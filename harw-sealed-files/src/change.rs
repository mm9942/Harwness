//! Text changes by exact text, patch or full text.
//!
//! Pure functions without file access, shared by host, phone and tools. Line
//! endings, a byte order mark and a missing final newline stay as they are.
//! Nothing is matched approximately.

use std::fmt;
use std::ops::Range;

use harw_protocol::cloud_files_v2::{HostRefusal, TextChange};

/// Largest text file that is changed, before and after the change.
pub const MAX_TEXT_FILE: usize = 8 * 1024 * 1024;

/// Line comparisons for all hunks of one patch. Many hunks that match nowhere
/// would otherwise block a host worker on a large file.
const MAX_COMPARISONS: u64 = 64_000_000;
const CONTEXT: usize = 3;
const MAX_PREVIEW: usize = 64 * 1024;

/// Above either limit the whole middle of two texts counts as one change.
const MAX_EDITS: usize = 1000;
const MAX_MIDDLE_LINES: usize = 200_000;

/// Apply one change to the current content of a file.
pub fn apply_text_change(current: &[u8], change: &TextChange) -> Result<Vec<u8>, HostRefusal> {
    if current.len() > MAX_TEXT_FILE {
        return Err(HostRefusal::TooLarge);
    }
    let text = std::str::from_utf8(current).map_err(|_| HostRefusal::Unsupported)?;
    match change {
        TextChange::Exact { old: empty, .. } | TextChange::Patch { text: empty }
            if empty.is_empty() =>
        {
            Err(HostRefusal::Unsupported)
        }
        _ if !change.is_valid() => Err(HostRefusal::TooLarge),
        TextChange::Exact {
            old,
            new,
            replace_all,
        } => replace_exact(text, old, new, *replace_all),
        TextChange::Patch { text: patch } => apply_patch(text, patch, MAX_COMPARISONS),
        TextChange::Full { text } => Ok(text.as_bytes().to_vec()),
    }
}

/// The same meaning as the `fs.edit` tool: one unique match, or all of them.
fn replace_exact(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<Vec<u8>, HostRefusal> {
    if old == new {
        return Err(HostRefusal::Unsupported);
    }
    let count = text.match_indices(old).count();
    if count == 0 || (count > 1 && !replace_all) {
        return Err(HostRefusal::PatchMismatch { line: 1 });
    }
    // Known before anything is allocated: a short text that occurs very often
    // could grow to terabytes.
    let kept = text.len() - count * old.len();
    count
        .checked_mul(new.len())
        .and_then(|added| added.checked_add(kept))
        .filter(|size| *size <= MAX_TEXT_FILE)
        .ok_or(HostRefusal::TooLarge)?;
    Ok(text.replace(old, new).into_bytes())
}

/// Lines with their line ending.
fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// One content line of a patch, without its mark and its `\n`.
#[derive(Clone, Copy)]
struct PatchLine<'p> {
    /// 1-based line of the patch text.
    number: u64,
    text: &'p str,
    /// Whether the line ends with `\n` in the file.
    ended: bool,
}

impl PatchLine<'_> {
    fn is(&self, line: &str) -> bool {
        match line.strip_suffix('\n') {
            Some(text) => self.ended && text == self.text,
            None => !self.ended && line == self.text,
        }
    }
}

struct Hunk<'p> {
    /// 1-based line of the header in the patch text.
    number: u64,
    /// First line of the old side. With an empty old side: the line after which
    /// the new side is inserted.
    start: usize,
    old: Vec<PatchLine<'p>>,
    new: Vec<PatchLine<'p>>,
}

