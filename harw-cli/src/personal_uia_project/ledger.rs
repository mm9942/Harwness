//! Which parts of a project conversation came from other projects. A source
//! that is no longer released must also leave the history that the model sees,
//! so the file notes from which transcript item on each source was used and
//! where that ended. It is written before anything of a source is delivered.
//! It names projects and positions only, never a text. A damaged file is
//! refused and never replaced, because it may have held a restriction.

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    io::{Error, ErrorKind, Read as _},
    ops::Range,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_home::{PartId, ProjectId, ReleasedSource, ResolvedHomeContext};
use harw_session_host::HostError;
use harw_types::SessionId;
use serde::{Deserialize, Serialize};

use crate::{personal_uia_checkpoint::locked, personal_uia_provision::open_private};

/// Directly in the part, next to `part.v1`.
pub(super) const FILE: &str = "conversation.v1";
const LOCK: &str = ".conversation.lock";
const VERSION: u8 = 1;
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 512;
const MAX_AREAS: usize = 64;
/// Together about one second. The holder writes one file.
const LOCK_TRIES: u32 = 40;

/// One release of another project's part.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub(super) project: ProjectId,
    pub(super) part: PartId,
    pub(super) epoch: u64,
}

impl Source {
    pub(super) fn of(source: &ReleasedSource) -> Self {
        Self {
            project: source.project.clone(),
            part: source.part.clone(),
            epoch: source.epoch,
        }
    }
}

/// The items from `from_items` up to `until_items` were written while the
/// conversation knew something of this source. Without an end it still does.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    project: ProjectId,
    part: PartId,
    epoch: u64,
    from_items: u64,
    until_items: Option<u64>,
}

impl Entry {
    fn is_of(&self, project: &ProjectId, part: &PartId, epoch: u64) -> bool {
        self.epoch == epoch && self.part == *part && self.project == *project
    }

