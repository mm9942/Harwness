//! Unprivileged, durable owner of the dispatcher for one configured Harw home.
//!
//! The installed Sentinel export is the only dispatcher input. No raw spool, Warden,
//! generic command, model approval, or privileged dependency is admitted.
//! The ingest cursor acknowledges durable routing state, NOT a completed
//! model verdict. The opt-in advisory worker owns its separate terminal outcome.
mod advisory;
mod defense_audit;
pub use advisory::DodAdvisoryWorker;
pub use defense_audit::checked_defense_audit;

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use harw_dod_client::{
    FindingHardness, FindingKind, FindingLine, FindingsCursor, FindingsTail,
    HealthReport, MAX_TAIL_BYTES, SYSTEM_EXPORT_DIR,
};
use harw_dod_client::findings::VerifiedFindingsExport;
use harw_dod_dispatch::{
    AskAnswer, AskTicket, DispatchAction, DispatchConfig, DispatchFinding,
    DispatchState, Dispatcher, Hardness, Severity, TriageFingerprint,
};
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_owned_directory, ensure_private_regular,
    mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at, write_atomic,
};
use harw_protocol::{PortError, dod as wire};
use harw_types::{ContentDigest, FindingId, ImpactSeverity};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

const ROOT: &str = "watch-v1";
const LOCK: &str = "owner.lock";
const STATE: &str = "state.v1";
const MAX_STATE: usize = 32 * 1024 * 1024;
const MAX_HEADER: usize = 512 * 1024;
const FRESH: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(5);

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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    epoch: String,
    sentinel_uid: u32,
    initialized: bool,
    ingest: Option<FindingsCursor>,
    coverage_gap: bool,
    skipped_unattributed: u64,
    dispatcher_digest: String,
    receipts: Vec<Receipt>,
    #[serde(default)]
    journal_head: u64,
    #[serde(default)]
    journal: Vec<wire::DispatchEventRow>,
}

impl Header {
    fn fresh(uid: u32) -> Self {
        Self {
            format: 1, epoch: FindingId::new().to_string(), sentinel_uid: uid,
            initialized: false, ingest: None, coverage_gap: false,
            skipped_unattributed: 0, dispatcher_digest: String::new(), receipts: Vec::new(),
            journal_head: 0, journal: Vec::new(),
        }
    }

    fn validate(&self, uid: u32, dispatcher: &[u8]) -> io::Result<()> {
        let epoch = wire::FeedCursor { instance: self.epoch.clone(), sequence: 1 };
        if self.format != 1 || !epoch.valid() || self.sentinel_uid != uid
            || self.dispatcher_digest != ContentDigest::of(dispatcher).to_string()
            || self.receipts.len() > wire::MAX_RECEIPTS
            || self.journal.len() > wire::MAX_DISPATCH_HISTORY
            || self.journal_head >= u64::MAX - 1_000_000
            || self.journal_head < self.journal.len() as u64
            || self.journal.last().map_or(self.journal_head != 0, |row| row.sequence != self.journal_head)
            || self.journal.iter().any(|row| !row.valid())
            || self.journal.windows(2).any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
            || (!self.initialized && (self.ingest.is_some() || !self.receipts.is_empty()))
            || self.ingest.as_ref().is_some_and(|c| {
                let cursor = wire::FeedCursor { instance: c.instance.clone(), sequence: c.seq };
                !cursor.valid()
            })
        {
            return Err(invalid());
        }
        let mut keys = std::collections::BTreeSet::new();
        for row in &self.receipts {
            if row.actor.len() != 64 || !row.actor.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                || row.result.validate().is_err() || row.result.request.ticket.owner_epoch != self.epoch
                || !keys.insert((&row.actor, &row.result.request.request_id))
            { return Err(invalid()); }
        }
        Ok(())
    }

    fn record(&mut self, now: i64, kind: wire::DispatchEventKind, finding: Option<&str>,
        job: Option<u64>, related: Option<u64>, incident: Option<u64>,
        detail: Option<&str>, severity: Option<&str>) {
        // Loading rejects the exhaustion boundary; one poll is bounded.
        // On reaching the boundary save fails and poisons the owner.
        self.journal_head = self.journal_head.saturating_add(1);
        if self.journal.len() == wire::MAX_DISPATCH_HISTORY { self.journal.remove(0); }
        self.journal.push(wire::DispatchEventRow {
            sequence: self.journal_head, at_unix: now, kind,
            finding_id: finding.filter(|id| harw_dod_dispatch::is_uuid_v4(id)).map(str::to_owned),
            job_id: job, related_job_id: related, incident_id: incident,
            detail: detail.map(str::to_owned), severity: severity.map(str::to_owned),
        });
    }

