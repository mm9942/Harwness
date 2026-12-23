//! The whole retained findings export, oldest row first: [`read_retained`].
//!
//! # Purpose
//! [`read_findings_tail`](crate::findings::read_findings_tail) and
//! [`VerifiedFindingsExport::read_checked`] see at most the newest 256 KiB.
//! This reader walks every rotated generation (`<path>.64` … `<path>.1`) and
//! then the current file, for views over everything the sentinel still keeps.
//!
//! # Untrusted input
//! Every file is opened under the pinned directory with the checks of the
//! verified reader: expected owner, no group or world write, one hard link, no
//! symlink. A refused file fails the whole call. Rows are read in chunks and
//! validated one by one, so memory is bounded by the row limit. A row that is
//! damaged, too long, dated in the future or from another host is skipped and
//! counted; it never fails the call.
//!
//! # Rotation
//! The files only move to higher numbers. When one moved during the read, the
//! read starts again once; if that happens again, the rows of the second pass
//! are returned as incomplete.
//!
//! # Concurrency
//! Read-only and without shared state; nothing is logged.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use harw_types::{FindingId, HostId};
use time::OffsetDateTime;

use crate::cursor::FindingsCursor;
use crate::error::DodClientError;
use crate::findings::{
    FindingLine, MAX_LINE_BYTES, ROTATION_ATTEMPTS, ReadStage, VerifiedFindingsExport,
    generation_path, latest_plausible, parse_record,
};

/// Highest rotated generation that is looked for, the largest value the
/// sentinel accepts for `--findings-export-keep`.
const MAX_GENERATIONS: u32 = 64;

/// How much of a file is read at once.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// What [`read_retained`] accepts and how much it reads.
///
/// The export does not know its own host and the reader never reads the clock,
/// so the caller names both here.
#[derive(Debug, Clone)]
pub struct HistoryLimits {
    /// Only rows of this host are returned; others count as unreadable.
    pub host: HostId,
    /// Current time; a row dated more than
    /// [`MAX_CLOCK_SKEW`](crate::findings::MAX_CLOCK_SKEW) after it is
    /// implausible and counts as unreadable.
    pub now: OffsetDateTime,
    /// Most export bytes read, spent from the newest row backwards.
    pub max_bytes: u64,
    /// Most rows returned; the newest are kept.
    pub max_lines: usize,
}

/// The rows [`read_retained`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetainedHistory {
    /// Rows in file order, which is recording order: oldest first. Every
    /// export position (sentinel instance and sequence) appears once.
    pub lines: Vec<FindingLine>,
    /// Finished rows that were skipped: damaged, too long, implausibly dated,
    /// from another host, or reusing a position with another finding id.
    pub unreadable_lines: u64,
    /// `false` when a limit cut older rows, when a generation between two
    /// existing files (or the current file while rotated files exist) is
    /// missing, or when the export kept changing during the read. Skipped rows
    /// are only counted and an unfinished last row is left for the next read;
    /// neither changes this value. It says nothing about rows the sentinel has
    /// already rotated away.
    pub complete: bool,
}

/// Reads every retained row of `export`, oldest first.
///
/// No export file at all is an empty, complete history.
///
/// # Errors
/// Any refusal of the verified reader, for the directory or for one of the
/// files (owner, permissions, hard link, symlink, not a regular file), and any
/// I/O failure.
pub fn read_retained(
    export: &VerifiedFindingsExport,
    limits: HistoryLimits,
) -> Result<RetainedHistory, DodClientError> {
    read_retained_with(export, &limits, |_| {})
}

/// [`read_retained`] with a hook that runs at each [`ReadStage`] of a pass
/// (tests inject rotations there).
fn read_retained_with(
    export: &VerifiedFindingsExport,
    limits: &HistoryLimits,
    mut hook: impl FnMut(ReadStage),
) -> Result<RetainedHistory, DodClientError> {
    let mut attempt = 1;
    loop {
        let (mut history, stable) = read_pass(export, limits, &mut hook)?;
        if stable {
            return Ok(history);
        }
        if attempt >= ROTATION_ATTEMPTS {
            history.complete = false;
            return Ok(history);
        }
        attempt += 1;
    }
}

