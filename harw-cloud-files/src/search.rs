//! Search by name and by text below one folder.
//!
//! Every limit ends the search with what was found so far and says that it is
//! not complete. Names that a device may not see are skipped, and the answer
//! only says that there were some. The query is neither logged nor recorded.
use crate::{
    boundary::{Account, revision},
    browse::Publisher,
    host_session::{HostSession, Result, boundary_before, changed, refusal},
    policy::Export,
};
use harw_protocol::{
    cloud_files::EntryKind,
    cloud_files_v2::{
        HostRefusal, HostReply, MAX_EXCERPT_BYTES, MAX_SEARCH_MATCHES, SearchMatch, valid_path,
    },
};
use harw_sealed_files::change::MAX_TEXT_FILE;
use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

struct Limits {
    time: Duration,
    entries: usize,
    /// Bytes read from all files together.
    read: u64,
    matches: usize,
    /// Longer files are not searched for text.
    file: u64,
}
const LIMITS: Limits = Limits {
    time: Duration::from_secs(10),
    entries: 200_000,
    read: 256 * 1024 * 1024,
    matches: MAX_SEARCH_MATCHES,
    file: MAX_TEXT_FILE as u64,
};
/// Of all matches, counted with escapes, so that the answer fits one frame.
const REPLY_BYTES: usize = 512 * 1024;
/// Of all paths of folders that still wait.
const WAITING_BYTES: usize = 8 * 1024 * 1024;
/// Enough to tell a binary file from a text.
const HEAD: u64 = 8 * 1024;
/// Bytes of a line that an excerpt shows before the match.
const LEAD: usize = 128;

/// Without upper case, character by character: every character of a line keeps
/// its own place, so a hit can be found again in the line itself.
fn fold(text: &str, folded: &mut String) {
    folded.clear();
    folded.extend(text.chars().flat_map(char::to_lowercase));
}
fn folded(text: &str) -> String {
    let mut result = String::new();
    fold(text, &mut result);
    result
}

struct Query {
    name: Option<String>,
    text: Option<String>,
}
impl Query {
    fn names(&self, name: &str) -> bool {
        self.name
            .as_ref()
            .is_none_or(|part| folded(name).contains(part))
    }
}

struct Found {
    matches: Vec<SearchMatch>,
    complete: bool,
    left_out: bool,
}
/// First matching line of a text.
struct Line {
    number: u64,
    excerpt: String,
}

/// The first line that holds `part`, which has no upper case.
fn first_line(text: &str, part: &str) -> Option<Line> {
    let mut low = String::new();
    for (number, line) in (1..).zip(text.lines()) {
        fold(line, &mut low);
        if let Some(at) = low.find(part) {
            return Some(Line {
                number,
                excerpt: excerpt(line, at),
            });
        }
    }
    None
}
/// `at` is the place of the match in the folded line.
fn excerpt(line: &str, at: usize) -> String {
    let mut seen = 0;
    let place = line
        .char_indices()
        .find(|(_, letter)| {
            seen += letter.to_lowercase().map(char::len_utf8).sum::<usize>();
            seen > at
        })
        .map_or(0, |(place, _)| place);
    let start = boundary_before(line, place.saturating_sub(LEAD));
    let end = boundary_before(line, start + MAX_EXCERPT_BYTES);
    let piece = line[start..end].replace('\t', " ");
    let mut shown = harw_untrusted_text::escape_line(&piece, MAX_EXCERPT_BYTES);
    shown.truncate(boundary_before(&shown, MAX_EXCERPT_BYTES));
    shown
}

