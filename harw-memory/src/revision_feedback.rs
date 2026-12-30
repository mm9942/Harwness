//! Revision-bound observational counters. This is separate from the
//! name-only usage.json history, not an epistemic verdict or a learned weight.
//! A writer retains the selected physical store and verifies a bounded fact
//! snapshot before and immediately before publishing a counter update.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, Read},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, OpenMode};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    facts::{FactScope, FactStore, FactType},
    routing::mounted_facts::{ClaimFileVersion, NativeClaimDirectory},
};

pub const REVISION_FEEDBACK_FILE: &str = "revision_feedback.json";
const LOCK: &str = "revision_feedback.lock";
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_ROWS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionFeedback {
    pub name: String,
    pub revision: ContentDigest,
    pub delivered: u64,
    pub mentions: u64,
    pub correction_hints: u64,
    pub tool_ok: u64,
    pub tool_errors: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub last_delivered: OffsetDateTime,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observation {
    Delivery,
    Mention,
    CorrectionHint,
    ToolResult { is_error: bool },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackFile {
    version: u32,
    scope: FactScope,
    rows: Vec<RevisionFeedback>,
}

fn invalid() -> io::Error { io::ErrorKind::InvalidData.into() }
fn denied() -> io::Error { io::ErrorKind::PermissionDenied.into() }

fn read_file(directory: &NativeClaimDirectory) -> io::Result<Option<Vec<u8>>> {
    directory.check_current()?;
    let rel = Path::new(REVISION_FEEDBACK_FILE);
    let file = match harw_fsutil::open_beneath(directory.root.as_fd(), rel, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    harw_fsutil::ensure_private_regular(&file)?;
    let before = file.metadata()?;
    if before.nlink() != 1 { return Err(denied()); }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    directory.check_current()?;
    if bytes.len() > MAX_BYTES || before.len() != bytes.len() as u64
        || (before.len(), before.mtime(), before.mtime_nsec(), before.ctime(), before.ctime_nsec())
            != (after.len(), after.mtime(), after.mtime_nsec(), after.ctime(), after.ctime_nsec())
        || after.nlink() != 1
        || !harw_fsutil::same_file_at(directory.root.as_fd(), rel, &file)?
    {
        return Err(denied());
    }
    Ok(Some(bytes))
}

fn decode(bytes: Option<&[u8]>, scope: FactScope) -> io::Result<FeedbackFile> {
    let Some(bytes) = bytes else { return Ok(FeedbackFile { version: 1, scope, rows: Vec::new() }); };
    let file: FeedbackFile = serde_json::from_slice(bytes).map_err(io::Error::other)?;
    let mut seen = HashSet::new();
    if file.version != 1 || file.scope != scope || file.rows.len() > MAX_ROWS
        || file.rows.iter().any(|row| row.delivered == 0 || !FactStore::is_valid_name(&row.name)
            || !seen.insert((row.name.clone(), row.revision)))
    { return Err(invalid()); }
    Ok(file)
}

struct SourceRead {
    relative: PathBuf,
    file: File,
    bytes: Vec<u8>,
    version: ClaimFileVersion,
    name: String,
    revision: ContentDigest,
}

/// A counter writer for one actual opened FactStore. No permission follows
/// from this mount or a digest: the host must already own the current scope.
pub(crate) struct RevisionFeedbackWriter {
    store: Arc<FactStore>,
    directory: NativeClaimDirectory,
}

impl RevisionFeedbackWriter {
    pub(crate) fn pin(store: Arc<FactStore>) -> Option<Self> {
        let directory = NativeClaimDirectory::open(&store).ok()?;
        Some(Self { store, directory })
    }

    /// Only accepted matching revisions are returned. Updates without a
    /// recorded delivery never create rows. No scanning other fact files.
    /// No silent eviction: capacity, corruption or contention refuse writes.
    pub(crate) fn record(&self, selected: &[(&str, ContentDigest)], observation: Observation,
        current: impl Fn() -> bool,
    ) -> io::Result<Vec<(String, ContentDigest)>> {
        if selected.is_empty() { return Ok(Vec::new()); }
        if !current() { return Err(denied()); }
        let dir = &self.directory;
        dir.check_current()?;
        let rel = Path::new(LOCK);
        let lock = harw_fsutil::open_beneath(dir.root.as_fd(), rel,
            OpenMode { create: true, mode: 0o600, ..OpenMode::read_write() })?;
        harw_fsutil::ensure_private_regular(&lock)?;
        lock.try_lock().map_err(io::Error::other)?;
        let check_lock = || {
            dir.check_current()?;
            harw_fsutil::ensure_private_regular(&lock)?;
            if lock.metadata()?.nlink() != 1 || !harw_fsutil::same_file_at(dir.root.as_fd(), rel, &lock)? {
                return Err(denied());
            }
            Ok(())
        };
        check_lock()?;
        let prior = read_file(dir)?;
        let mut state = decode(prior.as_deref(), self.store.scope())?;
        let now = OffsetDateTime::now_utc();
        let mut accepted = Vec::new();
        let mut observed = Vec::new();
        let mut unique = HashSet::new();
        let mut index: HashMap<_, _> = state.rows.iter().enumerate()
            .map(|(i, row)| ((row.name.clone(), row.revision), i)).collect();
        for &(name, revision) in selected {
            if !FactStore::is_valid_name(name) || !unique.insert((name, revision)) { continue; }
            let relative = PathBuf::from(format!("{name}.md"));
            let Ok((file, bytes, version)) = dir.read(&relative) else { continue };
            if self.store.recall_revision_from_bytes(name, &bytes) != Some(revision) { continue; }
            let key = (name.to_owned(), revision);
            let row = match index.get(&key).copied() {
                Some(i) => &mut state.rows[i],
                None if observation == Observation::Delivery => {
                    if state.rows.len() >= MAX_ROWS { return Err(invalid()); }
                    let i = state.rows.len();
                    index.insert(key.clone(), i);
                    state.rows.push(RevisionFeedback {
                        name: name.to_owned(), revision, delivered: 0, mentions: 0,
                        correction_hints: 0, tool_ok: 0, tool_errors: 0, last_delivered: now,
                    });
                    &mut state.rows[i]
                }
                None => continue,
            };
            match observation {
                Observation::Delivery => {
                    row.delivered = row.delivered.saturating_add(1); row.last_delivered = now;
                }
                Observation::Mention => row.mentions = row.mentions.saturating_add(1),
                Observation::CorrectionHint => row.correction_hints = row.correction_hints.saturating_add(1),
                Observation::ToolResult { is_error: true } => row.tool_errors = row.tool_errors.saturating_add(1),
                Observation::ToolResult { is_error: false } => row.tool_ok = row.tool_ok.saturating_add(1),
            }
            accepted.push(key);
            observed.push(SourceRead { relative, file, bytes, version, name: name.to_owned(), revision });
        }
        if accepted.is_empty() { return Ok(accepted); }
        let bytes = serde_json::to_vec(&state).map_err(io::Error::other)?;
        if bytes.len() > MAX_BYTES { return Err(invalid()); }
        let outcome = harw_fsutil::write_atomic_at_checked(
            dir.root.as_fd(), std::ffi::OsStr::new(REVISION_FEEDBACK_FILE), &bytes,
            AtomicWriteOptions::private(), || {
                if !current() { return Err(denied()); }
                check_lock()?;
                if read_file(dir)? != prior { return Err(denied()); }
                for source in &observed {
                    let (current, version) = dir.read_snapshot(&source.relative, &source.file)?;
                    if current != source.bytes || version != source.version
                        || self.store.recall_revision_from_bytes(&source.name, &current) != Some(source.revision)
                    { return Err(denied()); }
                }
                check_lock()?;
                if !current() { return Err(denied()); }
                Ok(())
            },
        )?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(accepted),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(error),
        }
    }
}

/// Explicit fact deletion clears its historical revision counters as it
/// already clears legacy usage. Replacement with new contents does not.
pub(crate) fn forget_name(store: &FactStore, name: &str) -> io::Result<()> {
    if !FactStore::is_valid_name(name) { return Err(invalid()); }
    let dir = NativeClaimDirectory::open(store)?;
    if read_file(&dir)?.is_none() { return Ok(()); }
    let rel = Path::new(LOCK);
    let lock = harw_fsutil::open_beneath(dir.root.as_fd(), rel,
        OpenMode { create: true, mode: 0o600, ..OpenMode::read_write() })?;
    harw_fsutil::ensure_private_regular(&lock)?;
    lock.try_lock().map_err(io::Error::other)?;
    let check = || {
        dir.check_current()?;
        harw_fsutil::ensure_private_regular(&lock)?;
        if lock.metadata()?.nlink() != 1 || !harw_fsutil::same_file_at(dir.root.as_fd(), rel, &lock)? {
            return Err(denied());
        }
        Ok(())
    };
    check()?;
    let prior = read_file(&dir)?;
    let mut file = decode(prior.as_deref(), store.scope())?;
    let count = file.rows.len();
    file.rows.retain(|row| row.name != name);
    if file.rows.len() == count { return Ok(()); }
    let bytes = serde_json::to_vec(&file).map_err(io::Error::other)?;
    match harw_fsutil::write_atomic_at_checked(dir.root.as_fd(),
        std::ffi::OsStr::new(REVISION_FEEDBACK_FILE), &bytes, AtomicWriteOptions::private(), || {
            check()?;
            if read_file(&dir)? != prior { return Err(denied()); }
            check()
        })?
    {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(error) => Err(error),
    }
}

/// Anonymous feedback counts for a single already authorized fact revision.
/// These are descriptive co-occurrences, not evidence, confidence or truth.
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize)]
#[serde(rename_all="snake_case")]
pub enum SelectedFeedback {
    NotSelected,
    FileMissing,
    NoRevisionRow,
    Observed { delivered:u64, mentions:u64, correction_hints:u64, tool_ok:u64, tool_errors:u64 },
    Unavailable,
}

