//! Context ledger: one record per context fragment and turn.
//!
//! # Responsibility
//! The context strand has five places that decide what a model sees, and none
//! of them remembered what was offered, what was left out and why. The ledger
//! is that memory: the turn loop records, per turn, every fragment it
//! **offered**, every one it **omitted** (with the reason) and, later, the ones
//! that were **used**. Learning, tuning and `harw doctor` read it; nothing else
//! depends on it.
//!
//! # Privacy
//! Entries carry labels, provider names, trust classes, sizes and reasons —
//! **never fragment content**. The file sink is bounded (one rotation) and lives
//! under a directory the caller chooses.
//!
//! # Use
//! A [`LedgerSink`] is injected into the session as an optional service (like
//! the tool-outcome observer). [`MemoryLedger`] collects entries for tests,
//! [`FileLedger`] appends JSON lines.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What happened to a fragment in a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    /// The fragment was part of the assembled context.
    Offered,
    /// The fragment was left out (see [`LedgerEntry::reason`]).
    Omitted,
    /// The fragment was referenced by the model's answer or tool calls.
    Used,
}

/// One ledger record. Labels and sizes only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerEntry {
    /// Wall clock, milliseconds since the Unix epoch.
    pub ts_unix_ms: u64,
    /// Session id.
    pub session_id: String,
    /// Turn id.
    pub turn_id: String,
    /// What happened.
    pub kind: LedgerKind,
    /// Fragment label (never content).
    pub label: String,
    /// Provider that produced the fragment, when known.
    pub provider: Option<String>,
    /// Trust class (`instruction`, `evidence`, `data`), when known.
    pub trust: Option<String>,
    /// Size in bytes, when known.
    pub bytes: Option<u64>,
    /// Estimated tokens, when known.
    pub tokens: Option<u32>,
    /// Why it was omitted, for [`LedgerKind::Omitted`].
    pub reason: Option<String>,
}