    fn record_actions(&mut self, now: i64, trigger: Option<&str>, actions: &[DispatchAction]) {
        use wire::DispatchEventKind as K;
        for action in actions {
            match action {
                DispatchAction::Notify { finding_id, severity, rule_id } =>
                    self.record(now, K::Notice, Some(finding_id), None, None, None, Some(rule_id), Some(severity.as_str())),
                DispatchAction::EnqueuedTriage { job_id, role } =>
                    self.record(now, K::Queued, trigger, Some(job_id.as_u64()), None, None, Some(role.role_name()), None),
                DispatchAction::AskUser { finding_id } =>
                    self.record(now, K::QuestionOpened, Some(finding_id), None, None, None, None, None),
                DispatchAction::AskWithdrawn { finding_id } =>
                    self.record(now, K::QuestionWithdrawn, Some(finding_id), None, None, None, None, None),
                DispatchAction::Dropped { finding_id, reason } =>
                    self.record(now, K::Dropped, Some(finding_id), None, None, None, Some(reason.as_str()), None),
                DispatchAction::Starved { cause, .. } => {
                    let detail = match cause {
                        harw_dod_dispatch::StarvedCause::Breaker => "breaker",
                        harw_dod_dispatch::StarvedCause::PartitionBudget => "partition-budget",
                        harw_dod_dispatch::StarvedCause::UidReserve => "uid-reserve",
                        harw_dod_dispatch::StarvedCause::GlobalBudget => "global-budget",
                        harw_dod_dispatch::StarvedCause::ReserveExhausted => "reserve-exhausted",
                    };
                    self.record(now, K::Starved, trigger, None, None, None, Some(detail), Some("high"));
                }
                DispatchAction::Grouped { incident_id, finding_id } =>
                    self.record(now, K::Grouped, Some(finding_id), None, None, Some(incident_id.as_u64()), None, None),
                DispatchAction::Merged { from, into } =>
                    self.record(now, K::Merged, trigger, Some(from.as_u64()), Some(into.as_u64()), None, None, None),
            }
        }
    }

    fn journal_page(&self, after: Option<&wire::DispatchJournalCursor>) -> wire::DispatchJournalPage {
        let oldest = self.journal.first().map_or(0, |row| row.sequence.saturating_sub(1));
        let continuous = after.filter(|cursor| cursor.owner_epoch == self.epoch
            && cursor.sequence >= oldest && cursor.sequence <= self.journal_head);
        let gap = after.is_some() && continuous.is_none();
        let start = continuous.map_or_else(
            || self.journal.len().saturating_sub(wire::MAX_RECENT_DISPATCH),
            |cursor| self.journal.partition_point(|row| row.sequence <= cursor.sequence),
        );
        let rows: Vec<_> = self.journal.iter().skip(start).take(wire::MAX_RECENT_DISPATCH).cloned().collect();
        let next_sequence = rows.last().map_or(self.journal_head, |row| row.sequence);
        wire::DispatchJournalPage {
            retained_total: self.journal.len() as u32,
            head_sequence: self.journal_head,
            next_sequence, gap, more: next_sequence < self.journal_head, rows,
        }
    }
}

struct Namespace {
    home_path: PathBuf,
    home: File,
    dod: File,
    root: File,
    lock: File,
}
fn private(dir: &File) -> io::Result<()> {
    ensure_owned_directory(dir)?;
    if dir.metadata()?.mode() & 0o077 != 0 { return Err(invalid()); }
    Ok(())
}