struct Search<'a> {
    publisher: &'a Publisher,
    export: &'a Export,
    account: &'a Account,
    /// The export's folder, relative to the account's home.
    prefix: &'a Path,
    query: &'a Query,
    limits: &'a Limits,
    deadline: Instant,
    entries: usize,
    /// What may still be read.
    budget: u64,
    reply_bytes: usize,
    /// Folders that were found but not searched yet.
    waiting: Vec<String>,
    waiting_bytes: usize,
    /// A limit was reached.
    stopped: bool,
    found: Found,
}
impl Search<'_> {
    fn stop(&mut self) {
        self.stopped = true;
        self.found.complete = false;
    }
    /// Also stops the search when its time is over.
    fn in_time(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            self.stop();
        }
        !self.stopped
    }
    fn open(&self, folder: &str) -> Result<(File, (u64, u64))> {
        let dir = self
            .publisher
            .object(self.export, Path::new(folder))
            .map_err(refusal)?;
        let metadata = dir.metadata().map_err(changed)?;
        if !metadata.is_dir() {
            return Err(HostRefusal::Changed);
        }
        Ok((dir, (metadata.dev(), metadata.ino())))
    }
    fn run(mut self, start: &str) -> Result<Found> {
        let (dir, identity) = self.open(start)?;
        self.folder(start, &dir, identity);
        while !self.waiting.is_empty()
            && self.in_time()
            && let Some(folder) = self.waiting.pop()
        {
            self.waiting_bytes -= folder.len();
            match self.open(&folder) {
                Ok((dir, identity)) => self.folder(&folder, &dir, identity),
                // It was there a moment ago.
                Err(_) => self.found.complete = false,
            }
        }
        self.found.matches.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(self.found)
    }
    /// Searches one folder and queues the folders in it. If the folder is no
    /// longer at its place afterwards, nothing from it counts.
    fn folder(&mut self, path: &str, dir: &File, identity: (u64, u64)) {
        let (matches, reply_bytes) = (self.found.matches.len(), self.reply_bytes);
        let (waiting, waiting_bytes) = (self.waiting.len(), self.waiting_bytes);
        if self.entries_of(path, dir).is_err() {
            self.found.complete = false;
        }
        if !self.open(path).is_ok_and(|(_, now)| now == identity) {
            self.found.matches.truncate(matches);
            self.reply_bytes = reply_bytes;
            self.waiting.truncate(waiting);
            self.waiting_bytes = waiting_bytes;
            self.found.complete = false;
        }
    }
    fn entries_of(&mut self, folder: &str, dir: &File) -> io::Result<()> {
        for entry in rustix::fs::Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if self.entries >= self.limits.entries {
                self.stop();
            }
            if !self.in_time() {
                break;
            }
            self.entries += 1;
            self.entry(folder, dir, name);
            if self.stopped {
                break;
            }
        }
        Ok(())
    }
    fn entry(&mut self, folder: &str, dir: &File, name: &[u8]) {
        let Some((path, name, file)) = self.permitted(folder, dir, name) else {
            self.found.left_out = true;
            return;
        };
        let Ok(metadata) = file.metadata() else {
            self.found.complete = false;
            return;
        };
        let named = self.query.names(name);
        if metadata.is_dir() {
            if self.waiting_bytes + path.len() > WAITING_BYTES {
                self.stop();
                return;
            }
            self.waiting_bytes += path.len();
            self.waiting.push(path.clone());
            // A folder holds no text of its own.
            if named && self.query.text.is_none() {
                self.add(path, &metadata, None);
            }
            return;
        }
        if !named {
            return;
        }
        let query = self.query;
        match &query.text {
            None => self.add(path, &metadata, None),
            Some(part) => {
                if let Some(line) = self.text_line(&file, &metadata, part) {
                    self.add(path, &metadata, Some(line));
                }
            }
        }
    }
    /// The path, name and open file or folder of an entry that the device may
    /// see. Links, files with several links and other mounts do not open.
    fn permitted<'n>(
        &self,
        folder: &str,
        dir: &File,
        name: &'n [u8],
    ) -> Option<(String, &'n str, File)> {
        let name = std::str::from_utf8(name).ok()?;
        if name.starts_with('.') {
            return None;
        }
        let path = if folder.is_empty() {
            name.to_owned()
        } else {
            format!("{folder}/{name}")
        };
        if !valid_path(&path) || !self.account.allowed(&self.prefix.join(&path)) {
            return None;
        }
        let file = self.account.child(dir, OsStr::new(name)).ok()?;
        Some((path, name, file))
    }
    fn add(&mut self, path: String, metadata: &Metadata, line: Option<Line>) {
        let (line, excerpt) = line.map(|line| (line.number, line.excerpt)).unzip();
        let bytes = 2 * (path.len() + excerpt.as_ref().map_or(0, String::len)) + 256;
        if self.found.matches.len() >= self.limits.matches
            || self.reply_bytes + bytes > REPLY_BYTES
        {
            self.stop();
            return;
        }
        self.reply_bytes += bytes;
        self.found.matches.push(SearchMatch {
            path,
            kind: if metadata.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            size: metadata.is_file().then_some(metadata.len()),
            revision: revision(metadata),
            line,
            excerpt,
        });
    }
    /// The first line of the file that holds `part`. A binary file has none.
    fn text_line(&mut self, file: &File, metadata: &Metadata, part: &str) -> Option<Line> {
        let size = metadata.len();
        let head = size.min(HEAD);
        if !self.in_time() {
            return None;
        }
        if self.budget < head {
            self.stop();
            return None;
        }
        self.budget -= head;
        let mut bytes = Vec::new();
        if !matches!(file.take(head).read_to_end(&mut bytes), Ok(read) if read as u64 == head) {
            self.found.complete = false;
            return None;
        }
        // A character may be cut at the end of the head.
        if bytes.contains(&0)
            || std::str::from_utf8(&bytes)
                .is_err_and(|error| size == head || error.error_len().is_some())
        {
            return None;
        }
        if size > self.limits.file {
            self.found.complete = false;
            return None;
        }
        let rest = size - head;
        if self.budget < rest {
            self.stop();
            return None;
        }
        self.budget -= rest;
        // One byte more shows that the file has grown.
        let read = file.take(rest + 1).read_to_end(&mut bytes);
        let same = file
            .metadata()
            .is_ok_and(|after| revision(&after) == revision(metadata));
        if !same || !matches!(read, Ok(read) if read as u64 == rest) {
            self.found.complete = false;
            return None;
        }
        if bytes.contains(&0) {
            return None;
        }
        first_line(std::str::from_utf8(&bytes).ok()?, part)
    }
}