/// One pass over all files; the second value is `false` when the export
/// changed meanwhile.
fn read_pass(
    export: &VerifiedFindingsExport,
    limits: &HistoryLimits,
    hook: &mut impl FnMut(ReadStage),
) -> Result<(RetainedHistory, bool), DodClientError> {
    export.confirm()?;
    // Slot 0 is the current file, slot n the generation `<path>.n`. A file only
    // moves to a higher slot, so opening upwards misses none.
    let current = export.findings_path();
    let mut paths: Vec<PathBuf> = vec![current.clone()];
    paths.extend((1..=MAX_GENERATIONS).map(|generation| generation_path(&current, generation)));
    let mut opened = Vec::with_capacity(paths.len());
    for (slot, path) in paths.iter().enumerate() {
        if slot == 1 {
            hook(ReadStage::BetweenOpens);
        }
        opened.push(export.open_file(path)?);
    }
    let identities: Vec<Option<(u64, u64)>> = opened
        .iter()
        .map(|file| file.as_ref().map(|file| file.identity))
        .collect();
    let mut rows = Rows::new(limits);
    // A free slot below an existing file is a missing generation.
    rows.complete = identities
        .iter()
        .skip_while(|identity| identity.is_some())
        .all(Option::is_none);

    // Spend the byte limit from the newest file backwards.
    let mut budget = limits.max_bytes;
    let mut taken = HashSet::new();
    let mut kept = Vec::new();
    for ((slot, path), file) in paths.iter().enumerate().zip(opened) {
        let Some(file) = file else {
            continue;
        };
        // A rotation between two opens shows the same file in both slots.
        if !taken.insert(file.identity) {
            continue;
        }
        let start = file.size.saturating_sub(budget);
        budget = budget.saturating_sub(file.size);
        rows.complete &= start == 0;
        if start < file.size {
            kept.push((slot, path, file, start));
        }
    }

    let mut stable = true;
    for (slot, path, file, start) in kept.iter().rev() {
        // No writer continues a rotated file, so its last row is finished.
        let sealed = *slot != 0;
        stable &= read_rows(path, &file.file, *start, file.size, sealed, &mut rows)?;
    }

    hook(ReadStage::BeforeStability);
    for (path, identity) in paths.iter().zip(&identities) {
        stable &= export.open_file(path)?.map(|file| file.identity) == *identity;
    }
    export.confirm()?;
    Ok((rows.into_history(), stable))
}

/// Reads the bytes `start..size` of `file` row by row into `rows`, never past
/// the size seen when it was opened. A row cut by `start` is dropped, and so is
/// an unfinished last row unless the file is `sealed`.
///
/// Returns `false` when the file ended early.
fn read_rows(
    path: &Path,
    mut file: &File,
    start: u64,
    size: u64,
    sealed: bool,
    rows: &mut Rows<'_>,
) -> Result<bool, DodClientError> {
    // One byte before the window: a newline there means `start` is a row
    // boundary, and dropping up to the first newline then drops nothing.
    let from = start.saturating_sub(1);
    let mut cut = start > 0;
    file.seek(SeekFrom::Start(from))
        .map_err(|error| DodClientError::io(path, error))?;
    let mut remaining = size.saturating_sub(from);
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    let mut row: Vec<u8> = Vec::new();
    while remaining > 0 {
        let want = usize::try_from(remaining).map_or(chunk.len(), |left| left.min(chunk.len()));
        let read = match file.read(&mut chunk[..want]) {
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(DodClientError::io(path, error)),
        };
        remaining = remaining.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        for piece in chunk[..read].split_inclusive(|byte| *byte == b'\n') {
            let (body, finished) = match piece.strip_suffix(b"\n") {
                Some(body) => (body, true),
                None => (piece, false),
            };
            if cut {
                cut = !finished;
                continue;
            }
            // One byte above the limit is enough to refuse the row.
            let room = (MAX_LINE_BYTES + 1).saturating_sub(row.len());
            row.extend_from_slice(&body[..body.len().min(room)]);
            if finished {
                rows.add(&row);
                row.clear();
            }
        }
    }
    if sealed {
        rows.add(&row);
    }
    Ok(true)
}