/// Host-only counter file identity. Never forwarded to a neural feature row.
#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) struct SelectedFeedbackSnapshot {
    pub(crate) state:SelectedFeedback,
    pub(crate) file_revision:Option<ContentDigest>,
}

/// Read only the original bounded sidecar on the captured store directory.
/// No fact inventory scan, old name-based counters, other names or prior
/// revisions become model inputs. A corrupt/unavailable read is not zero.
pub(crate) fn selected_feedback(directory:&NativeClaimDirectory,scope:FactScope,
    name:&str,revision:ContentDigest)->SelectedFeedbackSnapshot {
    let raw=match read_file(directory) {
        Ok(Some(bytes))=>bytes,
        Ok(None)=>return SelectedFeedbackSnapshot {
            state:SelectedFeedback::FileMissing,file_revision:None },
        Err(_)=>return SelectedFeedbackSnapshot {
            state:SelectedFeedback::Unavailable,file_revision:None },
    };
    let file_revision=Some(ContentDigest::of(&raw));
    let state=match decode(Some(&raw),scope) {
        Ok(file)=>file.rows.into_iter().find(|row|row.name==name && row.revision==revision)
            .map(|r|SelectedFeedback::Observed { delivered:r.delivered,mentions:r.mentions,
                correction_hints:r.correction_hints,tool_ok:r.tool_ok,tool_errors:r.tool_errors })
            .unwrap_or(SelectedFeedback::NoRevisionRow),
        Err(_)=>SelectedFeedback::Unavailable,
    };
    SelectedFeedbackSnapshot { state,file_revision }
}