impl LedgerEntry {
    /// Entry of `kind` for `label`, stamped with the current time.
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        kind: LedgerKind,
        label: impl Into<String>,
    ) -> Self {
        Self {
            ts_unix_ms: now_ms(),
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            kind,
            label: label.into(),
            provider: None,
            trust: None,
            bytes: None,
            tokens: None,
            reason: None,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Recent successful writes for an exact session and turn. These are counts
/// of records, not unique fragments, verified facts or a completion verdict.
/// Neither the absence of a record nor a positive count proves anything about
/// the truth of a fragment. No labels, provider names or content leave here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnActivity {
    pub offered_records: u32,
    pub omitted_records: u32,
    pub used_records: u32,
}

impl TurnActivity {
    fn observe(&mut self, kind: LedgerKind) {
        let count = match kind {
            LedgerKind::Offered => &mut self.offered_records,
            LedgerKind::Omitted => &mut self.omitted_records,
            LedgerKind::Used => &mut self.used_records,
        };
        *count = count.saturating_add(1);
    }
}

/// Receiver of ledger entries. Implementations must not block for long and
/// must never fail the turn: errors are swallowed or logged by the sink.
pub trait LedgerSink: Send + Sync {
    /// Records `entries` (one turn's worth).
    fn record(&self, entries: &[LedgerEntry]);

    /// An actual assembled request with no gathered fragments still advances
    /// the in-process turn revision. It is not a fragment record, a durable
    /// receipt, a successful model response or an authorization. Sinks that
    /// do not expose live observations may ignore it.
    fn record_empty_round(&self, _session: &str, _turn: &str) {}

    /// Optional current-process observation, not a complete historical record.
    /// The trusted caller must supply its own admitted session and turn IDs;
    /// string equality is not authorization. Missing or evicted observations
    /// return None, never a fabricated zero. Other sink implementations may
    /// decline this capability.
    fn observed_turn(&self, _session_id: &str, _turn_id: &str) -> Option<TurnActivity> {
        None
    }

    /// One read of counts and their sequence from the same live sink.
    /// Two independent getters cannot establish this binding across eviction.
    /// A sink without a coherent projection must decline native consumption.
    fn observed_turn_snapshot(
        &self, _session: &str, _turn: &str,
    ) -> Option<(TurnActivity, std::num::NonZeroU64)> {
        None
    }

    /// Sequence of the last successful observation for this exact turn.
    /// Only comparable within the same live sink. Counts can repeat after eviction.
    fn observed_turn_revision(&self, _session: &str, _turn: &str) -> Option<std::num::NonZeroU64> {
        None
    }
}

/// In-memory sink for tests and for readers that aggregate in process.
#[derive(Debug, Default)]
pub struct MemoryLedger {
    entries: Mutex<Vec<LedgerEntry>>,
}

impl MemoryLedger {
    /// Empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of all recorded entries.
    #[must_use]
    pub fn entries(&self) -> Vec<LedgerEntry> {
        self.entries.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

impl LedgerSink for MemoryLedger {
    fn record(&self, entries: &[LedgerEntry]) {
        if let Ok(mut all) = self.entries.lock() {
            all.extend_from_slice(entries);
        }
    }
}

/// File name of the active ledger.
pub const LEDGER_FILE: &str = "context-ledger.jsonl";
/// File name of the single rotated ledger.
pub const LEDGER_ROTATED: &str = "context-ledger.jsonl.1";
/// Default size at which the active file rotates.
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1_048_576;

/// JSON-lines sink under a directory. Bounded: when the active file exceeds
/// `max_bytes` it is renamed over the previous rotation, so the ledger never
/// holds more than about `2 * max_bytes`.
#[derive(Debug)]
pub struct FileLedger {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<FileState>,
}

/// Bounded, process-local projection of successful ledger writes. This is
/// not a second store: it has no durable contents and never replays files.
pub const MAX_OBSERVED_TURNS: usize = 64;
const MAX_OBSERVED_ID_BYTES: usize = 128;

#[derive(Debug, Default)]
struct FileState {
    file: Option<File>,
    observation: ObservationState,
}

#[derive(Debug, Default)]
struct ObservationState {
    sequence: u64,
    recent: VecDeque<(String, String, TurnActivity, u64)>,
}

impl ObservationState {
    fn observe(&mut self, entry: &LedgerEntry) {
        self.advance(&entry.session_id, &entry.turn_id, Some(entry.kind));
    }

    fn advance(&mut self, session: &str, turn: &str, kind: Option<LedgerKind>) {
        if session.is_empty()
            || turn.is_empty()
            || session.len() > MAX_OBSERVED_ID_BYTES
            || turn.len() > MAX_OBSERVED_ID_BYTES
        {
            return;
        }
        let Some(next) = self.sequence.checked_add(1) else {
            self.recent.clear();
            return;
        };
        self.sequence = next;
        let existing = self
            .recent
            .iter()
            .position(|(s, t, ..)| s == session && t == turn);
        let mut row = existing
            .and_then(|index| self.recent.remove(index))
            .unwrap_or_else(|| {
                (
                    session.to_owned(),
                    turn.to_owned(),
                    TurnActivity::default(),
                    next,
                )
            });
        if let Some(kind) = kind {
            row.2.observe(kind);
        }
        row.3 = next;
        if self.recent.len() == MAX_OBSERVED_TURNS {
            self.recent.pop_front();
        }
        self.recent.push_back(row);
    }

    fn snapshot(&self, session: &str, turn: &str)
        -> Option<(TurnActivity, std::num::NonZeroU64)>
    {
        let row = self.recent.iter().find(|(s, t, ..)| s == session && t == turn)?;
        Some((row.2, std::num::NonZeroU64::new(row.3)?))
    }
}

/// Process-local, root-specific observation sink for isolated projects.
/// Retains only bounded counts, root/turn identifiers and sequence. Label,
/// provider, reason, token/byte data and the entries themselves are discarded.
/// This is not a durable ledger, fact provenance, or a model grant.
pub struct EphemeralRootLedger {
    session: String,
    state: Mutex<Option<ObservationState>>,
}
impl EphemeralRootLedger {
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            state: Mutex::new(Some(ObservationState::default())),
        }
    }

    /// Permanently seal and drop every observation at the root's close.
    /// Even a retained sink cannot resume recording.
    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = None;
        }
    }
}

impl LedgerSink for EphemeralRootLedger {
    fn record(&self, entries: &[LedgerEntry]) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(state) = guard.as_mut() {
                for entry in entries.iter().filter(|entry| entry.session_id == self.session) {
                    state.observe(entry);
                }
            }
        }
    }

    fn record_empty_round(&self, session: &str, turn: &str) {
        if session != self.session {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            if let Some(state) = guard.as_mut() {
                state.advance(session, turn, None);
            }
        }
    }

    fn observed_turn(&self, session: &str, turn: &str) -> Option<TurnActivity> {
        self.observed_turn_snapshot(session, turn).map(|row| row.0)
    }

    fn observed_turn_revision(&self, session: &str, turn: &str) -> Option<std::num::NonZeroU64> {
        self.observed_turn_snapshot(session, turn).map(|row| row.1)
    }

    fn observed_turn_snapshot(
        &self, session: &str, turn: &str,
    ) -> Option<(TurnActivity, std::num::NonZeroU64)> {
        if session != self.session {
            return None;
        }
        self.state.try_lock().ok()?.as_ref()?.snapshot(session, turn)
    }
}