/// The rows of one pass, bounded to the newest `max_lines`.
struct Rows<'a> {
    host: &'a HostId,
    latest: Option<OffsetDateTime>,
    max_lines: usize,
    lines: VecDeque<FindingLine>,
    /// Position and finding id of every kept row that has a position.
    positions: HashMap<FindingsCursor, FindingId>,
    unreadable: u64,
    complete: bool,
}

impl<'a> Rows<'a> {
    fn new(limits: &'a HistoryLimits) -> Self {
        Self {
            host: &limits.host,
            latest: latest_plausible(limits.now),
            max_lines: limits.max_lines,
            lines: VecDeque::new(),
            positions: HashMap::new(),
            unreadable: 0,
            complete: true,
        }
    }

    /// Takes one finished row without its line break; an empty one is ignored.
    fn add(&mut self, raw: &[u8]) {
        if raw.is_empty() {
            return;
        }
        let Some(line) = parse_record(raw, self.latest).filter(|line| line.host == *self.host)
        else {
            self.unreadable = self.unreadable.saturating_add(1);
            return;
        };
        if let Some(position) = FindingsCursor::of(&line) {
            match self.positions.entry(position) {
                Entry::Occupied(known) => {
                    if *known.get() != line.finding_id {
                        self.unreadable = self.unreadable.saturating_add(1);
                    }
                    return;
                }
                Entry::Vacant(free) => {
                    free.insert(line.finding_id.clone());
                }
            }
        }
        self.lines.push_back(line);
        if self.lines.len() > self.max_lines
            && let Some(oldest) = self.lines.pop_front()
        {
            if let Some(position) = FindingsCursor::of(&oldest) {
                self.positions.remove(&position);
            }
            self.complete = false;
        }
    }