impl Namespace {
    fn claim(home_path: &Path) -> io::Result<(Self, bool)> {
        let home_path = home_path.canonicalize()?;
        let home = File::from(open_dir_nofollow(&home_path)?);
        ensure_owned_directory(&home)?;
        if mkdir_at(home.as_fd(), Path::new("dod"), 0o700)? { home.sync_all()?; }
        let dod = open_dir_at(home.as_fd(), Path::new("dod"))?;
        ensure_owned_directory(&dod)?;
        let created = mkdir_at(dod.as_fd(), Path::new(ROOT), 0o700)?;
        let root = open_dir_at(dod.as_fd(), Path::new(ROOT))?;
        private(&root)?;
        let mode = if created {
            OpenMode { read: true, ..OpenMode::write_create_new(0o600) }
        } else {
            OpenMode::read_write()
        };
        let lock = open_beneath(root.as_fd(), Path::new(LOCK), mode)?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, "DoD owner already active"),
            std::fs::TryLockError::Error(error) => error,
        })?;
        let ns = Self { home_path, home, dod, root, lock };
        ns.confirm()?;
        if created {
            ns.lock.sync_all()?;
            ns.root.sync_all()?;
            ns.dod.sync_all()?;
        }
        Ok((ns, created))
    }

    fn confirm(&self) -> io::Result<()> {
        ensure_owned_directory(&self.home)?;
        ensure_owned_directory(&self.dod)?;
        private(&self.root)?;
        ensure_private_regular(&self.lock)?;
        let actual = File::from(open_dir_nofollow(&self.home_path)?).metadata()?;
        let expected = self.home.metadata()?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino())
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(self.home.as_fd(), Path::new("dod"), &self.dod)?
            || !same_file_at(self.dod.as_fd(), Path::new(ROOT), &self.root)?
            || !same_file_at(self.root.as_fd(), Path::new(LOCK), &self.lock)?
        { return Err(invalid()); }
        Ok(())
    }

    fn load(&self, uid: u32) -> io::Result<(Header, Dispatcher)> {
        self.confirm()?;
        let file = open_beneath(self.root.as_fd(), Path::new(STATE), OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 || meta.len() > MAX_STATE as u64 { return Err(invalid()); }
        let mut bytes = Vec::new();
        file.take(MAX_STATE as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STATE { return Err(invalid()); }
        let split = bytes.iter().position(|byte| *byte == b'\n').ok_or_else(invalid)?;
        if split > MAX_HEADER { return Err(invalid()); }
        let header: Header = serde_json::from_slice(&bytes[..split]).map_err(|_| invalid())?;
        let state = &bytes[split + 1..];
        header.validate(uid, state)?;
        let dispatch = DispatchState::from_json_bounded(state).map_err(|_| invalid())?;
        let dispatch = Dispatcher::restore(config(), dispatch).map_err(|_| invalid())?;
        Ok((header, dispatch))
    }

    fn save(&self, header: &Header, dispatcher: &Dispatcher) -> io::Result<()> {
        self.confirm()?;
        let state = dispatcher.snapshot().to_json().map_err(|_| invalid())?;
        if state.len() > MAX_STATE { return Err(invalid()); }
        let mut header = header.clone();
        header.dispatcher_digest = ContentDigest::of(&state).to_string();
        header.validate(header.sentinel_uid, &state)?;
        let mut bytes = serde_json::to_vec(&header).map_err(|_| invalid())?;
        if bytes.len() > MAX_HEADER || bytes.len().saturating_add(1).saturating_add(state.len()) > MAX_STATE {
            return Err(invalid());
        }
        bytes.push(b'\n');
        bytes.extend_from_slice(&state);
        // Same descriptor anchoring used by private remote writer. The
        // directory is private, not writable by the monitored workload.
        let root = PathBuf::from("/proc/self/fd").join(self.root.as_raw_fd().to_string()).join(".");
        let reopened = File::from(open_dir_nofollow(&root)?).metadata()?;
        let pinned = self.root.metadata()?;
        if (reopened.dev(), reopened.ino()) != (pinned.dev(), pinned.ino()) { return Err(invalid()); }
        write_atomic(&root.join(STATE), &bytes, AtomicWriteOptions::private())?;
        self.confirm()
    }
}

// Deployment contract: /var/lib is root-controlled, then the state and
// export directory are owned by the dedicated Sentinel UID. The runtime
// itself must not be root or that UID. The Sentinel remains trusted to
// produce evidence; this is not cryptographic spool verification.
fn protected_dir(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.mode() & 0o022 != 0 { return Err(invalid()); }
    Ok(meta)
}
fn installed_uid(home_uid: u32) -> io::Result<u32> {
    for parent in ["/", "/var", "/var/lib"] {
        if protected_dir(Path::new(parent))?.uid() != 0 { return Err(invalid()); }
    }
    let base = Path::new(SYSTEM_EXPORT_DIR).parent().ok_or_else(invalid)?;
    let uid = protected_dir(base)?.uid();
    if home_uid == 0 || uid == 0 || uid == home_uid || protected_dir(Path::new(SYSTEM_EXPORT_DIR))?.uid() != uid {
        return Err(invalid());
    }
    Ok(uid)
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
        finding_id: line.finding_id.as_str().to_owned(), rule_id: line.rule_id.clone(),
        severity, hardness, kind, dedup_key: line.dedup_key.clone()?,
        cgroup_kid: line.cgroup_kid, uid: origin.uid, sensor: origin.sensor.clone(),
        occurrences: line.occurrences?, observed_at_unix: line.observed_at.unix_timestamp(),
        scope_obfuscated: line.scope_obfuscated, record_digest: line.record_digest.clone(),
        loopback: origin.loopback && line.rule_id == harw_dod_dispatch::RULE_EGRESS_FLOW,
        verified_source: true,
        fingerprint: TriageFingerprint {
            port: line.evidence_card.as_ref().and_then(|card| card.destination).map(|addr| addr.port()),
            ..TriageFingerprint::default()
        },
    })
}