fn find(
    publisher: &Publisher,
    export: &Export,
    start: &str,
    query: &Query,
    limits: &Limits,
) -> Result<Found> {
    let (account, prefix) = publisher.scope(export).map_err(refusal)?;
    Search {
        publisher,
        export,
        account,
        prefix,
        query,
        limits,
        deadline: Instant::now() + limits.time,
        entries: 0,
        budget: limits.read,
        reply_bytes: 0,
        waiting: Vec::new(),
        waiting_bytes: 0,
        stopped: false,
        found: Found {
            matches: Vec::new(),
            complete: true,
            left_out: false,
        },
    }
    .run(start)
}

impl HostSession {
    pub(crate) fn search(
        &self,
        export: &str,
        path: Option<&str>,
        name: Option<&str>,
        text: Option<&str>,
    ) -> Result<HostReply> {
        let query = Query {
            name: name.map(folded),
            text: text.map(folded),
        };
        let result = self.search_export(export, path.unwrap_or_default(), &query);
        // A client asks again after `Busy`, which is no decision.
        if !matches!(result, Err(HostRefusal::Busy)) {
            self.audit("search", export, result.is_ok(), 0)?;
        }
        result
    }
    fn search_export(&self, id: &str, start: &str, query: &Query) -> Result<HostReply> {
        let _place = self
            .publisher
            .host
            .searches
            .take(&self.peer, Duration::ZERO)
            .ok_or(HostRefusal::Busy)?;
        let export = self.grant(id)?;
        let found = find(&self.publisher, &export, start, query, &LIMITS)?;
        self.confirm(&export)?;
        Ok(HostReply::Search {
            matches: found.matches,
            complete: found.complete,
            left_out: found.left_out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_session::tests::{Fixture, TestResult, refused};
    use harw_protocol::cloud_files_v2::HostRequest;
    use std::fs;

    fn search(f: &Fixture, name: Option<&str>, text: Option<&str>) -> TestResult<Found> {
        let request = HostRequest::Search {
            export: f.id.clone(),
            path: None,
            name: name.map(str::to_owned),
            text: text.map(str::to_owned),
        };
        match f.phone()?.handle(request) {
            HostReply::Search {
                matches,
                complete,
                left_out,
            } => Ok(Found {
                matches,
                complete,
                left_out,
            }),
            other => Err(format!("matches expected, not {other:?}").into()),
        }
    }
    fn paths(found: &Found) -> Vec<&str> {
        found
            .matches
            .iter()
            .map(|found| found.path.as_str())
            .collect()
    }
    fn limited(f: &Fixture, text: Option<&str>, limits: &Limits) -> TestResult<Found> {
        let export = f.phone()?.grant(&f.id).map_err(|_| "grant expected")?;
        let query = Query {
            name: None,
            text: text.map(folded),
        };
        find(&f.publisher, &export, "", &query, limits)
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    #[test]
    fn names_and_text_are_found_without_regard_to_case() -> TestResult {
        let f = Fixture::new()?;
        fs::create_dir_all(f.path("Reports/old"))?;
        fs::write(f.path("Reports/old/REPORT.txt"), "one\nthe Budget\nBUDGET")?;
        fs::write(f.path("plan.txt"), "budget")?;
        fs::write(f.path("image"), b"budget\0")?;
        fs::write(f.path("latin"), b"budget \xe4")?;

        let found = search(&f, Some("report"), None)?;
        assert_eq!(paths(&found), ["Reports", "Reports/old/REPORT.txt"]);
        assert_eq!(found.matches[0].kind, EntryKind::Directory);
        assert_eq!(found.matches[0].line, None);
        assert!(found.complete && !found.left_out);

        let found = search(&f, None, Some("BUDGET"))?;
        assert_eq!(paths(&found), ["Reports/old/REPORT.txt", "plan.txt"]);
        assert_eq!(found.matches[0].line, Some(2));
        assert_eq!(found.matches[0].excerpt.as_deref(), Some("the Budget"));
        assert!(found.complete && !found.left_out);

        let found = search(&f, Some("report"), Some("budget"))?;
        assert_eq!(paths(&found), ["Reports/old/REPORT.txt"]);
        assert_eq!(f.audits("search", "allow")?, 3);
        let log = f.admin.audit_list()?.join("\n").to_lowercase();
        assert!(!log.contains("budget") && !log.contains("report"));
        Ok(())
    }

    #[test]
    fn withheld_names_are_only_counted_as_left_out() -> TestResult {
        let withheld: [(&str, fn(&Fixture) -> io::Result<()>); 5] = [
            ("dot", |f| fs::write(f.path(".plan.txt"), "plan")),
            ("credential", |f| fs::write(f.path("plan-token"), "plan")),
            ("link", |f| {
                std::os::unix::fs::symlink("/etc/passwd", f.path("plan-link"))
            }),
            ("folder link", |f| {
                std::os::unix::fs::symlink("/etc", f.path("etc"))
            }),
            ("hard link", |f| {
                fs::write(f.path("plan-1"), "plan")?;
                fs::hard_link(f.path("plan-1"), f.path("plan-2"))
            }),
        ];
        for (label, make) in withheld {
            let f = Fixture::new()?;
            make(&f)?;
            for (name, text) in [(Some("p"), None), (None, Some("p"))] {
                let found = search(&f, name, text)?;
                assert!(found.matches.is_empty(), "{label}");
                assert!(found.left_out && found.complete, "{label}");
            }
        }
        Ok(())
    }

    #[test]
    fn every_limit_makes_the_answer_incomplete() -> TestResult {
        let f = Fixture::new()?;
        for number in 0..4 {
            fs::write(f.path(&format!("file-{number}")), "text")?;
        }
        let found = limited(&f, Some("text"), &LIMITS)?;
        assert_eq!(found.matches.len(), 4);
        assert!(found.complete);
        for (limits, most) in [
            (
                Limits {
                    time: Duration::ZERO,
                    ..LIMITS
                },
                0,
            ),
            (
                Limits {
                    entries: 3,
                    ..LIMITS
                },
                3,
            ),
            (Limits { read: 10, ..LIMITS }, 2),
            (
                Limits {
                    matches: 3,
                    ..LIMITS
                },
                3,
            ),
            (Limits { file: 3, ..LIMITS }, 0),
        ] {
            let found = limited(&f, Some("text"), &limits)?;
            assert!(!found.complete);
            assert_eq!(found.matches.len(), most);
        }
        // Exactly as many as allowed are complete.
        let exact = Limits {
            entries: 4,
            matches: 4,
            ..LIMITS
        };
        assert!(limited(&f, Some("text"), &exact)?.complete);
        Ok(())
    }

    #[test]
    fn many_long_paths_still_fit_one_frame() -> TestResult {
        let f = Fixture::new()?;
        let deep = vec!["d".repeat(200); 15].join("/");
        fs::create_dir_all(f.path(&deep))?;
        for number in 0..MAX_SEARCH_MATCHES {
            fs::write(f.path(&format!("{deep}/file-{number}")), "text")?;
        }
        let found = search(&f, Some("file"), None)?;
        assert!(!found.complete && !found.matches.is_empty());
        let reply = HostReply::Search {
            matches: found.matches,
            complete: found.complete,
            left_out: found.left_out,
        };
        assert!(reply.encode().is_ok());
        Ok(())
    }

    #[test]
    fn an_excerpt_is_short_and_shows_the_match() {
        // The capital letter has two bytes, its small form three.
        let line = format!("{}\tNeedle{}", "\u{130}".repeat(4000), "\u{e4}".repeat(4000));
        let found = first_line(&format!("first\n{line}\n"), "needle");
        let Some(Line { number, excerpt }) = found else {
            panic!("a match is expected")
        };
        assert_eq!(number, 2);
        assert!(excerpt.len() <= MAX_EXCERPT_BYTES);
        assert!(excerpt.contains(" Needle"));
        assert!(!excerpt.chars().any(char::is_control));
    }

    #[test]
    fn waiting_for_a_place_is_no_refused_search() -> TestResult {
        let f = Fixture::new()?;
        let places = &f.publisher.host.searches;
        let held: Vec<_> = [f.phone()?, f.tablet()?]
            .iter()
            .filter_map(|session| places.take(&session.peer, Duration::ZERO))
            .collect();
        assert_eq!(held.len(), 2);
        let request = || HostRequest::Search {
            export: f.id.clone(),
            path: None,
            name: Some("note".into()),
            text: None,
        };
        assert_eq!(f.phone()?.handle(request()), refused(HostRefusal::Busy));
        assert_eq!(f.audits("search", "deny")?, 0);
        drop(held);
        assert!(matches!(
            f.phone()?.handle(request()),
            HostReply::Search { .. }
        ));
        assert_eq!(f.audits("search", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn a_start_that_cannot_be_opened_is_changed() -> TestResult {
        let f = Fixture::new()?;
        fs::write(f.path("file"), "text")?;
        let session = f.phone()?;
        for path in ["missing", "file", "server.key"] {
            let request = HostRequest::Search {
                export: f.id.clone(),
                path: Some(path.into()),
                name: Some("a".into()),
                text: None,
            };
            assert_eq!(session.handle(request), refused(HostRefusal::Changed));
        }
        assert_eq!(f.audits("search", "deny")?, 3);
        Ok(())
    }
}