    fn source(&self) -> Source {
        Source {
            project: self.project.clone(),
            part: self.part.clone(),
            epoch: self.epoch,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    version: u8,
    part: PartId,
    session: SessionId,
    /// Items of an earlier memory of this project. They stay readable for the
    /// owner, but no turn sees them.
    withheld_before: u64,
    /// In the order of their start.
    entries: Vec<Entry>,
    /// The sources of each conditional fact area. The name of its directory is
    /// only a digest of them.
    areas: Vec<Vec<Source>>,
}

impl Ledger {
    fn new(file: &LedgerFile, withheld_before: u64) -> Self {
        Self {
            version: VERSION,
            part: file.part.clone(),
            session: file.session.clone(),
            withheld_before,
            entries: Vec::new(),
            areas: Vec::new(),
        }
    }

    fn valid(&self, file: &LedgerFile) -> bool {
        self.version == VERSION
            && self.part == file.part
            && self.session == file.session
            && self.entries.len() <= MAX_ENTRIES
            && self.entries.iter().enumerate().all(|(index, entry)| {
                let earlier = &self.entries[..index];
                entry.part != self.part
                    && entry.from_items >= self.withheld_before
                    && entry.until_items.is_none_or(|end| end > entry.from_items)
                    && earlier
                        .last()
                        .is_none_or(|last| last.from_items <= entry.from_items)
                    && earlier
                        .iter()
                        .filter(|other| other.is_of(&entry.project, &entry.part, entry.epoch))
                        .all(|other| other.until_items.is_some_and(|end| end <= entry.from_items))
            })
            && self.areas.len() <= MAX_AREAS
            && self.areas.iter().enumerate().all(|(index, area)| {
                !area.is_empty()
                    && area.windows(2).all(|pair| pair[0] < pair[1])
                    && area.iter().all(|source| source.part != self.part)
                    && !self.areas[..index].contains(area)
            })
    }

    /// Whether every position exists in a transcript with this many items.
    fn fits(&self, items: u64) -> bool {
        self.withheld_before <= items
            && self
                .entries
                .iter()
                .all(|entry| entry.until_items.unwrap_or(entry.from_items) <= items)
    }

    /// End the use of every source that is not in `current`. An interval
    /// without any item hides nothing and is dropped.
    fn close(&mut self, current: &BTreeSet<Source>, items: u64) {
        for entry in &mut self.entries {
            if entry.until_items.is_none() && !current.contains(&entry.source()) {
                entry.until_items = Some(items);
            }
        }
        self.entries
            .retain(|entry| entry.until_items.is_none_or(|end| end > entry.from_items));
    }

    /// Note that the conversation knows something of `source` from here on.
    pub(super) fn open(&mut self, source: &Source, items: u64) -> Result<(), HostError> {
        if self.knows(source) {
            return Ok(());
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(full());
        }
        self.entries.push(Entry {
            project: source.project.clone(),
            part: source.part.clone(),
            epoch: source.epoch,
            from_items: items,
            until_items: None,
        });
        Ok(())
    }

    fn knows(&self, source: &Source) -> bool {
        self.entries.iter().any(|entry| {
            entry.until_items.is_none() && entry.is_of(&source.project, &source.part, source.epoch)
        })
    }

    /// The sources that the visible history may depend on.
    pub(super) fn open_sources(&self) -> BTreeSet<Source> {
        self.entries
            .iter()
            .filter(|entry| entry.until_items.is_none())
            .map(Entry::source)
            .collect()
    }

    pub(super) fn areas(&self) -> &[Vec<Source>] {
        &self.areas
    }

    /// Note the sources of a conditional area, before anything is in it.
    pub(super) fn record_area(&mut self, sources: &BTreeSet<Source>) -> Result<(), HostError> {
        let area: Vec<Source> = sources.iter().cloned().collect();
        if self.areas.contains(&area) {
            return Ok(());
        }
        if self.areas.len() >= MAX_AREAS {
            return Err(full());
        }
        self.areas.push(area);
        Ok(())
    }

    /// The items that no turn may see, sorted and without overlaps.
    pub(super) fn withheld(&self) -> Vec<Range<u64>> {
        let mut ranges: Vec<Range<u64>> = std::iter::once(0..self.withheld_before)
            .chain(
                self.entries
                    .iter()
                    .filter_map(|entry| Some(entry.from_items..entry.until_items?)),
            )
            .filter(|range| !range.is_empty())
            .collect();
        ranges.sort_by_key(|range| (range.start, range.end));
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }
}

/// Where the ledger of one conversation is.
pub(super) struct LedgerFile {
    root: PathBuf,
    part: PartId,
    session: SessionId,
}

impl LedgerFile {
    pub(super) fn of(
        context: &ResolvedHomeContext,
        session: &SessionId,
    ) -> Result<Self, HostError> {
        let memory = &context.memory;
        let (Some(layout), Some(part)) = (memory.part_layout(), memory.part()) else {
            return Err(unreadable());
        };
        Ok(Self {
            root: layout.root,
            part: part.clone(),
            session: session.clone(),
        })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// The stored ledger. A missing one is an error here.
    pub(super) fn load(&self) -> Result<Ledger, HostError> {
        self.read(&self.directory()?)?.ok_or_else(unreadable)
    }

    /// Create the ledger of a conversation without any item. An existing file
    /// stays as it is, whatever is in it.
    pub(super) fn create_empty(
        &self,
        is_empty: impl FnOnce() -> Result<bool, HostError>,
    ) -> Result<(), HostError> {
        let directory = self.directory()?;
        let lock = lock(&directory)?;
        if entry_type_at(directory.as_fd(), Path::new(FILE))
            .map_err(|_| unreadable())?
            .is_some()
            || !is_empty()?
        {
            return Ok(());
        }
        self.write(&directory, &lock, &Ledger::new(self, 0))
    }

    /// The ledger for a turn that starts after `items` items. Without a file
    /// nothing is known about them, so all of them are withheld. The use of
    /// every source that is not `current` ends here.
    pub(super) fn start_turn(
        &self,
        items: u64,
        current: &BTreeSet<Source>,
    ) -> Result<Ledger, HostError> {
        let directory = self.directory()?;
        let lock = lock(&directory)?;
        let stored = self.read(&directory)?;
        let mut ledger = stored.clone().unwrap_or_else(|| Ledger::new(self, items));
        if !ledger.fits(items) {
            return Err(unreadable());
        }
        ledger.close(current, items);
        if stored.as_ref() != Some(&ledger) {
            self.write(&directory, &lock, &ledger)?;
        }
        Ok(ledger)
    }

    /// Change the stored ledger. After an error the change must not be relied
    /// on.
    pub(super) fn change(
        &self,
        change: impl FnOnce(&mut Ledger) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let directory = self.directory()?;
        let lock = lock(&directory)?;
        let stored = self.read(&directory)?.ok_or_else(unreadable)?;
        let mut ledger = stored.clone();
        change(&mut ledger)?;
        if ledger == stored {
            return Ok(());
        }
        self.write(&directory, &lock, &ledger)
    }

    fn directory(&self) -> Result<File, HostError> {
        open_private(&self.root).map_err(|_| unreadable())
    }

    fn read(&self, directory: &File) -> Result<Option<Ledger>, HostError> {
        let path = Path::new(FILE);
        match entry_type_at(directory.as_fd(), path).map_err(|_| unreadable())? {
            None => return Ok(None),
            Some(EntryType::File) => {}
            Some(_) => return Err(unreadable()),
        }
        let bytes = || -> std::io::Result<Vec<u8>> {
            let file = open_beneath(directory.as_fd(), path, OpenMode::read_only())?;
            ensure_private_regular(&file)?;
            let meta = file.metadata()?;
            if meta.nlink() != 1 || meta.len() > MAX_BYTES {
                return Err(Error::from(ErrorKind::InvalidData));
            }
            let mut bytes = Vec::new();
            (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let bytes = bytes().map_err(|_| unreadable())?;
        let ledger: Ledger = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        ledger
            .valid(self)
            .then_some(Some(ledger))
            .ok_or_else(unreadable)
    }

    fn write(&self, directory: &File, lock: &File, ledger: &Ledger) -> Result<(), HostError> {
        if !ledger.valid(self) {
            return Err(unreadable());
        }
        let bytes = serde_json::to_vec(ledger).map_err(|_| unreadable())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(full());
        }
        let written = write_atomic_at_checked(
            directory.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if same_file_at(directory.as_fd(), Path::new(LOCK), lock)? {
                    Ok(())
                } else {
                    Err(Error::from(ErrorKind::PermissionDenied))
                }
            },
        );
        match written {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            Ok(AtomicWriteOutcome::DurabilityUncertain(_)) | Err(_) => Err(HostError::Storage(
                "project conversation ledger was not stored".into(),
            )),
        }
    }
}

fn lock(directory: &File) -> Result<File, HostError> {
    locked(directory, LOCK, LOCK_TRIES).map_err(|_| unreadable())
}

fn unreadable() -> HostError {
    HostError::Storage("project conversation ledger is unavailable".into())
}

fn full() -> HostError {
    HostError::Storage("project conversation ledger is full".into())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    fn source(digit: char, epoch: u64) -> TestResult<Source> {
        let id = |len| std::iter::repeat_n(digit, len).collect::<String>();
        Ok(Source {
            project: ProjectId::try_from(id(32)).map_err(ctx("project id"))?,
            part: PartId::try_from(id(64)).map_err(ctx("part id"))?,
            epoch,
        })
    }

    fn part() -> TestResult<(tempfile::TempDir, LedgerFile)> {
        let root = tempfile::tempdir().map_err(ctx("part"))?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).map_err(ctx("mode"))?;
        let file = LedgerFile {
            root: root.path().to_path_buf(),
            part: source('f', 0)?.part,
            session: SessionId::from_str("conversation"),
        };
        Ok((root, file))
    }

    fn set(sources: &[&Source]) -> BTreeSet<Source> {
        sources.iter().map(|source| (*source).clone()).collect()
    }

    fn hidden(ranges: &[(u64, u64)]) -> Vec<Range<u64>> {
        ranges.iter().map(|(start, end)| *start..*end).collect()
    }

    #[test]
    fn a_missing_ledger_withholds_what_is_already_there() -> TestResult {
        let (_root, file) = part()?;
        file.create_empty(|| Ok(false)).map_err(ctx("not empty"))?;
        assert!(file.load().is_err());
        let ledger = file.start_turn(4, &BTreeSet::new()).map_err(ctx("start"))?;
        assert_eq!(ledger.withheld(), hidden(&[(0, 4)]));
        let again = file
            .start_turn(6, &BTreeSet::new())
            .map_err(ctx("start again"))?;
        assert_eq!(again.withheld(), hidden(&[(0, 4)]));

        let (_root, file) = part()?;
        file.create_empty(|| Ok(true)).map_err(ctx("empty"))?;
        let ledger = file.start_turn(2, &BTreeSet::new()).map_err(ctx("start"))?;
        assert!(ledger.withheld().is_empty());
        Ok(())
    }

    #[test]
    fn a_closed_interval_stays_and_the_same_release_opens_a_new_one() -> TestResult {
        let (_root, file) = part()?;
        let (one, two) = (source('a', 0)?, source('b', 3)?);
        let both = set(&[&one, &two]);
        let start = |items, current: &BTreeSet<Source>| {
            file.start_turn(items, current).map_err(ctx("start"))
        };
        start(0, &both)?;
        for known in [&one, &two, &one] {
            file.change(|ledger| ledger.open(known, 0))
                .map_err(ctx("open"))?;
        }
        let ledger = start(2, &both)?;
        assert_eq!(ledger.open_sources(), both);
        assert!(ledger.withheld().is_empty() && ledger.entries.len() == 2);

        // The release of the first one ends before the turn at four items.
        let ledger = start(4, &set(&[&two]))?;
        assert_eq!(ledger.withheld(), hidden(&[(0, 4)]));
        assert_eq!(ledger.open_sources(), set(&[&two]));
        // It returns with the same number and is used again.
        assert_eq!(start(6, &both)?.withheld(), hidden(&[(0, 4)]));
        file.change(|ledger| ledger.open(&one, 6))
            .map_err(ctx("open again"))?;
        assert_eq!(start(8, &both)?.open_sources(), both);
        // Overlapping and touching intervals become one.
        let ledger = start(10, &BTreeSet::new())?;
        assert_eq!(ledger.withheld(), hidden(&[(0, 10)]));
        assert_eq!(ledger.entries.len(), 3);
        Ok(())
    }

    #[test]
    fn a_turn_that_stored_nothing_leaves_no_interval() -> TestResult {
        let (_root, file) = part()?;
        let one = source('a', 0)?;
        file.start_turn(0, &set(&[&one])).map_err(ctx("start"))?;
        file.change(|ledger| ledger.open(&one, 0))
            .map_err(ctx("open"))?;
        let ledger = file
            .start_turn(0, &BTreeSet::new())
            .map_err(ctx("stopped turn"))?;
        assert!(ledger.entries.is_empty() && ledger.withheld().is_empty());
        Ok(())
    }

    #[test]
    fn a_damaged_or_foreign_ledger_is_refused_and_never_replaced() -> TestResult {
        let (_root, file) = part()?;
        let one = source('a', 0)?;
        file.start_turn(2, &set(&[&one])).map_err(ctx("start"))?;
        file.change(|ledger| ledger.open(&one, 2))
            .map_err(ctx("open"))?;
        let path = file.root().join(FILE);
        let good = fs::read_to_string(&path).map_err(ctx("read ledger"))?;
        let part = file.part.as_str();
        for damaged in [
            "damaged".to_owned(),
            String::new(),
            good.replace("\"version\":1", "\"version\":2"),
            good.replace("\"conversation\"", "\"other\""),
            good.replace(part, one.part.as_str()),
            good.replace("\"from_items\":2", "\"from_items\":1"),
            good.replace("\"until_items\":null", "\"until_items\":2"),
            good.replace("\"withheld_before\":2", "\"withheld_before\":9"),
            good.replace("\"areas\":[]", "\"areas\":[[]]"),
            good.replace("\"areas\":[]", "\"areas\":[],\"more\":1"),
        ] {
            assert!(damaged != good);
            fs::write(&path, &damaged).map_err(ctx("damage ledger"))?;
            assert!(file.start_turn(4, &BTreeSet::new()).is_err(), "{damaged}");
            assert!(file.load().is_err(), "{damaged}");
            file.create_empty(|| Ok(true)).map_err(ctx("open"))?;
            assert!(file.change(|_| Ok(())).is_err(), "{damaged}");
            let left = fs::read_to_string(&path).map_err(ctx("read ledger"))?;
            assert_eq!(left, damaged);
        }
        fs::write(&path, &good).map_err(ctx("restore ledger"))?;
        file.start_turn(2, &BTreeSet::new())
            .map_err(ctx("the original is fine"))?;
        // A shorter transcript than the one that was noted.
        assert!(file.start_turn(1, &BTreeSet::new()).is_err());
        Ok(())
    }

    #[test]
    fn a_full_ledger_takes_no_source_and_no_area() -> TestResult {
        let (_root, file) = part()?;
        let mut ledger = Ledger::new(&file, 0);
        for epoch in 0..MAX_ENTRIES as u64 {
            ledger
                .open(&source('a', epoch)?, 0)
                .map_err(ctx("open source"))?;
        }
        assert!(ledger.open(&source('b', 0)?, 0).is_err());
        ledger
            .open(&source('a', 0)?, 0)
            .map_err(ctx("known source"))?;
        for epoch in 0..MAX_AREAS as u64 {
            ledger
                .record_area(&set(&[&source('a', epoch)?]))
                .map_err(ctx("record area"))?;
        }
        assert!(ledger.record_area(&set(&[&source('b', 0)?])).is_err());
        assert!(ledger.valid(&file));
        assert!(some_or(serde_json::to_vec(&ledger).ok(), "encoded")?.len() as u64 <= MAX_BYTES);
        Ok(())
    }
}