impl FileLedger {
    /// Opens (creating) `dir`; entries append to `<dir>/context-ledger.jsonl`.
    ///
    /// # Errors
    /// I/O error when the directory cannot be created.
    pub fn open(dir: &Path, max_bytes: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            max_bytes: max_bytes.max(1024),
            state: Mutex::new(FileState::default()),
        })
    }

    fn active(&self) -> PathBuf {
        self.dir.join(LEDGER_FILE)
    }

    fn append(&self, entries: &[LedgerEntry]) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| std::io::Error::other("ledger lock poisoned"))?;
        let result = self.append_batch(&mut state.file, entries);
        match result {
            Ok(()) => {
                for entry in entries {
                    state.observation.observe(entry);
                }
            }
            Err(_) => {
                // A partial/failed append may have invalidated the counts.
                // Discard the projection instead of claiming complete activity.
                state.observation.recent.clear();
            }
        }
        result
    }

    fn append_batch(
        &self,
        file: &mut Option<File>,
        entries: &[LedgerEntry],
    ) -> std::io::Result<()> {
        if file.is_none() {
            *file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.active())?,
            );
        }
        let mut text = String::new();
        for entry in entries {
            let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
            text.push_str(&line);
            text.push('\n');
        }
        if let Some(handle) = file.as_mut() {
            handle.write_all(text.as_bytes())?;
            if handle.metadata()?.len() > self.max_bytes {
                *file = None;
                std::fs::rename(self.active(), self.dir.join(LEDGER_ROTATED))?;
            }
        }
        Ok(())
    }
}

impl LedgerSink for FileLedger {
    fn record(&self, entries: &[LedgerEntry]) {
        if entries.is_empty() {
            return;
        }
        // A broken ledger must never break a turn.
        let _ = self.append(entries);
    }

    fn record_empty_round(&self, session: &str, turn: &str) {
        // No fragment to persist and no synthetic JSON line. This observation
        // belongs only to the current process, just like the live sequence.
        if let Ok(mut state) = self.state.lock() {
            state.observation.advance(session, turn, None);
        }
    }

    fn observed_turn(&self, session_id: &str, turn_id: &str) -> Option<TurnActivity> {
        self.observed_turn_snapshot(session_id, turn_id).map(|row| row.0)
    }

    fn observed_turn_revision(&self, session: &str, turn: &str) -> Option<std::num::NonZeroU64> {
        self.observed_turn_snapshot(session, turn).map(|row| row.1)
    }

    fn observed_turn_snapshot(
        &self, session: &str, turn: &str,
    ) -> Option<(TurnActivity, std::num::NonZeroU64)> {
        // Do not block an interactive caller behind file writes.
        let state = self.state.try_lock().ok()?;
        state.observation.snapshot(session, turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_test_support::define_test_error;

    define_test_error!(pub(crate));

    fn entry(kind: LedgerKind, label: &str) -> LedgerEntry {
        LedgerEntry::new("s1", "t1", kind, label)
    }

    #[test]
    fn ephemeral_root_observes_only_own_session_and_seals_on_close() {
        let ledger = EphemeralRootLedger::new("s1");
        assert_eq!(ledger.observed_turn_snapshot("s1", "t1"), None);
        ledger.record(&[
            entry(LedgerKind::Offered, "private-a"),
            LedgerEntry::new("other-session", "t1", LedgerKind::Used, "private-b"),
            entry(LedgerKind::Omitted, "private-c"),
        ]);
        let first = ledger.observed_turn_snapshot("s1", "t1");
        assert_eq!(first.map(|row| row.0), Some(TurnActivity {
            offered_records: 1, omitted_records: 1, used_records: 0,
        }));
        assert_eq!(ledger.observed_turn_snapshot("other-session", "t1"), None);
        for n in 0..MAX_OBSERVED_TURNS {
            ledger.record(&[LedgerEntry::new("s1", format!("turn-{n}"), LedgerKind::Used, "label")]);
        }
        assert_eq!(ledger.observed_turn_snapshot("s1", "t1"), None);
        ledger.record(&[entry(LedgerKind::Offered, "private-a")]);
        assert!(ledger.observed_turn_revision("s1", "t1") > first.map(|row| row.1));
        ledger.close();
        ledger.record(&[entry(LedgerKind::Used, "late")]);
        assert_eq!(ledger.observed_turn_snapshot("s1", "t1"), None);
    }

    #[test]
    fn native_activity_is_exact_scoped_and_only_observed() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        ledger.record(&[
            entry(LedgerKind::Offered, "private-a"),
            LedgerEntry::new("other-session", "t1", LedgerKind::Used, "private-b"),
            LedgerEntry::new("s1", "other-turn", LedgerKind::Omitted, "private-c"),
            entry(LedgerKind::Omitted, "private-d"),
        ]);
        ledger.record(&[entry(LedgerKind::Used, "private-a")]);
        assert_eq!(
            ledger.observed_turn("s1", "t1"),
            Some(TurnActivity {
                offered_records: 1,
                omitted_records: 1,
                used_records: 1
            })
        );
        assert_eq!(ledger.observed_turn("missing", "t1"), None);
        // Current-process-only observations are not silently reconstructed
        // from unbound or rotated historical records.
        let reopened = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("reopen"))?;
        assert_eq!(reopened.observed_turn("s1", "t1"), None);
        Ok(())
    }