struct Live {
    header: Header,
    dispatcher: Dispatcher,
    last_poll: Option<Instant>,
    poisoned: bool,
}

/// A single cooperating owner per canonical Harw home, not a host-global
/// exclusion against another OS account. The default observer has no executor.
pub struct DodWatch {
    ns: Namespace,
    uid: u32,
    home_uid: u32,
    source: Option<VerifiedFindingsExport>,
    started: AtomicBool,
    live: Mutex<Live>,
}

impl DodWatch {
    pub fn open(home: &Path) -> io::Result<Self> {
        // Refuse an unavailable system deployment before creating state.
        let resolved = home.canonicalize()?;
        let home_file = File::from(open_dir_nofollow(&resolved)?);
        ensure_owned_directory(&home_file)?;
        let home_uid = home_file.metadata()?.uid();
        let uid = installed_uid(home_uid)?;
        let source = VerifiedFindingsExport::open(Path::new(SYSTEM_EXPORT_DIR), uid)
            .map_err(io::Error::other)?;
        let (ns, created) = Namespace::claim(&resolved)?;
        if ns.home.metadata()?.uid() != home_uid { return Err(invalid()); }
        let mut owner = Self::open_claimed(ns, created, uid, home_uid)?;
        owner.source = Some(source);
        Ok(owner)
    }

    fn open_claimed(ns: Namespace, created: bool, uid: u32, home_uid: u32) -> io::Result<Self> {
        let (header, dispatcher) = if created {
            let header = Header::fresh(uid);
            let dispatcher = Dispatcher::new(config()).map_err(|_| invalid())?;
            ns.save(&header, &dispatcher)?;
            (header, dispatcher)
        } else {
            ns.load(uid)?
        };
        Ok(Self {
            ns, uid, home_uid, source: None,
            started: AtomicBool::new(false),
            live: Mutex::new(Live { header, dispatcher, last_poll: None, poisoned: false }),
        })
    }

    /// One supervised task independent of phones and sessions. The owner
    /// stays alive only while the host retains it. No task owns a strong
    /// reference during sleep, and only one blocking poll is in flight.
    pub fn start(self: &Arc<Self>) {
        self.start_with_advisory(None);
    }

    /// The optional worker is an explicitly selected read-only model route.
    /// Calling start twice cannot create a second dispatcher loop.
    pub fn start_with_advisory(self: &Arc<Self>, worker: Option<DodAdvisoryWorker>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let _task = tokio::spawn(async move {
            loop {
                let Some(owner) = weak.upgrade() else { break; };
                let result = tokio::task::spawn_blocking(move || owner.poll()).await;
                if result.is_err() { break; }
                if let Some(worker) = &worker {
                    worker.run_one(&weak).await;
                }
                tokio::time::sleep(POLL).await;
            }
        });
    }

    fn checked_source(&self) -> io::Result<&VerifiedFindingsExport> {
        if installed_uid(self.home_uid)? != self.uid {
            return Err(invalid());
        }
        let source = self.source.as_ref().ok_or_else(invalid)?;
        source.confirm().map_err(io::Error::other)?;
        Ok(source)
    }