/// Read the local diagnostic history, including old revisions. The returned
/// data is descriptive only, with no inference or disclosure grant.
pub fn history(store: &FactStore) -> io::Result<Vec<RevisionFeedback>> {
    let dir = NativeClaimDirectory::open(store)?;
    Ok(decode(read_file(&dir)?.as_deref(), store.scope())?.rows)
}

/// Coverage is over stored historical rows, not all facts in the store.
/// Rows partition exactly into these categories. A present replacement
/// without a row is separately counted as an unobserved current name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionCoverage {
    pub historical_rows: usize,
    pub current_rows: usize,
    pub superseded_rows: usize,
    pub missing_rows: usize,
    pub not_recallable_rows: usize,
    pub unavailable_rows: usize,
    pub unobserved_current_names: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RevisionRecord {
    pub fact_type: FactType,
    pub feedback: RevisionFeedback,
}

/// A local observation with explicit coverage. Absence of the counter file
/// is not a recorded zero. Scope and revision identify observations, not a
/// disclosure right, independent corroboration or evidence of causality.
pub struct RevisionObservationSnapshot {
    pub scope: FactScope,
    pub custody: ContentDigest,
    pub file_revision: Option<ContentDigest>,
    pub coverage: RevisionCoverage,
    pub records: Vec<RevisionRecord>,
}