/// Reads a unified patch of exactly one file.
fn parse_patch(patch: &str) -> Result<Vec<Hunk<'_>>, HostRefusal> {
    use HostRefusal::Unsupported;
    let mut lines = patch.split_inclusive('\n').zip(1_u64..).peekable();
    lines.next_if(|(line, _)| line.starts_with("diff "));
    lines.next_if(|(line, _)| line.starts_with("index "));
    if let Some((old, _)) = lines.next_if(|(line, _)| line.starts_with("--- ")) {
        let new = lines
            .next()
            .and_then(|(line, _)| line.strip_prefix("+++ "))
            .ok_or(Unsupported)?;
        if !old
            .strip_prefix("--- ")
            .is_some_and(|old| same_file(old, new))
        {
            return Err(Unsupported);
        }
    }
    let mut hunks = Vec::new();
    // Renames, modes, binary data and a second file have no place here: only
    // hunks may follow.
    while let Some((line, number)) = lines.next() {
        let (start, mut old_left, mut new_left) = hunk_header(line).ok_or(Unsupported)?;
        let mut hunk = Hunk {
            number,
            start,
            old: Vec::new(),
            new: Vec::new(),
        };
        // The counts decide where the body ends. A removed line `-- x` looks
        // like the header of another file.
        while old_left > 0 || new_left > 0 {
            let (line, number) = lines.next().ok_or(Unsupported)?;
            let (in_old, in_new, content) = if let Some(content) = line.strip_prefix(' ') {
                (true, true, content)
            } else if let Some(content) = line.strip_prefix('-') {
                (true, false, content)
            } else if let Some(content) = line.strip_prefix('+') {
                (false, true, content)
            } else if matches!(line, "\n" | "\r\n") {
                // An empty context line whose space was trimmed.
                (true, true, line)
            } else {
                return Err(Unsupported);
            };
            // Without this mark the line has a line ending in the file, even if
            // the patch text itself stops without one.
            let unended = lines
                .next_if(|(line, _)| line.starts_with("\\ "))
                .is_some();
            let text = content.strip_suffix('\n').unwrap_or(content);
            if unended && text.is_empty() {
                return Err(Unsupported);
            }
            let line = PatchLine {
                number,
                text,
                ended: !unended,
            };
            if in_old {
                old_left = old_left.checked_sub(1).ok_or(Unsupported)?;
                hunk.old.push(line);
            }
            if in_new {
                new_left = new_left.checked_sub(1).ok_or(Unsupported)?;
                hunk.new.push(line);
            }
        }
        hunks.push(hunk);
    }
    if hunks.is_empty() {
        return Err(Unsupported);
    }
    Ok(hunks)
}

/// Compares the names after `--- ` and `+++ `. Which file the patch is applied
/// to is decided by the caller, never by these names.
fn same_file(old: &str, new: &str) -> bool {
    fn name<'a>(text: &'a str, prefix: &str) -> &'a str {
        let text = text.trim_end_matches(['\r', '\n']);
        let text = text.split_once('\t').map_or(text, |(name, _)| name);
        // Git puts names with special characters in quotes.
        let text = text.strip_prefix('"').unwrap_or(text);
        text.strip_prefix(prefix).unwrap_or(text)
    }
    let (old, new) = (name(old, "a/"), name(new, "b/"));
    old == new && !old.is_empty() && old != "/dev/null"
}

/// Start of the old side and both line counts of `@@ -a[,b] +c[,d] @@`.
fn hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    fn number(text: &str) -> Option<usize> {
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse().ok())
            .flatten()
    }
    fn range(text: &str) -> Option<(usize, usize)> {
        match text.split_once(',') {
            Some((start, count)) => Some((number(start)?, number(count)?)),
            None => Some((number(text)?, 1)),
        }
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let (old, rest) = line.strip_prefix("@@ -")?.split_once(" +")?;
    let (new, section) = rest.split_once(" @@")?;
    let (start, old_count) = range(old)?;
    let (_, new_count) = range(new)?;
    let section_fits = section.is_empty() || section.starts_with(' ');
    let empty = old_count == 0 && new_count == 0;
    let before_first = start == 0 && old_count > 0;
    (section_fits && !empty && !before_first).then_some((start, old_count, new_count))
}

/// Looks for the place of each hunk and counts the line comparisons.
struct Search<'a> {
    file: &'a [&'a str],
    left: u64,
}

