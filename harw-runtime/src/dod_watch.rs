//! The gateway's durable, unprivileged owner of one host's DoD dispatcher.

mod advisory;
mod containment;
mod defense_audit;
mod handoff;
mod history;
mod incident;
mod origin;
mod owner;
mod progress;
mod rollback;
mod snapshot;
mod source;
mod triage;

pub use advisory::{
    AssessedSecurity, AssessmentBudget, AssessmentError, SecurityInput, SecurityProcessor, assess,
};
pub use defense_audit::checked_defense_audit;
pub use handoff::{DodHandoff, HandoffState, handoff_owner};
pub use incident::{
    IncidentError, IncidentFacts, IncidentOwner, ObservedGrouping, OwnedIncident,
    append_assessment, append_candidate, append_review, hand_over, read_incident, read_incidents,
    record_containment, record_incident, record_recovery,
};
pub use owner::{DodOwnerHandle, DodOwnerReadOptions, RemoteDodOwner, serve_notify_owner};
pub use progress::{DispatcherFollow, DispatcherGap, DispatcherState, DispatcherStop, GapReason};
pub use rollback::{DodRollback, RollbackState, rollback_owner};
pub use source::DodSystemSource;
pub use triage::DodTriageSpawner;

use self::progress::{Attempt, Disposition, Gaps, Loss, MAX_PENDING, Progress};
use self::source::SourceIdentity;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt as _, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harw_core_bridge::security_verdict::{
    ObservedVerdictSink, VerdictAcceptError, VerdictBinding, accept_security_verdict,
};
use harw_dod_client::findings::VerifiedExportTail;
use harw_dod_client::{FindingHardness, FindingKind, FindingLine, FindingsCursor, FindingsTail};
use harw_dod_dispatch::{
    AskAnswer, AskTicket, DispatchAction, DispatchConfig, DispatchFinding, DispatchState,
    Dispatcher, Hardness, MAX_PARALLEL_LIMIT, Severity, TriageFingerprint, TriageJob, TriageJobId,
    TriageOutcome,
};
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_owned_directory, ensure_private_regular, mkdir_at,
    open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
};
use harw_observe::{BreakerPartitionKind, DispatchMetrics};
use harw_protocol::{PortError, dod as wire};
use harw_session_store::dod_verdict::{
    StoredClassification, StoredSeverity, VerdictRef, VerdictStore,
};
use harw_types::cancel::{CancelReason, CancelToken};
use harw_types::{ContentDigest, FindingId, ImpactSeverity};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

const HOST_PARENT: &str = "/var/lib/harw-dod-watch";
const HOST_OWNER: &str = "owner";
const ROOT: &str = "watch-v1";
const RUN_BUDGET: Duration = Duration::from_secs(120);
const LOCK: &str = "owner.lock";
const STATE: &str = "state.v1";
const MAX_STATE: usize = 32 * 1024 * 1024;
const MAX_HEADER: usize = 12 * 1024 * 1024;
const FRESH: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(5);
const MAX_JUDGED: usize = 512;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "DoD owner state refused")
}
fn unavailable() -> PortError {
    PortError::Busy("DoD owner unavailable".into())
}
fn denied() -> PortError {
    PortError::Denied("DoD question is not currently answerable".into())
}
fn config() -> DispatchConfig {
    // A conservative bound for the unprivileged owner, not a change to the
    // dispatcher's default or to the root-owned Sentinel configuration.
    DispatchConfig {
        queue_capacity: 128,
        max_known_keys: 4096,
        max_tracked_cgroups: 512,
        ..DispatchConfig::default()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    // Hash of exact authenticated tenant/device/node/key identity.
    actor: String,
    result: wire::AnswerReceipt,
}

/// The dispatcher's identity of a repeated activity. The kernel reuses cgroup
/// ids after a restart, so a dedup key is only comparable within one boot. An
/// unknown boot never equals a known one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    dedup_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_boot: Option<String>,
}

impl Activity {
    fn of(line: &FindingLine) -> Option<Self> {
        Some(Self {
            dedup_key: line.dedup_key.clone()?,
            scope_boot: line.scope_boot.clone(),
        })
    }

    fn valid(&self) -> bool {
        harw_dod_dispatch::is_dedup_key(&self.dedup_key)
            && self
                .scope_boot
                .as_deref()
                .is_none_or(harw_dod_dispatch::is_uuid_v4)
    }
}

/// The latest model verdict on one deduplicated activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Judged {
    activity: Activity,
    classification: StoredClassification,
    severity: StoredSeverity,
}

impl Judged {
    /// Whether an answer contradicts this verdict. Allowing contradicts any
    /// suspicion, treating as low only a suspicion of more than low weight.
    /// Normal treatment asks for another triage. It is counted separately, in
    /// `Overrides::normal_treatments`.
    fn overridden_by(&self, answer: wire::TriageAnswer) -> bool {
        self.classification != StoredClassification::Benign
            && match answer {
                wire::TriageAnswer::AllowCurrent => true,
                wire::TriageAnswer::TreatAsLow => {
                    !matches!(self.severity, StoredSeverity::Info | StoredSeverity::Low)
                }
                wire::TriageAnswer::TreatNormally => false,
            }
    }
}

/// Verdicts a later question can override, and the committed overrides that
/// `human_overrides_total` has not counted yet.
///
/// Every reported finding has a new id, so the activity is what connects a
/// question with the verdict on an earlier occurrence. An evicted or older,
/// unrecorded verdict is unknown and never counts as overridden or as treated
/// normally.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Overrides {
    judged: VecDeque<Judged>,
    uncounted: u64,
    /// Lifetime count of committed "treat normally" answers to a question whose
    /// activity had a known verdict. Whether they are overrides is an open owner
    /// decision, so they never enter `human_overrides_total`.
    normal_treatments: u64,
}

impl Overrides {
    fn is_empty(&self) -> bool {
        self.judged.is_empty() && self.uncounted == 0 && self.normal_treatments == 0
    }

    fn valid(&self) -> bool {
        let mut activities = std::collections::BTreeSet::new();
        self.judged.len() <= MAX_JUDGED
            && self
                .judged
                .iter()
                .all(|row| row.activity.valid() && activities.insert(&row.activity))
    }

    fn remember(&mut self, verdict: Judged) {
        self.judged.retain(|row| row.activity != verdict.activity);
        if self.judged.len() == MAX_JUDGED {
            self.judged.pop_front();
        }
        self.judged.push_back(verdict);
    }
}

// The signature serde requires of `skip_serializing_if`.
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The first line of the checkpoint.
///
/// Older versions refuse unknown fields. A field added later is therefore
/// written only when it carries something, and [`rollback`] must handle it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    epoch: String,
    sentinel_uid: u32,
    initialized: bool,
    ingest: Option<FindingsCursor>,
    /// A recorded gap is open. Historic gaps stay in `gaps`.
    coverage_gap: bool,
    skipped_unattributed: u64,
    dispatcher_digest: String,
    receipts: Vec<Receipt>,
    #[serde(default, skip_serializing_if = "is_zero")]
    journal_head: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    journal: Vec<wire::DispatchEventRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<SourceIdentity>,
    #[serde(default, skip_serializing_if = "Progress::is_empty")]
    progress: Progress,
    #[serde(default, skip_serializing_if = "Overrides::is_empty")]
    overrides: Overrides,
    /// Empty together with a set `coverage_gap` only in an older state.
    #[serde(default, skip_serializing_if = "Gaps::is_empty")]
    gaps: Gaps,
}

struct JournalEvent<'a> {
    kind: wire::DispatchEventKind,
    finding: Option<&'a str>,
    job: Option<u64>,
    related: Option<u64>,
    incident: Option<u64>,
    detail: Option<&'a str>,
    severity: Option<&'a str>,
}

impl JournalEvent<'_> {
    const fn new(kind: wire::DispatchEventKind) -> Self {
        Self {
            kind,
            finding: None,
            job: None,
            related: None,
            incident: None,
            detail: None,
            severity: None,
        }
    }
}

impl Header {
    fn fresh(uid: u32) -> Self {
        Self {
            format: 1,
            epoch: FindingId::new().to_string(),
            sentinel_uid: uid,
            initialized: false,
            ingest: None,
            coverage_gap: false,
            skipped_unattributed: 0,
            dispatcher_digest: String::new(),
            receipts: Vec::new(),
            journal_head: 0,
            journal: Vec::new(),
            source: None,
            progress: Progress::default(),
            overrides: Overrides::default(),
            gaps: Gaps::default(),
        }
    }