    fn checked_tail(
        source: &VerifiedFindingsExport,
        now: OffsetDateTime,
    ) -> io::Result<Option<FindingsTail>> {
        match source.read_tail(MAX_TAIL_BYTES, now) {
            Ok(tail) => Ok(Some(tail)),
            Err(error) if error.is_not_found() && source.verified_empty().map_err(io::Error::other)? => {
                Ok(None)
            }
            Err(error) => Err(io::Error::other(error)),
        }
    }

    /// The same pinned Sentinel directory supplies dispatch and operator observations.
    /// No configured fallback path or request-provided path is accepted here.
    pub fn checked_observation(
        &self,
        now: OffsetDateTime,
    ) -> io::Result<(Option<FindingsTail>, Option<HealthReport>)> {
        let source = self.checked_source()?;
        let findings = Self::checked_tail(source, now)?;
        let health = source.read_health().map_err(io::Error::other)?;
        self.checked_source()?;
        Ok((findings, health))
    }

    fn poll(&self) {
        let result = (|| {
            let source = self.checked_source()?;
            let now = OffsetDateTime::now_utc();
            match Self::checked_tail(source, now)? {
                Some(tail) => self.ingest(tail, now.unix_timestamp()),
                // Only an empty pinned current and retained export can establish
                // the starting baseline. An unreadable source never advances it.
                None => self.ingest_with_source(
                    FindingsTail { lines: Vec::new(), truncated: false },
                    now.unix_timestamp(),
                    false,
                ),
            }
        })();
        if result.is_err() {
            if let Ok(mut live) = self.live.lock() {
                if live.last_poll.take().is_some() {
                    tracing::warn!("DoD watch source or persistence unavailable");
                }
            }
        }
    }

    fn ingest(&self, tail: FindingsTail, now: i64) -> io::Result<()> {
        self.ingest_with_source(tail, now, true)
    }

    fn ingest_with_source(&self, tail: FindingsTail, now: i64, readable: bool) -> io::Result<()> {
        let mut live = self.live.lock().map_err(|_| invalid())?;
        if live.poisoned { return Err(invalid()); }
        self.ns.confirm()?;
        if !readable && live.header.initialized { live.last_poll = None; return Ok(()); }
        let head = tail.lines.iter().rev().find_map(FindingsCursor::of);
        let mut changed = false;
        if !live.header.initialized {
            // On first enable, baseline existing history rather than ask
            // about old loopback traffic. Expose that missing coverage.
            live.header.coverage_gap = tail.truncated || !tail.lines.is_empty();
            if live.header.coverage_gap {
                live.header.record(now, wire::DispatchEventKind::SourceGap, None, None, None, None, Some("initial-baseline"), None);
            }
            live.header.ingest = head;
            live.header.initialized = true;
            changed = true;
        } else {
            let page = harw_dod_client::cursor::replay_page(tail, live.header.ingest.as_ref(), 64);
            if page.gap {
                // Unknown history cannot reopen old questions or charge a
                // partition again. Preserve the gap and start at a new head.
                live.header.coverage_gap = true;
                live.header.record(now, wire::DispatchEventKind::SourceGap, None, None, None, None, Some("cursor-gap"), None);
                live.header.ingest = head;
                changed = true;
            } else if !page.lines.is_empty() {
                for line in &page.lines {
                    if let Some(finding) = project(line) {
                        let trigger = finding.finding_id.clone();
                        let actions = live.dispatcher.offer(finding, now);
                        live.header.record_actions(now, Some(&trigger), &actions);
                    } else {
                        live.header.skipped_unattributed = live.header.skipped_unattributed.saturating_add(1);
                        live.header.record(now, wire::DispatchEventKind::Unattributed, Some(line.finding_id.as_str()), None, None, None, None, None);
                    }
                }
                live.header.ingest = page.cursor;
                changed = true;
            }
        }
        let expired = live.dispatcher.expire_questions(now);
        if !expired.is_empty() {
            live.header.record_actions(now, None, &expired);
            changed = true;
        }
        if changed {
            if let Err(error) = self.ns.save(&live.header, &live.dispatcher) {
                live.poisoned = true;
                live.last_poll = None;
                return Err(error);
            }
        }
        live.last_poll = readable.then(Instant::now);
        Ok(())
    }