impl Search<'_> {
    fn fits(&mut self, hunk: &Hunk<'_>, at: usize) -> Result<bool, HostRefusal> {
        let lines = self.file.get(at..).unwrap_or_default();
        if lines.len() < hunk.old.len() {
            return Ok(false);
        }
        for (expected, line) in hunk.old.iter().zip(lines) {
            self.left = self.left.checked_sub(1).ok_or(HostRefusal::TooLarge)?;
            if !expected.is(line) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The stated place, or the only other one in the whole file. `free_from`
    /// is the end of the previous hunk.
    fn place(&mut self, hunk: &Hunk<'_>, free_from: usize) -> Result<usize, HostRefusal> {
        let misplaced = HostRefusal::PatchMismatch { line: hunk.number };
        if hunk.old.is_empty() {
            return if (free_from..=self.file.len()).contains(&hunk.start) {
                Ok(hunk.start)
            } else {
                Err(misplaced)
            };
        }
        let stated = hunk.start.saturating_sub(1);
        if stated >= free_from && self.fits(hunk, stated)? {
            return Ok(stated);
        }
        let mut found = None;
        for at in 0..=self.file.len().saturating_sub(hunk.old.len()) {
            if self.fits(hunk, at)? && found.replace(at).is_some() {
                return Err(misplaced);
            }
        }
        match found {
            Some(at) if at >= free_from => Ok(at),
            Some(_) => Err(misplaced),
            None => Err(HostRefusal::PatchMismatch {
                line: self.first_difference(hunk, stated),
            }),
        }
    }

    fn first_difference(&self, hunk: &Hunk<'_>, at: usize) -> u64 {
        let lines = self.file.get(at..).unwrap_or_default();
        hunk.old
            .iter()
            .enumerate()
            .find(|(index, expected)| !lines.get(*index).is_some_and(|line| expected.is(line)))
            .map_or(hunk.number, |(_, expected)| expected.number)
    }
}

/// The new content while it is put together.
struct Output {
    bytes: Vec<u8>,
    /// Patch line that was used last.
    line: u64,
}

impl Output {
    /// Adds one line, but never behind a line without a line ending: that
    /// would join two lines.
    fn push(&mut self, line: &str) -> Result<(), HostRefusal> {
        if self.bytes.last().is_some_and(|last| *last != b'\n') {
            return Err(HostRefusal::PatchMismatch { line: self.line });
        }
        self.bytes.extend_from_slice(line.as_bytes());
        Ok(())
    }
}

fn apply_patch(text: &str, patch: &str, comparisons: u64) -> Result<Vec<u8>, HostRefusal> {
    let hunks = parse_patch(patch)?;
    let file = split_lines(text);
    let mut search = Search {
        file: &file,
        left: comparisons,
    };
    let mut out = Output {
        bytes: Vec::with_capacity(text.len()),
        line: 1,
    };
    let mut done = 0;
    for hunk in &hunks {
        let at = search.place(hunk, done)?;
        for line in &file[done..at] {
            out.push(line)?;
        }
        for line in &hunk.new {
            out.line = line.number;
            out.push(line.text)?;
            if line.ended {
                out.bytes.push(b'\n');
            }
        }
        done = at + hunk.old.len();
    }
    for line in &file[done..] {
        out.push(line)?;
    }
    if out.bytes.len() > MAX_TEXT_FILE {
        return Err(HostRefusal::TooLarge);
    }
    Ok(out.bytes)
}

/// Lines that differ. Between two regions lies at least one equal line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Region {
    old: Range<usize>,
    new: Range<usize>,
}

/// A small line diff of its own. The one of `harw-tool-fsread` would bring
/// harw-tools, harw-extension-api, harw-config and nine more crates into every
/// phone build.
fn regions(old: &[&str], new: &[&str]) -> Vec<Region> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[prefix..], &new[prefix..]);
    let suffix = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_middle = &old_rest[..old_rest.len() - suffix];
    let new_middle = &new_rest[..new_rest.len() - suffix];
    if old_middle.is_empty() && new_middle.is_empty() {
        return Vec::new();
    }
    let script = if old_middle.is_empty()
        || new_middle.is_empty()
        || old_middle.len() + new_middle.len() > MAX_MIDDLE_LINES
    {
        None
    } else {
        edit_script(old_middle, new_middle)
    };
    let Some(script) = script else {
        return vec![Region {
            old: prefix..prefix + old_middle.len(),
            new: prefix..prefix + new_middle.len(),
        }];
    };
    let mut regions: Vec<Region> = Vec::new();
    let (mut x, mut y) = (prefix, prefix);
    for edit in script {
        if edit != Edit::Equal
            && regions
                .last()
                .is_none_or(|last| last.old.end != x || last.new.end != y)
        {
            regions.push(Region {
                old: x..x,
                new: y..y,
            });
        }
        match edit {
            Edit::Equal => {
                x += 1;
                y += 1;
                continue;
            }
            Edit::Delete => x += 1,
            Edit::Insert => y += 1,
        }
        if let Some(last) = regions.last_mut() {
            last.old.end = x;
            last.new.end = y;
        }
    }
    regions
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Equal,
    Delete,
    Insert,
}