    fn validate(&self, uid: u32, dispatcher: &[u8]) -> io::Result<()> {
        let epoch = wire::FeedCursor {
            instance: self.epoch.clone(),
            sequence: 1,
        };
        if self.format != 1
            || !epoch.valid()
            || self.sentinel_uid != uid
            || self.dispatcher_digest != ContentDigest::of(dispatcher).to_string()
            || !self.progress.valid()
            || !self.overrides.valid()
            || !self.gaps.valid()
            || (!self.gaps.is_empty() && self.coverage_gap != self.gaps.open())
            || self.source.as_ref().is_some_and(|source| {
                source.uid != uid || !self.progress.matches_host(&source.host)
            })
            || self.receipts.len() > wire::MAX_RECEIPTS
            || self.journal.len() > wire::MAX_DISPATCH_HISTORY
            || self.journal_head >= u64::MAX - 1_000_000
            || self.journal_head < self.journal.len() as u64
            || self.journal.last().map_or(self.journal_head != 0, |row| {
                row.sequence != self.journal_head
            })
            || self.journal.iter().any(|row| !row.valid())
            || self
                .journal
                .windows(2)
                .any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
            || (!self.initialized && (self.ingest.is_some() || !self.receipts.is_empty()))
            || self.ingest.as_ref().is_some_and(|c| {
                let cursor = wire::FeedCursor {
                    instance: c.instance.clone(),
                    sequence: c.seq,
                };
                !cursor.valid()
            })
        {
            return Err(invalid());
        }
        let mut keys = std::collections::BTreeSet::new();
        for row in &self.receipts {
            if row.actor.len() != 64
                || !row
                    .actor
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                || row.result.validate().is_err()
                || row.result.request.ticket.owner_epoch != self.epoch
                || !keys.insert((&row.actor, &row.result.request.request_id))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn record(&mut self, now: i64, event: JournalEvent<'_>) {
        let JournalEvent {
            kind,
            finding,
            job,
            related,
            incident,
            detail,
            severity,
        } = event;
        // Loading rejects the exhaustion boundary; one poll is bounded.
        // On reaching the boundary save fails and poisons the owner.
        self.journal_head = self.journal_head.saturating_add(1);
        if self.journal.len() == wire::MAX_DISPATCH_HISTORY {
            self.journal.remove(0);
        }
        self.journal.push(wire::DispatchEventRow {
            sequence: self.journal_head,
            at_unix: now,
            kind,
            finding_id: finding
                .filter(|id| harw_dod_dispatch::is_uuid_v4(id))
                .map(str::to_owned),
            job_id: job,
            related_job_id: related,
            incident_id: incident,
            detail: detail.map(str::to_owned),
            severity: severity.map(str::to_owned),
        });
    }

    fn record_actions(&mut self, now: i64, trigger: Option<&str>, actions: &[DispatchAction]) {
        use wire::DispatchEventKind as K;
        for action in actions {
            match action {
                DispatchAction::Notify {
                    finding_id,
                    severity,
                    rule_id,
                } => self.record(
                    now,
                    JournalEvent {
                        finding: Some(finding_id),
                        detail: Some(rule_id),
                        severity: Some(severity.as_str()),
                        ..JournalEvent::new(K::Notice)
                    },
                ),
                DispatchAction::EnqueuedTriage { job_id, role } => self.record(
                    now,
                    JournalEvent {
                        finding: trigger,
                        job: Some(job_id.as_u64()),
                        detail: Some(role.role_name()),
                        ..JournalEvent::new(K::Queued)
                    },
                ),
                DispatchAction::AskUser { finding_id } => self.record(
                    now,
                    JournalEvent {
                        finding: Some(finding_id),
                        ..JournalEvent::new(K::QuestionOpened)
                    },
                ),
                DispatchAction::AskWithdrawn { finding_id } => {
                    self.progress.mark(finding_id, Disposition::Withdrawn);
                    self.record(
                        now,
                        JournalEvent {
                            finding: Some(finding_id),
                            ..JournalEvent::new(K::QuestionWithdrawn)
                        },
                    );
                }
                DispatchAction::Dropped { finding_id, reason } => {
                    self.progress.mark(finding_id, Disposition::Dropped);
                    self.record(
                        now,
                        JournalEvent {
                            finding: Some(finding_id),
                            detail: Some(reason.as_str()),
                            ..JournalEvent::new(K::Dropped)
                        },
                    );
                }
                DispatchAction::Starved { cause, .. } => {
                    let detail = match cause {
                        harw_dod_dispatch::StarvedCause::Breaker => "breaker",
                        harw_dod_dispatch::StarvedCause::PartitionBudget => "partition-budget",
                        harw_dod_dispatch::StarvedCause::UidReserve => "uid-reserve",
                        harw_dod_dispatch::StarvedCause::GlobalBudget => "global-budget",
                        harw_dod_dispatch::StarvedCause::ReserveExhausted => "reserve-exhausted",
                    };
                    self.record(
                        now,
                        JournalEvent {
                            finding: trigger,
                            detail: Some(detail),
                            severity: Some("high"),
                            ..JournalEvent::new(K::Starved)
                        },
                    );
                }
                DispatchAction::Grouped {
                    incident_id,
                    finding_id,
                } => self.record(
                    now,
                    JournalEvent {
                        finding: Some(finding_id),
                        incident: Some(incident_id.as_u64()),
                        ..JournalEvent::new(K::Grouped)
                    },
                ),
                DispatchAction::Merged { from, into } => self.record(
                    now,
                    JournalEvent {
                        finding: trigger,
                        job: Some(from.as_u64()),
                        related: Some(into.as_u64()),
                        ..JournalEvent::new(K::Merged)
                    },
                ),
            }
        }
    }

    /// Record a loss after the current position. One gap writes one journal row,
    /// however often the same evidence is read.
    fn note_gap(&mut self, now: i64, loss: &Loss<'_>) -> bool {
        let (changed, new) = self.gaps.note(now, self.ingest.as_ref(), loss);
        self.coverage_gap = self.gaps.open();
        if new {
            self.record(
                now,
                JournalEvent {
                    detail: Some(loss.reason.as_str()),
                    ..JournalEvent::new(wire::DispatchEventKind::SourceGap)
                },
            );
        }
        changed
    }

    fn settle_gaps(&mut self, now: i64, caught_up: bool) -> bool {
        let changed = self.gaps.settle(now, caught_up, &mut self.progress);
        self.coverage_gap = self.gaps.open();
        changed
    }

    /// Read the lasting gap mark of an older state as the gaps it stood for.
    ///
    /// The first baseline lost nothing, and an unstable export held the cursor.
    /// Every other journal row was a loss. A mark whose cause is no longer
    /// retained stays an open gap of unknown time and reason.
    fn adopt_old_gap(&mut self) {
        if !self.coverage_gap || !self.gaps.is_empty() {
            return;
        }
        for row in &self.journal {
            if row.kind != wire::DispatchEventKind::SourceGap {
                continue;
            }
            let reason = match row.detail.as_deref() {
                Some("initial-baseline" | "unstable-export") => continue,
                Some("cursor-gap") => GapReason::MissingRows,
                Some("legacy-terminal-coverage") => GapReason::LegacyCoverage,
                _ => GapReason::Unrecorded,
            };
            self.gaps.restore(Some(row.at_unix), reason);
        }
        if self.gaps.is_empty()
            && (self.journal_head > self.journal.len() as u64 || self.progress.fenced())
        {
            self.gaps.restore(None, GapReason::Unrecorded);
        }
        self.coverage_gap = self.gaps.open();
    }

    /// The latest model verdict on the activity of an open question.
    fn judged_for(&self, ticket: &wire::QuestionTicket) -> Option<&Judged> {
        let activity = self
            .progress
            .pending
            .iter()
            .find(|row| {
                row.disposition.is_none()
                    && row.line.finding_id.as_str() == ticket.finding_id
                    && row.line.record_digest.as_deref() == Some(ticket.record_digest.as_str())
            })
            .and_then(|row| Activity::of(&row.line))?;
        self.overrides
            .judged
            .iter()
            .find(|row| row.activity == activity)
    }

    /// Whether an answer to an open question contradicts the latest model
    /// verdict on the same activity.
    fn overrides_verdict(&self, request: &wire::AnswerRequest) -> bool {
        self.judged_for(&request.ticket)
            .is_some_and(|verdict| verdict.overridden_by(request.answer))
    }

    fn journal_page(
        &self,
        after: Option<&wire::DispatchJournalCursor>,
    ) -> wire::DispatchJournalPage {
        let oldest = self
            .journal
            .first()
            .map_or(0, |row| row.sequence.saturating_sub(1));
        let continuous = after.filter(|cursor| {
            cursor.owner_epoch == self.epoch
                && cursor.sequence >= oldest
                && cursor.sequence <= self.journal_head
        });
        let gap = after.is_some() && continuous.is_none();
        let start = continuous.map_or_else(
            || self.journal.len().saturating_sub(wire::MAX_RECENT_DISPATCH),
            |cursor| {
                self.journal
                    .partition_point(|row| row.sequence <= cursor.sequence)
            },
        );
        let rows: Vec<_> = self
            .journal
            .iter()
            .skip(start)
            .take(wire::MAX_RECENT_DISPATCH)
            .cloned()
            .collect();
        let next_sequence = rows.last().map_or(self.journal_head, |row| row.sequence);
        wire::DispatchJournalPage {
            retained_total: self.journal.len() as u32,
            head_sequence: self.journal_head,
            next_sequence,
            gap,
            more: next_sequence < self.journal_head,
            rows,
        }
    }
}

struct Namespace {
    home_path: PathBuf,
    home: File,
    dod: File,
    root: File,
    lock: File,
    dod_name: &'static str,
    admin_uid: Option<u32>,
}
fn private(dir: &File) -> io::Result<()> {
    ensure_owned_directory(dir)?;
    if dir.metadata()?.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(())
}

impl Namespace {
    fn claim(home_path: &Path) -> io::Result<(Self, bool)> {
        let home_path = home_path.canonicalize()?;
        let home = File::from(open_dir_nofollow(&home_path)?);
        ensure_owned_directory(&home)?;
        if mkdir_at(home.as_fd(), Path::new("dod"), 0o700)? {
            home.sync_all()?;
        }
        let (ns, created) = Self::claim_root(home_path, home, "dod", None)?;
        // The mark is written under this lock, so it cannot appear later.
        if harw_fsutil::entry_type_at(ns.root.as_fd(), Path::new(handoff::HANDED_OVER))?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "legacy DoD state was handed over to the installed owner",
            ));
        }
        Ok((ns, created))
    }

    fn claim_installed(sentinel_uid: u32) -> io::Result<(Self, bool)> {
        for path in ["/", "/var", "/var/lib", HOST_PARENT] {
            source::check_directory(Path::new(path), 0)?;
        }
        let home_path = PathBuf::from(HOST_PARENT);
        let home = File::from(open_dir_nofollow(&home_path)?);
        let service = open_dir_at(home.as_fd(), Path::new(HOST_OWNER))?;
        let owner_uid = service.metadata()?.uid();
        if owner_uid == 0 || owner_uid == sentinel_uid {
            return Err(invalid());
        }
        Self::claim_root(home_path, home, HOST_OWNER, Some(0))
    }

    fn claim_root(
        home_path: PathBuf,
        home: File,
        dod_name: &'static str,
        admin_uid: Option<u32>,
    ) -> io::Result<(Self, bool)> {
        let dod = open_dir_at(home.as_fd(), Path::new(dod_name))?;
        if admin_uid.is_some() {
            private(&dod)?;
        } else {
            ensure_owned_directory(&dod)?;
        }
        let created = mkdir_at(dod.as_fd(), Path::new(ROOT), 0o700)?;
        let root = open_dir_at(dod.as_fd(), Path::new(ROOT))?;
        private(&root)?;
        let create = OpenMode {
            read: true,
            ..OpenMode::write_create_new(0o600)
        };
        let lock_path = Path::new(LOCK);
        let lock = if created || admin_uid.is_some() {
            match open_beneath(root.as_fd(), lock_path, create) {
                Err(error)
                    if admin_uid.is_some() && error.kind() == io::ErrorKind::AlreadyExists =>
                {
                    open_beneath(root.as_fd(), lock_path, OpenMode::read_write())?
                }
                result => result?,
            }
        } else {
            open_beneath(root.as_fd(), lock_path, OpenMode::read_write())?
        };
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::WouldBlock, "DoD owner already active")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        let ns = Self {
            home_path,
            home,
            dod,
            root,
            lock,
            dod_name,
            admin_uid,
        };
        ns.confirm()?;
        if created || admin_uid.is_some() {
            ns.lock.sync_all()?;
            ns.root.sync_all()?;
            ns.dod.sync_all()?;
        }
        let uninitialized = if admin_uid.is_some() {
            !ns.sealed()?
                && harw_fsutil::entry_type_at(ns.root.as_fd(), Path::new(STATE))?.is_none()
        } else {
            created
        };
        Ok((ns, uninitialized))
    }

    fn sealed(&self) -> io::Result<bool> {
        match self.lock.metadata()?.len() {
            0 => Ok(false),
            1 => {
                let mut marker = [0];
                self.lock.read_exact_at(&mut marker, 0)?;
                if marker == *b"1" {
                    Ok(true)
                } else {
                    Err(invalid())
                }
            }
            _ => Err(invalid()),
        }
    }

    fn seal_initial_checkpoint(&self) -> io::Result<()> {
        self.confirm()?;
        if !self.sealed()? {
            self.lock.write_all_at(b"1", 0)?;
            self.lock.sync_all()?;
        }
        Ok(())
    }

    fn confirm(&self) -> io::Result<()> {
        if let Some(admin_uid) = self.admin_uid {
            source::check_directory(&self.home_path, admin_uid)?;
            private(&self.dod)?;
        } else {
            ensure_owned_directory(&self.home)?;
            ensure_owned_directory(&self.dod)?;
        }
        private(&self.root)?;
        ensure_private_regular(&self.lock)?;
        let actual = File::from(open_dir_nofollow(&self.home_path)?).metadata()?;
        let expected = self.home.metadata()?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino())
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(self.home.as_fd(), Path::new(self.dod_name), &self.dod)?
            || !same_file_at(self.dod.as_fd(), Path::new(ROOT), &self.root)?
            || !same_file_at(self.root.as_fd(), Path::new(LOCK), &self.lock)?
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn root_path(&self) -> PathBuf {
        self.home_path.join(self.dod_name).join(ROOT)
    }

    fn load(&self, uid: u32, config: DispatchConfig) -> io::Result<(Header, Dispatcher)> {
        let (file, bytes) = self.read_state()?;
        let state = Self::decode(&bytes, uid, config)?;
        self.settle_state(&file)?;
        Ok(state)
    }

    /// The exact checkpoint bytes, not yet verified, with the file they are from.
    fn read_state(&self) -> io::Result<(File, Vec<u8>)> {
        self.confirm()?;
        let file = open_beneath(self.root.as_fd(), Path::new(STATE), OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 || meta.len() > MAX_STATE as u64 {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        (&file).take(MAX_STATE as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STATE {
            return Err(invalid());
        }
        Ok((file, bytes))
    }

    /// Make a decoded checkpoint durable.
    fn settle_state(&self, file: &File) -> io::Result<()> {
        // A previous atomic rename may have returned an uncertain directory sync.
        file.sync_all()?;
        self.root.sync_all()?;
        self.confirm()
    }

    fn decode(bytes: &[u8], uid: u32, config: DispatchConfig) -> io::Result<(Header, Dispatcher)> {
        let split = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(invalid)?;
        if split > MAX_HEADER {
            return Err(invalid());
        }
        let mut header: Header = serde_json::from_slice(&bytes[..split]).map_err(|_| invalid())?;
        let state = &bytes[split + 1..];
        header.validate(uid, state)?;
        header.adopt_old_gap();
        let dispatch = DispatchState::from_json_bounded(state).map_err(|_| invalid())?;
        let dispatch = Dispatcher::restore(config, dispatch).map_err(|_| invalid())?;
        Ok((header, dispatch))
    }

    fn encode(header: &Header, dispatcher: &Dispatcher) -> io::Result<Vec<u8>> {
        let state = dispatcher.snapshot().to_json().map_err(|_| invalid())?;
        if state.len() > MAX_STATE {
            return Err(invalid());
        }
        let mut header = header.clone();
        header.dispatcher_digest = ContentDigest::of(&state).to_string();
        header.validate(header.sentinel_uid, &state)?;
        let mut bytes = serde_json::to_vec(&header).map_err(|_| invalid())?;
        if bytes.len() > MAX_HEADER
            || bytes.len().saturating_add(1).saturating_add(state.len()) > MAX_STATE
        {
            return Err(invalid());
        }
        bytes.push(b'\n');
        bytes.extend_from_slice(&state);
        Ok(bytes)
    }

    fn save(&self, header: &Header, dispatcher: &Dispatcher) -> io::Result<()> {
        self.save_bytes(STATE, &Self::encode(header, dispatcher)?)
    }

    fn save_bytes(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        use harw_fsutil::{AtomicWriteOutcome, write_atomic_at_with_outcome};
        self.confirm()?;
        match write_atomic_at_with_outcome(
            self.root.as_fd(),
            std::ffi::OsStr::new(name),
            bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => {}
            AtomicWriteOutcome::DurabilityUncertain(error) => return Err(error),
        }
        self.confirm()
    }
}

fn project(line: &FindingLine) -> Option<DispatchFinding> {
    let origin = line.dispatch.as_ref()?;
    if line.schema_version != Some(4) || !origin.valid() || !line.has_uuid_v4_id() {
        return None;
    }
    let severity = match line.severity {
        ImpactSeverity::Info => Severity::Info,
        ImpactSeverity::Low => Severity::Low,
        ImpactSeverity::Medium => Severity::Medium,
        ImpactSeverity::High => Severity::High,
        ImpactSeverity::Critical => Severity::Critical,
    };
    let kind = match line.kind? {
        FindingKind::RuleTriggered => harw_dod_dispatch::FindingKind::RuleTriggered,
        FindingKind::Anomaly => harw_dod_dispatch::FindingKind::Anomaly,
    };
    let hardness = match line.hardness? {
        FindingHardness::Observed => Hardness::Observed,
        FindingHardness::Correlated => Hardness::Correlated,
        FindingHardness::Inferred => Hardness::Inferred,
    };
    Some(DispatchFinding {
        finding_id: line.finding_id.as_str().to_owned(),
        rule_id: line.rule_id.clone(),
        severity,
        hardness,
        kind,
        dedup_key: line.dedup_key.clone()?,
        scope_boot: line.scope_boot.clone(),
        cgroup_kid: line.cgroup_kid,
        uid: origin.uid,
        sensor: origin.sensor.clone(),
        occurrences: line.occurrences?,
        observed_at_unix: line.observed_at.unix_timestamp(),
        scope_obfuscated: line.scope_obfuscated,
        record_digest: line.record_digest.clone(),
        loopback: origin.loopback && line.rule_id == harw_dod_dispatch::RULE_EGRESS_FLOW,
        verified_source: true,
        fingerprint: TriageFingerprint {
            port: line
                .evidence_card
                .as_ref()
                .and_then(|card| card.destination)
                .map(|addr| addr.port()),
            ..TriageFingerprint::default()
        },
    })
}

/// End restored jobs as failed, so a new occurrence of their findings is triaged.
///
/// Only a handed-out job can fail. Jobs are therefore handed out here, without
/// running any, until the given ones are reached; the others return to the
/// queue as after a restart. A job behind [`MAX_PARALLEL_LIMIT`] more urgent
/// ones cannot be reached. It is closed as well, but its findings stay known.
fn fail_restored(
    dispatcher: Dispatcher,
    config: DispatchConfig,
    jobs: impl Iterator<Item = TriageJobId>,
    now: i64,
) -> io::Result<Dispatcher> {
    let mut open: std::collections::BTreeSet<_> = jobs.collect();
    if open.is_empty() {
        return Ok(dispatcher);
    }
    let wide = DispatchConfig {
        max_parallel: MAX_PARALLEL_LIMIT,
        ..config
    };
    let mut drained = Dispatcher::restore(wide, dispatcher.snapshot()).map_err(|_| invalid())?;
    while !open.is_empty() {
        let Some(job) = drained.next_triage(now) else {
            break;
        };
        if open.remove(&job.job_id()) {
            drained.complete(&job.job_id(), TriageOutcome::Failed, now);
        }
    }
    let mut dispatcher = Dispatcher::restore(config, drained.snapshot()).map_err(|_| invalid())?;
    for job in open {
        dispatcher.complete_restored(job, now);
    }
    Ok(dispatcher)
}

/// Bind a decoded legacy checkpoint to the installed source.
///
/// Adoption keeps the epoch, receipts, journal, committed positions, and open
/// questions. It refuses a source recorded for another installation, an
/// unstable export, and a cursor or question that the export cannot confirm. An
/// attempt in flight ends as failed and is never run again: no verdict was
/// accepted here, which does not mean that none was written. Only a new
/// occurrence can be triaged. A legacy coverage gap is always recorded.
fn adopt(
    mut header: Header,
    mut dispatcher: Dispatcher,
    source: &DodSystemSource,
    config: DispatchConfig,
) -> io::Result<(Header, Dispatcher)> {
    // Older headers recorded no source; the cursor and questions bind them below.
    if header
        .source
        .as_ref()
        .is_some_and(|recorded| *recorded != source.identity)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "legacy DoD source belongs to another installation",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let capture = source.tail(now)?.unwrap_or_default();
    if capture.unstable {
        return Err(invalid());
    }
    let tail = capture.tail;
    if let Some(cursor) = &header.ingest {
        if !tail
            .lines
            .iter()
            .any(|line| FindingsCursor::of(line).as_ref() == Some(cursor))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "legacy DoD cursor cannot be bound to this installation",
            ));
        }
        for position in tail.lines.iter().filter_map(FindingsCursor::of) {
            header.progress.observe(&position);
            if position == *cursor {
                break;
            }
        }
    }
    if dispatcher
        .pending_questions(now.unix_timestamp())
        .iter()
        .any(|question| {
            !tail.lines.iter().any(|line| {
                line.finding_id.as_str() == question.ticket.finding_id
                    && line.record_digest.as_deref() == Some(question.ticket.record_digest.as_str())
            })
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "legacy DoD questions cannot be bound to this installation",
        ));
    }
    let now_unix = now.unix_timestamp();
    // The new verdict store lacks legacy verdicts, so an attempt kept here
    // would look unanswered to `recover` and could run again.
    let attempts = header.progress.attempts.clone();
    dispatcher = fail_restored(dispatcher, config, attempts.keys().copied(), now_unix)?;
    for (job, attempt) in attempts {
        header.progress.finish(job, &attempt.finding, None);
        header.record(
            now_unix,
            JournalEvent {
                finding: Some(attempt.finding.as_str()),
                job: Some(job.as_u64()),
                detail: Some("legacy-attempt-unresolved"),
                severity: Some("info"),
                ..JournalEvent::new(wire::DispatchEventKind::Notice)
            },
        );
    }
    header.note_gap(
        now_unix,
        &Loss {
            reason: GapReason::LegacyCoverage,
            lines: 0,
            before: None,
            missing: None,
            lost: true,
        },
    );
    header.source = Some(source.identity.clone());
    Ok((header, dispatcher))
}

/// Load the owner state, or create it once, optionally from a legacy home owner.
///
/// Migration only reads the legacy namespace. It refuses a staged answer and
/// whatever [`adopt`] refuses.
fn initialize(
    ns: &Namespace,
    created: bool,
    legacy: Option<&Namespace>,
    source: &DodSystemSource,
    config: DispatchConfig,
) -> io::Result<(Header, Dispatcher)> {
    let uid = source.identity.uid;
    if !created {
        let (header, dispatcher) = ns.load(uid, config)?;
        if header.source.as_ref() != Some(&source.identity) {
            return Err(invalid());
        }
        return Ok((header, dispatcher));
    }
    let (mut header, dispatcher) = if let Some(legacy) = legacy {
        // The effect of a staged answer is undecided, so neither commit nor drop it.
        if owner::has_prepared_answer(legacy)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "legacy DoD answer is still staged",
            ));
        }
        let (header, dispatcher) = legacy.load(uid, config)?;
        adopt(header, dispatcher, source, config)?
    } else {
        (
            Header::fresh(uid),
            Dispatcher::new(config).map_err(|_| invalid())?,
        )
    };
    header.source = Some(source.identity.clone());
    ns.save(&header, &dispatcher)?;
    Ok((header, dispatcher))
}

struct Work {
    job: TriageJob,
    attempt: Attempt,
    context: Option<harw_ops::dod::DodSnapshot>,
    deadline: tokio::time::Instant,
}

struct Finished {
    work: Work,
    result: Result<String, &'static str>,
    retry: bool,
}

struct Live {
    header: Header,
    dispatcher: Dispatcher,
    last_poll: Option<Instant>,
    egress_ready: bool,
    poisoned: bool,
    /// When a complete current capture was last processed.
    followed_unix: Option<i64>,
    /// Why and since when the owner does not follow the source.
    stop: Option<(DispatcherStop, i64)>,
}

impl Live {
    /// Stop until a reload. The first cause and its time stay.
    fn halt(&mut self, reason: DispatcherStop) {
        if !self.poisoned {
            self.stop = Some((reason, OffsetDateTime::now_utc().unix_timestamp()));
        }
        self.poisoned = true;
        self.last_poll = None;
    }

    fn reconcile(&mut self) {
        self.header.progress.link_retained(&self.dispatcher);
        self.header.progress.complete_prefix();
    }

    fn finish(&mut self, job: &TriageJob, reference: Option<VerdictRef>, now: i64, reason: &str) {
        let outcome = if reference.is_some() {
            TriageOutcome::Verdict
        } else {
            TriageOutcome::Failed
        };
        self.dispatcher.complete(&job.job_id(), outcome, now);
        self.header.progress.finish(
            job.job_id(),
            &FindingId::from_str(job.finding_id()),
            reference,
        );
        self.header.record(
            now,
            JournalEvent {
                finding: Some(job.finding_id()),
                job: Some(job.job_id().as_u64()),
                detail: Some(reason),
                severity: Some("info"),
                ..JournalEvent::new(wire::DispatchEventKind::Notice)
            },
        );
    }
}

/// Public status when the installed Sentinel egress policy cannot be established.
pub const EGRESS_UNAVAILABLE: &str = "notify only: trusted Sentinel triage egress unavailable";

/// Whether the installed, root-trusted Sentinel active profile permits triage egress.
#[must_use]
pub fn triage_egress_ready() -> bool {
    harw_dod_client::read_system_config(None).is_ok_and(|report| report.allows_triage_egress())
}

/// Production triage availability for one installed owner lease.
pub enum DodRoute {
    /// Deterministic notices, with the reason exposed to read-only clients.
    Notify(&'static str),
    /// One explicitly configured and usable model route.
    Triage(DodTriageSpawner),
}

impl DodRoute {
    fn is_advisory(&self) -> bool {
        matches!(self, Self::Triage(spawner) if spawner.is_advisory())
    }

    fn admitted(&self) -> bool {
        matches!(self, Self::Triage(spawner) if spawner.admitted())
    }
}

/// The sole unprivileged gateway writer for the fixed observation host.
pub struct DodWatch {
    ns: Namespace,
    _legacy: Option<Namespace>,
    uid: u32,
    source: Option<DodSystemSource>,
    config: DispatchConfig,
    route: DodRoute,
    metrics: Option<Arc<DispatchMetrics>>,
    live: Mutex<Live>,
    /// Never locked together with `live`.
    history: Mutex<history::History>,
}

impl std::fmt::Debug for DodWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DodWatch").finish_non_exhaustive()
    }
}

impl DodWatch {
    /// Claim the provisioned host root and bind it to the protected local source.
    pub fn open(
        home: &Path,
        route: DodRoute,
        max_parallel: u8,
        metrics: Arc<DispatchMetrics>,
    ) -> io::Result<Self> {
        Self::open_inner(Some(home), route, max_parallel, Some(metrics), None)
    }

    fn open_inner(
        home: Option<&Path>,
        route: DodRoute,
        max_parallel: u8,
        metrics: Option<Arc<DispatchMetrics>>,
        decisions: Option<&owner::DecisionLog>,
    ) -> io::Result<Self> {
        let source = DodSystemSource::open()?;
        let uid = source.identity.uid;
        let legacy = if let Some(home) = home {
            match fs::symlink_metadata(home.join("dod").join(ROOT)) {
                Ok(metadata) if metadata.is_dir() => Some(Namespace::claim(home)?.0),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                _ => return Err(invalid()),
            }
        } else {
            None
        };
        let (ns, created) = Namespace::claim_installed(uid)?;
        let owner_uid = ns.dod.metadata()?.uid();
        if legacy
            .as_ref()
            .is_some_and(|ns| ns.dod.metadata().map_or(true, |m| m.uid() != owner_uid))
        {
            return Err(invalid());
        }
        let config = DispatchConfig {
            max_parallel: if route.is_advisory() {
                1
            } else {
                usize::from(max_parallel)
            },
            ..config()
        };
        let (mut header, mut dispatcher) =
            initialize(&ns, created, legacy.as_ref(), &source, config)?;
        if let Some(decisions) = decisions {
            owner::recover_answer(&ns, &mut header, &mut dispatcher, config, decisions)?;
        } else if owner::has_prepared_answer(&ns)? {
            return Err(invalid());
        }
        ns.seal_initial_checkpoint()?;
        let egress_ready = route.admitted();
        let owner = Self {
            ns,
            _legacy: legacy,
            uid,
            source: Some(source),
            config,
            route,
            metrics,
            live: Mutex::new(Live {
                header,
                dispatcher,
                last_poll: None,
                egress_ready,
                poisoned: false,
                followed_unix: None,
                stop: None,
            }),
            history: Mutex::new(history::History::new()),
        };
        owner.recover()?;
        if let Some(source) = &owner.source {
            let now = OffsetDateTime::now_utc();
            if let (Ok(tail), Ok(health)) = (source.tail(now), source.health(now)) {
                let current = tail.is_some() && health.is_some();
                owner.ingest_capture(tail.unwrap_or_default(), now.unix_timestamp(), current)?;
            }
        }
        Ok(owner)
    }