    fn into_history(self) -> RetainedHistory {
        RetainedHistory {
            lines: self.lines.into(),
            unreadable_lines: self.unreadable,
            complete: self.complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    use tempfile::TempDir;

    use super::*;
    use crate::findings::MAX_TAIL_BYTES;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const INSTANCE: &str = "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d";

    fn row(seq: u64) -> String {
        format!(
            r#"{{"schema_version":3,"finding_id":"5e1f0c2a-7b3d-4c9e-8f10-{seq:012x}","host":"host-a","rule_id":"listener-new","severity":"high","summary":"fixture","observed_at":"1970-01-01T00:00:00Z","instance":"{INSTANCE}","seq":{seq}}}"#
        )
    }

    /// The rows of `seqs`, each with its line break.
    fn rows(seqs: impl IntoIterator<Item = u64>) -> String {
        seqs.into_iter().map(|seq| row(seq) + "\n").collect()
    }

    /// Path of the current file (slot 0) or of a rotated generation.
    fn slot(dir: &TempDir, generation: u32) -> PathBuf {
        let current = dir.path().join("findings.jsonl");
        if generation == 0 {
            current
        } else {
            generation_path(&current, generation)
        }
    }

    fn open(dir: &TempDir) -> Result<VerifiedFindingsExport, Box<dyn std::error::Error>> {
        let uid = dir.path().metadata()?.uid();
        Ok(VerifiedFindingsExport::open(dir.path(), uid)?)
    }

    fn limits() -> Result<HistoryLimits, Box<dyn std::error::Error>> {
        Ok(HistoryLimits {
            host: HostId::try_from_str("host-a")?,
            now: OffsetDateTime::UNIX_EPOCH,
            max_bytes: u64::MAX,
            max_lines: usize::MAX,
        })
    }

    fn read(dir: &TempDir) -> Result<RetainedHistory, Box<dyn std::error::Error>> {
        Ok(read_retained(&open(dir)?, limits()?)?)
    }

    fn sequences(history: &RetainedHistory) -> Vec<u64> {
        history.lines.iter().filter_map(|line| line.seq).collect()
    }

    /// The sentinel's rotation: every file moves one slot up and a new current
    /// file starts with `fresh`.
    fn rotate(dir: &TempDir, fresh: &str) -> std::io::Result<()> {
        for generation in (0..4).rev() {
            let from = slot(dir, generation);
            if from.exists() {
                fs::rename(from, slot(dir, generation + 1))?;
            }
        }
        fs::write(slot(dir, 0), fresh)
    }

    #[test]
    fn every_generation_is_read_in_recording_order() -> TestResult {
        let dir = tempfile::tempdir()?;
        for (generation, seqs) in [(2, 1..=700), (1, 701..=1400), (0, 1401..=2100)] {
            fs::write(slot(&dir, generation), rows(seqs))?;
            let len = usize::try_from(fs::metadata(slot(&dir, generation))?.len())?;
            assert!(len > READ_CHUNK_BYTES, "rows cross a chunk border");
        }
        let total = (0..3).try_fold(0_u64, |sum, generation| {
            fs::metadata(slot(&dir, generation)).map(|meta| sum + meta.len())
        })?;
        assert!(total > MAX_TAIL_BYTES);
        let history = read(&dir)?;
        assert!(history.complete);
        assert_eq!(history.unreadable_lines, 0);
        assert_eq!(sequences(&history), (1..=2100).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn a_missing_file_in_between_makes_the_history_incomplete() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(slot(&dir, 2), rows([1]))?;
        fs::write(slot(&dir, 0), rows([3]))?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 3]);
        assert!(!history.complete);

        let dir = tempfile::tempdir()?;
        fs::write(slot(&dir, 1), rows([1, 2]))?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 2]);
        assert!(!history.complete);
        assert_eq!(history.unreadable_lines, 0);