/// Shortest edit script after Myers, as in `harw-tool-fsread/src/textdiff.rs`.
/// `None` above [`MAX_EDITS`]; the memory grows with the square of the edits.
fn edit_script(old: &[&str], new: &[&str]) -> Option<Vec<Edit>> {
    let n = isize::try_from(old.len()).ok()?;
    let m = isize::try_from(new.len()).ok()?;
    let limit = (old.len() + new.len()).min(MAX_EDITS);
    let max_d = isize::try_from(limit).ok()?;
    let index = |k: isize| usize::try_from(k + max_d + 1).ok();
    // Furthest `x` on each diagonal `k`, and its state before every step.
    let mut furthest = vec![0_isize; 2 * limit + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'search: for d in 0..=max_d {
        trace.push(furthest[index(-d - 1)?..=index(d + 1)?].to_vec());
        let mut k = -d;
        while k <= d {
            let below = furthest[index(k - 1)?];
            let above = furthest[index(k + 1)?];
            let mut x = if k == -d || (k != d && below < above) {
                above
            } else {
                below + 1
            };
            let mut y = x - k;
            while x < n
                && y < m
                && old[usize::try_from(x).ok()?] == new[usize::try_from(y).ok()?]
            {
                x += 1;
                y += 1;
            }
            furthest[index(k)?] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    let mut script = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=found?).rev() {
        let before = &trace[usize::try_from(d).ok()?];
        let furthest = |k: isize| before.get(usize::try_from(k + d + 1).ok()?).copied();
        let k = x - y;
        let previous_k = if k == -d || (k != d && furthest(k - 1)? < furthest(k + 1)?) {
            k + 1
        } else {
            k - 1
        };
        let previous_x = furthest(previous_k)?;
        let previous_y = previous_x - previous_k;
        while x > previous_x && y > previous_y {
            script.push(Edit::Equal);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == previous_x {
                script.push(Edit::Insert);
                y -= 1;
            } else {
                script.push(Edit::Delete);
                x -= 1;
            }
        }
    }
    script.reverse();
    Some(script)
}

/// Unified hunks without file names. Stops behind the line that exceeds
/// `limit`, so a longer result is incomplete.
fn unified_hunks(old: &[&str], new: &[&str], regions: &[Region], limit: usize) -> String {
    fn shown(range: &Range<usize>) -> String {
        match range.len() {
            0 => format!("{},0", range.start),
            1 => (range.start + 1).to_string(),
            len => format!("{},{len}", range.start + 1),
        }
    }
    let mut out = String::new();
    let mut rest = regions;
    while let Some(first) = rest.first() {
        // Regions whose context would touch share one hunk.
        let last = rest
            .windows(2)
            .take_while(|pair| pair[1].old.start - pair[0].old.end <= 2 * CONTEXT)
            .count();
        let (group, following) = rest.split_at(last + 1);
        rest = following;
        let lead = first.old.start.min(CONTEXT);
        let tail = (old.len() - group[last].old.end).min(CONTEXT);
        let old_shown = first.old.start - lead..group[last].old.end + tail;
        let new_shown = first.new.start - lead..group[last].new.end + tail;
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            shown(&old_shown),
            shown(&new_shown)
        ));
        let mut from = old_shown.start;
        let mut pieces = Vec::with_capacity(3 * group.len() + 1);
        for region in group {
            pieces.push((' ', &old[from..region.old.start]));
            pieces.push(('-', &old[region.old.clone()]));
            pieces.push(('+', &new[region.new.clone()]));
            from = region.old.end;
        }
        pieces.push((' ', &old[from..old_shown.end]));
        for (mark, lines) in pieces {
            for line in lines {
                out.push(mark);
                out.push_str(line);
                if !line.ends_with('\n') {
                    out.push_str("\n\\ No newline at end of file\n");
                }
                if out.len() > limit {
                    return out;
                }
            }
        }
    }
    out
}

/// What a change does, for display.
#[derive(Clone, PartialEq, Eq)]
pub struct TextPreview {
    /// Unified hunks with three lines of context, at most 64 KiB.
    pub diff: String,
    /// Lines of the whole change, also when `diff` is shortened.
    pub added: u64,
    pub removed: u64,
    pub shortened: bool,
}

impl fmt::Debug for TextPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextPreview")
            .field("length", &self.diff.len())
            .field("added", &self.added)
            .field("removed", &self.removed)
            .field("shortened", &self.shortened)
            .finish()
    }
}

#[must_use]
pub fn preview(old: &str, new: &str) -> TextPreview {
    let (old, new) = (split_lines(old), split_lines(new));
    let regions = regions(&old, &new);
    let mut diff = unified_hunks(&old, &new, &regions, MAX_PREVIEW);
    let shortened = diff.len() > MAX_PREVIEW;
    if shortened {
        let mut end = MAX_PREVIEW;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        let line_end = diff[..end].rfind('\n').map_or(0, |at| at + 1);
        // Cut inside a line only if a whole line would hide most of the text.
        diff.truncate(if line_end > MAX_PREVIEW / 2 {
            line_end
        } else {
            end
        });
    }
    TextPreview {
        diff,
        added: regions.iter().map(|region| region.new.len() as u64).sum(),
        removed: regions.iter().map(|region| region.old.len() as u64).sum(),
        shortened,
    }
}

/// Changes of both sides that cannot be combined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conflicts {
    pub count: usize,
    /// 1-based line of `base`.
    pub first_line: u64,
}