    #[cfg(test)]
    fn open_claimed(ns: Namespace, created: bool, uid: u32, _home_uid: u32) -> io::Result<Self> {
        let config = config();
        let (header, dispatcher) = if created {
            let header = Header::fresh(uid);
            let dispatcher = Dispatcher::new(config).map_err(|_| invalid())?;
            ns.save(&header, &dispatcher)?;
            (header, dispatcher)
        } else {
            ns.load(uid, config)?
        };
        Ok(Self {
            ns,
            _legacy: None,
            uid,
            source: None,
            config,
            route: DodRoute::Notify("test"),
            metrics: None,
            live: Mutex::new(Live {
                header,
                dispatcher,
                last_poll: None,
                egress_ready: true,
                poisoned: false,
                followed_unix: None,
                stop: None,
            }),
            history: Mutex::new(history::History::new()),
        })
    }

    /// The descriptor-pinned export shared by the read-only operator ports.
    #[must_use]
    pub fn system_source(&self) -> Option<&DodSystemSource> {
        self.source.as_ref()
    }

    /// Verified verdicts written by this host owner.
    #[must_use]
    pub fn verdict_store(&self) -> VerdictStore {
        VerdictStore::new(&self.ns.root_path())
    }

    /// Read-only handle to the fixed installed owner's verdict history.
    #[must_use]
    pub fn system_verdict_store() -> VerdictStore {
        VerdictStore::new(&Path::new(HOST_PARENT).join(HOST_OWNER).join(ROOT))
    }