    #[test]
    fn native_activity_does_not_claim_failed_writes() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        std::fs::create_dir(dir.path().join(LEDGER_FILE)).map_err(ctx("block file"))?;
        ledger.record(&[entry(LedgerKind::Used, "not-persisted")]);
        assert_eq!(ledger.observed_turn("s1", "t1"), None);
        Ok(())
    }

    #[test]
    fn turn_revision_cannot_repeat_after_eviction_or_count_replay() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        let revision = || ledger.observed_turn_revision("s1", "t1");
        assert_eq!(revision(), None);
        ledger.record(&[entry(LedgerKind::Used, "same")]);
        let first = revision();
        let initial = ledger.observed_turn_snapshot("s1", "t1");
        assert_eq!(initial.map(|row| row.1), first);
        assert!(first.is_some());
        for i in 0..MAX_OBSERVED_TURNS {
            ledger.record(&[LedgerEntry::new(
                "other",
                &format!("turn-{i}"),
                LedgerKind::Used,
                "other",
            )]);
            if i == 0 {
                assert_eq!(revision(), first);
            }
        }
        assert_eq!(revision(), None);
        ledger.record(&[entry(LedgerKind::Used, "same")]);
        assert!(revision() > first);
        let replay = ledger.observed_turn_snapshot("s1", "t1");
        assert_eq!(replay.map(|row| row.0), initial.map(|row| row.0));
        assert_ne!(replay, initial);
        Ok(())
    }

    #[test]
    fn native_activity_recent_index_is_bounded() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        ledger.record(&[entry(LedgerKind::Offered, "first")]);
        for n in 0..MAX_OBSERVED_TURNS {
            ledger.record(&[LedgerEntry::new(
                "s1",
                format!("turn-{n}"),
                LedgerKind::Used,
                "a",
            )]);
        }
        assert_eq!(ledger.observed_turn("s1", "t1"), None);
        assert!(
            ledger
                .observed_turn("s1", &format!("turn-{}", MAX_OBSERVED_TURNS - 1))
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn memory_ledger_collects_entries() {
        let ledger = MemoryLedger::new();
        ledger.record(&[
            entry(LedgerKind::Offered, "a"),
            entry(LedgerKind::Omitted, "b"),
        ]);
        let all = ledger.entries();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].kind, LedgerKind::Omitted);
    }

    #[test]
    fn file_ledger_writes_json_lines_without_content() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        let mut e = entry(LedgerKind::Omitted, "memory-facts");
        e.reason = Some("over-budget".to_owned());
        e.bytes = Some(120);
        ledger.record(&[e.clone()]);
        let text = std::fs::read_to_string(dir.path().join(LEDGER_FILE)).map_err(ctx("read"))?;
        let back: LedgerEntry = serde_json::from_str(text.trim()).map_err(ctx("parse"))?;
        assert_eq!(back, e);
        assert!(!text.contains("body"), "no content field exists");
        Ok(())
    }

    #[test]
    fn file_ledger_rotates_once_and_stays_bounded() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), 1024).map_err(ctx("open"))?;
        for n in 0..200 {
            ledger.record(&[entry(LedgerKind::Offered, &format!("label-{n}"))]);
        }
        let active = std::fs::metadata(dir.path().join(LEDGER_FILE))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(active <= 2048, "active file bounded, got {active}");
        assert!(
            dir.path().join(LEDGER_ROTATED).exists(),
            "one rotation exists"
        );
        let files = std::fs::read_dir(dir.path()).map_err(ctx("list"))?.count();
        assert!(files <= 2, "never more than active + one rotation");
        Ok(())
    }

    #[test]
    fn unknown_fields_are_rejected_and_empty_batches_write_nothing() -> TestResult {
        let bad = r#"{"ts_unix_ms":1,"session_id":"s","turn_id":"t","kind":"offered","label":"l","provider":null,"trust":null,"bytes":null,"tokens":null,"reason":null,"body":"x"}"#;
        assert!(serde_json::from_str::<LedgerEntry>(bad).is_err());
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let ledger = FileLedger::open(dir.path(), DEFAULT_MAX_BYTES).map_err(ctx("open"))?;
        ledger.record(&[]);
        assert!(!dir.path().join(LEDGER_FILE).exists());
        Ok(())
    }
}