        // The last generation the sentinel can keep is still found.
        fs::write(slot(&dir, MAX_GENERATIONS), rows([7]))?;
        assert_eq!(sequences(&read(&dir)?), [7, 1, 2]);
        Ok(())
    }

    #[test]
    fn a_rotation_during_the_read_is_retried_or_stays_incomplete() -> TestResult {
        for stage_to_hit in [ReadStage::BetweenOpens, ReadStage::BeforeStability] {
            let dir = tempfile::tempdir()?;
            fs::write(slot(&dir, 1), rows([1]))?;
            fs::write(slot(&dir, 0), rows([2]))?;
            let export = open(&dir)?;
            let mut rotations = 0;
            let mut result = Ok(());
            let history = read_retained_with(&export, &limits()?, |stage| {
                if stage == stage_to_hit && rotations == 0 {
                    rotations += 1;
                    result = rotate(&dir, &rows([3]));
                }
            })?;
            result?;
            assert_eq!(sequences(&history), [1, 2, 3]);
            assert!(history.complete);

            let mut next = 3;
            let mut result = Ok(());
            let history = read_retained_with(&export, &limits()?, |stage| {
                if stage == stage_to_hit && result.is_ok() {
                    next += 1;
                    result = rotate(&dir, &rows([next]));
                }
            })?;
            result?;
            assert_eq!(next, 5, "two passes");
            assert_eq!(sequences(&history), [1, 2, 3, 4]);
            assert!(!history.complete);
            assert_eq!(history.unreadable_lines, 0);
        }
        Ok(())
    }

    #[test]
    fn a_file_that_shrinks_during_the_read_is_never_a_complete_history() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(slot(&dir, 0), rows([1, 2]))?;
        let export = open(&dir)?;
        let mut result = Ok(());
        let history = read_retained_with(&export, &limits()?, |stage| {
            if stage == ReadStage::BetweenOpens && result.is_ok() {
                // Grown again before the next pass, cut back after its open.
                result = fs::write(slot(&dir, 0), rows([1]));
            } else if stage == ReadStage::BeforeStability && result.is_ok() {
                result = fs::write(slot(&dir, 0), rows([1, 2]));
            }
        })?;
        result?;
        assert_eq!(sequences(&history), [1]);
        assert!(!history.complete);
        Ok(())
    }

    #[test]
    fn damaged_rows_are_counted_and_the_rows_around_them_kept() -> TestResult {
        let dir = tempfile::tempdir()?;
        // The torn end of a rotated file is finished: nobody continues it.
        fs::write(
            slot(&dir, 1),
            format!("{}{{bad}}\n{}{{\"schema", rows([1]), rows([2])),
        )?;
        fs::write(
            slot(&dir, 0),
            format!("{}\n\nnot json\n{}{{bad}}\n", rows([3]), rows([4])),
        )?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 2, 3, 4]);
        assert_eq!(history.unreadable_lines, 4);
        assert!(history.complete, "damage is counted, not missing coverage");
        Ok(())
    }

    #[test]
    fn a_last_row_without_newline_is_finished_only_in_a_rotated_file() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(slot(&dir, 1), row(1))?;
        fs::write(slot(&dir, 0), rows([2]) + &row(3))?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 2]);
        assert_eq!(history.unreadable_lines, 0);
        assert!(history.complete);
        Ok(())
    }

    #[test]
    fn overlong_foreign_and_future_rows_are_counted_once_each() -> TestResult {
        let dir = tempfile::tempdir()?;
        let huge = row(2).replace("fixture", &"x".repeat(200 * 1024));
        let foreign = row(3).replace("host-a", "host-b");
        let future = row(4).replace("T00:00:00Z", "T00:05:01Z");
        let skewed = row(5).replace("T00:00:00Z", "T00:05:00Z");
        fs::write(
            slot(&dir, 0),
            format!("{}{huge}\n{foreign}\n{future}\n{skewed}\n", rows([1])),
        )?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 5]);
        assert_eq!(history.unreadable_lines, 3);
        assert!(history.complete);

        // The longest accepted row is not cut by the bounded buffer.
        let fill = MAX_LINE_BYTES - row(1).len();
        let longest = row(1).replace("fixture", &format!("fixture{}", "x".repeat(fill)));
        assert_eq!(longest.len(), MAX_LINE_BYTES);
        let over = row(2).replace("fixture", &format!("fixture{}", "x".repeat(fill + 1)));
        fs::write(slot(&dir, 0), format!("{longest}\n{over}\n"))?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1]);
        assert_eq!(history.unreadable_lines, 1);
        Ok(())
    }

    #[test]
    fn limits_keep_the_newest_rows() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(slot(&dir, 1), rows([1, 2, 3]))?;
        fs::write(slot(&dir, 0), rows([4, 5]))?;
        let export = open(&dir)?;
        let len = u64::try_from(row(1).len())? + 1;
        for (max_bytes, expected, complete) in [
            (5 * len, vec![1, 2, 3, 4, 5], true),
            (5 * len - 1, vec![2, 3, 4, 5], false),
            // Exactly on a row border, in the rotated and the current file.
            (4 * len, vec![2, 3, 4, 5], false),
            (3 * len + 1, vec![3, 4, 5], false),
            (2 * len, vec![4, 5], false),
            (len, vec![5], false),
            (len - 1, vec![], false),
            (0, vec![], false),
        ] {
            let history = read_retained(
                &export,
                HistoryLimits {
                    max_bytes,
                    ..limits()?
                },
            )?;
            assert_eq!(sequences(&history), expected, "{max_bytes} bytes");
            assert_eq!(history.complete, complete, "{max_bytes} bytes");
            assert_eq!(history.unreadable_lines, 0, "a cut row is not damaged");
        }
        for (max_lines, expected, complete) in [
            (5, vec![1, 2, 3, 4, 5], true),
            (3, vec![3, 4, 5], false),
            (0, vec![], false),
        ] {
            let history = read_retained(
                &export,
                HistoryLimits {
                    max_lines,
                    ..limits()?
                },
            )?;
            assert_eq!(sequences(&history), expected, "{max_lines} rows");
            assert_eq!(history.complete, complete, "{max_lines} rows");
        }
        let nothing = read_retained(
            &export,
            HistoryLimits {
                max_bytes: 0,
                max_lines: 0,
                ..limits()?
            },
        )?;
        assert!(nothing.lines.is_empty() && !nothing.complete);
        Ok(())
    }

    #[test]
    fn a_position_appears_once_and_rows_without_one_are_kept() -> TestResult {
        let dir = tempfile::tempdir()?;
        let legacy = r#"{"finding_id":"legacy-1","host":"host-a","rule_id":"r","severity":"low","summary":"s","observed_at":"1970-01-01T00:00:00Z"}"#;
        fs::write(slot(&dir, 1), format!("{legacy}\n{}", rows([1, 2])))?;
        // Position 2 again, once unchanged and once with another finding id.
        let other = row(2).replace("-000000000002", "-00000000000f");
        fs::write(
            slot(&dir, 0),
            format!("{}{other}\n{legacy}\n{}", rows([2]), rows([3])),
        )?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 2, 3]);
        assert_eq!(history.lines.len(), 5, "both rows without a position");
        assert_eq!(history.unreadable_lines, 1);
        assert!(history.complete);
        assert!(
            history
                .lines
                .iter()
                .all(|line| !line.finding_id.as_str().ends_with('f'))
        );
        Ok(())
    }

    #[test]
    fn refused_files_and_owners_fail_the_whole_call() -> TestResult {
        for generation in [0, 1] {
            let dir = tempfile::tempdir()?;
            fs::write(slot(&dir, 0), rows([2]))?;
            fs::write(slot(&dir, 1), rows([1]))?;
            let export = open(&dir)?;
            let path = slot(&dir, generation);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o660))?;
            assert!(matches!(
                read_retained(&export, limits()?),
                Err(DodClientError::Io { .. })
            ));

            let target = dir.path().join("target");
            fs::rename(&path, &target)?;
            symlink(&target, &path)?;
            assert!(matches!(
                read_retained(&export, limits()?),
                Err(DodClientError::Symlink { .. })
            ));
        }

        let dir = tempfile::tempdir()?;
        let uid = dir.path().metadata()?.uid();
        assert!(VerifiedFindingsExport::open(dir.path(), uid.wrapping_add(1)).is_err());
        Ok(())
    }

    #[test]
    fn an_empty_or_absent_export_is_a_complete_empty_history() -> TestResult {
        let empty = RetainedHistory {
            complete: true,
            ..RetainedHistory::default()
        };
        let dir = tempfile::tempdir()?;
        assert_eq!(read(&dir)?, empty);
        fs::write(slot(&dir, 0), "")?;
        assert_eq!(read(&dir)?, empty);
        let nothing = HistoryLimits {
            max_bytes: 0,
            max_lines: 0,
            ..limits()?
        };
        assert_eq!(read_retained(&open(&dir)?, nothing)?, empty);
        Ok(())
    }

    #[test]
    fn a_row_keeps_its_origin() -> TestResult {
        let dir = tempfile::tempdir()?;
        let with_origin = row(1).replace(
            r#""seq":1}"#,
            r#""seq":1,"origin":{"sensor":"listener-0","listener":{"port":8080}}}"#,
        );
        fs::write(slot(&dir, 1), format!("{with_origin}\n"))?;
        fs::write(slot(&dir, 0), rows([2]))?;
        let history = read(&dir)?;
        assert_eq!(sequences(&history), [1, 2]);
        let [first, second] = history.lines.as_slice() else {
            return Err("two rows".into());
        };
        let origin = first.origin.as_ref().ok_or("origin")?;
        assert_eq!(origin.sensor.as_deref(), Some("listener-0"));
        assert_eq!(
            origin.listener.as_ref().and_then(|listener| listener.port),
            Some(8080)
        );
        assert_eq!(second.origin, None);
        Ok(())
    }
}