/// Apply my change of `base` to `theirs`. Changes that overlap or touch are
/// conflicts, unless both sides made the identical change; it is then applied
/// once.
pub fn rebase(base: &str, mine: &str, theirs: &str) -> Result<Vec<u8>, Conflicts> {
    fn touches(range: &Range<usize>, region: &Region) -> bool {
        range.start <= region.old.end && region.old.start <= range.end
    }
    let (base, mine, theirs) = (split_lines(base), split_lines(mine), split_lines(theirs));
    let (my_regions, their_regions) = (regions(&base, &mine), regions(&base, &theirs));
    let mut my_rest = my_regions.iter().peekable();
    let mut their_rest = their_regions.iter().peekable();
    let mut merged: Vec<(&Range<usize>, &[&str])> = Vec::new();
    let mut conflicts: Option<Conflicts> = None;
    loop {
        let (my_next, their_next) = (my_rest.peek().copied(), their_rest.peek().copied());
        match (my_next, their_next) {
            (Some(my), Some(their)) if touches(&my.old, their) => {
                my_rest.next();
                their_rest.next();
                let my_lines = &mine[my.new.clone()];
                if my.old == their.old && my_lines == &theirs[their.new.clone()] {
                    merged.push((&my.old, my_lines));
                    continue;
                }
                // One conflict covers everything that hangs together.
                let mut range = my.old.start.min(their.old.start)..my.old.end.max(their.old.end);
                while let Some(more) = my_rest
                    .next_if(|region| touches(&range, region))
                    .or_else(|| their_rest.next_if(|region| touches(&range, region)))
                {
                    range.end = range.end.max(more.old.end);
                }
                conflicts
                    .get_or_insert(Conflicts {
                        count: 0,
                        first_line: range.start as u64 + 1,
                    })
                    .count += 1;
            }
            (Some(my), their) if their.is_none_or(|their| my.old.start < their.old.start) => {
                my_rest.next();
                merged.push((&my.old, &mine[my.new.clone()]));
            }
            (_, Some(their)) => {
                their_rest.next();
                merged.push((&their.old, &theirs[their.new.clone()]));
            }
            // The arm above takes every change of mine without one of theirs.
            (_, None) => break,
        }
    }
    if let Some(conflicts) = conflicts {
        return Err(conflicts);
    }
    let end = base.len()..base.len();
    merged.push((&end, &[]));
    let mut out: Vec<u8> = Vec::new();
    let mut done = 0;
    for (range, lines) in merged {
        for line in base[done..range.start].iter().chain(lines) {
            if out.last().is_some_and(|last| *last != b'\n') {
                return Err(Conflicts {
                    count: 1,
                    first_line: range.start as u64 + 1,
                });
            }
            out.extend_from_slice(line.as_bytes());
        }
        done = range.end;
    }
    Ok(out)
}