    fn current(live: &Live) -> bool {
        !live.poisoned && live.last_poll.is_some_and(|last| last.elapsed() <= FRESH)
    }

    pub fn inbox(&self, now: i64) -> Result<wire::InboxPage, PortError> {
        self.inbox_after(now, None)
    }

    pub fn inbox_after(&self, now: i64, after: Option<&wire::DispatchJournalCursor>) -> Result<wire::InboxPage, PortError> {
        if after.is_some_and(|cursor| !cursor.valid()) { return Err(denied()); }
        self.ns.confirm().map_err(|_| unavailable())?;
        let live = self.live.lock().map_err(|_| unavailable())?;
        if live.poisoned { return Err(unavailable()); }
        let source_current = Self::current(&live);
        let mut pending = live.dispatcher.pending_questions(now);
        pending.sort_by_key(|row| row.ticket.revision);
        let pending_total = pending.len() as u32;
        let questions = if source_current {
            pending.into_iter().take(wire::MAX_QUESTIONS).map(|row| wire::QuestionRow {
                ticket: wire::QuestionTicket {
                    owner_epoch: live.header.epoch.clone(), finding_id: row.ticket.finding_id,
                    record_digest: row.ticket.record_digest, revision: row.ticket.revision,
                },
                severity: row.severity.as_str().into(), sensor: row.sensor, uid: row.uid,
                cgroup_kid: row.cgroup_kid, asked_unix: row.asked_at_unix, expires_unix: row.expires_at_unix,
            }).collect()
        } else { Vec::new() };
        let page = wire::InboxPage {
            owner_epoch: live.header.epoch.clone(), source_current,
            coverage_gap: live.header.coverage_gap, skipped_unattributed: live.header.skipped_unattributed,
            queued: live.dispatcher.queue_len() as u32, in_flight: live.dispatcher.in_flight_len() as u32,
            pending_total, as_of_unix: now, questions,
            recent_answers: live.header.receipts.iter().rev().take(wire::MAX_RECENT_ANSWERS)
                .map(|row| row.result.clone()).collect(),
            journal: Some(live.header.journal_page(after)),
        };
        page.validate()?;
        Ok(page)
    }