#[derive(PartialEq, Eq)]
enum SourceState {
    Present {
        dev: u64, ino: u64, version: ClaimFileVersion, bytes: ContentDigest,
        recall: Option<(ContentDigest, FactType)>,
    },
    Missing,
    Unavailable,
}

fn probe_name(dir: &NativeClaimDirectory, store: &FactStore, name: &str) -> SourceState {
    let path = PathBuf::from(format!("{name}.md"));
    match dir.read(&path) {
        Ok((file, bytes, version)) => match file.metadata() {
            Ok(meta) => SourceState::Present {
                dev: meta.dev(), ino: meta.ino(), version,
                bytes: ContentDigest::of(&bytes),
                recall: store.recall_metadata_from_bytes(name, &bytes),
            },
            Err(_) => SourceState::Unavailable,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => SourceState::Missing,
        Err(_) => SourceState::Unavailable,
    }
}

/// Inspect the exact bounded counter file and each represented name twice,
/// keeping only descriptor identity, versions and digests, not the fact
/// bodies or a directory-wide collection of open file handles. Refuse a
/// changed read window. Unknown names remain explicitly unavailable. This
/// is not an atomic guarantee beyond the final observation.
pub fn observe(store: &FactStore) -> io::Result<RevisionObservationSnapshot> {
    let dir=NativeClaimDirectory::open(store)?;
    observe_mounted(&dir,store,MAX_ROWS,false,||true)
}

/// Trusted local aggregate consumer: cap the represented cohort before
/// opening any fact, retain the original directory pin and reauthorize at
/// every file-read boundary. No silent prefix or widened scope.
pub(crate) fn observe_mounted(dir:&NativeClaimDirectory,store:&FactStore,max_rows:usize,
    strict_unavailable_readback:bool,mut current:impl FnMut()->bool)->io::Result<RevisionObservationSnapshot> {
    if max_rows==0 || max_rows>MAX_ROWS { return Err(io::ErrorKind::InvalidInput.into()); }
    if !current() { return Err(denied()); }
    let custody = dir.observation_custody()?;
    let raw = read_file(dir)?;
    let file_revision = raw.as_ref().map(|bytes| ContentDigest::of(bytes));
    let rows = decode(raw.as_deref(), store.scope())?.rows;
    if rows.len()>max_rows { return Err(io::ErrorKind::InvalidInput.into()); }
    if !current() { return Err(denied()); }
    let mut states = BTreeMap::new();
    let mut coverage = RevisionCoverage { historical_rows: rows.len(), ..Default::default() };
    let mut records = Vec::new();
    for row in rows {
        if !current() { return Err(denied()); }
        let state = states.entry(row.name.clone()).or_insert_with(|| probe_name(dir, store, &row.name));
        match state {
            SourceState::Present { recall: Some((revision, fact_type)), .. } if *revision == row.revision => {
                coverage.current_rows += 1;
                records.push(RevisionRecord { fact_type: *fact_type, feedback: row });
            }
            SourceState::Present { recall: Some(_), .. } => coverage.superseded_rows += 1,
            SourceState::Present { recall: None, .. } => coverage.not_recallable_rows += 1,
            SourceState::Missing => coverage.missing_rows += 1,
            SourceState::Unavailable => coverage.unavailable_rows += 1,
        }
    }
    let current_names: HashSet<_> = records.iter().map(|record| record.feedback.name.as_str()).collect();
    coverage.unobserved_current_names = states.iter().filter(|(name, state)|
        matches!(state, SourceState::Present { recall: Some(_), .. })
            && !current_names.contains(name.as_str())).count();
    drop(current_names);
    for (name, state) in states {
        if !current() { return Err(denied()); }
        if (strict_unavailable_readback || state != SourceState::Unavailable)
            && probe_name(dir, store, &name) != state {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    if !current() { return Err(denied()); }
    if read_file(dir)? != raw { return Err(io::ErrorKind::Interrupted.into()); }
    if dir.observation_custody()? != custody { return Err(io::ErrorKind::Interrupted.into()); }
    if !current() { return Err(denied()); }
    records.sort_by(|a, b| a.feedback.name.cmp(&b.feedback.name)
        .then_with(|| a.feedback.revision.cmp(&b.feedback.revision)));
    Ok(RevisionObservationSnapshot { scope: store.scope(), custody, file_revision, coverage, records })
}

/// Strict consumer view (including retention). An unreadable represented
/// source is not equivalent to no delivered observations.
pub fn current(store: &FactStore) -> io::Result<Vec<RevisionFeedback>> {
    let snapshot = observe(store)?;
    if snapshot.coverage.unavailable_rows != 0 { return Err(io::ErrorKind::PermissionDenied.into()); }
    Ok(snapshot.records.into_iter().map(|record| record.feedback).collect())
}

/// Single-name retention lookup without reading unrelated fact files.
pub(crate) fn current_for_name(store: &FactStore, name: &str) -> io::Result<Option<RevisionFeedback>> {
    if !FactStore::is_valid_name(name) { return Ok(None); }
    let dir = NativeClaimDirectory::open(store)?;
    let raw = read_file(&dir)?;
    let rows = decode(raw.as_deref(), store.scope())?.rows;
    if !rows.iter().any(|row| row.name == name) { return Ok(None); }
    let state = probe_name(&dir, store, name);
    let revision = match &state {
        SourceState::Present { recall: Some((revision, _)), .. } => *revision,
        SourceState::Missing | SourceState::Present { recall: None, .. } => return Ok(None),
        SourceState::Unavailable => return Err(io::ErrorKind::PermissionDenied.into()),
    };
    if probe_name(&dir, store, name) != state || read_file(&dir)? != raw {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(rows.into_iter().find(|row| row.name == name && row.revision == revision))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{Fact, FactTerms, FactType, Sensitivity};
    use crate::test_support::{TestError, TestResult, ctx};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture() -> TestResult<(tempfile::TempDir, Arc<FactStore>, Fact, ContentDigest)> {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let store = Arc::new(FactStore::open(root.path(), FactScope::Project).map_err(ctx("store"))?);
        let now = OffsetDateTime::now_utc();
        let fact = Fact {
            name: "same-name".into(), description: "same description".into(),
            fact_type: FactType::Reference, scope: FactScope::Project,
            created: now, updated: now, confidence: 0.8, sources: Vec::new(), tags: Vec::new(),
            body: "old content".into(),
        };
        store.write_with_terms(&fact, FactTerms { sensitivity: Sensitivity::Normal, valid_until: None })
            .map_err(ctx("fact"))?;
        let revision = store.auto_recall_facts(FactScope::Project).map_err(ctx("revision"))?
            .first().map(|(_, revision)| *revision).ok_or(TestError::Missing("revision"))?;
        Ok((root, store, fact, revision))
    }

    #[test]
    fn exact_record_revisions_do_not_inherit_name_based_or_old_outcomes() -> TestResult {
        let (_root, store, mut fact, first) = fixture()?;
        let writer = RevisionFeedbackWriter::pin(Arc::clone(&store)).ok_or(TestError::Missing("writer"))?;
        let selected = [(fact.name.as_str(), first)];
        assert!(writer.record(&selected, Observation::CorrectionHint, || true).map_err(ctx("no delivery"))?.is_empty());
        store.record_usage(&["same-name"]).map_err(ctx("legacy"))?;
        assert_eq!(writer.record(&selected, Observation::Delivery, || true).map_err(ctx("delivery"))?.len(), 1);
        writer.record(&selected, Observation::Mention, || true).map_err(ctx("mention"))?;
        assert_eq!(current(&store).map_err(ctx("current"))?[0].mentions, 1);

        // Identical name and description, different body and revision.
        fact.body = "new content".into();
        store.write(&fact).map_err(ctx("replace body"))?;
        let second = store.auto_recall_facts(FactScope::Project).map_err(ctx("second revision"))?
            .first().map(|(_, rev)| *rev).ok_or(TestError::Missing("second"))?;
        assert_ne!(first, second);
        assert!(current(&store).map_err(ctx("no current"))?.is_empty());
        assert!(writer.record(&selected, Observation::CorrectionHint, || true).map_err(ctx("stale"))?.is_empty());
        assert_eq!(writer.record(&[(fact.name.as_str(), second)], Observation::Delivery, || true)
            .map_err(ctx("new delivery"))?.len(), 1);
        let rows = history(&store).map_err(ctx("history"))?;
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].revision, rows[0].mentions, rows[0].correction_hints), (first, 1, 0));
        assert_eq!((rows[1].revision, rows[1].mentions, rows[1].correction_hints), (second, 0, 0));
        assert_eq!(store.feedback("same-name").map(|f| f.delivered), Some(1)); // legacy only
        assert_eq!(current(&store).map_err(ctx("new current"))?[0].revision, second);
        assert!(store.delete("same-name").map_err(ctx("delete fact"))?);
        assert!(history(&store).map_err(ctx("deleted revision history"))?.is_empty());
        assert!(store.feedback("same-name").is_none());
        Ok(())
    }

    #[test]
    fn coverage_separates_replaced_missing_restricted_and_unavailable_records() -> TestResult {
        let (root, store, mut fact, first) = fixture()?;
        let absent = observe(&store).map_err(ctx("absent"))?;
        assert!(absent.file_revision.is_none());
        let writer = RevisionFeedbackWriter::pin(Arc::clone(&store)).ok_or(TestError::Missing("writer"))?;
        writer.record(&[(fact.name.as_str(), first)], Observation::Delivery, || true).map_err(ctx("delivery"))?;
        let initial = observe(&store).map_err(ctx("initial"))?;
        assert_eq!((initial.coverage.historical_rows, initial.coverage.current_rows), (1, 1));
        assert!(initial.file_revision.is_some());
        fact.body = "new unobserved body".into();
        store.write(&fact).map_err(ctx("replace"))?;
        let changed = observe(&store).map_err(ctx("changed"))?;
        assert_eq!((changed.coverage.superseded_rows, changed.coverage.unobserved_current_names), (1, 1));
        assert!(changed.records.is_empty());
        store.write_with_terms(&fact, FactTerms { sensitivity: Sensitivity::Sensitive, valid_until: None })
            .map_err(ctx("restricted"))?;
        let restricted = observe(&store).map_err(ctx("restricted observation"))?;
        assert_eq!(restricted.coverage.not_recallable_rows, 1);
        assert_eq!(restricted.coverage.unavailable_rows, 0);
        let path = root.path().join("facts/same-name.md");
        std::fs::remove_file(&path).map_err(ctx("missing fixture"))?;
        assert_eq!(observe(&store).map_err(ctx("missing"))?.coverage.missing_rows, 1);
        std::os::unix::fs::symlink(root.path().join("absent-target"), &path).map_err(ctx("symlink fixture"))?;
        let unknown = observe(&store).map_err(ctx("unknown source"))?;
        assert_eq!(unknown.coverage.unavailable_rows, 1);
        assert_eq!(unknown.coverage.missing_rows, 0);
        assert!(current(&store).is_err(), "strict retention must not treat unreadable as zero");
        Ok(())
    }

    #[test]
    fn revocation_before_publication_and_replacement_mount_refuse_writes() -> TestResult {
        let (root, store, fact, revision) = fixture()?;
        let writer = RevisionFeedbackWriter::pin(Arc::clone(&store)).ok_or(TestError::Missing("writer"))?;
        let checks = AtomicUsize::new(0);
        let selected = [(fact.name.as_str(), revision)];
        assert!(writer.record(&selected, Observation::Delivery,
            || checks.fetch_add(1, Ordering::SeqCst) == 0).is_err());
        assert!(history(&store).map_err(ctx("no publication"))?.is_empty());
        writer.record(&selected, Observation::Delivery, || true).map_err(ctx("allowed"))?;

        let old = root.path().join("old-facts");
        std::fs::rename(root.path().join("facts"), &old).map_err(ctx("rename"))?;
        std::fs::create_dir(root.path().join("facts")).map_err(ctx("replacement"))?;
        let name = "same-name.md";
        let bytes = std::fs::read(old.join(name)).map_err(ctx("old bytes"))?;
        harw_fsutil::write_atomic(&root.path().join("facts").join(name), &bytes, AtomicWriteOptions::private())
            .map_err(ctx("copy"))?;
        assert!(writer.record(&selected, Observation::Mention, || true).is_err());
        assert_eq!(history(&store).map_err(ctx("retained"))?[0].mentions, 0);
        Ok(())
    }
}