/// The smallest form of a change: exact text, a patch or the full text. The two
/// short forms are used only if they really turn `old` into `new`.
///
/// `Full` may exceed `MAX_INLINE_TEXT`. The caller checks `is_valid()` and
/// sends such a text as an upload.
#[must_use]
pub fn smallest_change(old: &str, new: &str) -> TextChange {
    let mut best = TextChange::Full {
        text: new.to_owned(),
    };
    if old == new {
        return best;
    }
    let mut best_len = new.len();
    let works = |change: &TextChange| {
        change.is_valid()
            && apply_text_change(old.as_bytes(), change)
                .is_ok_and(|result| result == new.as_bytes())
    };
    let (old_lines, new_lines) = (split_lines(old), split_lines(new));
    let regions = regions(&old_lines, &new_lines);
    if let [region] = regions.as_slice() {
        // Context only as far as the text needs it to be unique.
        for context in 0..=CONTEXT {
            let lead = context.min(region.old.start);
            let tail = context.min(old_lines.len() - region.old.end);
            let old = old_lines[region.old.start - lead..region.old.end + tail].concat();
            let new = new_lines[region.new.start - lead..region.new.end + tail].concat();
            let len = old.len() + new.len();
            if len >= best_len {
                break;
            }
            let change = TextChange::Exact {
                old,
                new,
                replace_all: false,
            };
            if works(&change) {
                best = change;
                best_len = len;
                break;
            }
        }
    }
    let mut text = String::from("--- a/file\n+++ b/file\n");
    text.push_str(&unified_hunks(&old_lines, &new_lines, &regions, best_len));
    if text.len() < best_len {
        let change = TextChange::Patch { text };
        if works(&change) {
            return change;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use harw_protocol::cloud_files_v2::MAX_INLINE_TEXT;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn exact(old: &str, new: &str, replace_all: bool) -> TextChange {
        TextChange::Exact {
            old: old.into(),
            new: new.into(),
            replace_all,
        }
    }

    fn patch(text: &str) -> TextChange {
        TextChange::Patch { text: text.into() }
    }

    fn apply(text: &str, change: &TextChange) -> TestResult<String> {
        let changed = apply_text_change(text.as_bytes(), change)
            .map_err(|refusal| format!("{refusal:?}"))?;
        Ok(String::from_utf8(changed)?)
    }

    fn refusal(text: &str, change: &TextChange) -> Option<HostRefusal> {
        apply_text_change(text.as_bytes(), change).err()
    }

    fn mismatch(line: u64) -> Option<HostRefusal> {
        Some(HostRefusal::PatchMismatch { line })
    }

    /// Deterministic generator, as in the tests of `textdiff.rs`.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }

        fn text(&mut self, lines: u64, kinds: u64) -> String {
            let mut text = String::new();
            for _ in 0..self.below(lines) {
                match self.below(kinds) {
                    0 => text.push('\n'),
                    1 => text.push_str("-- x\r\n"),
                    2 => text.push_str("++ y\n"),
                    kind => text.push_str(&format!("line {kind}\n")),
                }
            }
            if self.below(3) == 0 {
                text.push_str("end");
            }
            text
        }
    }

    #[test]
    fn exact_text_is_unique_or_replaced_everywhere() -> TestResult {
        let text = "\u{feff}one\r\ntwo\r\none";
        assert_eq!(
            apply(text, &exact("two\r\n", "2\r\n", false))?,
            "\u{feff}one\r\n2\r\none"
        );
        assert_eq!(
            apply(text, &exact("one", "", true))?,
            "\u{feff}\r\ntwo\r\n"
        );
        assert_eq!(refusal(text, &exact("one", "1", false)), mismatch(1));
        assert_eq!(refusal(text, &exact("two\n", "2", false)), mismatch(1));
        for unsupported in [
            exact("one", "one", true),
            exact("", "x", false),
            patch(""),
        ] {
            assert_eq!(
                refusal(text, &unsupported),
                Some(HostRefusal::Unsupported)
            );
        }
        assert_eq!(
            apply_text_change(&[0xff, b'a'], &exact("a", "b", false)),
            Err(HostRefusal::Unsupported)
        );
        Ok(())
    }

    #[test]
    fn sizes_are_limited_before_anything_is_built() -> TestResult {
        let many = "a".repeat(1024 * 1024);
        let long = "b".repeat(MAX_INLINE_TEXT - 1);
        assert_eq!(
            refusal(&many, &exact("a", &long, true)),
            Some(HostRefusal::TooLarge)
        );
        assert_eq!(
            refusal("a", &exact("a", &"b".repeat(MAX_INLINE_TEXT), false)),
            Some(HostRefusal::TooLarge)
        );
        assert_eq!(
            apply_text_change(&vec![b'a'; MAX_TEXT_FILE + 1], &exact("a", "b", true)),
            Err(HostRefusal::TooLarge)
        );
        let full = TextChange::Full {
            text: "\u{feff}new\r\nlast".into(),
        };
        assert_eq!(apply("old\n", &full)?, "\u{feff}new\r\nlast");
        Ok(())
    }

    #[test]
    fn patch_applies_with_and_without_headers() -> TestResult {
        let text = "one\ntwo\nthree\n";
        let hunk = "@@ -1,3 +1,3 @@ section\n one\n-two\n+TWO\n three\n";
        for header in [
            "",
            "--- a/x.txt\t2026-01-01\n+++ b/x.txt\n",
            "--- x.txt\r\n+++ x.txt\r\n",
            "diff --git a/x b/x\nindex 1234..5678 100644\n--- \"a/x\"\n+++ \"b/x\"\n",
        ] {
            let change = patch(&format!("{header}{hunk}"));
            assert_eq!(apply(text, &change)?, "one\nTWO\nthree\n");
        }
        // The patch text may stop without a line ending.
        assert_eq!(
            apply("a\nb\n", &patch("@@ -2 +2 @@\n-b\n+c"))?,
            "a\nc\n"
        );
        Ok(())
    }

    #[test]
    fn patch_keeps_line_endings_and_byte_order_mark() -> TestResult {
        let text = "\u{feff}one\r\ntwo\r\n\r\nend\r\n";
        let change = patch("@@ -1,4 +1,4 @@\n \u{feff}one\r\n-two\r\n+2\r\n\r\n end\r\n");
        assert_eq!(apply(text, &change)?, "\u{feff}one\r\n2\r\n\r\nend\r\n");
        let unix = patch("@@ -2 +2 @@\n-two\n+2\n");
        assert_eq!(refusal(text, &unix), mismatch(2));
        Ok(())
    }

    #[test]
    fn missing_final_newline_is_added_removed_and_kept() -> TestResult {
        let mark = "\\ No newline at end of file\n";
        let added = patch(&format!("@@ -2 +2 @@\n-b\n{mark}+b\n"));
        assert_eq!(apply("a\nb", &added)?, "a\nb\n");
        assert_eq!(refusal("a\nb\n", &added), mismatch(2));
        let removed = patch(&format!("@@ -2 +2 @@\n-b\n+b\n{mark}"));
        assert_eq!(apply("a\nb\n", &removed)?, "a\nb");
        let kept = patch(&format!("@@ -1,2 +1,2 @@\n-a\n+A\n b\n{mark}"));
        assert_eq!(apply("a\nb", &kept)?, "A\nb");
        // Nothing may follow a line without a line ending.
        assert_eq!(
            refusal("a\nb", &patch("@@ -2,0 +3 @@\n+c\n")),
            mismatch(2)
        );
        assert_eq!(
            refusal("a\nb\n", &patch(&format!("@@ -1 +1 @@\n-a\n+A\n{mark}"))),
            mismatch(3)
        );
        Ok(())
    }

    #[test]
    fn hunks_without_an_old_side_insert_after_their_line() -> TestResult {
        assert_eq!(apply("", &patch("@@ -0,0 +1,2 @@\n+a\n+b\n"))?, "a\nb\n");
        assert_eq!(apply("a\nb\n", &patch("@@ -1,0 +2 @@\n+x\n"))?, "a\nx\nb\n");
        assert_eq!(apply("a\n", &patch("@@ -1 +0,0 @@\n-a\n"))?, "");
        assert_eq!(
            refusal("a\n", &patch("@@ -2,0 +3 @@\n+x\n")),
            mismatch(1)
        );
        Ok(())
    }

    #[test]
    fn moved_hunk_needs_exactly_one_place() -> TestResult {
        let change = patch("@@ -1,2 +1,2 @@\n x\n-old\n+new\n");
        assert_eq!(apply("0\n1\nx\nold\n", &change)?, "0\n1\nx\nnew\n");
        // The stated place wins over a repetition.
        assert_eq!(apply("x\nold\nx\nold\n", &change)?, "x\nnew\nx\nold\n");
        assert_eq!(refusal("0\nx\nold\nx\nold\n", &change), mismatch(1));
        assert_eq!(refusal("x\nother\n", &change), mismatch(3));
        assert_eq!(refusal("", &change), mismatch(2));
        Ok(())
    }

    #[test]
    fn overlapping_hunks_are_refused() -> TestResult {
        let text = "a\nb\nc\nd\n";
        let apart = "@@ -1 +1 @@\n-a\n+A\n@@ -2 +2 @@\n-b\n+B\n";
        assert_eq!(apply(text, &patch(apart))?, "A\nB\nc\nd\n");
        let overlapping = "@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n";
        assert_eq!(refusal(text, &patch(overlapping)), mismatch(5));
        let backwards = "@@ -3 +3 @@\n-c\n+C\n@@ -1,0 +2 @@\n+x\n";
        assert_eq!(refusal(text, &patch(backwards)), mismatch(4));
        Ok(())
    }

    #[test]
    fn removed_line_may_look_like_a_header() -> TestResult {
        let change = patch("@@ -1,2 +1,2 @@\n--- x\n+++ y\n last\n");
        assert_eq!(apply("-- x\nlast\n", &change)?, "++ y\nlast\n");
        Ok(())
    }

    #[test]
    fn anything_but_one_plain_file_is_unsupported() {
        let hunk = "@@ -1 +1 @@\n-a\n+b\n";
        for text in [
            format!("--- a/x\n+++ b/y\n{hunk}"),
            format!("--- a/x\n{hunk}"),
            format!("--- /dev/null\n+++ b/x\n{hunk}"),
            format!("--- a/x\n+++ b/x\n{hunk}--- a/y\n+++ b/y\n{hunk}"),
            format!("{hunk}diff --git a/y b/y\n"),
            format!("diff --git a/x b/y\nrename from x\nrename to y\n{hunk}"),
            format!("diff --git a/x b/x\nold mode 100644\nnew mode 100755\n{hunk}"),
            "diff --git a/x b/x\nindex 1..2\nBinary files a/x and b/x differ\n".to_owned(),
            "diff --git a/x b/x\nindex 1..2\nGIT binary patch\nliteral 1\n".to_owned(),
            "--- a/x\n+++ b/x\n".to_owned(),
            "@@ -1,2 +1 @@\n-a\n+b\n".to_owned(),
            "@@ -1 +1 @@\n-a\n-b\n".to_owned(),
            "@@ -0 +1 @@\n-a\n+b\n".to_owned(),
            "@@ -1,0 +1,0 @@\n".to_owned(),
            "@@ -+1 +1 @@\n-a\n+b\n".to_owned(),
            "@@ -99999999999999999999999 +1 @@\n-a\n+b\n".to_owned(),
        ] {
            assert_eq!(
                refusal("a\n", &patch(&text)),
                Some(HostRefusal::Unsupported),
                "{text}"
            );
        }
    }

    #[test]
    fn search_stops_at_its_limit() {
        let text = "a\n".repeat(1000);
        let nowhere = "@@ -1,3 +1,2 @@\n a\n a\n-b\n";
        assert_eq!(
            apply_patch(&text, nowhere, 1000),
            Err(HostRefusal::TooLarge)
        );
        assert_eq!(
            apply_patch(&text, nowhere, MAX_COMPARISONS).err(),
            mismatch(4)
        );
    }

    #[test]
    fn preview_counts_everything_and_is_bounded() {
        let small = preview("a\nb\n", "a\nc");
        assert_eq!(
            small.diff,
            "@@ -1,2 +1,2 @@\n a\n-b\n+c\n\\ No newline at end of file\n"
        );
        assert_eq!((small.added, small.removed, small.shortened), (1, 1, false));
        assert!(preview("a\n", "a\n").diff.is_empty());

        let lines = preview("", &"a line of text\n".repeat(20_000));
        assert_eq!((lines.added, lines.removed, lines.shortened), (20_000, 0, true));
        assert!(lines.diff.len() <= MAX_PREVIEW && lines.diff.ends_with('\n'));

        let one_line = preview("", &"\u{fc}".repeat(MAX_PREVIEW));
        assert_eq!((one_line.added, one_line.shortened), (1, true));
        assert!(one_line.diff.len() <= MAX_PREVIEW && one_line.diff.len() > MAX_PREVIEW - 2);
        assert_eq!(
            format!("{small:?}"),
            format!(
                "TextPreview {{ length: {}, added: 1, removed: 1, shortened: false }}",
                small.diff.len()
            )
        );
    }

    #[test]
    fn many_edits_become_one_region() {
        let old: String = (0..1500).map(|line| format!("a{line}\n")).collect();
        let new: String = (0..1500).map(|line| format!("b{line}\n")).collect();
        let old = format!("same\n{old}same\n");
        let new = format!("same\n{new}same\n");
        assert_eq!(
            regions(&split_lines(&old), &split_lines(&new)),
            [Region {
                old: 1..1501,
                new: 1..1501
            }]
        );
    }

    #[test]
    fn rebase_combines_separate_changes_only() {
        let base = "1\n2\n3\n4\n5\n";
        let merged = rebase(base, "1\nmine\n3\n4\n5\n", "1\n2\n3\n4\ntheirs\n6\n");
        assert_eq!(merged.as_deref(), Ok(&b"1\nmine\n3\n4\ntheirs\n6\n"[..]));
        // Identical on both sides, and one more change of mine.
        let merged = rebase(base, "1\nx\n3\n4\nmine\n", "1\nx\n3\n4\n5\n");
        assert_eq!(merged.as_deref(), Ok(&b"1\nx\n3\n4\nmine\n"[..]));
        for (mine, theirs, count, first_line) in [
            ("1\nx\n3\n4\n5\n", "1\ny\n3\n4\n5\n", 1, 2),
            // Neighbouring lines touch.
            ("1\nx\n3\n4\n5\n", "1\n2\ny\n4\n5\n", 1, 2),
            // Two different insertions at the same place.
            ("1\n2\n3\n4\n5\nx\n", "1\n2\n3\n4\n5\ny\n", 1, 6),
            ("x\n2\n3\n4\nx\n", "y\n2\n3\n4\ny\n", 2, 1),
            ("1\n2\n3\n4\n5", "1\n2\n3\n4\n5\n6\n", 1, 5),
        ] {
            assert_eq!(
                rebase(base, mine, theirs),
                Err(Conflicts { count, first_line })
            );
        }
    }

    #[test]
    fn random_patches_and_rebases_give_the_new_text() -> TestResult {
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        for _ in 0..500 {
            let (old, new) = (random.text(12, 5), random.text(12, 5));
            let (old_lines, new_lines) = (split_lines(&old), split_lines(&new));
            let regions = regions(&old_lines, &new_lines);
            if old != new {
                let hunks = unified_hunks(&old_lines, &new_lines, &regions, usize::MAX);
                assert_eq!(apply(&old, &patch(&hunks))?, new, "{old:?} {hunks}");
            }
            assert_eq!(apply(&old, &smallest_change(&old, &new))?, new);
            assert_eq!(rebase(&old, &new, &old).as_deref(), Ok(new.as_bytes()));
            assert_eq!(rebase(&old, &old, &new).as_deref(), Ok(new.as_bytes()));
            assert_eq!(rebase(&old, &new, &new).as_deref(), Ok(new.as_bytes()));
        }
        Ok(())
    }

    #[test]
    fn smallest_change_uses_the_short_forms() -> TestResult {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let (mut exact, mut patches) = (0, 0);
        for _ in 0..200 {
            let old: Vec<String> = (0..60)
                .map(|_| format!("a longer line of text with number {}\n", random.below(20)))
                .collect();
            let mut new = old.clone();
            for _ in 0..=random.below(2) {
                let at = usize::try_from(random.below(60))?;
                new[at] = format!("changed {}\n", random.below(9));
            }
            let (old, new) = (old.concat(), new.concat());
            let change = smallest_change(&old, &new);
            match change {
                TextChange::Exact { .. } => exact += 1,
                TextChange::Patch { .. } => patches += 1,
                TextChange::Full { .. } => {}
            }
            assert_eq!(apply(&old, &change)?, new);
        }
        assert!(exact > 0 && patches > 0);

        let same = smallest_change("a\n", "a\n");
        assert_eq!(same, TextChange::Full { text: "a\n".into() });
        let long = "x".repeat(MAX_INLINE_TEXT + 1);
        assert!(!smallest_change("", &long).is_valid());
        Ok(())
    }
}