    /// Authorization is transport-derived and checked inside the exclusive
    /// transaction just before persistence. A second device/old revision
    /// cannot resolve the same question. Exact request retry returns the
    /// durable receipt, without executing the dispatch operation again.
    pub fn answer(
        &self, actor: &str, request: wire::AnswerRequest, authorized: impl Fn() -> bool,
    ) -> Result<wire::AnswerReceipt, PortError> {
        request.validate()?;
        let mut live = self.live.lock().map_err(|_| unavailable())?;
        self.ns.confirm().map_err(|_| unavailable())?;
        if live.poisoned || !authorized() || request.ticket.owner_epoch != live.header.epoch {
            return Err(denied());
        }
        if actor.len() != 64 || !actor.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')) {
            return Err(denied());
        }
        if let Some(prior) = live.header.receipts.iter().find(|row|
            row.actor == actor && row.result.request.request_id == request.request_id) {
            return if prior.result.request == request { Ok(prior.result.clone()) } else { Err(denied()) };
        }
        if !Self::current(&live) || self.checked_source().is_err() {
            return Err(denied());
        }
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.commit_answer(&mut live, actor, request, now, &authorized)
    }

    /// Recover a retained answer without resolving the question or enqueuing any work.
    pub fn answer_receipt(
        &self, actor: &str, request: &wire::AnswerRequest, authorized: impl Fn() -> bool,
    ) -> Result<Option<wire::AnswerReceipt>, PortError> {
        request.validate()?;
        let live = self.live.lock().map_err(|_| unavailable())?;
        self.ns.confirm().map_err(|_| unavailable())?;
        if live.poisoned || request.ticket.owner_epoch != live.header.epoch || !authorized() {
            return Err(denied());
        }
        let receipt = live.header.receipts.iter().find(|row| {
            row.actor == actor && row.result.request.request_id == request.request_id
        });
        match receipt {
            Some(row) if row.result.request == *request => Ok(Some(row.result.clone())),
            Some(_) => Err(denied()),
            None => Ok(None),
        }
    }

    fn commit_answer(
        &self, live: &mut Live, actor: &str, request: wire::AnswerRequest, now: i64,
        authorized: &impl Fn() -> bool,
    ) -> Result<wire::AnswerReceipt, PortError> {
        // This owner has no in-flight model executor. Restoring a snapshot
        // would requeue in-flight work, so explicitly refuse if a future
        // consumer violates that assumption before transactional migration.
        if live.dispatcher.in_flight_len() != 0 { return Err(unavailable()); }
        let mut candidate = Dispatcher::restore(config(), live.dispatcher.snapshot()).map_err(|_| unavailable())?;
        let ticket = AskTicket {
            finding_id: request.ticket.finding_id.clone(), record_digest: request.ticket.record_digest.clone(),
            revision: request.ticket.revision,
        };
        let answer = match request.answer {
            wire::TriageAnswer::AllowCurrent => AskAnswer::Allow,
            wire::TriageAnswer::TreatAsLow => AskAnswer::TreatAsLow,
            wire::TriageAnswer::TreatNormally => AskAnswer::TreatNormally,
        };
        let actions = candidate.resolve_ask_exact(&ticket, answer, now).map_err(|_| denied())?;
        let disposition = match answer {
            AskAnswer::Allow | AskAnswer::TreatAsLow => wire::AnswerDisposition::SkippedCurrentTriage,
            AskAnswer::TreatNormally if actions.iter().any(|action| matches!(action, DispatchAction::EnqueuedTriage { .. })) =>
                wire::AnswerDisposition::TriageQueued,
            AskAnswer::TreatNormally => wire::AnswerDisposition::TriageNotQueued,
        };
        let receipt = wire::AnswerReceipt { request, accepted_unix: now, disposition };
        receipt.validate()?;
        let mut header = live.header.clone();
        header.record_actions(now, Some(&receipt.request.ticket.finding_id), &actions);
        let detail = match receipt.disposition {
            wire::AnswerDisposition::SkippedCurrentTriage => "skipped-current-triage",
            wire::AnswerDisposition::TriageQueued => "triage-queued",
            wire::AnswerDisposition::TriageNotQueued => "triage-not-queued",
        };
        header.record(now, wire::DispatchEventKind::AnswerSaved, Some(&receipt.request.ticket.finding_id), None, None, None, Some(detail), None);
        if header.receipts.len() == wire::MAX_RECEIPTS { header.receipts.remove(0); }
        header.receipts.push(Receipt { actor: actor.to_owned(), result: receipt.clone() });
        if !authorized() { return Err(denied()); }
        if self.ns.save(&header, &candidate).is_err() {
            live.poisoned = true;
            live.last_poll = None;
            return Err(unavailable());
        }
        live.header = header;
        live.dispatcher = candidate;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const INSTANCE: &str = "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d";
    const FINDING: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
    const ACTOR: &str = "abababababababababababababababababababababababababababababababab";
    fn fixture(home: &Path) -> io::Result<DodWatch> {
        let (ns, created) = Namespace::claim(home)?;
        DodWatch::open_claimed(ns, created, 12345, 12346)
    }
    fn line(seq: u64, schema: u32) -> io::Result<FindingLine> {
        let value = serde_json::json!({
            "schema_version":schema, "finding_id":FINDING, "host":"host-a", "rule_id":"egress-flow",
            "severity":"medium", "summary":"observed loopback", "observed_at":"2026-11-30T00:00:00Z",
            "instance":INSTANCE, "seq":seq, "record_digest":"ab".repeat(32),
            "dedup_key":"ab".repeat(16), "occurrences":1, "kind":"rule_triggered", "hardness":"observed",
            "dispatch":{"sensor":"probe-bpf-0","uid":1000,"loopback":true}
        });
        harw_dod_client::parse_finding_line(&value.to_string()).ok_or_else(invalid)
    }
    fn tail(lines: Vec<FindingLine>) -> FindingsTail { FindingsTail { lines, truncated: false } }

    #[test]
    fn exclusive_owner_restores_exact_question_and_receipt() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        assert!(fixture(temp.path()).is_err());
        owner.ingest(tail(Vec::new()), 100)?;
        owner.ingest(tail(vec![line(1, 4)?]), 101)?;
        let page = owner.inbox(101)?;
        let ticket = page.questions.first().ok_or_else(invalid)?.ticket.clone();
        let request = wire::AnswerRequest { request_id: FindingId::new().to_string(), ticket, answer: wire::TriageAnswer::TreatNormally };
        assert_eq!(owner.answer_receipt(ACTOR, &request, || true)?, None);
        let result = {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            assert!(owner.commit_answer(&mut live, ACTOR, request.clone(), 102, &|| false).is_err());
            assert_eq!(live.dispatcher.pending_questions(102).len(), 1);
            let result = owner.commit_answer(&mut live, ACTOR, request.clone(), 102, &|| true)?;
            // More recent entries can displace an answer from the inbox
            // without evicting it from the durable receipt journal.
            for offset in 1..=wire::MAX_RECENT_ANSWERS as u64 {
                let mut later = result.clone();
                later.request.request_id = FindingId::new().to_string();
                later.request.ticket.finding_id = FindingId::new().to_string();
                later.request.ticket.revision += offset;
                live.header.receipts.push(Receipt { actor: ACTOR.into(), result: later });
            }
            owner.ns.save(&live.header, &live.dispatcher)?;
            result
        };
        assert_eq!(result.disposition, wire::AnswerDisposition::TriageQueued);
        drop(owner);
        let restored = fixture(temp.path())?;
        let recent = restored.inbox(103)?.recent_answers;
        assert!(!recent.iter().any(|receipt| receipt.request == request));
        assert_eq!(restored.answer_receipt(ACTOR, &request, || true)?, Some(result.clone()));
        assert_eq!(restored.answer_receipt(&"bb".repeat(32), &request, || true)?, None);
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
        assert!(journal.rows.iter().any(|row| row.kind == wire::DispatchEventKind::QuestionOpened));
        assert!(journal.rows.iter().any(|row| row.kind == wire::DispatchEventKind::Queued));
        assert!(journal.rows.iter().any(|row| row.kind == wire::DispatchEventKind::AnswerSaved));
        Ok(())
    }

    #[test]
    fn first_attach_and_gap_never_replay_old_questions() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        owner.ingest(tail(vec![line(1, 4)?]), 100)?;
        assert!(owner.inbox(100)?.questions.is_empty());
        owner.ingest(tail(vec![line(3, 4)?]), 101)?;
        let page = owner.inbox(101)?;
        assert!(page.coverage_gap && page.questions.is_empty());
        owner.ingest(tail(vec![line(3, 4)?, line(4, 3)?]), 102)?;
        assert_eq!(owner.inbox(102)?.skipped_unattributed, 1);
        Ok(())
    }

    #[test]
    fn missing_initial_export_does_not_skip_first_new_finding() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        owner.ingest_with_source(tail(Vec::new()), 100, false)?;
        assert!(!owner.inbox(100)?.source_current);
        owner.ingest(tail(vec![line(1, 4)?]), 101)?;
        let inbox = owner.inbox(101)?;
        assert!(inbox.source_current && !inbox.coverage_gap);
        assert_eq!(inbox.questions.len(), 1);
        Ok(())
    }

    #[test]
    fn journal_retains_bounded_suffix_and_monotonic_head() {
        let mut header = Header::fresh(12345);
        for n in 0..(wire::MAX_DISPATCH_HISTORY + 10) {
            header.record(n as i64, wire::DispatchEventKind::SourceGap, None, None, None, None, None, None);
        }
        assert_eq!(header.journal.len(), wire::MAX_DISPATCH_HISTORY);
        let page = header.journal_page(None);
        assert!(page.valid());
        assert_eq!(page.head_sequence, (wire::MAX_DISPATCH_HISTORY + 10) as u64);
        assert_eq!(page.rows.len(), wire::MAX_RECENT_DISPATCH);
        let reset = header.journal_page(Some(&wire::DispatchJournalCursor { owner_epoch: header.epoch.clone(), sequence: 0 }));
        assert!(reset.valid() && reset.gap && !reset.more);
        let mut cursor = wire::DispatchJournalCursor { owner_epoch: header.epoch.clone(), sequence: 10 };
        let mut received = 0;
        loop {
            let next = header.journal_page(Some(&cursor));
            assert!(next.valid() && !next.gap);
            received += next.rows.len();
            cursor.sequence = next.next_sequence;
            if !next.more { break; }
        }
        assert_eq!(received, wire::MAX_DISPATCH_HISTORY);
        let caught_up = header.journal_page(Some(&cursor));
        assert!(caught_up.valid() && caught_up.rows.is_empty() && !caught_up.more);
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