    /// Verify that the owner completed a recent trusted source poll.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.live.lock().is_ok_and(|live| Self::current(&live))
    }

    /// What the dispatcher does now, apart from the newest recorded gap.
    #[must_use]
    pub fn follow(&self) -> DispatcherFollow {
        let Ok(live) = self.live.lock() else {
            return DispatcherFollow {
                state: DispatcherState::Stopped {
                    reason: DispatcherStop::StateNotDurable,
                    since_unix: None,
                },
                gap: None,
                gaps_total: 0,
                skipped_lines_total: 0,
            };
        };
        let state = match live.stop {
            // A refused source is not why a poisoned owner stopped.
            Some((reason, since)) if !live.poisoned || reason != DispatcherStop::SourceRefused => {
                DispatcherState::Stopped {
                    reason,
                    since_unix: Some(since),
                }
            }
            _ if live.poisoned => DispatcherState::Stopped {
                reason: DispatcherStop::StateNotDurable,
                since_unix: live.followed_unix,
            },
            _ if Self::current(&live) => DispatcherState::Following,
            _ => DispatcherState::WaitingForSource {
                since_unix: live.followed_unix,
            },
        };
        let gaps = &live.header.gaps;
        DispatcherFollow {
            state,
            gap: gaps.latest().cloned(),
            gaps_total: gaps.recorded(),
            skipped_lines_total: gaps.skipped_lines(),
        }
    }

    fn poll(&self) -> io::Result<Vec<Work>> {
        {
            // An answer committed just before a stop is still uncounted.
            let mut live = self.live.lock().map_err(|_| invalid())?;
            if !live.poisoned {
                self.count_overrides(&mut live)?;
            }
        }
        let source = self.source.as_ref().ok_or_else(invalid)?;
        let now = OffsetDateTime::now_utc();
        let read = source
            .health(now)
            .and_then(|health| Ok((health, source.tail(now)?)));
        let (health, capture) = match read {
            Ok(read) => read,
            Err(error) => {
                let mut live = self.live.lock().map_err(|_| invalid())?;
                if !live.poisoned && live.stop.is_none() {
                    live.stop = Some((DispatcherStop::SourceRefused, now.unix_timestamp()));
                }
                return Err(error);
            }
        };
        let fresh = capture.as_ref().is_some_and(|capture| !capture.unstable) && health.is_some();
        let capture = capture.unwrap_or_default();
        let snapshot = fresh.then(|| source.snapshot(capture.tail.clone(), health, now));
        let egress_ready = self.route.admitted();
        {
            let mut live = self.live.lock().map_err(|_| invalid())?;
            live.egress_ready = egress_ready;
            if !live.poisoned {
                live.stop = None;
            }
        }
        self.ingest_capture(capture, now.unix_timestamp(), fresh)?;
        match snapshot {
            Some(snapshot) => self.prepare(snapshot, now.unix_timestamp()),
            None => Ok(Vec::new()),
        }
    }

    /// Process a capture. An unstable one says nothing about its rows, so the
    /// cursor is held and the next poll reads them again. This loses nothing.
    fn ingest_capture(
        &self,
        capture: VerifiedExportTail,
        now: i64,
        current: bool,
    ) -> io::Result<()> {
        if !capture.unstable {
            return self.ingest_with_source(capture, now, current);
        }
        let mut live = self.live.lock().map_err(|_| invalid())?;
        live.last_poll = None;
        if live.poisoned {
            return Err(invalid());
        }
        self.ns.confirm()
    }

    #[cfg(test)]
    fn ingest(&self, tail: FindingsTail, now: i64) -> io::Result<()> {
        let capture = VerifiedExportTail {
            tail,
            ..Default::default()
        };
        self.ingest_with_source(capture, now, true)
    }

    fn ingest_with_source(
        &self,
        capture: VerifiedExportTail,
        now: i64,
        current: bool,
    ) -> io::Result<()> {
        let mut live = self.live.lock().map_err(|_| invalid())?;
        if live.poisoned {
            return Err(invalid());
        }
        self.ns.confirm()?;
        let before = live.dispatcher.counters().breaker_trips;
        let mut changed = false;
        let mut caught_up = false;
        if !live.header.initialized {
            // Baseline previously retained history. It was never due for triage,
            // so its absence is not a gap.
            for position in capture.tail.lines.iter().filter_map(FindingsCursor::of) {
                if live.header.progress.observe(&position) {
                    live.header.ingest = Some(position);
                }
            }
            live.header.initialized = true;
            changed = true;
        } else if current || !capture.tail.lines.is_empty() {
            (changed, caught_up) = self.ingest_page(&mut live, capture, now, current);
        }
        let expired = live.dispatcher.expire_questions(now);
        if !expired.is_empty() {
            live.header.record_actions(now, None, &expired);
            changed = true;
        }
        if changed {
            live.reconcile();
        }
        changed |= live.header.settle_gaps(now, caught_up);
        if changed {
            self.persist(&mut live)?;
            if let Some(metrics) = &self.metrics {
                let episodes = live
                    .dispatcher
                    .counters()
                    .breaker_trips
                    .saturating_sub(before);
                for _ in 0..episodes {
                    metrics.breaker_trip(BreakerPartitionKind::Combined);
                }
            }
        }
        live.last_poll = current.then(Instant::now);
        if current {
            live.followed_unix = Some(now);
        }
        Ok(())
    }

    /// Admit the next rows after the cursor in one walk over the capture.
    /// Returns whether the state changed and whether the walk reached the end.
    ///
    /// A line that cannot be read is counted in the gap between the rows around
    /// it. The cursor before it identifies this gap, so nothing about the line
    /// itself is kept and the next poll finds the same gap again.
    fn ingest_page(
        &self,
        live: &mut Live,
        capture: VerifiedExportTail,
        now: i64,
        current: bool,
    ) -> (bool, bool) {
        let VerifiedExportTail {
            tail,
            unsealed,
            damaged,
            ..
        } = capture;
        let room = MAX_PENDING.saturating_sub(live.header.progress.pending.len());
        if room == 0 {
            return (false, false);
        }
        let limit = room.min(64);
        let cut = tail.truncated && !unsealed && damaged.is_empty();
        let total = tail.lines.len();
        let since = harw_dod_client::lines_after(tail, live.header.ingest.as_ref());
        // The rows after the cursor are always the end of the capture.
        let start = total.saturating_sub(since.lines.len());
        let regressed = live
            .header
            .ingest
            .as_ref()
            .zip(since.cursor.as_ref())
            .is_some_and(|(old, head)| old.instance == head.instance && head.seq < old.seq);
        let mut changed = false;
        if since.gap || regressed || (live.header.ingest.is_none() && cut) {
            changed = live.header.note_gap(
                now,
                &Loss {
                    reason: GapReason::MissingRows,
                    lines: 0,
                    before: None,
                    missing: None,
                    lost: true,
                },
            );
        }
        let mut damage = damaged.into_iter().filter(|at| *at >= start).peekable();
        let mut skipped = 0_u64;
        let mut taken = 0_usize;
        for (index, line) in (start..).zip(since.lines) {
            while damage.next_if(|at| *at <= index).is_some() {
                skipped = skipped.saturating_add(1);
            }
            let Some(position) = FindingsCursor::of(&line) else {
                skipped = skipped.saturating_add(1);
                continue;
            };
            if live.header.progress.seen(&position)
                || live
                    .header
                    .progress
                    .retired_instance(&position, live.header.ingest.as_ref())
            {
                if since.gap {
                    // The whole tail came back. What lies before a processed
                    // row was handled together with that row.
                    skipped = 0;
                }
                continue;
            }
            if taken == limit {
                return (changed, false);
            }
            if !live.header.progress.observe(&position) {
                continue;
            }
            taken += 1;
            // Preserve a durable position even for notice-only and policy drops.
            let duplicate_id = live
                .header
                .progress
                .pending
                .iter()
                .any(|row| row.disposition.is_none() && row.line.finding_id == line.finding_id);
            let routed = current
                && live.egress_ready
                && (matches!(self.route, DodRoute::Triage(_)) || self.source.is_none())
                && !duplicate_id;
            let id = line.finding_id.clone();
            if duplicate_id {
                // The new occurrence must not attach to another record's pending job.
                live.header.record(
                    now,
                    JournalEvent {
                        finding: Some(id.as_str()),
                        detail: Some("reused-finding-id"),
                        ..JournalEvent::new(wire::DispatchEventKind::Dropped)
                    },
                );
            }
            let finding = routed.then(|| project(&line)).flatten();
            let severity = line.severity.to_string();
            let rule = harw_dod_dispatch::RouteTable::new()
                .canonical_rule_id(&line.rule_id)
                .unwrap_or(harw_dod_dispatch::UNKNOWN_RULE);
            let unattributed = line.dispatch.is_none();
            let missing = live
                .header
                .ingest
                .as_ref()
                .filter(|old| old.instance == position.instance)
                .and_then(|old| position.seq.checked_sub(old.seq)?.checked_sub(1));
            let gap_before = match &live.header.ingest {
                Some(old) if old.instance == position.instance => missing != Some(0),
                _ => position.seq != 1,
            };
            if gap_before || skipped != 0 {
                live.header.note_gap(
                    now,
                    &Loss {
                        reason: if skipped == 0 {
                            GapReason::MissingRows
                        } else {
                            GapReason::UnreadableLine
                        },
                        lines: skipped,
                        before: Some(&position),
                        missing,
                        lost: gap_before,
                    },
                );
            } else {
                live.header
                    .gaps
                    .reach(live.header.ingest.as_ref(), &position, missing);
            }
            skipped = 0;
            live.header
                .progress
                .enqueue(position.clone(), line, gap_before);
            if let Some(finding) = finding {
                let actions = live.dispatcher.offer(finding, now);
                live.header.record_actions(now, Some(id.as_str()), &actions);
            } else {
                if unattributed {
                    live.header.skipped_unattributed =
                        live.header.skipped_unattributed.saturating_add(1);
                    live.header.record(
                        now,
                        JournalEvent {
                            finding: Some(id.as_str()),
                            ..JournalEvent::new(wire::DispatchEventKind::Unattributed)
                        },
                    );
                }
                live.header.record(
                    now,
                    JournalEvent {
                        finding: Some(id.as_str()),
                        detail: Some(rule),
                        severity: Some(&severity),
                        ..JournalEvent::new(wire::DispatchEventKind::Notice)
                    },
                );
                if let Some(row) = live.header.progress.pending.back_mut() {
                    row.disposition = Some(if duplicate_id {
                        Disposition::Dropped
                    } else {
                        Disposition::Notice
                    });
                }
            }
            live.header.ingest = Some(position);
            changed = true;
        }
        skipped = skipped.saturating_add(damage.count() as u64);
        if skipped != 0 {
            changed |= live.header.note_gap(
                now,
                &Loss {
                    reason: GapReason::UnreadableLine,
                    lines: skipped,
                    before: None,
                    missing: None,
                    lost: false,
                },
            );
        }
        (changed, true)
    }

    fn persist(&self, live: &mut Live) -> io::Result<()> {
        if let Err(error) = self.ns.save(&live.header, &live.dispatcher) {
            live.halt(DispatcherStop::StateNotDurable);
            return Err(error);
        }
        if let Some(metrics) = &self.metrics {
            metrics.set_untriaged_backlog(live.dispatcher.queue_len());
        }
        Ok(())
    }

    /// Count committed overrides in `human_overrides_total`.
    ///
    /// The decision and its uncounted mark share one transaction. The cleared
    /// mark is durable before the counter moves, so neither a failed save nor
    /// a restart counts a decision twice.
    fn count_overrides(&self, live: &mut Live) -> io::Result<()> {
        let Some(metrics) = &self.metrics else {
            return Ok(());
        };
        let uncounted = std::mem::take(&mut live.header.overrides.uncounted);
        if uncounted == 0 {
            return Ok(());
        }
        self.persist(live)?;
        metrics.human_overrides(uncounted);
        Ok(())
    }

    /// Keep an accepted verdict for the activities of its job that can open a
    /// question again. Call before the job's rows become terminal.
    fn remember_verdict(
        &self,
        live: &mut Live,
        job: TriageJobId,
        finding: &FindingId,
        reference: VerdictRef,
    ) {
        let activities: Vec<Activity> = live
            .header
            .progress
            .pending
            .iter()
            .filter(|row| {
                row.job == Some(job)
                    && row.disposition.is_none()
                    && row.line.rule_id == harw_dod_dispatch::RULE_EGRESS_FLOW
                    && row
                        .line
                        .dispatch
                        .as_ref()
                        .is_some_and(|origin| origin.loopback)
            })
            .filter_map(|row| Activity::of(&row.line))
            .collect();
        if activities.is_empty() {
            return;
        }
        let record = self
            .verdict_store()
            .latest_for(finding)
            .ok()
            .flatten()
            .filter(|record| record.reference() == reference);
        for activity in activities {
            match &record {
                Some(record) => live.header.overrides.remember(Judged {
                    activity,
                    classification: record.classification(),
                    severity: record.severity(),
                }),
                // The latest verdict is unknown; an older one no longer applies.
                None => live
                    .header
                    .overrides
                    .judged
                    .retain(|row| row.activity != activity),
            }
        }
    }

    /// Journal rows that are on disk. The rows of a poisoned owner may not be,
    /// and after a reload their numbers name other rows.
    fn committed_journal(&self) -> Option<history::Journal> {
        let live = self.live.lock().ok()?;
        (!live.poisoned).then(|| history::Journal {
            epoch: live.header.epoch.clone(),
            rows: live.header.journal.clone(),
        })
    }

    /// Bring the readable history up to date, also while the dispatcher is
    /// stopped. A failure stays in the history. Only the worker may call this.
    fn record_history(&self) {
        let Some(source) = &self.source else {
            return;
        };
        // Copied before the export is read, which then covers what it names.
        let journal = self.committed_journal();
        history::follow(
            &self.history,
            &self.ns,
            source,
            journal,
            OffsetDateTime::now_utc(),
        );
    }

    fn history_page(
        &self,
        request: &wire::HistoryRequest,
        include_origin: bool,
    ) -> Option<(wire::HistoryPage, Vec<wire::HistoryCursor>)> {
        history::page(&self.history, request, include_origin)
    }

    /// Drive source polling and bounded model runs until explicit cancellation.
    /// The caller must await this future before releasing the host lease or
    /// flushing its telemetry. Blocking commits are always joined.
    pub async fn run(self: Arc<Self>, cancel: CancelToken) {
        let mut active = tokio::task::JoinSet::new();
        let mut delay = Duration::ZERO;
        let mut next = Box::pin(tokio::time::sleep(delay));
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                Some(joined) = active.join_next(), if !active.is_empty() => {
                    let outcome = match joined {
                        Ok(outcome) => {
                            let owner = Arc::clone(&self);
                            tokio::task::spawn_blocking(move || owner.complete(outcome)).await.ok().and_then(Result::ok)
                        }
                        Err(_) => None,
                    };
                    match outcome {
                        Some(Some(work)) if !cancel.is_cancelled() => self.spawn_work(&mut active, work, &cancel),
                        Some(_) => {},
                        None => {
                            self.invalidate();
                            active.abort_all();
                            while active.join_next().await.is_some() {}
                        }
                    }
                    next.as_mut().reset(tokio::time::Instant::now());
                }
                () = &mut next => {
                    let owner = Arc::clone(&self);
                    let result = tokio::task::spawn_blocking(move || {
                        if owner.needs_recovery() { owner.reload()?; }
                        owner.poll()
                    }).await;
                    match result {
                        Ok(Ok(work)) => {
                            for job in work {
                                if cancel.is_cancelled() { break; }
                                self.spawn_work(&mut active, job, &cancel);
                            }
                            delay = POLL;
                        }
                        _ => {
                            self.mark_source_unavailable();
                            delay = delay.max(POLL).saturating_mul(2).min(Duration::from_secs(60));
                            if self.needs_recovery() {
                                active.abort_all();
                                while active.join_next().await.is_some() {}
                            }
                        }
                    }
                    // Also after a failure, and never ahead of the jobs above.
                    if !cancel.is_cancelled() {
                        let owner = Arc::clone(&self);
                        let _ = tokio::task::spawn_blocking(move || owner.record_history()).await;
                    }
                    next.as_mut().reset(tokio::time::Instant::now() + delay);
                }
            }
        }
        active.abort_all();
        while active.join_next().await.is_some() {}
        self.mark_source_unavailable();
    }

    fn prepare(&self, snapshot: harw_ops::dod::DodSnapshot, now: i64) -> io::Result<Vec<Work>> {
        let mut live = self.live.lock().map_err(|_| invalid())?;
        if !Self::current(&live) {
            return Ok(Vec::new());
        }
        let mut work = Vec::new();
        let mut changed = false;
        while let Some(job) = live.dispatcher.next_triage(now) {
            changed = true;
            if let Some(item) = self.begin(&mut live, job.clone(), &snapshot, now) {
                work.push(item);
            } else {
                live.finish(&job, None, now, "route-or-evidence-unavailable");
            }
        }
        if changed {
            self.persist(&mut live)?;
        }
        Ok(work)
    }

    fn begin(
        &self,
        live: &mut Live,
        job: TriageJob,
        snapshot: &harw_ops::dod::DodSnapshot,
        now: i64,
    ) -> Option<Work> {
        if !live.egress_ready || !matches!(self.route, DodRoute::Triage(_)) {
            return None;
        }
        let line = live.header.progress.representative(&job)?;
        let finding = line.finding_id.clone();
        let digest = line.record_digest.as_deref()?.parse().ok()?;
        let previous = live.header.progress.attempts.get(&job.job_id());
        let advisory = self.route.is_advisory();
        if advisory
            && (previous.is_some() || !advisory::retained(snapshot.findings.as_ref()?, &job))
        {
            return None;
        }
        let budget = if advisory {
            advisory::BUDGET
        } else {
            RUN_BUDGET
        };
        let context = (!advisory).then(|| {
            let mut context = snapshot.clone();
            if let Some(findings) = &mut context.findings {
                findings
                    .lines
                    .retain(|candidate| candidate.finding_id != line.finding_id);
                findings.lines.push(line.clone());
            }
            context
        });
        let count = previous.map_or(1, |attempt| attempt.count.saturating_add(1));
        let until_unix = previous.map_or_else(
            || now.saturating_add(budget.as_secs() as i64),
            |row| row.until_unix,
        );
        if count > 2
            || now >= until_unix
            || previous.is_some_and(|row| row.finding != finding || row.digest != digest)
        {
            return None;
        }
        let attempt = Attempt {
            id: ContentDigest::of(FindingId::new().as_str().as_bytes()),
            finding,
            digest,
            count,
            until_unix,
        };
        live.header
            .progress
            .attempts
            .insert(job.job_id(), attempt.clone());
        live.header.record(
            now,
            JournalEvent {
                finding: Some(attempt.finding.as_str()),
                job: Some(job.job_id().as_u64()),
                detail: Some("triage-running"),
                severity: Some("info"),
                ..JournalEvent::new(wire::DispatchEventKind::Notice)
            },
        );
        let remaining =
            Duration::from_secs(u64::try_from(until_unix.saturating_sub(now)).ok()?).min(budget);
        Some(Work {
            job,
            attempt,
            context,
            deadline: tokio::time::Instant::now() + remaining,
        })
    }

    fn spawn_work(
        self: &Arc<Self>,
        active: &mut tokio::task::JoinSet<Finished>,
        work: Work,
        cancel: &CancelToken,
    ) {
        let owner = Arc::clone(self);
        let cancel = cancel.child();
        active.spawn(async move { owner.execute(work, cancel).await });
    }

    async fn execute(&self, work: Work, cancel: CancelToken) -> Finished {
        let request = async {
            let DodRoute::Triage(spawner) = &self.route else {
                return Err("triage route unavailable");
            };
            spawner
                .run(&work.job, work.context.clone(), cancel.clone())
                .await
        };
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err("triage cancelled"),
            answer = tokio::time::timeout_at(work.deadline, request) => match answer {
                Ok(reply) => reply,
                Err(_) => {
                    cancel.cancel(CancelReason::Budget);
                    Err("triage deadline exhausted")
                }
            },
        };
        let retry = result.is_err()
            && !self.route.is_advisory()
            && result.as_ref().err() != Some(&EGRESS_UNAVAILABLE)
            && !cancel.is_cancelled()
            && work.attempt.count < 2;
        Finished {
            work,
            result,
            retry,
        }
    }

    fn complete(&self, outcome: Finished) -> io::Result<Option<Work>> {
        let Finished {
            mut work,
            result,
            retry,
        } = outcome;
        // The owner runs completion on a blocking worker. Read the bounded
        // export before taking the owner lock, never while awaiting a model.
        let advisory = self.route.is_advisory();
        let retained = !advisory
            || result.is_err()
            || self
                .source
                .as_ref()
                .is_none_or(|source| advisory::current(source, &work.job));
        let mut live = self.live.lock().map_err(|_| invalid())?;
        self.ns.confirm()?;
        if live.poisoned
            || live
                .header
                .progress
                .attempts
                .get(&work.job.job_id())
                .is_none_or(|row| row.id != work.attempt.id)
        {
            return Err(invalid());
        }
        if !advisory
            && retry
            && live.egress_ready
            && Self::current(&live)
            && tokio::time::Instant::now() < work.deadline
        {
            let existing = live
                .header
                .progress
                .attempts
                .get_mut(&work.job.job_id())
                .ok_or_else(invalid)?;
            existing.id = ContentDigest::of(FindingId::new().as_str().as_bytes());
            existing.count = 2;
            work.attempt = existing.clone();
            self.persist(&mut live)?;
            return Ok(Some(work));
        }
        let (reference, reason) = match (&self.route, result, &self.metrics) {
            (DodRoute::Triage(spawner), Ok(_), _)
                if advisory && (!live.egress_ready || !spawner.admitted()) =>
            {
                live.egress_ready = false;
                (None, "advisory-admission-withdrawn")
            }
            (_, Ok(raw), _)
                if advisory
                    && (!retained
                        || !Self::current(&live)
                        || tokio::time::Instant::now() >= work.deadline
                        || !advisory::classification_only(&raw)) =>
            {
                (None, "advisory-invalid-or-stale")
            }
            (DodRoute::Triage(spawner), Ok(raw), Some(metrics)) => {
                let sink = ObservedVerdictSink::new(self.verdict_store(), Arc::clone(metrics))
                    .with_attempt(work.attempt.id);
                let binding = VerdictBinding {
                    finding_id: work.attempt.finding,
                    record_digest: work.attempt.digest,
                };
                match accept_security_verdict(
                    &raw,
                    &binding,
                    Some(spawner.model_label()),
                    &harw_types::SystemClock,
                    &sink,
                ) {
                    Ok(accepted) => {
                        let reference = accepted.verdict_ref();
                        self.remember_verdict(
                            &mut live,
                            work.job.job_id(),
                            accepted.finding_id(),
                            reference,
                        );
                        (Some(reference), "triage-verdict")
                    }
                    Err(VerdictAcceptError::Store(error)) => return Err(io::Error::other(error)),
                    Err(VerdictAcceptError::Unbound) => (None, "triage-unbound"),
                    Err(VerdictAcceptError::Invalid(_)) => (None, "triage-invalid"),
                }
            }
            (_, Err(EGRESS_UNAVAILABLE), _) => {
                live.egress_ready = false;
                (None, "triage-egress-unavailable")
            }
            _ => (None, "triage-failed"),
        };
        live.finish(
            &work.job,
            reference,
            OffsetDateTime::now_utc().unix_timestamp(),
            reason,
        );
        self.persist(&mut live)?;
        Ok(None)
    }

    fn recover(&self) -> io::Result<()> {
        let mut live = self.live.lock().map_err(|_| invalid())?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let store = self.verdict_store();
        let attempts = live.header.progress.attempts.clone();
        for (job, attempt) in attempts {
            if let Some(reference) = store
                .for_attempt(attempt.id, &attempt.finding, attempt.digest)
                .map_err(io::Error::other)?
            {
                live.dispatcher.complete_restored(job, now);
                self.remember_verdict(&mut live, job, &attempt.finding, reference);
                live.header
                    .progress
                    .finish(job, &attempt.finding, Some(reference));
                live.header.record(
                    now,
                    JournalEvent {
                        finding: Some(attempt.finding.as_str()),
                        job: Some(job.as_u64()),
                        detail: Some("triage-verdict-recovered"),
                        severity: Some("info"),
                        ..JournalEvent::new(wire::DispatchEventKind::Notice)
                    },
                );
            } else if live
                .dispatcher
                .job_for_member(attempt.finding.as_str(), &attempt.digest.to_string())
                != Some(job)
            {
                live.header.progress.finish(job, &attempt.finding, None);
                live.header.record(
                    now,
                    JournalEvent {
                        finding: Some(attempt.finding.as_str()),
                        job: Some(job.as_u64()),
                        detail: Some("restore-eviction"),
                        ..JournalEvent::new(wire::DispatchEventKind::Dropped)
                    },
                );
            }
        }
        live.reconcile();
        self.persist(&mut live)
    }

    fn needs_recovery(&self) -> bool {
        self.live.lock().map_or(true, |live| live.poisoned)
    }

    fn reload(&self) -> io::Result<()> {
        {
            let mut live = self.live.lock().map_err(|_| invalid())?;
            // Only the private owner service can reconcile a staged answer.
            if owner::has_prepared_answer(&self.ns)? {
                return Err(invalid());
            }
            let (header, dispatcher) = self.ns.load(self.uid, self.config)?;
            if header.source.as_ref() != self.source.as_ref().map(|source| &source.identity) {
                return Err(invalid());
            }
            live.header = header;
            live.dispatcher = dispatcher;
            live.last_poll = None;
        }
        self.recover()?;
        let mut live = self.live.lock().map_err(|_| invalid())?;
        live.poisoned = false;
        live.stop = None;
        Ok(())
    }

    fn invalidate(&self) {
        if let Ok(mut live) = self.live.lock() {
            live.halt(DispatcherStop::RunUnsettled);
        }
    }

    fn mark_source_unavailable(&self) {
        if let Ok(mut live) = self.live.lock() {
            if live.last_poll.take().is_some() {
                tracing::warn!("DoD watch source or durable storage unavailable");
            }
        }
    }

    fn current(live: &Live) -> bool {
        !live.poisoned && live.last_poll.is_some_and(|last| last.elapsed() <= FRESH)
    }

    pub fn inbox(&self, now: i64) -> Result<wire::InboxPage, PortError> {
        self.inbox_after(now, None)
    }

    pub fn inbox_after(
        &self,
        now: i64,
        after: Option<&wire::DispatchJournalCursor>,
    ) -> Result<wire::InboxPage, PortError> {
        self.inbox_query(
            now,
            &wire::SnapshotRequest {
                include_inbox: true,
                journal_after: after.cloned(),
                ..wire::SnapshotRequest::default()
            },
            false,
            None,
            true,
        )
    }

    /// Read bounded question pages and optionally an exact retained actor receipt.
    /// The caller's verified capture can withhold current-source presentation.
    pub fn inbox_query(
        &self,
        now: i64,
        query: &wire::SnapshotRequest,
        question_paging: bool,
        actor: Option<&str>,
        verified_current_capture: bool,
    ) -> Result<wire::InboxPage, PortError> {
        query.validate()?;
        let capture = self
            .source
            .as_ref()
            .filter(|_| verified_current_capture)
            .and_then(|source| {
                let sampled = OffsetDateTime::now_utc();
                source.health(sampled).ok().flatten()?;
                source
                    .tail(sampled)
                    .ok()
                    .flatten()
                    .filter(|capture| !capture.unstable)
            });
        self.inbox_at_capture(
            now,
            query,
            question_paging,
            actor,
            verified_current_capture,
            capture.as_ref().map(|capture| &capture.tail),
        )
    }

    fn inbox_at_capture(
        &self,
        now: i64,
        query: &wire::SnapshotRequest,
        question_paging: bool,
        actor: Option<&str>,
        verified_current_capture: bool,
        capture: Option<&FindingsTail>,
    ) -> Result<wire::InboxPage, PortError> {
        query.validate()?;
        self.ns.confirm().map_err(|_| unavailable())?;
        let live = self.live.lock().map_err(|_| unavailable())?;
        if live.poisoned {
            return Err(unavailable());
        }
        let source_current = verified_current_capture && Self::current(&live);
        let mut pending = live.dispatcher.pending_questions(now);
        pending.sort_by_key(|row| row.ticket.revision);
        let pending_total = pending.len() as u32;
        let active_epoch = &live.header.epoch;
        let after = query.question_after.as_ref().filter(|_| question_paging);
        let valid_after = after.filter(|cursor| {
            cursor.owner_epoch == *active_epoch
                && cursor.revision <= live.dispatcher.counters().asked_user
        });
        let offset = valid_after.map_or(0, |cursor| {
            pending.partition_point(|row| row.ticket.revision <= cursor.revision)
        });
        let questions = if source_current {
            pending
                .into_iter()
                .skip(offset)
                .take(wire::MAX_QUESTIONS)
                .map(|row| wire::QuestionRow {
                    ticket: wire::QuestionTicket {
                        owner_epoch: active_epoch.clone(),
                        finding_id: row.ticket.finding_id,
                        record_digest: row.ticket.record_digest,
                        revision: row.ticket.revision,
                    },
                    severity: row.severity.as_str().into(),
                    sensor: row.sensor,
                    uid: row.uid,
                    cgroup_kid: row.cgroup_kid,
                    asked_unix: row.asked_at_unix,
                    expires_unix: row.expires_at_unix,
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let question_next =
            if question_paging && offset.saturating_add(questions.len()) < pending_total as usize {
                questions.last().map(|question| wire::DodQuestionCursor {
                    owner_epoch: active_epoch.clone(),
                    revision: question.ticket.revision,
                })
            } else {
                None
            };
        let visible = |row: &&Receipt| actor.is_some_and(|actor| actor == row.actor);
        let receipt =
            actor
                .zip(query.receipt_request_id.as_deref())
                .and_then(|(actor, request_id)| {
                    live.header
                        .receipts
                        .iter()
                        .find(|row| {
                            actor == row.actor && row.result.request.request_id == request_id
                        })
                        .map(|row| row.result.clone())
                });
        let journal = live.header.journal_page(query.journal_after.as_ref());
        let question_gap = after.is_some() && valid_after.is_none();
        // A fresh poll can still have an ingestion backlog. Compare the
        // complete capture against the durable frontier under the same lock
        // as the dispatcher read. No visible page establishes this count.
        let caught_up = capture.is_some_and(|tail| {
            !tail.truncated
                && match (tail.lines.last(), live.header.ingest.as_ref()) {
                    (Some(last), Some(frontier)) => {
                        FindingsCursor::of(last).as_ref() == Some(frontier)
                    }
                    (None, None) => true,
                    _ => false,
                }
        });
        let open_incidents = if source_current
            && live.header.initialized
            && caught_up
            && !live.header.coverage_gap
            && live.header.skipped_unattributed == 0
            && !journal.gap
            && !question_gap
        {
            live.dispatcher.open_incidents(now)
        } else {
            None
        };
        let page = wire::InboxPage {
            owner_epoch: live.header.epoch.clone(),
            source_current,
            open_incidents,
            coverage_gap: live.header.coverage_gap,
            skipped_unattributed: live.header.skipped_unattributed,
            queued: live.dispatcher.queue_len() as u32,
            in_flight: live.dispatcher.in_flight_len() as u32,
            pending_total,
            as_of_unix: now,
            questions,
            recent_answers: live
                .header
                .receipts
                .iter()
                .rev()
                .filter(visible)
                .take(wire::MAX_RECENT_ANSWERS)
                .map(|row| row.result.clone())
                .collect(),
            journal: Some(journal),
            question_next,
            question_gap,
            receipt,
            answer_scope: None,
            terminal_committed: if question_paging {
                live.header
                    .progress
                    .committed
                    .as_ref()
                    .map(progress::wire_cursor)
            } else {
                None
            },
            terminal: if question_paging {
                let rows = &live.header.progress.recent_terminal;
                rows.iter()
                    .skip(rows.len().saturating_sub(wire::MAX_RECENT_DISPATCH))
                    .map(progress::Terminal::view)
                    .collect()
            } else {
                Vec::new()
            },
        };
        page.validate()?;
        Ok(page)
    }

    /// Operator-readable route and owner status for read-only surfaces.
    #[must_use]
    pub fn route_status(&self) -> &'static str {
        match (&self.route, self.live.lock()) {
            (_, Ok(live)) if !Self::current(&live) => {
                "observation source or durable owner unavailable"
            }
            (DodRoute::Notify(reason), Ok(_)) => reason,
            (DodRoute::Triage(spawner), Ok(live)) if live.egress_ready && spawner.is_advisory() => {
                "explicit tool-free advisory route available"
            }
            (DodRoute::Triage(_), Ok(live)) if live.egress_ready => {
                "explicit triage route available"
            }
            (DodRoute::Triage(_), Ok(_)) => EGRESS_UNAVAILABLE,
            (_, Err(_)) => "observation source or durable owner unavailable",
        }
    }

    /// Authorization is transport-derived and checked inside the exclusive
    /// transaction just before persistence. A second device/old revision
    /// cannot resolve the same question. Exact request retry returns the
    /// durable receipt, without executing the dispatch operation again.
    pub fn answer(
        &self,
        actor: &str,
        request: wire::AnswerRequest,
        authorized: impl Fn() -> bool,
    ) -> Result<wire::AnswerReceipt, PortError> {
        let mut live = self.live.lock().map_err(|_| unavailable())?;
        if !authorized() {
            return Err(denied());
        }
        if let Some(receipt) = self.exact_answer_receipt(&live, actor, &request)? {
            return Ok(receipt);
        }
        let sampled = OffsetDateTime::now_utc();
        if !self.answer_source_current(&live, sampled) {
            return Err(denied());
        }
        self.commit_answer(
            &mut live,
            actor,
            request,
            sampled.unix_timestamp(),
            &authorized,
        )
    }

    fn exact_answer_receipt(
        &self,
        live: &Live,
        actor: &str,
        request: &wire::AnswerRequest,
    ) -> Result<Option<wire::AnswerReceipt>, PortError> {
        request.validate()?;
        self.ns.confirm().map_err(|_| unavailable())?;
        if live.poisoned || request.ticket.owner_epoch != live.header.epoch {
            return Err(denied());
        }
        if actor.len() != 64
            || !actor
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(denied());
        }
        if let Some(prior) =
            live.header.receipts.iter().find(|row| {
                row.actor == actor && row.result.request.request_id == request.request_id
            })
        {
            return if &prior.result.request == request {
                Ok(Some(prior.result.clone()))
            } else {
                Err(denied())
            };
        }
        Ok(None)
    }

    fn answer_source_current(&self, live: &Live, sampled: OffsetDateTime) -> bool {
        Self::current(live)
            && self.source.as_ref().is_some_and(|source| {
                source.health(sampled).ok().flatten().is_some()
                    && source
                        .tail(sampled)
                        .ok()
                        .flatten()
                        .is_some_and(|capture| !capture.unstable)
            })
    }

    /// Recover a retained answer without resolving the question or enqueuing any work.
    pub fn answer_receipt(
        &self,
        actor: &str,
        request: &wire::AnswerRequest,
        authorized: impl Fn() -> bool,
    ) -> Result<Option<wire::AnswerReceipt>, PortError> {
        let live = self.live.lock().map_err(|_| unavailable())?;
        if !authorized() {
            return Err(denied());
        }
        self.exact_answer_receipt(&live, actor, request)
    }

    fn commit_answer(
        &self,
        live: &mut Live,
        actor: &str,
        request: wire::AnswerRequest,
        now: i64,
        authorized: &impl Fn() -> bool,
    ) -> Result<wire::AnswerReceipt, PortError> {
        let (header, candidate, receipt) = Self::answer_candidate(live, actor, request, now)?;
        if !authorized() {
            return Err(denied());
        }
        if self.ns.save(&header, &candidate).is_err() {
            live.halt(DispatcherStop::StateNotDurable);
            return Err(unavailable());
        }
        self.publish_answer(live, header, candidate);
        Ok(receipt)
    }

    fn answer_candidate(
        live: &Live,
        actor: &str,
        request: wire::AnswerRequest,
        now: i64,
    ) -> Result<(Header, Dispatcher, wire::AnswerReceipt), PortError> {
        // A live clone retains running jobs without applying the restart requeue.
        let mut candidate = live.dispatcher.clone();
        let ticket = AskTicket {
            finding_id: request.ticket.finding_id.clone(),
            record_digest: request.ticket.record_digest.clone(),
            revision: request.ticket.revision,
        };
        let answer = match request.answer {
            wire::TriageAnswer::AllowCurrent => AskAnswer::Allow,
            wire::TriageAnswer::TreatAsLow => AskAnswer::TreatAsLow,
            wire::TriageAnswer::TreatNormally => AskAnswer::TreatNormally,
        };
        let actions = candidate
            .resolve_ask_exact(&ticket, answer, now)
            .map_err(|_| denied())?;
        let disposition = match answer {
            AskAnswer::Allow | AskAnswer::TreatAsLow => {
                wire::AnswerDisposition::SkippedCurrentTriage
            }
            AskAnswer::TreatNormally
                if actions
                    .iter()
                    .any(|action| matches!(action, DispatchAction::EnqueuedTriage { .. })) =>
            {
                wire::AnswerDisposition::TriageQueued
            }
            AskAnswer::TreatNormally => wire::AnswerDisposition::TriageNotQueued,
        };
        let receipt = wire::AnswerReceipt {
            request,
            accepted_unix: now,
            disposition,
        };
        receipt.validate()?;
        let mut header = live.header.clone();
        if header.overrides_verdict(&receipt.request) {
            header.overrides.uncounted = header.overrides.uncounted.saturating_add(1);
        }
        // Read the verdict before the pending row of the question is closed below.
        let normal_treatment = header
            .judged_for(&receipt.request.ticket)
            .filter(|_| matches!(receipt.request.answer, wire::TriageAnswer::TreatNormally))
            .map(|verdict| verdict.classification);
        if normal_treatment.is_some() {
            header.overrides.normal_treatments =
                header.overrides.normal_treatments.saturating_add(1);
        }
        header.record_actions(now, Some(&receipt.request.ticket.finding_id), &actions);
        if receipt.disposition == wire::AnswerDisposition::SkippedCurrentTriage {
            header
                .progress
                .mark(&receipt.request.ticket.finding_id, Disposition::Notice);
        }
        header.progress.link_retained(&candidate);
        header.progress.complete_prefix();
        let detail = match receipt.disposition {
            wire::AnswerDisposition::SkippedCurrentTriage => "skipped-current-triage",
            wire::AnswerDisposition::TriageQueued => "triage-queued",
            wire::AnswerDisposition::TriageNotQueued => "triage-not-queued",
        };
        header.record(
            now,
            JournalEvent {
                finding: Some(&receipt.request.ticket.finding_id),
                detail: Some(detail),
                ..JournalEvent::new(wire::DispatchEventKind::AnswerSaved)
            },
        );
        if let Some(classification) = normal_treatment {
            let detail = format!(
                "normal-treatment-after-{}-verdict.{}",
                classification.as_str(),
                header.overrides.normal_treatments
            );
            header.record(
                now,
                JournalEvent {
                    finding: Some(&receipt.request.ticket.finding_id),
                    detail: Some(&detail),
                    severity: Some("info"),
                    ..JournalEvent::new(wire::DispatchEventKind::Notice)
                },
            );
        }
        if header.receipts.len() == wire::MAX_RECEIPTS {
            header.receipts.remove(0);
        }
        header.receipts.push(Receipt {
            actor: actor.to_owned(),
            result: receipt.clone(),
        });
        Ok((header, candidate, receipt))
    }

    fn publish_answer(&self, live: &mut Live, header: Header, candidate: Dispatcher) {
        live.header = header;
        live.dispatcher = candidate;
        if let Some(metrics) = &self.metrics {
            metrics.set_untriaged_backlog(live.dispatcher.queue_len());
        }
        // The answer itself is already durable. A failed save marks the owner
        // for a reload, and the next poll counts what is still uncounted.
        if self.count_overrides(live).is_err() {
            tracing::warn!("DoD override count could not be saved");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const INSTANCE: &str = "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d";
    const FINDING: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
    pub(super) const ACTOR: &str =
        "abababababababababababababababababababababababababababababababab";
    pub(super) fn fixture(home: &Path) -> io::Result<DodWatch> {
        let (ns, created) = Namespace::claim(home)?;
        DodWatch::open_claimed(ns, created, 12345, 12346)
    }
    pub(super) fn line(seq: u64, schema: u32) -> io::Result<FindingLine> {
        let value = serde_json::json!({
            "schema_version":schema, "finding_id":FINDING, "host":"host-a", "rule_id":"egress-flow",
            "severity":"medium", "summary":"observed loopback", "observed_at":"2026-11-30T00:00:00Z",
            "instance":INSTANCE, "seq":seq, "record_digest":"ab".repeat(32),
            "dedup_key":"ab".repeat(16), "occurrences":1, "kind":"rule_triggered", "hardness":"observed",
            "dispatch":{"sensor":"probe-bpf-0","uid":1000,"loopback":true}
        });
        harw_dod_client::parse_finding_line(&value.to_string()).ok_or_else(invalid)
    }
    pub(super) fn tail(lines: Vec<FindingLine>) -> FindingsTail {
        FindingsTail {
            lines,
            truncated: false,
        }
    }

    #[test]
    fn fixed_owner_recovers_interrupted_initialization_and_refuses_deleted_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let host_parent = tempfile::tempdir()?;
        let admin = host_parent.path().metadata()?.uid();
        let owner = host_parent.path().join(HOST_OWNER);
        let mut builder = fs::DirBuilder::new();
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700).create(owner)?;
        let claim = || {
            Namespace::claim_root(
                host_parent.path().to_path_buf(),
                File::from(open_dir_nofollow(host_parent.path())?),
                HOST_OWNER,
                Some(admin),
            )
        };
        let (first, needs_initial_checkpoint) = claim()?;
        assert!(needs_initial_checkpoint);
        assert!(matches!(claim(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        drop(first);
        let (interrupted, needs_initial_checkpoint) = claim()?;
        assert!(needs_initial_checkpoint);
        let header = Header::fresh(12345);
        let dispatcher = Dispatcher::new(config())?;
        interrupted.save(&header, &dispatcher)?;
        interrupted.seal_initial_checkpoint()?;
        let state = interrupted.root_path().join(STATE);
        drop(interrupted);
        fs::remove_file(state)?;
        let (restored, needs_initial_checkpoint) = claim()?;
        assert!(!needs_initial_checkpoint);
        assert!(restored.load(12345, config()).is_err());
        Ok(())
    }

    #[test]
    fn exclusive_owner_restores_exact_question_and_receipt()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        assert!(fixture(temp.path()).is_err());
        owner.ingest(tail(Vec::new()), 100)?;
        owner.ingest(tail(vec![line(1, 4)?]), 101)?;
        let page = owner.inbox(101)?;
        let ticket = page.questions.first().ok_or_else(invalid)?.ticket.clone();
        let request = wire::AnswerRequest {
            request_id: FindingId::new().to_string(),
            ticket,
            answer: wire::TriageAnswer::TreatNormally,
        };
        assert_eq!(owner.answer_receipt(ACTOR, &request, || true)?, None);
        let result = {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            assert!(
                owner
                    .commit_answer(&mut live, ACTOR, request.clone(), 102, &|| false)
                    .is_err()
            );
            assert_eq!(live.dispatcher.pending_questions(102).len(), 1);
            let result = owner.commit_answer(&mut live, ACTOR, request.clone(), 102, &|| true)?;
            // More recent entries can displace an answer from the inbox
            // without evicting it from the durable receipt journal.
            for offset in 1..=wire::MAX_RECENT_ANSWERS as u64 {
                let mut later = result.clone();
                later.request.request_id = FindingId::new().to_string();
                later.request.ticket.finding_id = FindingId::new().to_string();
                later.request.ticket.revision += offset;
                live.header.receipts.push(Receipt {
                    actor: ACTOR.into(),
                    result: later,
                });
            }
            owner.ns.save(&live.header, &live.dispatcher)?;
            result
        };
        assert_eq!(result.disposition, wire::AnswerDisposition::TriageQueued);
        drop(owner);
        let restored = fixture(temp.path())?;
        let recent = restored.inbox(103)?.recent_answers;
        assert!(!recent.iter().any(|receipt| receipt.request == request));
        assert_eq!(
            restored.answer_receipt(ACTOR, &request, || true)?,
            Some(result.clone())
        );
        assert_eq!(
            restored.answer_receipt(&"bb".repeat(32), &request, || true)?,
            None
        );
        assert!(restored.answer_receipt(ACTOR, &request, || false).is_err());
        assert_eq!(restored.answer(ACTOR, request.clone(), || true)?, result);
        let mut changed = request.clone();
        changed.answer = wire::TriageAnswer::AllowCurrent;
        assert!(restored.answer_receipt(ACTOR, &changed, || true).is_err());
        assert!(restored.answer(ACTOR, changed, || true).is_err());
        assert!(restored.answer(ACTOR, request, || false).is_err());
        let live = restored.live.lock().map_err(|_| invalid())?;
        assert_eq!(live.dispatcher.pending_questions(103).len(), 0);
        assert_eq!(live.dispatcher.queue_len(), 1);
        let journal = live.header.journal_page(None);
        assert!(journal.valid());
        assert!(
            journal
                .rows
                .iter()
                .any(|row| row.kind == wire::DispatchEventKind::QuestionOpened)
        );
        assert!(
            journal
                .rows
                .iter()
                .any(|row| row.kind == wire::DispatchEventKind::Queued)
        );
        assert!(
            journal
                .rows
                .iter()
                .any(|row| row.kind == wire::DispatchEventKind::AnswerSaved)
        );
        Ok(())
    }

    #[test]
    fn open_incidents_require_a_current_complete_dispatcher_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        let query = wire::SnapshotRequest {
            include_inbox: true,
            ..Default::default()
        };
        let inbox = |query: &wire::SnapshotRequest, capture: &FindingsTail, current| {
            owner.inbox_at_capture(101, query, true, None, current, Some(capture))
        };
        let empty = tail(Vec::new());
        assert_eq!(inbox(&query, &empty, true)?.open_incidents, None);
        owner.ingest(empty.clone(), 100)?;
        assert_eq!(inbox(&query, &empty, true)?.open_incidents, Some(0));
        let observed = tail(vec![line(1, 4)?]);
        assert_eq!(inbox(&query, &observed, true)?.open_incidents, None);
        owner.ingest(observed.clone(), 101)?;
        let page = inbox(&query, &observed, true)?;
        assert_eq!(page.open_incidents, Some(1));
        let next = wire::SnapshotRequest {
            question_after: Some(wire::DodQuestionCursor {
                owner_epoch: page.owner_epoch,
                revision: page.questions.first().ok_or_else(invalid)?.ticket.revision,
            }),
            ..query.clone()
        };
        let later = inbox(&next, &observed, true)?;
        assert!(later.questions.is_empty());
        assert_eq!(later.open_incidents, Some(1));
        assert_eq!(inbox(&query, &observed, false)?.open_incidents, None);
        let truncated = FindingsTail {
            truncated: true,
            ..observed.clone()
        };
        assert_eq!(inbox(&query, &truncated, true)?.open_incidents, None);
        let lost = wire::SnapshotRequest {
            journal_after: Some(wire::DispatchJournalCursor {
                owner_epoch: INSTANCE.to_owned(),
                sequence: u64::MAX,
            }),
            ..query.clone()
        };
        assert_eq!(inbox(&lost, &observed, true)?.open_incidents, None);
        let mut notice = line(2, 4)?;
        notice.dispatch = None;
        let incomplete = tail(vec![line(1, 4)?, notice]);
        owner.ingest(incomplete.clone(), 101)?;
        let page = inbox(&query, &incomplete, true)?;
        assert_eq!(page.skipped_unattributed, 1);
        assert_eq!(page.open_incidents, None);
        Ok(())
    }

    #[test]
    fn gap_preserves_new_rows_and_does_not_readmit_a_rolled_back_position()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        owner.ingest(tail(vec![line(1, 4)?]), 100)?;
        assert!(owner.inbox(100)?.questions.is_empty());
        owner.ingest(tail(vec![line(3, 4)?]), 101)?;
        let page = owner.inbox(101)?;
        assert!(page.coverage_gap);
        let query = wire::SnapshotRequest {
            include_inbox: true,
            ..Default::default()
        };
        let capture = tail(vec![line(3, 4)?]);
        assert_eq!(
            owner
                .inbox_at_capture(101, &query, true, None, true, Some(&capture))?
                .open_incidents,
            None
        );
        assert_eq!(page.questions.len(), 1);
        let ticket = page.questions[0].ticket.clone();
        owner.ingest(tail(vec![line(1, 4)?]), 102)?;
        owner.ingest(tail(vec![line(1, 4)?, line(3, 4)?]), 103)?;
        let page = owner.inbox(103)?;
        assert_eq!(page.questions.len(), 1);
        assert_eq!(page.questions[0].ticket, ticket);
        let live = owner.live.lock().map_err(|_| invalid())?;
        assert_eq!(live.header.ingest.as_ref().map(|pos| pos.seq), Some(3));
        Ok(())
    }

    /// A notice-only row with an identity of its own.
    pub(super) fn notice(seq: u64) -> io::Result<FindingLine> {
        let mut row = line(seq, 4)?;
        row.finding_id = FindingId::new();
        row.dispatch = None;
        Ok(row)
    }

    #[test]
    fn terminal_prefix_crosses_a_missing_sequence_only_after_the_rows_behind_it_ended()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        let rows = vec![notice(1)?, line(3, 4)?, notice(4)?];
        owner.ingest(tail(Vec::new()), 100)?;
        owner.ingest(tail(rows.clone()), 101)?;
        let query = wire::SnapshotRequest {
            include_inbox: true,
            ..Default::default()
        };
        let page = owner.inbox_query(101, &query, true, None, true)?;
        assert!(page.coverage_gap);
        assert_eq!(
            page.terminal_committed.map(|cursor| cursor.sequence),
            Some(1)
        );
        let expires = page.questions.first().ok_or_else(invalid)?.expires_unix;
        drop(owner);

        let owner = fixture(temp.path())?;
        let page = owner.inbox_query(102, &query, true, None, true)?;
        assert!(page.coverage_gap);
        assert_eq!(
            page.terminal_committed.map(|cursor| cursor.sequence),
            Some(1)
        );

        // The question behind the gap ends without an answer.
        let later = expires + 1;
        owner.ingest(tail(rows.clone()), later)?;
        let page = owner.inbox_query(later, &query, true, None, true)?;
        assert!(!page.coverage_gap);
        assert_eq!(
            page.terminal_committed.map(|cursor| cursor.sequence),
            Some(4)
        );
        let gap = owner.follow().gap.ok_or_else(invalid)?;
        assert_eq!(gap.reason, GapReason::MissingRows);
        assert_eq!(gap.at_unix, Some(101));
        assert_eq!(gap.missing_rows, Some(1));
        assert_eq!(gap.closed_unix, Some(later));

        let mut restarted = notice(1)?;
        restarted.instance = Some("b7e6d5c4-b3a2-4910-a8f7-e6d5c4b3a291".into());
        owner.ingest(tail(vec![rows[2].clone(), restarted]), later + 1)?;
        let page = owner.inbox_query(later + 1, &query, true, None, true)?;
        let cursor = page.terminal_committed.ok_or_else(invalid)?;
        assert_eq!(cursor.instance, "b7e6d5c4-b3a2-4910-a8f7-e6d5c4b3a291");
        assert_eq!(cursor.sequence, 1);
        assert!(!page.coverage_gap);
        Ok(())
    }

    /// A real export directory next to an owner that reads it like `poll`.
    pub(super) struct Export {
        pub(super) dir: tempfile::TempDir,
        pub(super) source: DodSystemSource,
        pub(super) now: OffsetDateTime,
    }

    impl Export {
        pub(super) fn new() -> io::Result<Self> {
            let dir = tempfile::tempdir()?;
            let host = harw_types::HostId::try_from_str("host-a").map_err(|_| invalid())?;
            let uid = dir.path().metadata()?.uid();
            let source = DodSystemSource::open_verified(dir.path(), uid, host)?;
            let now = line(1, 4)?
                .observed_at
                .checked_add(time::Duration::days(1))
                .ok_or_else(invalid)?;
            Ok(Self { dir, source, now })
        }

        pub(super) fn write(&self, bytes: &[u8]) -> io::Result<()> {
            use std::os::unix::fs::PermissionsExt as _;
            let path = self.dir.path().join("findings.jsonl");
            fs::write(&path, bytes)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        }

        pub(super) fn poll(&self, owner: &DodWatch) -> io::Result<()> {
            let capture = self.source.tail(self.now)?.ok_or_else(invalid)?;
            assert!(!capture.unstable);
            owner.ingest_capture(capture, self.unix(), true)
        }

        fn unix(&self) -> i64 {
            self.now.unix_timestamp()
        }
    }

    pub(super) fn sealed(rows: &[FindingLine]) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut bytes, row)?;
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    /// The start of one record glued to another whole record in one line.
    pub(super) fn glued(first: u64, second: u64) -> io::Result<Vec<u8>> {
        let first = sealed(&[notice(first)?])?;
        let mut bytes = first.get(..200).ok_or_else(invalid)?.to_vec();
        bytes.extend(sealed(&[notice(second)?])?);
        Ok(bytes)
    }

    pub(super) fn notices(seqs: std::ops::RangeInclusive<u64>) -> io::Result<Vec<FindingLine>> {
        seqs.map(notice).collect()
    }

    fn header(owner: &DodWatch) -> io::Result<Header> {
        Ok(owner.live.lock().map_err(|_| invalid())?.header.clone())
    }

    fn source_gaps(header: &Header) -> Vec<Option<&str>> {
        header
            .journal
            .iter()
            .filter(|row| row.kind == wire::DispatchEventKind::SourceGap)
            .map(|row| row.detail.as_deref())
            .collect()
    }

    fn ingested(header: &Header) -> Option<u64> {
        header.ingest.as_ref().map(|cursor| cursor.seq)
    }

    #[test]
    fn a_damaged_line_is_skipped_once_and_later_rows_are_processed()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let good = notices(1..=58)?;
        let owner = fixture(home.path())?;
        export.write(&sealed(&good[..55])?)?;
        export.poll(&owner)?;
        // The first baseline is not a loss.
        assert_eq!(owner.follow().gap, None);
        assert!(!header(&owner)?.coverage_gap);
        assert!(header(&owner)?.journal.is_empty());

        let mut bytes = sealed(&good)?;
        bytes.extend(glued(59, 104)?);
        bytes.extend(sealed(&notices(105..=120)?)?);
        export.write(&bytes)?;
        export.poll(&owner)?;
        assert!(owner.ready());
        let follow = owner.follow();
        assert_eq!(follow.state, DispatcherState::Following);
        assert_eq!((follow.gaps_total, follow.skipped_lines_total), (1, 1));
        let gap = follow.gap.clone().ok_or_else(invalid)?;
        assert_eq!(gap.reason, GapReason::UnreadableLine);
        assert_eq!(gap.at_unix, Some(export.unix()));
        assert_eq!(gap.after.as_ref().map(|at| at.seq), Some(58));
        assert_eq!(gap.before.as_ref().map(|at| at.seq), Some(105));
        assert_eq!((gap.skipped_lines, gap.missing_rows), (1, Some(46)));
        assert_eq!(gap.closed_unix, Some(export.unix()));
        let before = header(&owner)?;
        assert!(!before.coverage_gap);
        assert_eq!(ingested(&before), Some(120));
        assert_eq!(before.progress.recent_terminal.len(), 19);
        assert_eq!(source_gaps(&before), [Some("unreadable-line")]);
        let query = wire::SnapshotRequest {
            include_inbox: true,
            ..Default::default()
        };
        let page = owner.inbox_query(export.unix(), &query, true, None, true)?;
        assert_eq!(
            page.terminal_committed.map(|cursor| cursor.sequence),
            Some(120)
        );

        // The same bytes add nothing, neither at the next poll nor after a restart.
        export.poll(&owner)?;
        assert_eq!(owner.follow(), follow);
        drop(owner);
        let owner = fixture(home.path())?;
        export.poll(&owner)?;
        assert_eq!(owner.follow(), follow);
        let after = header(&owner)?;
        assert_eq!(after.journal_head, before.journal_head);
        assert_eq!(ingested(&after), Some(120));
        assert_eq!(after.progress.recent_terminal.len(), 19);
        Ok(())
    }

    #[test]
    fn a_torn_last_line_is_waited_for() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let rows = notices(1..=4)?;
        let owner = fixture(home.path())?;
        export.write(&sealed(&rows[..3])?)?;
        export.poll(&owner)?;

        let whole = sealed(&rows)?;
        let torn = whole.len() - sealed(&rows[3..])?.len() / 2;
        export.write(&whole[..torn])?;
        export.poll(&owner)?;
        let follow = owner.follow();
        assert_eq!(follow.state, DispatcherState::Following);
        assert_eq!((follow.gap, follow.gaps_total), (None, 0));
        assert_eq!(ingested(&header(&owner)?), Some(3));

        export.write(&whole)?;
        for _ in 0..2 {
            export.poll(&owner)?;
            let header = header(&owner)?;
            assert_eq!(ingested(&header), Some(4));
            assert_eq!(header.progress.recent_terminal.len(), 1);
            assert!(!header.coverage_gap && source_gaps(&header).is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_damaged_last_line_keeps_one_gap_when_the_next_row_arrives()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let rows = notices(1..=3)?;
        let owner = fixture(home.path())?;
        export.write(&sealed(&rows)?)?;
        export.poll(&owner)?;

        let mut bytes = sealed(&rows)?;
        bytes.extend(glued(4, 5)?);
        export.write(&bytes)?;
        for _ in 0..2 {
            export.poll(&owner)?;
            let gap = owner.follow().gap.ok_or_else(invalid)?;
            assert_eq!(gap.after.as_ref().map(|at| at.seq), Some(3));
            assert_eq!((gap.before, gap.missing_rows), (None, None));
            assert_eq!(gap.skipped_lines, 1);
        }

        bytes.extend(sealed(&notices(4..=4)?)?);
        export.write(&bytes)?;
        export.poll(&owner)?;
        let follow = owner.follow();
        assert_eq!((follow.gaps_total, follow.skipped_lines_total), (1, 1));
        let gap = follow.gap.ok_or_else(invalid)?;
        assert_eq!(gap.before.as_ref().map(|at| at.seq), Some(4));
        assert_eq!(gap.missing_rows, Some(0));
        assert!(gap.closed_unix.is_some());
        let header = header(&owner)?;
        assert!(!header.coverage_gap);
        assert_eq!(source_gaps(&header), [Some("unreadable-line")]);
        Ok(())
    }

    #[test]
    fn more_than_one_page_after_a_gap_keeps_it_open_until_caught_up()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        let mut rows = vec![notice(1)?];
        owner.ingest(tail(rows.clone()), 100)?;
        rows.extend(notices(3..=72)?);

        owner.ingest(tail(rows.clone()), 101)?;
        let gap = owner.follow().gap.ok_or_else(invalid)?;
        assert_eq!((gap.missing_rows, gap.closed_unix), (Some(1), None));
        assert_eq!(ingested(&header(&owner)?), Some(66));
        assert!(owner.inbox(101)?.coverage_gap);

        owner.ingest(tail(rows), 102)?;
        let gap = owner.follow().gap.ok_or_else(invalid)?;
        assert_eq!((gap.at_unix, gap.closed_unix), (Some(101), Some(102)));
        let header = header(&owner)?;
        assert_eq!(ingested(&header), Some(72));
        assert_eq!(header.progress.committed, header.ingest);
        assert_eq!(source_gaps(&header), [Some("cursor-gap")]);
        assert!(!owner.inbox(102)?.coverage_gap);
        Ok(())
    }

    #[test]
    fn an_old_baseline_flag_is_not_a_gap() -> Result<(), Box<dyn std::error::Error>> {
        for (detail, lost) in [("initial-baseline", false), ("cursor-gap", true)] {
            let temp = tempfile::tempdir()?;
            let owner = fixture(temp.path())?;
            {
                let mut live = owner.live.lock().map_err(|_| invalid())?;
                live.header.initialized = true;
                live.header.coverage_gap = true;
                live.header.record(
                    77,
                    JournalEvent {
                        detail: Some(detail),
                        ..JournalEvent::new(wire::DispatchEventKind::SourceGap)
                    },
                );
                owner.ns.save(&live.header, &live.dispatcher)?;
            }
            let state = fs::read(owner.ns.root_path().join(STATE))?;
            assert!(!String::from_utf8(state)?.contains("\"gaps\""));
            drop(owner);

            let owner = fixture(temp.path())?;
            let loaded = header(&owner)?;
            assert_eq!(loaded.coverage_gap, lost, "{detail}");
            assert_eq!(loaded.journal.len(), 1);
            let gap = owner.follow().gap;
            assert_eq!(gap.is_some(), lost, "{detail}");
            if let Some(gap) = gap {
                assert_eq!(gap.reason, GapReason::MissingRows);
                assert_eq!((gap.at_unix, gap.closed_unix), (Some(77), None));
                assert_eq!(gap.missing_rows, None);
            }
            owner.ingest(tail(Vec::new()), 100)?;
            assert!(!header(&owner)?.coverage_gap, "{detail}");
            assert_eq!(
                owner.follow().gap.and_then(|gap| gap.closed_unix),
                lost.then_some(100)
            );
        }
        Ok(())
    }

    #[test]
    fn follow_names_a_held_source_and_a_failed_save() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        assert_eq!(
            owner.follow().state,
            DispatcherState::WaitingForSource { since_unix: None }
        );
        owner.ingest(tail(vec![notice(1)?]), 100)?;
        assert_eq!(owner.follow().state, DispatcherState::Following);
        let unstable = VerifiedExportTail {
            unstable: true,
            ..Default::default()
        };
        owner.ingest_capture(unstable, 101, false)?;
        assert_eq!(
            owner.follow().state,
            DispatcherState::WaitingForSource {
                since_unix: Some(100)
            }
        );

        let state = owner.ns.root_path().join(STATE);
        fs::remove_file(&state)?;
        fs::create_dir(&state)?;
        assert!(owner.ingest(tail(vec![notice(2)?]), 102).is_err());
        assert!(matches!(
            owner.follow().state,
            DispatcherState::Stopped {
                reason: DispatcherStop::StateNotDurable,
                since_unix: Some(_),
            }
        ));
        Ok(())
    }

    #[test]
    fn a_refused_source_is_named_until_it_can_be_read_again()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let mut foreign = notice(1)?;
        foreign.host = harw_types::HostId::try_from_str("host-b").map_err(|_| invalid())?;
        export.write(&sealed(&[foreign])?)?;
        let mut owner = fixture(home.path())?;
        let uid = export.dir.path().metadata()?.uid();
        let host = export.source.identity.host.clone();
        owner.source = Some(DodSystemSource::open_verified(
            export.dir.path(),
            uid,
            host,
        )?);
        assert!(owner.poll().is_err());
        assert!(matches!(
            owner.follow().state,
            DispatcherState::Stopped {
                reason: DispatcherStop::SourceRefused,
                since_unix: Some(_),
            }
        ));

        // Readable again, but without a health report it is not current.
        export.write(&sealed(&notices(1..=1)?)?)?;
        owner.poll()?;
        assert_eq!(
            owner.follow().state,
            DispatcherState::WaitingForSource { since_unix: None }
        );
        Ok(())
    }

    #[test]
    fn missing_initial_export_does_not_skip_first_new_finding()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        owner.ingest_with_source(VerifiedExportTail::default(), 100, false)?;
        assert!(!owner.inbox(100)?.source_current);
        owner.ingest(tail(vec![line(1, 4)?]), 101)?;
        let inbox = owner.inbox(101)?;
        assert!(inbox.source_current && !inbox.coverage_gap);
        assert_eq!(inbox.questions.len(), 1);
        Ok(())
    }

    #[test]
    fn unstable_capture_holds_owner_cursor_until_stable_overlap()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = fixture(dir.path())?;
        owner.ingest(tail(vec![line(4, 4)?]), 100)?;
        assert!(owner.ready());
        let before = owner
            .live
            .lock()
            .map_err(|_| invalid())?
            .header
            .ingest
            .clone();
        let recovered = tail(vec![line(4, 4)?, line(5, 4)?]);
        owner.ingest_capture(
            VerifiedExportTail {
                tail: recovered.clone(),
                unstable: true,
                ..Default::default()
            },
            101,
            false,
        )?;
        let state = owner.live.lock().map_err(|_| invalid())?;
        assert_eq!(state.header.ingest, before);
        assert!(!state.header.coverage_gap);
        drop(state);
        assert!(!owner.ready());
        owner.ingest(recovered, 102)?;
        assert!(owner.ready());
        assert_eq!(
            owner
                .live
                .lock()
                .map_err(|_| invalid())?
                .header
                .ingest
                .as_ref()
                .map(|cursor| cursor.seq),
            Some(5)
        );
        Ok(())
    }

    #[test]
    fn journal_retains_bounded_suffix_and_monotonic_head() {
        let mut header = Header::fresh(12345);
        for n in 0..(wire::MAX_DISPATCH_HISTORY + 10) {
            header.record(
                n as i64,
                JournalEvent::new(wire::DispatchEventKind::SourceGap),
            );
        }
        assert_eq!(header.journal.len(), wire::MAX_DISPATCH_HISTORY);
        let page = header.journal_page(None);
        assert!(page.valid());
        assert_eq!(page.head_sequence, (wire::MAX_DISPATCH_HISTORY + 10) as u64);
        assert_eq!(page.rows.len(), wire::MAX_RECENT_DISPATCH);
        let reset = header.journal_page(Some(&wire::DispatchJournalCursor {
            owner_epoch: header.epoch.clone(),
            sequence: 0,
        }));
        assert!(reset.valid() && reset.gap && !reset.more);
        let mut cursor = wire::DispatchJournalCursor {
            owner_epoch: header.epoch.clone(),
            sequence: 10,
        };
        let mut received = 0;
        loop {
            let next = header.journal_page(Some(&cursor));
            assert!(next.valid() && !next.gap);
            received += next.rows.len();
            cursor.sequence = next.next_sequence;
            if !next.more {
                break;
            }
        }
        assert_eq!(received, wire::MAX_DISPATCH_HISTORY);
        let caught_up = header.journal_page(Some(&cursor));
        assert!(caught_up.valid() && caught_up.rows.is_empty() && !caught_up.more);
    }

    fn prepared_work(owner: &DodWatch, home: &Path) -> Result<Work, Box<dyn std::error::Error>> {
        let now = OffsetDateTime::now_utc();
        owner.ingest(tail(Vec::new()), now.unix_timestamp())?;
        let mut row = line(1, 4)?;
        row.dispatch.as_mut().ok_or_else(invalid)?.loopback = false;
        owner.ingest(tail(vec![row.clone()]), now.unix_timestamp())?;
        let source =
            DodSystemSource::open_verified(home, home.metadata()?.uid(), row.host.clone())?;
        let context = source.snapshot(tail(vec![row]), None, now);
        owner
            .prepare(context, now.unix_timestamp())?
            .pop()
            .ok_or_else(|| invalid().into())
    }

    fn fixture_verdict(digest: &str) -> String {
        serde_json::json!({"contract":"harwness.security-verdict/v1", "finding":FINDING,
            "bound_evidence":digest, "classification":"benign", "severity":"low",
            "rationale":"fixture", "issued_by":"security-egress-triage", "issued_at":"2026-11-30T00:00:00Z"}).to_string()
    }

    fn triage_fixture(
        home: &Path,
        provider: Arc<dyn harw_core::ModelProvider>,
    ) -> Result<DodWatch, Box<dyn std::error::Error>> {
        let mut owner = fixture(home)?;
        owner.route = DodRoute::Triage(DodTriageSpawner::test_provider(home, provider)?);
        let routes = harw_observe::RoutingSink::new(Arc::new(harw_observe::NullSink));
        let (_, metrics) = DispatchMetrics::install(routes)?;
        owner.metrics = Some(Arc::new(metrics));
        Ok(owner)
    }

    /// Every `human_overrides_total` value a standard target received.
    #[derive(Debug, Default)]
    struct OverrideTotals(Mutex<Vec<u64>>);

    impl OverrideTotals {
        fn seen(&self) -> io::Result<Vec<u64>> {
            Ok(self.0.lock().map_err(|_| invalid())?.clone())
        }

        fn install(self: &Arc<Self>) -> Result<Arc<DispatchMetrics>, harw_observe::ObserveError> {
            let target = Arc::clone(self) as Arc<dyn harw_observe::TelemetrySink>;
            let (_, metrics) = DispatchMetrics::install(harw_observe::RoutingSink::new(target))?;
            Ok(Arc::new(metrics))
        }
    }

    impl harw_observe::TelemetrySink for OverrideTotals {
        fn record(
            &self,
            key: &harw_observe::MetricKey,
            value: harw_observe::MetricValue,
            _labels: &[(harw_observe::FieldName, harw_observe::FieldValue)],
        ) {
            if key.name == "human_overrides_total"
                && let harw_observe::MetricValue::Count(total) = value
                && let Ok(mut seen) = self.0.lock()
            {
                seen.push(total);
            }
        }

        fn flush(&self) {}

        fn name(&self) -> &'static str {
            "override-totals"
        }
    }

    pub(super) fn answer_open(
        owner: &DodWatch,
        answer: wire::TriageAnswer,
        now: i64,
    ) -> Result<wire::AnswerRequest, Box<dyn std::error::Error>> {
        let request = wire::AnswerRequest {
            request_id: FindingId::new().to_string(),
            ticket: owner
                .inbox(now)?
                .questions
                .first()
                .ok_or_else(invalid)?
                .ticket
                .clone(),
            answer,
        };
        let mut live = owner.live.lock().map_err(|_| invalid())?;
        owner.commit_answer(&mut live, ACTOR, request.clone(), now, &|| true)?;
        Ok(request)
    }

    /// A model judged the first occurrence. A stronger second occurrence of
    /// the same activity then left one open question.
    fn judged_question(
        home: &Path,
        classification: &str,
        severity: &str,
    ) -> Result<(DodWatch, Arc<OverrideTotals>, i64), Box<dyn std::error::Error>> {
        let digest = "ab".repeat(32);
        let mut owner = triage_fixture(home, Arc::new(harw_core::EchoModelProvider::default()))?;
        let totals = Arc::new(OverrideTotals::default());
        owner.metrics = Some(totals.install()?);
        let now = OffsetDateTime::now_utc();
        let now_unix = now.unix_timestamp();
        owner.ingest(tail(Vec::new()), now_unix)?;
        let mut first = line(1, 4)?;
        first.hardness = Some(FindingHardness::Inferred);
        owner.ingest(tail(vec![first.clone()]), now_unix)?;
        // Without a verdict there is nothing to override.
        answer_open(&owner, wire::TriageAnswer::TreatNormally, now_unix)?;

        let source =
            DodSystemSource::open_verified(home, home.metadata()?.uid(), first.host.clone())?;
        let context = source.snapshot(tail(vec![first.clone()]), None, now);
        let work = owner
            .prepare(context, now_unix)?
            .pop()
            .ok_or_else(invalid)?;
        let reply = fixture_verdict(&digest)
            .replace("\"benign\"", &format!("\"{classification}\""))
            .replace("\"low\"", &format!("\"{severity}\""));
        let finished = Finished {
            work,
            result: Ok(reply),
            retry: false,
        };
        assert!(owner.complete(finished)?.is_none());

        let mut second = line(2, 4)?;
        second.finding_id = FindingId::new();
        second.record_digest = Some("cd".repeat(32));
        owner.ingest(tail(vec![first, second]), now_unix)?;
        assert_eq!(totals.seen()?, [0]);
        Ok((owner, totals, now_unix))
    }

    #[test]
    fn only_a_contradicting_answer_counts_as_a_human_override()
    -> Result<(), Box<dyn std::error::Error>> {
        use wire::TriageAnswer::{AllowCurrent, TreatAsLow, TreatNormally};
        for (classification, severity, answer, overridden) in [
            ("suspicious", "low", AllowCurrent, true),
            ("confirmed", "critical", TreatAsLow, true),
            ("suspicious", "low", TreatAsLow, false),
            ("confirmed", "high", TreatNormally, false),
            ("benign", "low", AllowCurrent, false),
            ("benign", "low", TreatNormally, false),
        ] {
            let dir = tempfile::tempdir()?;
            let (owner, totals, now) = judged_question(dir.path(), classification, severity)?;
            let request = answer_open(&owner, answer, now)?;
            let expected: &[u64] = if overridden { &[0, 1] } else { &[0] };
            assert_eq!(
                totals.seen()?,
                expected,
                "{classification}/{severity} {answer:?}"
            );

            // An exact retry returns the saved receipt and counts nothing.
            owner.answer(ACTOR, request.clone(), || true)?;
            let normal = answer == TreatNormally;
            let live = owner.live.lock().map_err(|_| invalid())?;
            assert_eq!(
                live.header.overrides.normal_treatments,
                u64::from(normal),
                "{classification}/{severity} {answer:?}"
            );
            let rows: Vec<_> = live
                .header
                .journal
                .iter()
                .filter(|row| {
                    row.detail
                        .as_deref()
                        .is_some_and(|detail| detail.starts_with("normal-treatment-after-"))
                })
                .collect();
            assert_eq!(rows.len(), usize::from(normal));
            for row in rows {
                assert_eq!(row.kind, wire::DispatchEventKind::Notice);
                assert_eq!(
                    row.finding_id.as_deref(),
                    Some(request.ticket.finding_id.as_str())
                );
                assert_eq!(
                    row.detail,
                    Some(format!("normal-treatment-after-{classification}-verdict.1"))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_retried_override_is_counted_once_across_restarts() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let (owner, totals, now) = judged_question(dir.path(), "confirmed", "high")?;
        let request = answer_open(&owner, wire::TriageAnswer::AllowCurrent, now)?;
        let receipt = owner.answer(ACTOR, request.clone(), || true)?;
        assert_eq!(totals.seen()?, [0, 1]);
        drop(owner);

        let mut restored = fixture(dir.path())?;
        let totals = Arc::new(OverrideTotals::default());
        restored.metrics = Some(totals.install()?);
        assert_eq!(restored.answer(ACTOR, request, || true)?, receipt);
        let mut live = restored.live.lock().map_err(|_| invalid())?;
        restored.count_overrides(&mut live)?;
        assert_eq!(totals.seen()?, [0]);
        Ok(())
    }

    #[test]
    fn an_override_committed_before_a_stop_is_counted_once_later()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (mut owner, totals, now) = judged_question(dir.path(), "confirmed", "high")?;
        // The owner stops after the commit and before it counts the decision.
        owner.metrics = None;
        answer_open(&owner, wire::TriageAnswer::AllowCurrent, now)?;
        assert_eq!(totals.seen()?, [0]);
        drop(owner);

        for expected in [vec![0_u64, 1], vec![0]] {
            let mut restored = fixture(dir.path())?;
            let totals = Arc::new(OverrideTotals::default());
            restored.metrics = Some(totals.install()?);
            // The fixture has no source, so only the leading count succeeds.
            assert!(restored.poll().is_err());
            assert!(restored.poll().is_err());
            assert_eq!(totals.seen()?, expected);
        }
        Ok(())
    }

    #[test]
    fn a_failed_count_checkpoint_never_counts_early_or_twice()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (mut owner, totals, now) = judged_question(dir.path(), "confirmed", "high")?;
        let metrics = owner.metrics.take();
        answer_open(&owner, wire::TriageAnswer::AllowCurrent, now)?;
        owner.metrics = metrics;
        let state = owner.ns.root_path().join(STATE);
        let saved = fs::read(&state)?;
        fs::remove_file(&state)?;
        fs::create_dir(&state)?;
        {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            assert!(owner.count_overrides(&mut live).is_err());
            assert!(live.poisoned);
        }
        assert_eq!(totals.seen()?, [0]);

        fs::remove_dir(&state)?;
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&state)?;
            file.write_all(&saved)?;
        }
        owner.reload()?;
        for _ in 0..2 {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            owner.count_overrides(&mut live)?;
        }
        assert_eq!(totals.seen()?, [0, 1]);
        Ok(())
    }

    #[test]
    fn remembered_verdicts_are_bounded_and_keep_the_latest() {
        let judged = |index: usize, severity| Judged {
            activity: Activity {
                dedup_key: format!("{index:032x}"),
                scope_boot: None,
            },
            classification: StoredClassification::Suspicious,
            severity,
        };
        let mut overrides = Overrides::default();
        assert!(overrides.is_empty());
        for index in 0..=MAX_JUDGED {
            overrides.remember(judged(index, StoredSeverity::Low));
        }
        overrides.remember(judged(1, StoredSeverity::High));
        assert!(overrides.valid());
        assert_eq!(overrides.judged.len(), MAX_JUDGED);
        assert!(!overrides.judged.contains(&judged(0, StoredSeverity::Low)));
        assert_eq!(
            overrides.judged.back(),
            Some(&judged(1, StoredSeverity::High))
        );
        overrides.judged.push_front(judged(1, StoredSeverity::Low));
        assert!(!overrides.valid());
    }

    #[test]
    fn a_verdict_from_another_boot_is_never_overridden() -> Result<(), Box<dyn std::error::Error>> {
        let boot = |line: &FindingLine, boot: Option<&str>| FindingLine {
            scope_boot: boot.map(str::to_owned),
            ..line.clone()
        };
        let line = line(1, 4)?;
        assert_eq!(
            project(&boot(&line, Some(INSTANCE))).and_then(|finding| finding.scope_boot),
            Some(INSTANCE.to_owned())
        );
        let mut header = Header::fresh(12345);
        header.overrides.remember(Judged {
            activity: Activity::of(&boot(&line, Some(INSTANCE))).ok_or_else(invalid)?,
            classification: StoredClassification::Confirmed,
            severity: StoredSeverity::High,
        });
        assert!(header.overrides.valid());
        let request = wire::AnswerRequest {
            request_id: FindingId::new().to_string(),
            ticket: wire::QuestionTicket {
                owner_epoch: header.epoch.clone(),
                finding_id: FINDING.to_owned(),
                record_digest: "ab".repeat(32),
                revision: 1,
            },
            answer: wire::TriageAnswer::AllowCurrent,
        };
        for (scope, overridden) in [
            (Some(INSTANCE), true),
            (Some(FINDING), false),
            (None, false),
        ] {
            header.progress = Progress::default();
            header.progress.enqueue(
                FindingsCursor::of(&line).ok_or_else(invalid)?,
                boot(&line, scope),
                false,
            );
            assert_eq!(header.overrides_verdict(&request), overridden, "{scope:?}");
        }
        Ok(())
    }

    struct AdvisoryProbe {
        pin: (&'static str, &'static str),
        response: harw_core::ModelResponse,
    }

    impl harw_core::ModelProvider for AdvisoryProbe {
        fn pinned_provider_id(&self) -> Option<String> {
            Some(self.pin.0.into())
        }
        fn pinned_model_id(&self) -> Option<String> {
            Some(self.pin.1.into())
        }

        fn respond(&self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'_> {
            assert_eq!(self.pin, ("fixture", "explicit"));
            assert_eq!(
                request.provider_id.as_ref().map(|id| id.as_str()),
                Some(self.pin.0)
            );
            assert_eq!(
                request.model_id.as_ref().map(|id| id.as_str()),
                Some(self.pin.1)
            );
            assert!(request.tools.is_empty() && request.context.is_empty());
            assert!(request.instruction_fragments.is_empty() && request.data_block.is_none());
            assert_eq!(request.history.items().len(), 1);
            assert!(
                request
                    .max_output_tokens
                    .is_some_and(|tokens| (1..=1024).contains(&tokens))
            );
            let prompt = request.history.last_user_text().unwrap_or_default();
            assert!(prompt.contains(FINDING) && prompt.contains(&"ab".repeat(32)));
            for raw in ["host-a", "observed loopback", "probe-bpf-0", "2026-11-30"] {
                assert!(!prompt.contains(raw) && !request.system_prompt.contains(raw));
            }
            Box::pin(std::future::ready(Ok(self.response.clone())))
        }
    }

    fn advisory_fixture(
        home: &Path,
        response: harw_core::ModelResponse,
        pin: (&'static str, &'static str),
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<DodWatch, Box<dyn std::error::Error>> {
        let mut owner = triage_fixture(home, Arc::new(AdvisoryProbe { pin, response }))?;
        let DodRoute::Triage(spawner) = &mut owner.route else {
            return Err(invalid().into());
        };
        spawner.test_advisory(current);
        Ok(owner)
    }

    #[tokio::test]
    async fn advisory_is_metadata_only_and_uses_the_same_bound_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let response = harw_core::ModelResponse::text(fixture_verdict(&"ab".repeat(32)));
        let owner = advisory_fixture(dir.path(), response, ("fixture", "explicit"), || true)?;
        let work = prepared_work(&owner, dir.path())?;
        assert!(work.context.is_none());
        let attempt = work.attempt.clone();
        let outcome = owner.execute(work, CancelToken::new()).await;
        assert!(outcome.result.is_ok() && !outcome.retry);
        assert!(owner.complete(outcome)?.is_none());
        let store = owner.verdict_store();
        let record = store.latest_for(&attempt.finding)?.ok_or_else(invalid)?;
        assert_eq!(record.model(), Some("fixture/explicit"));
        assert!(record.suggested_response().is_none());
        assert!(
            store
                .for_attempt(attempt.id, &attempt.finding, attempt.digest)?
                .is_some()
        );
        drop(owner);
        let restored = fixture(dir.path())?;
        restored.recover()?;
        assert_eq!(store.verify_chain()?.records, 1);
        assert_eq!(
            restored
                .live
                .lock()
                .map_err(|_| invalid())?
                .dispatcher
                .queue_len(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn advisory_refuses_model_and_provider_drift_and_even_read_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        for pin in [
            ("fixture", "other"),
            ("other", "explicit"),
            ("fixture", "explicit"),
        ] {
            let dir = tempfile::tempdir()?;
            let mut response = harw_core::ModelResponse::text(fixture_verdict(&"ab".repeat(32)));
            response.tool_calls.push(harw_tools::ToolCall {
                id: harw_types::ToolCallId::from_str("fixture-read"),
                name: harw_tools::ToolName::new("dod_status"),
                arguments: serde_json::json!({}),
            });
            let owner = advisory_fixture(dir.path(), response, pin, || true)?;
            let work = prepared_work(&owner, dir.path())?;
            let outcome = owner.execute(work, CancelToken::new()).await;
            assert!(outcome.result.is_err() && !outcome.retry);
            assert!(owner.complete(outcome)?.is_none());
            assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn advisory_rejects_suggestions_actions_and_withdrawn_admission_before_append()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicBool, Ordering};
        for extra in [
            serde_json::json!({"suggested_response":"contain"}),
            serde_json::json!({"suggested_response":null}),
            serde_json::json!({"executable":"fixture"}),
            serde_json::json!({"bound_evidence":"ff".repeat(32)}),
            serde_json::json!({}),
        ] {
            let dir = tempfile::tempdir()?;
            let current = Arc::new(AtomicBool::new(true));
            let check = Arc::clone(&current);
            let mut verdict: serde_json::Value =
                serde_json::from_str(&fixture_verdict(&"ab".repeat(32)))?;
            let fields = extra.as_object().ok_or_else(invalid)?;
            verdict
                .as_object_mut()
                .ok_or_else(invalid)?
                .extend(fields.clone());
            let response = harw_core::ModelResponse::text(verdict.to_string());
            let owner =
                advisory_fixture(dir.path(), response, ("fixture", "explicit"), move || {
                    check.load(Ordering::Acquire)
                })?;
            let work = prepared_work(&owner, dir.path())?;
            let outcome = owner.execute(work, CancelToken::new()).await;
            assert!(outcome.result.is_ok());
            if fields.is_empty() {
                current.store(false, Ordering::Release);
            }
            assert!(owner.complete(outcome)?.is_none());
            assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn forged_digest_is_terminal_without_a_persisted_verdict()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reply = fixture_verdict(&"ff".repeat(32));
        let owner = triage_fixture(
            dir.path(),
            Arc::new(harw_core::EchoModelProvider::new(reply)),
        )?;
        let work = prepared_work(&owner, dir.path())?;
        let outcome = owner.execute(work, CancelToken::new()).await;
        assert!(outcome.result.is_ok());
        assert!(owner.complete(outcome)?.is_none());
        assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        let live = owner.live.lock().map_err(|_| invalid())?;
        assert_eq!(
            live.header
                .progress
                .committed
                .as_ref()
                .map(|cursor| cursor.seq),
            Some(1)
        );
        assert!(matches!(
            live.header
                .progress
                .recent_terminal
                .back()
                .map(|row| &row.disposition),
            Some(Disposition::Failed)
        ));
        Ok(())
    }

    #[test]
    fn restart_reconciles_exact_attempt_without_another_append()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reply = fixture_verdict(&"ab".repeat(32));
        let owner = triage_fixture(
            dir.path(),
            Arc::new(harw_core::EchoModelProvider::new(reply.clone())),
        )?;
        let work = prepared_work(&owner, dir.path())?;
        let store = owner.verdict_store();
        let metrics = owner.metrics.as_ref().ok_or_else(invalid)?;
        let sink = ObservedVerdictSink::new(store.clone(), Arc::clone(metrics))
            .with_attempt(work.attempt.id);
        let binding = VerdictBinding {
            finding_id: work.attempt.finding,
            record_digest: work.attempt.digest,
        };
        let written = accept_security_verdict(
            &reply,
            &binding,
            Some("fixture/explicit"),
            &harw_types::SystemClock,
            &sink,
        )?
        .verdict_ref();
        drop(owner);
        let restored = fixture(dir.path())?;
        restored.recover()?;
        let live = restored.live.lock().map_err(|_| invalid())?;
        assert_eq!(live.dispatcher.queue_len(), 0);
        assert_eq!(
            live.header
                .progress
                .committed
                .as_ref()
                .map(|cursor| cursor.seq),
            Some(1)
        );
        assert_eq!(store.verify_chain()?.last, Some(written));
        assert_eq!(store.verify_chain()?.records, 1);
        Ok(())
    }

    struct MutationAttempt;
    impl harw_core::ModelProvider for MutationAttempt {
        fn respond(&self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'_> {
            Box::pin(async move {
                assert_eq!(
                    request.provider_id.as_ref().map(|id| id.as_str()),
                    Some("fixture")
                );
                assert_eq!(
                    request.model_id.as_ref().map(|id| id.as_str()),
                    Some("explicit")
                );
                let expected = harw_registry_defaults::profile::DOD_TRIAGE_ROLE_TOOLS;
                assert_eq!(request.tools.len(), expected.len());
                assert!(
                    request
                        .tools
                        .iter()
                        .all(|tool| expected.contains(&tool.name()))
                );
                let mut reply = harw_core::ModelResponse::text("");
                reply.usage.output_tokens = 20;
                reply.tool_calls.push(harw_tools::ToolCall {
                    id: harw_types::ToolCallId::from_str("fixture-mutation"),
                    name: harw_tools::ToolName::new("shell.exec"),
                    arguments: serde_json::json!({}),
                });
                Ok(reply)
            })
        }
    }

    #[tokio::test]
    async fn explicit_model_receives_only_read_tools_and_cannot_invoke_mutation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = triage_fixture(dir.path(), Arc::new(MutationAttempt))?;
        let work = prepared_work(&owner, dir.path())?;
        let outcome = owner.execute(work, CancelToken::new()).await;
        assert_eq!(outcome.result, Err("unavailable triage tool requested"));
        assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        Ok(())
    }

    fn loopback_config(
        home: &Path,
        listener: &tokio::net::TcpListener,
    ) -> Result<harw_config::ResolvedConfig, Box<dyn std::error::Error>> {
        let providers = home.join("providers");
        fs::create_dir(&providers)?;
        fs::write(
            providers.join("fixture.toml"),
            format!(
                "name = \"fixture\"\napi = \"openai-chat\"\nbase_url = \"http://{}/v1\"\nauth_header = \"none\"\nmodels = [\"explicit\"]\n",
                listener.local_addr()?,
            ),
        )?;
        let mut config = harw_config::discover_config(&[home.to_path_buf()])?;
        config.harness.default_provider = Some("fixture".into());
        config.harness.default_model = Some("explicit".into());
        Ok(config)
    }

    #[tokio::test]
    async fn advisory_withdrawal_before_dispatch_sends_no_http_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut config = loopback_config(dir.path(), &listener)?;
        config.dod.dispatch.owner = true;
        config.dod.triage.model = Some("fixture/explicit".into());
        let allowed = Arc::new(AtomicBool::new(true));
        let current = Arc::clone(&allowed);
        let mut owner = fixture(dir.path())?;
        owner.route = DodRoute::Triage(DodTriageSpawner::test_advisory_backend(
            &config,
            dir.path(),
            move || current.load(Ordering::Acquire),
        )?);
        let work = prepared_work(&owner, dir.path())?;
        allowed.store(false, Ordering::Release);
        let outcome = tokio::time::timeout(
            Duration::from_secs(4),
            owner.execute(work, CancelToken::new()),
        )
        .await?;
        assert_eq!(outcome.result, Err(EGRESS_UNAVAILABLE));
        assert!(!outcome.retry);
        assert!(
            tokio::time::timeout(Duration::from_millis(75), listener.accept())
                .await
                .is_err()
        );
        assert!(owner.complete(outcome)?.is_none());
        assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        Ok(())
    }

    #[tokio::test]
    async fn policy_withdrawal_between_tool_rounds_prevents_a_second_http_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_provider_http::{ExactRequestAdmission, build_exact_backend_with_admission};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let config = loopback_config(dir.path(), &listener)?;

        let allowed = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&allowed);
        let provider = build_exact_backend_with_admission(
            &config,
            "fixture",
            dir.path(),
            None,
            None,
            Some(ExactRequestAdmission::new(move || {
                check.load(Ordering::Acquire)
            })),
        )?;
        let owner = triage_fixture(dir.path(), Arc::from(provider))?;
        let work = prepared_work(&owner, dir.path())?;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut header = String::new();
            let mut body_len = None;
            while socket.read_line(&mut header).await? != 0 && header != "\r\n" {
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        body_len = value.trim().parse::<usize>().ok();
                    }
                }
                header.clear();
            }
            let mut body = vec![0; body_len.ok_or_else(invalid)?];
            socket.read_exact(&mut body).await?;
            assert_eq!(header, "\r\n");
            let request: serde_json::Value =
                serde_json::from_slice(&body).map_err(io::Error::other)?;
            assert!(
                request["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| {
                        tool.pointer("/function/name")
                            .and_then(serde_json::Value::as_str)
                            == Some("dod_status")
                    }))
            );
            let reply = serde_json::json!({
                "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                    "role": "assistant", "tool_calls": [{"id": "fixture-read", "type": "function",
                      "function": {"name": "dod_status", "arguments": "{}"}}],
                }}],
                "usage": {"prompt_tokens": 25, "completion_tokens": 5, "total_tokens": 30}
            })
            .to_string();
            // The first HTTP request reached the provider. The next tool
            // round must observe withdrawal before it reaches the socket.
            allowed.store(false, Ordering::Release);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len(),
            );
            socket.get_mut().write_all(response.as_bytes()).await?;
            Ok::<_, io::Error>(listener)
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(4),
            owner.execute(work, CancelToken::new()),
        )
        .await?;
        assert_eq!(outcome.result, Err(EGRESS_UNAVAILABLE));
        assert!(!outcome.retry);
        let listener = server.await??;
        assert!(
            tokio::time::timeout(Duration::from_millis(75), listener.accept())
                .await
                .is_err()
        );
        assert!(owner.complete(outcome)?.is_none());
        assert_eq!(owner.route_status(), EGRESS_UNAVAILABLE);
        assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        Ok(())
    }

    struct StalledProvider;
    impl harw_core::ModelProvider for StalledProvider {
        fn respond(&self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn monotonic_deadline_stops_a_stalled_provider_without_an_extra_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = triage_fixture(dir.path(), Arc::new(StalledProvider))?;
        let mut work = prepared_work(&owner, dir.path())?;
        work.deadline = tokio::time::Instant::now();
        let cancel = CancelToken::new();
        let outcome = owner.execute(work, cancel.clone()).await;
        assert_eq!(outcome.result, Err("triage deadline exhausted"));
        assert_eq!(cancel.reason(), Some(CancelReason::Budget));
        assert!(!outcome.retry);
        assert!(owner.complete(outcome)?.is_none());
        assert_eq!(owner.verdict_store().verify_chain()?.records, 0);
        Ok(())
    }

    #[test]
    fn receipt_lookup_extends_beyond_the_display_window_and_is_actor_bound()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = fixture(dir.path())?;
        owner.ingest(tail(Vec::new()), 100)?;
        let ticket = wire::QuestionTicket {
            owner_epoch: owner
                .live
                .lock()
                .map_err(|_| invalid())?
                .header
                .epoch
                .clone(),
            finding_id: FINDING.into(),
            record_digest: "ab".repeat(32),
            revision: 1,
        };
        let oldest = FindingId::new().to_string();
        {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            for index in 0..=wire::MAX_RECENT_ANSWERS {
                let request = wire::AnswerRequest {
                    request_id: if index == 0 {
                        oldest.clone()
                    } else {
                        FindingId::new().to_string()
                    },
                    ticket: ticket.clone(),
                    answer: wire::TriageAnswer::AllowCurrent,
                };
                live.header.receipts.push(Receipt {
                    actor: ACTOR.into(),
                    result: wire::AnswerReceipt {
                        request,
                        accepted_unix: index as i64,
                        disposition: wire::AnswerDisposition::SkippedCurrentTriage,
                    },
                });
            }
            owner.persist(&mut live)?;
        }
        drop(owner);
        let restored = fixture(dir.path())?;
        let query = wire::SnapshotRequest {
            include_inbox: true,
            receipt_request_id: Some(oldest.clone()),
            ..wire::SnapshotRequest::default()
        };
        let visible = restored.inbox_query(101, &query, true, Some(ACTOR), true)?;
        assert!(!visible.source_current);
        assert_eq!(
            visible
                .receipt
                .as_ref()
                .map(|receipt| &receipt.request.request_id),
            Some(&oldest)
        );
        assert!(
            !visible
                .recent_answers
                .iter()
                .any(|receipt| receipt.request.request_id == oldest)
        );
        let foreign = restored.inbox_query(101, &query, true, Some(&"23".repeat(32)), true)?;
        assert!(foreign.receipt.is_none());
        assert!(foreign.recent_answers.is_empty());
        Ok(())
    }

    #[test]
    fn read_projection_keeps_receipts_actor_scoped_and_hides_questions_on_a_bad_sample()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = fixture(dir.path())?;
        owner.ingest(tail(Vec::new()), 100)?;
        owner.ingest(tail(vec![line(1, 4)?]), 101)?;
        let ticket = owner.inbox(101)?.questions[0].ticket.clone();
        let scoped = |tenant: &str| {
            ContentDigest::of(format!("harw.dod.unix-answer/v1\n12345\n{tenant}").as_bytes())
                .to_string()
        };
        let local = scoped("tenant-a");
        let actors = [&local, &scoped("tenant-b"), &ACTOR.to_owned()];
        let mut ids = Vec::new();
        {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            for actor in actors {
                let request_id = FindingId::new().to_string();
                live.header.receipts.push(Receipt {
                    actor: actor.clone(),
                    result: wire::AnswerReceipt {
                        request: wire::AnswerRequest {
                            request_id: request_id.clone(),
                            ticket: ticket.clone(),
                            answer: wire::TriageAnswer::AllowCurrent,
                        },
                        accepted_unix: 100,
                        disposition: wire::AnswerDisposition::SkippedCurrentTriage,
                    },
                });
                ids.push(request_id);
            }
        }
        let query = wire::SnapshotRequest {
            include_inbox: true,
            receipt_request_id: Some(ids[0].clone()),
            ..Default::default()
        };
        let read_only = owner.inbox_query(101, &query, true, None, true)?;
        assert!(read_only.source_current);
        assert!(read_only.recent_answers.is_empty() && read_only.receipt.is_none());

        // The gateway's sample fails before the background owner has polled again.
        assert!(owner.ready());
        let stale = owner.inbox_query(101, &query, true, Some(&local), false)?;
        assert!(!stale.source_current);
        assert!(stale.questions.is_empty() && stale.question_next.is_none());
        assert_eq!(stale.pending_total, 1);
        assert!(
            stale
                .journal
                .is_some_and(|journal| !journal.rows.is_empty())
        );
        assert_eq!(stale.recent_answers.len(), 1);
        assert_eq!(stale.recent_answers[0].request.request_id, ids[0]);
        assert_eq!(stale.receipt, stale.recent_answers.first().cloned());
        Ok(())
    }

    #[test]
    fn blocked_store_preserves_the_pending_attempt_and_source_cursor()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let reply = fixture_verdict(&"ab".repeat(32));
        let owner = triage_fixture(
            dir.path(),
            Arc::new(harw_core::EchoModelProvider::new(reply.clone())),
        )?;
        let work = prepared_work(&owner, dir.path())?;
        fs::write(owner.ns.root_path().join("dod"), b"blocked store")?;
        assert!(
            owner
                .complete(Finished {
                    work,
                    result: Ok(reply),
                    retry: false
                })
                .is_err()
        );
        let live = owner.live.lock().map_err(|_| invalid())?;
        assert!(live.header.progress.committed.is_none());
        assert_eq!(live.header.progress.attempts.len(), 1);
        Ok(())
    }

    /// Separate legacy home, provisioned host root, and Sentinel export.
    pub(super) struct Migration {
        pub(super) home: tempfile::TempDir,
        pub(super) host: tempfile::TempDir,
        pub(super) export: tempfile::TempDir,
        pub(super) uid: u32,
        pub(super) now: i64,
    }

    impl Migration {
        pub(super) fn new() -> io::Result<Self> {
            use std::os::unix::fs::DirBuilderExt as _;
            let host = tempfile::tempdir()?;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(host.path().join(HOST_OWNER))?;
            let export = tempfile::tempdir()?;
            Ok(Self {
                home: tempfile::tempdir()?,
                host,
                uid: export.path().metadata()?.uid(),
                export,
                now: OffsetDateTime::now_utc().unix_timestamp(),
            })
        }

        /// A row that `initialize` accepts under the real clock.
        pub(super) fn row(&self, seq: u64) -> io::Result<FindingLine> {
            let mut row = line(seq, 4)?;
            row.observed_at =
                OffsetDateTime::from_unix_timestamp(self.now).map_err(io::Error::other)?;
            Ok(row)
        }

        pub(super) fn write_export(dir: &Path, rows: &[FindingLine]) -> io::Result<()> {
            use std::os::unix::fs::PermissionsExt as _;
            let mut bytes = Vec::new();
            for row in rows {
                serde_json::to_writer(&mut bytes, row)?;
                bytes.push(b'\n');
            }
            let path = dir.join("findings.jsonl");
            fs::write(&path, bytes)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        }

        pub(super) fn source(&self, dir: &Path, host: &str) -> io::Result<DodSystemSource> {
            let host = harw_types::HostId::try_from_str(host).map_err(|_| invalid())?;
            DodSystemSource::open_verified(dir, self.uid, host)
        }

        /// The legacy owner under the uid of the export, unlike `fixture`.
        pub(super) fn legacy(&self) -> io::Result<DodWatch> {
            let (ns, created) = Namespace::claim(self.home.path())?;
            DodWatch::open_claimed(ns, created, self.uid, self.uid)
        }

        /// Leave one open question for the first row in the legacy namespace.
        pub(super) fn legacy_question(&self) -> io::Result<()> {
            let owner = self.legacy()?;
            owner.ingest(tail(Vec::new()), self.now)?;
            owner.ingest(tail(vec![self.row(1)?]), self.now)
        }

        pub(super) fn legacy_state(&self) -> PathBuf {
            self.home.path().join("dod").join(ROOT).join(STATE)
        }

        pub(super) fn claim_host(&self) -> io::Result<(Namespace, bool)> {
            Namespace::claim_root(
                self.host.path().to_path_buf(),
                File::from(open_dir_nofollow(self.host.path())?),
                HOST_OWNER,
                Some(self.host.path().metadata()?.uid()),
            )
        }

        fn migrate(&self, source: &DodSystemSource) -> io::Result<(Header, Dispatcher)> {
            let (legacy, _) = Namespace::claim(self.home.path())?;
            let (ns, created) = self.claim_host()?;
            initialize(&ns, created, Some(&legacy), source, config())
        }

        fn assert_refused(&self, source: &DodSystemSource, reason: &str) -> io::Result<()> {
            let before = fs::read(self.legacy_state())?;
            let error = self.migrate(source).err().ok_or_else(invalid)?;
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), reason);
            let state = self.host.path().join(HOST_OWNER).join(ROOT).join(STATE);
            assert!(!state.try_exists()?);
            assert_eq!(fs::read(self.legacy_state())?, before);
            Ok(())
        }
    }

    #[test]
    fn legacy_migration_keeps_history_and_marks_the_coverage_gap()
    -> Result<(), Box<dyn std::error::Error>> {
        let setup = Migration::new()?;
        let first = setup.row(1)?;
        let mut second = setup.row(2)?;
        second.finding_id = FindingId::new();
        second.record_digest = Some("cd".repeat(32));
        second.dedup_key = Some("cd".repeat(16));
        let owner = setup.legacy()?;
        owner.ingest(tail(Vec::new()), setup.now)?;
        owner.ingest(tail(vec![first.clone()]), setup.now)?;
        let page = owner.inbox(setup.now)?;
        let request = wire::AnswerRequest {
            request_id: FindingId::new().to_string(),
            ticket: page.questions.first().ok_or_else(invalid)?.ticket.clone(),
            answer: wire::TriageAnswer::AllowCurrent,
        };
        {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            owner.commit_answer(&mut live, ACTOR, request.clone(), setup.now, &|| true)?;
        }
        let rows = vec![first, second];
        owner.ingest(tail(rows.clone()), setup.now)?;
        let (before, questions) = {
            let live = owner.live.lock().map_err(|_| invalid())?;
            (
                live.header.clone(),
                live.dispatcher.pending_questions(setup.now),
            )
        };
        assert_eq!(questions.len(), 1);
        assert!(!before.coverage_gap && before.source.is_none());
        assert_eq!(before.ingest.as_ref().map(|cursor| cursor.seq), Some(2));
        assert_eq!(
            before.progress.committed.as_ref().map(|cursor| cursor.seq),
            Some(1)
        );
        drop(owner);

        Migration::write_export(setup.export.path(), &rows)?;
        let source = setup.source(setup.export.path(), "host-a")?;
        let legacy_bytes = fs::read(setup.legacy_state())?;
        let (header, dispatcher) = setup.migrate(&source)?;
        assert_eq!(header.epoch, before.epoch);
        assert_eq!(header.ingest, before.ingest);
        assert_eq!(header.progress.committed, before.progress.committed);
        assert_eq!(header.source.as_ref(), Some(&source.identity));
        assert_eq!(dispatcher.pending_questions(setup.now), questions);
        assert_eq!(header.receipts.len(), 1);
        assert_eq!(header.receipts[0].actor, ACTOR);
        assert_eq!(header.receipts[0].result.request, request);
        assert!(header.coverage_gap);
        assert!(header.journal.starts_with(&before.journal));
        assert_eq!(header.journal.len(), before.journal.len() + 1);
        let last = header.journal.last().ok_or_else(invalid)?;
        assert_eq!(last.kind, wire::DispatchEventKind::SourceGap);
        assert_eq!(last.detail.as_deref(), Some("legacy-terminal-coverage"));
        assert_eq!(fs::read(setup.legacy_state())?, legacy_bytes);

        // The next start loads the migrated state instead of migrating again.
        let (legacy, _) = Namespace::claim(setup.home.path())?;
        let (ns, created) = setup.claim_host()?;
        assert!(!created);
        let (again, _) = initialize(&ns, created, Some(&legacy), &source, config())?;
        assert_eq!(again.epoch, before.epoch);
        assert_eq!(again.journal_head, header.journal_head);
        Ok(())
    }

    #[test]
    fn legacy_migration_refuses_an_unconfirmed_cursor_or_question()
    -> Result<(), Box<dyn std::error::Error>> {
        let setup = Migration::new()?;
        setup.legacy_question()?;
        let source = setup.source(setup.export.path(), "host-a")?;
        Migration::write_export(setup.export.path(), &[setup.row(2)?])?;
        setup.assert_refused(
            &source,
            "legacy DoD cursor cannot be bound to this installation",
        )?;
        // The position matches, but the question was asked about another record.
        let mut changed = setup.row(1)?;
        changed.record_digest = Some("cd".repeat(32));
        Migration::write_export(setup.export.path(), &[changed])?;
        setup.assert_refused(
            &source,
            "legacy DoD questions cannot be bound to this installation",
        )?;
        Ok(())
    }

    #[test]
    fn legacy_migration_refuses_a_recorded_foreign_source() -> Result<(), Box<dyn std::error::Error>>
    {
        let setup = Migration::new()?;
        setup.legacy_question()?;
        let replaced = tempfile::tempdir()?;
        for dir in [setup.export.path(), replaced.path()] {
            Migration::write_export(dir, &[setup.row(1)?])?;
        }
        let source = setup.source(setup.export.path(), "host-a")?;
        {
            let owner = setup.legacy()?;
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            live.header.source = Some(source.identity.clone());
            owner.persist(&mut live)?;
        }
        let reason = "legacy DoD source belongs to another installation";
        setup.assert_refused(&setup.source(setup.export.path(), "host-b")?, reason)?;
        // The same rows in another export directory are still another source.
        setup.assert_refused(&setup.source(replaced.path(), "host-a")?, reason)?;
        let (header, _) = setup.migrate(&source)?;
        assert_eq!(header.source.as_ref(), Some(&source.identity));
        Ok(())
    }

    #[test]
    fn legacy_migration_closes_an_attempt_in_flight_without_running_it_again()
    -> Result<(), Box<dyn std::error::Error>> {
        let setup = Migration::new()?;
        let mut owner = setup.legacy()?;
        owner.route = DodRoute::Triage(DodTriageSpawner::test_provider(
            setup.home.path(),
            Arc::new(harw_core::EchoModelProvider::default()),
        )?);
        let attempt = prepared_work(&owner, setup.home.path())?.attempt;
        drop(owner);

        Migration::write_export(setup.export.path(), &[setup.row(1)?])?;
        let source = setup.source(setup.export.path(), "host-a")?;
        let (header, mut dispatcher) = setup.migrate(&source)?;
        assert!(header.progress.attempts.is_empty());
        assert_eq!(dispatcher.queue_len(), 0);
        assert_eq!(dispatcher.in_flight_len(), 0);
        let terminal = header.progress.recent_terminal.back().ok_or_else(invalid)?;
        assert_eq!(terminal.finding, attempt.finding);
        assert!(matches!(terminal.disposition, Disposition::Failed));
        assert!(header.journal.iter().any(|row| {
            row.kind == wire::DispatchEventKind::Notice
                && row.detail.as_deref() == Some("legacy-attempt-unresolved")
                && row.finding_id.as_deref() == Some(attempt.finding.as_str())
        }));
        assert!(header.coverage_gap);
        assert_eq!(dispatcher.counters().failed, 1);
        assert_eq!(dispatcher.counters().completed, 0);

        // The same dedup key without a material change is triaged as a new job.
        let mut again = setup.row(2)?;
        again.finding_id = FindingId::new();
        again.dispatch.as_mut().ok_or_else(invalid)?.loopback = false;
        let actions = dispatcher.offer(project(&again).ok_or_else(invalid)?, setup.now);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, DispatchAction::EnqueuedTriage { .. }))
        );
        assert_eq!(dispatcher.queue_len(), 1);
        Ok(())
    }

    #[test]
    fn failing_a_restored_job_keeps_the_more_urgent_queued_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut dispatcher = Dispatcher::new(config())?;
        let mut target = line(1, 4)?;
        target.dispatch.as_mut().ok_or_else(invalid)?.loopback = false;
        let mut other = target.clone();
        other.finding_id = FindingId::new();
        other.severity = ImpactSeverity::High;
        other.record_digest = Some("cd".repeat(32));
        other.dedup_key = Some("cd".repeat(16));
        for row in [&target, &other] {
            dispatcher.offer(project(row).ok_or_else(invalid)?, 100);
        }
        let job_of = |dispatcher: &Dispatcher, row: &FindingLine| {
            let digest = row.record_digest.as_deref()?;
            dispatcher.job_for_member(row.finding_id.as_str(), digest)
        };
        let failed = job_of(&dispatcher, &target).ok_or_else(invalid)?;
        let kept = job_of(&dispatcher, &other).ok_or_else(invalid)?;
        assert_ne!(failed, kept);
        let mut dispatcher = fail_restored(dispatcher, config(), std::iter::once(failed), 100)?;
        assert_eq!(dispatcher.config(), &config());
        assert_eq!(job_of(&dispatcher, &target), None);
        assert_eq!(dispatcher.queue_len(), 1);
        assert_eq!(dispatcher.in_flight_len(), 0);
        assert_eq!(dispatcher.counters().failed, 1);
        let next = dispatcher.next_triage(100).ok_or_else(invalid)?;
        assert_eq!(next.job_id(), kept);
        Ok(())
    }

    #[test]
    fn a_handed_over_legacy_state_is_never_claimed_again() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        drop(fixture(temp.path())?);
        let mark = temp
            .path()
            .join("dod")
            .join(ROOT)
            .join(handoff::HANDED_OVER);
        fs::write(mark, b"{}")?;
        let error = Namespace::claim(temp.path()).err().ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "legacy DoD state was handed over to the installed owner"
        );
        Ok(())
    }

    #[test]
    fn corrupted_state_is_not_silently_reset() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        drop(owner);
        fs::write(temp.path().join("dod").join(ROOT).join(STATE), b"corrupt")?;
        assert!(fixture(temp.path()).is_err());
        Ok(())
    }
}
