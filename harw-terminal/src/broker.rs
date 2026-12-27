//! The gateway owns grant checks, the generation fence and bounded I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::ops::RangeInclusive;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harw_job_core::ExitOutcome;
use harw_job_exec::TerminalDirectoryIdentity;
use harw_protocol::operator_command::{OWNER_HOST_PROFILE, is_owner_host_profile};
use harw_protocol::terminal::{
    MAX_TERMINAL_BLOCK_BYTES, TerminalBlock, TerminalErrorCode as Refusal, TerminalHandle,
    TerminalLimits, TerminalProfileInfo, TerminalSize, TerminalSnapshot, TerminalState,
    next_block_offset, validate_directory,
};
use harw_types::{ContentDigest, DeviceId, NodeId, TenantId};
use serde::{Deserialize, Serialize};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::sync::watch;

use crate::{ExecutionScope, LauncherInspection, launcher, local, state};

/// In effect for every limit the root-owned startup file leaves out.
const DEFAULT_LIMITS: TerminalLimits = TerminalLimits {
    max_block_bytes: MAX_TERMINAL_BLOCK_BYTES as u32,
    output_buffer_bytes: 256 * 1024,
    detached_grace_secs: 60 * 60,
    idle_secs: 15 * 60,
    lifetime_secs: 8 * 60 * 60,
    sessions_per_device: 4,
    sessions_per_node: 8,
};
const MAX_RECORDS: usize = 32;
const MAX_LISTED: usize = 8;
/// The launcher ends every lease at its own ceiling, so no timer may exceed it.
const TIMER_SECS: RangeInclusive<u32> = 60..=launcher::MAX_LIFETIME.as_secs() as u32;
/// The ring must hold one whole block. The upper bound caps memory per session.
const OUTPUT_BUFFER_BYTES: RangeInclusive<u32> = MAX_TERMINAL_BLOCK_BYTES as u32..=1024 * 1024;
/// Every live session stays listable, and each launcher keeps worker slots free
/// for probes and recovery.
const SESSIONS: RangeInclusive<u32> = 1..=MAX_LISTED as u32;
const TERMINAL_SOCKETS_PER_NODE: u8 = 32;
const MAX_PROFILES: usize = 8;
const MAX_GRANTS: usize = 128;
const MAX_CONFIG_BYTES: u64 = 128 * 1024;
const INPUT_BYTES_PER_SECOND: u64 = 64 * 1024;
const TURN: Duration = Duration::from_millis(25);
const LIFECYCLE_AUDIT: &str = "harw::terminal::lifecycle";

/// The exact authenticated device and independently pinned node targeted.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalIdentity {
    pub tenant: TenantId,
    pub device: DeviceId,
    pub peer_node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub node: NodeId,
}

/// One terminal-specific grant, always tied to its enclosing policy revision.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalGrant {
    pub identity: TerminalIdentity,
    pub profile: String,
    pub expires_unix_secs: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GrantCapability {
    #[default]
    Terminal,
    OperatorCommand,
    OperatorExpression,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantPolicy {
    #[serde(default)]
    capability: GrantCapability,
    #[serde(default)]
    execution_scope: ExecutionScope,
    revision: u64,
    grants: Vec<TerminalGrant>,
}

impl GrantPolicy {
    fn validate(&self) -> io::Result<()> {
        if self.revision == 0 || self.grants.len() > MAX_GRANTS {
            return Err(io::Error::other(
                "invalid terminal grant policy version or size",
            ));
        }
        for (index, grant) in self.grants.iter().enumerate() {
            let owner_host = self.execution_scope == ExecutionScope::OwnerHost;
            if grant.identity.key_fingerprint == [0; 32]
                || grant.expires_unix_secs == 0
                || !state::valid_profile(&grant.profile)
                || is_owner_host_profile(&grant.profile) != owner_host
                || owner_host
                    && self.capability == GrantCapability::Terminal
                    && grant.profile != OWNER_HOST_PROFILE
                || self.grants[..index]
                    .iter()
                    .any(|other| other.identity == grant.identity && other.profile == grant.profile)
            {
                return Err(io::Error::other("invalid or duplicate terminal grant"));
            }
        }
        Ok(())
    }

    fn revision_for(&self, identity: &TerminalIdentity, profile: &str) -> Option<u64> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        self.grants
            .iter()
            .any(|grant| {
                &grant.identity == identity
                    && grant.profile == profile
                    && now < grant.expires_unix_secs
            })
            .then_some(self.revision)
    }
}

struct GrantPublication {
    policy: GrantPolicy,
    file: Option<GrantFileStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct GrantFileStamp {
    identity: (u64, u64, i64, i64),
    digest: blake3::Hash,
    ancestors: Vec<state::DirectoryStamp>,
}

impl GrantFileStamp {
    fn same_ancestry(&self, other: &Self) -> bool {
        self.ancestors
            .iter()
            .map(|dir| dir.identity)
            .eq(other.ancestors.iter().map(|dir| dir.identity))
    }

    fn same_leaf(&self, other: &Self) -> bool {
        self.identity == other.identity && self.digest == other.digest
    }
}

impl GrantPublication {
    fn read(path: &Path) -> io::Result<Self> {
        let (file, ancestors) = state::root_file_with_chain(path)?;
        Self::read_selected(file, ancestors)
    }

    fn observe(path: &Path) -> io::Result<(Self, state::PublicationWatch)> {
        let (file, ancestors) = state::root_file_with_chain(path)?;
        let watch = ancestors.watch_publication(&file)?;
        Ok((Self::read_selected(file, ancestors)?, watch))
    }

    fn read_selected(file: std::fs::File, ancestors: state::TrustedAncestors) -> io::Result<Self> {
        let identity_of =
            |meta: std::fs::Metadata| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());
        let identity = identity_of(file.metadata()?);
        let data = read_config(&file)?;
        if identity_of(file.metadata()?) != identity {
            return Err(io::Error::other(
                "terminal grant publication changed while reading",
            ));
        }
        let policy: GrantPolicy = serde_json::from_slice(&data)?;
        policy.validate()?;
        Ok(Self {
            policy,
            file: Some(GrantFileStamp {
                identity,
                digest: blake3::hash(&data),
                ancestors: ancestors.verify()?,
            }),
        })
    }
}

/// Terminal grants managed independently from session roles and file grants.
pub struct TerminalGrantTable {
    file: Option<PathBuf>,
    policy: Mutex<GrantPublication>,
}

type LocalDecision =
    dyn Fn(&mut dyn FnMut() -> Result<(), Refusal>) -> Result<(), Refusal> + Send + Sync;

/// Ordered local authority for releasing a staged Owner host process.
/// Authorization encloses the grant refresh. The final gate encloses the
/// single nonblocking release write and must not wait on external services.
pub struct OwnerExecutionGate {
    authorize: Box<LocalDecision>,
    release: Box<LocalDecision>,
}

impl OwnerExecutionGate {
    pub fn new(
        authorize: impl Fn(&mut dyn FnMut() -> Result<(), Refusal>) -> Result<(), Refusal>
        + Send
        + Sync
        + 'static,
        release: impl Fn(&mut dyn FnMut() -> Result<(), Refusal>) -> Result<(), Refusal>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            authorize: Box::new(authorize),
            release: Box::new(release),
        }
    }
}

impl TerminalGrantTable {
    pub fn new(revision: u64, grants: Vec<TerminalGrant>) -> io::Result<Self> {
        let policy = GrantPolicy {
            capability: GrantCapability::Terminal,
            execution_scope: ExecutionScope::Isolated,
            revision,
            grants,
        };
        policy.validate()?;
        Ok(Self {
            file: None,
            policy: Mutex::new(GrantPublication { policy, file: None }),
        })
    }

    pub fn from_file(path: PathBuf) -> io::Result<Self> {
        Self::from_terminal_file(path, ExecutionScope::Isolated)
    }

    fn from_terminal_file(path: PathBuf, scope: ExecutionScope) -> io::Result<Self> {
        Self::from_capability_file(path, GrantCapability::Terminal, scope)
    }

    pub(crate) fn from_command_file(path: PathBuf, scope: ExecutionScope) -> io::Result<Self> {
        Self::from_capability_file(path, GrantCapability::OperatorCommand, scope)
    }

    /// Grants for shell expressions. An argv command grant file never loads here.
    pub(crate) fn from_expression_file(path: PathBuf, scope: ExecutionScope) -> io::Result<Self> {
        Self::from_capability_file(path, GrantCapability::OperatorExpression, scope)
    }

    fn from_capability_file(
        path: PathBuf,
        capability: GrantCapability,
        scope: ExecutionScope,
    ) -> io::Result<Self> {
        let (policy, watch) = GrantPublication::observe(&path)?;
        if policy.policy.capability != capability
            || policy.policy.execution_scope != scope
            || !watch.unchanged()
        {
            return Err(io::Error::other(
                "terminal grant publication changed during startup",
            ));
        }
        Ok(Self {
            file: Some(path),
            policy: Mutex::new(policy),
        })
    }

    /// Replace grants atomically, fencing all sessions admitted on the old revision.
    pub fn replace(&self, revision: u64, grants: Vec<TerminalGrant>) -> io::Result<()> {
        if self.file.is_some() {
            return Err(io::Error::other("replace the root-owned grant file"));
        }
        let next = GrantPolicy {
            capability: GrantCapability::Terminal,
            execution_scope: ExecutionScope::Isolated,
            revision,
            grants,
        };
        next.validate()?;
        let mut current = self
            .policy
            .lock()
            .map_err(|_| io::Error::other("terminal policy unavailable"))?;
        if next.revision <= current.policy.revision {
            return Err(io::Error::other("terminal grant revision must increase"));
        }
        current.policy = next;
        Ok(())
    }

    pub(crate) fn revision(&self, identity: &TerminalIdentity, profile: &str) -> Option<u64> {
        let mut policy = self.policy.lock().ok()?;
        self.revision_of(&mut policy, identity, profile)
    }

    /// Whether any identity holds an unexpired grant in the loaded publication.
    /// Diagnosis only: it neither refreshes the file nor names the identity.
    pub(crate) fn has_current_grant(&self, node: &NodeId, profile: &str) -> bool {
        let Ok(publication) = self.policy.lock() else {
            return false;
        };
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return false;
        };
        publication.policy.grants.iter().any(|grant| {
            grant.identity.node == *node
                && grant.profile == profile
                && now.as_secs() < grant.expires_unix_secs
        })
    }

    pub(crate) fn commit_at_revision<T>(
        &self,
        identity: &TerminalIdentity,
        profile: &str,
        expected: u64,
        current: impl FnOnce() -> bool,
        commit: impl FnOnce() -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        self.commit_at_revision_checked(identity, profile, expected, current, |_| commit())
    }

    fn commit_at_revision_checked<T>(
        &self,
        identity: &TerminalIdentity,
        profile: &str,
        expected: u64,
        current: impl FnOnce() -> bool,
        commit: impl FnOnce(&dyn Fn() -> bool) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut policy = self.policy.lock().map_err(|_| Refusal::Denied)?;
        let watch = if let Some(path) = &self.file {
            let (next, watch) = GrantPublication::observe(path).map_err(|_| Refusal::Denied)?;
            Self::accept_publication(&mut policy, next).ok_or(Refusal::Denied)?;
            Some(watch)
        } else {
            None
        };
        if policy.policy.revision_for(identity, profile) != Some(expected) {
            return Err(Refusal::Denied);
        }
        let observed = policy.file.clone();
        if !current()
            || self.revision_of(&mut policy, identity, profile) != Some(expected)
            || policy.file != observed
            || watch.as_ref().is_some_and(|watch| !watch.unchanged())
        {
            return Err(Refusal::Denied);
        }
        // The same monotonically published file fenced the enrollment check.
        // The second snapshot follows all blocking authorization callbacks.
        // A later registration gate can recheck expiry and the same watch
        // without blocking immediately before its nonblocking release write.
        commit(&|| {
            policy.policy.revision_for(identity, profile) == Some(expected)
                && watch
                    .as_ref()
                    .is_none_or(state::PublicationWatch::unchanged)
        })
    }

    pub(crate) fn commit_owner_at_revision(
        &self,
        identity: &TerminalIdentity,
        profile: &str,
        expected: u64,
        gate: &OwnerExecutionGate,
        current: impl FnOnce() -> bool,
        release: impl FnOnce() -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        let mut current = Some(current);
        let mut release = Some(release);
        (gate.authorize)(&mut || {
            let current = current.take().ok_or(Refusal::Denied)?;
            self.commit_at_revision_checked(identity, profile, expected, current, |authorized| {
                (gate.release)(&mut || {
                    if !authorized() {
                        return Err(Refusal::Denied);
                    }
                    let release = release.take().ok_or(Refusal::Denied)?;
                    release()
                })
            })
        })
    }

    fn refresh(&self, current: &mut GrantPublication) -> Option<()> {
        if let Some(path) = &self.file {
            Self::accept_publication(current, GrantPublication::read(path).ok()?)?;
        }
        Some(())
    }

    fn accept_publication(current: &mut GrantPublication, next: GrantPublication) -> Option<()> {
        let previous_file = current.file.as_ref()?;
        let next_file = next.file.as_ref()?;
        if !previous_file.same_ancestry(next_file)
            || next.policy.capability != current.policy.capability
            || next.policy.execution_scope != current.policy.execution_scope
            || next.policy.revision < current.policy.revision
            || next.policy.revision == current.policy.revision
                && (next.policy != current.policy || !previous_file.same_leaf(next_file))
        {
            return None;
        }
        *current = next;
        Some(())
    }

    fn revision_of(
        &self,
        publication: &mut GrantPublication,
        identity: &TerminalIdentity,
        profile: &str,
    ) -> Option<u64> {
        self.refresh(publication)?;
        publication.policy.revision_for(identity, profile)
    }
}

/// Trusted per-profile endpoint and display label. No profile fields come from the peer.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalProfile {
    pub id: String,
    pub account: String,
    pub launcher_uid: u32,
    pub socket: PathBuf,
}

pub struct TerminalServiceConfig {
    pub node: NodeId,
    pub state_dir: PathBuf,
    pub state_dir_identity: TerminalDirectoryIdentity,
    pub profiles: Vec<TerminalProfile>,
    pub grants: Arc<TerminalGrantTable>,
}

/// Optional overrides from the root-owned startup file. No value comes from the peer.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ConfiguredLimits {
    lifetime_secs: Option<u32>,
    idle_secs: Option<u32>,
    detached_grace_secs: Option<u32>,
    sessions_per_device: Option<u32>,
    sessions_per_node: Option<u32>,
    output_buffer_bytes: Option<u32>,
}

impl ConfiguredLimits {
    /// Fill in the defaults and refuse, never clamp, a value outside its bounds.
    fn resolve(self) -> io::Result<TerminalLimits> {
        let bounded =
            |name: &str, value: Option<u32>, default: u32, bounds: RangeInclusive<u32>| {
                let value = value.unwrap_or(default);
                if bounds.contains(&value) {
                    Ok(value)
                } else {
                    Err(io::Error::other(format!(
                        "terminal limit {name} must be between {} and {}, got {value}",
                        bounds.start(),
                        bounds.end()
                    )))
                }
            };
        Ok(TerminalLimits {
            max_block_bytes: DEFAULT_LIMITS.max_block_bytes,
            output_buffer_bytes: bounded(
                "output_buffer_bytes",
                self.output_buffer_bytes,
                DEFAULT_LIMITS.output_buffer_bytes,
                OUTPUT_BUFFER_BYTES,
            )?,
            detached_grace_secs: bounded(
                "detached_grace_secs",
                self.detached_grace_secs,
                DEFAULT_LIMITS.detached_grace_secs,
                TIMER_SECS,
            )?,
            idle_secs: bounded(
                "idle_secs",
                self.idle_secs,
                DEFAULT_LIMITS.idle_secs,
                TIMER_SECS,
            )?,
            lifetime_secs: bounded(
                "lifetime_secs",
                self.lifetime_secs,
                DEFAULT_LIMITS.lifetime_secs,
                TIMER_SECS,
            )?,
            sessions_per_device: bounded(
                "sessions_per_device",
                self.sessions_per_device,
                DEFAULT_LIMITS.sessions_per_device,
                SESSIONS,
            )?,
            sessions_per_node: bounded(
                "sessions_per_node",
                self.sessions_per_node,
                DEFAULT_LIMITS.sessions_per_node,
                SESSIONS,
            )?,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    execution_scope: ExecutionScope,
    #[serde(default)]
    limits: ConfiguredLimits,
    node: NodeId,
    state_dir: PathBuf,
    state_dir_identity: TerminalDirectoryIdentity,
    profiles: Vec<TerminalProfile>,
    grant_file: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    #[serde(default, skip_serializing_if = "ExecutionScope::is_isolated")]
    execution_scope: ExecutionScope,
    owner: TerminalIdentity,
    revision: u64,
    request_digest: [u8; 32],
    launcher: local::LauncherIdentity,
    boot: String,
    snapshot: TerminalSnapshot,
    /// The start folder of an `OpenIn`. Never audited, logged or listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
}

struct Session {
    record: Record,
    limits: TerminalLimits,
    lease: Option<local::Lease>,
    current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    output: VecDeque<u8>,
    output_changes: watch::Sender<()>,
    timers: Timers,
    close_state: TerminalState,
    input_credit: u64,
    refreshed_credit: Instant,
    process_exit: Option<ExitOutcome>,
    recovery_pending: bool,
    opening: bool,
    activity_file: Option<std::fs::File>,
    cpu_usage: Option<u64>,
}

struct Timers {
    started: Instant,
    activity: Instant,
    detached: Option<Instant>,
    current_check: Instant,
    cpu_check: Instant,
}

impl Timers {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            activity: now,
            detached: None,
            current_check: now,
            cpu_check: now,
        }
    }
}

impl Session {
    fn new(
        record: Record,
        lease: Option<local::Lease>,
        current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        limits: TerminalLimits,
    ) -> Self {
        let now = Instant::now();
        Self {
            recovery_pending: lease.is_none() && record.snapshot.state == TerminalState::Closing,
            record,
            limits,
            lease,
            current,
            output: VecDeque::new(),
            output_changes: watch::channel(()).0,
            timers: Timers::new(now),
            close_state: TerminalState::Exited,
            input_credit: u64::from(limits.max_block_bytes),
            refreshed_credit: now,
            process_exit: None,
            opening: false,
            activity_file: None,
            cpu_usage: None,
        }
    }

    fn snapshot(&self) -> &TerminalSnapshot {
        &self.record.snapshot
    }
    fn snapshot_mut(&mut self) -> &mut TerminalSnapshot {
        &mut self.record.snapshot
    }

    fn audit_lifecycle(&self, transition: &'static str) {
        let snapshot = self.snapshot();
        let closing_for = (snapshot.state == TerminalState::Closing).then_some(self.close_state);
        tracing::info!(
            target: LIFECYCLE_AUDIT,
            source = LIFECYCLE_AUDIT,
            terminal_id = %snapshot.handle.id,
            generation = snapshot.handle.epoch,
            node = %self.record.owner.node,
            profile = %snapshot.profile,
            state = ?snapshot.state,
            closing_for = ?closing_for,
            exit_code = ?snapshot.exit_code,
            signal = ?snapshot.signal,
            transition,
            "terminal lifecycle"
        );
    }

    fn live(&self) -> bool {
        self.lease.is_some() || self.recovery_pending || self.opening
    }

    fn admission_current(&self) -> bool {
        !self.live() || self.current.as_ref().is_some_and(|check| check())
    }

    fn sample_detached_activity(&mut self, now: Instant) {
        if self.timers.detached.is_none()
            || now.duration_since(self.timers.cpu_check) < Duration::from_secs(1)
        {
            return;
        }
        self.timers.cpu_check = now;
        let sample = self.activity_file.as_mut().and_then(read_cpu_usage);
        if sample.is_some() && self.cpu_usage != sample {
            self.timers.activity = now;
        }
        self.cpu_usage = sample;
    }

    fn deadline_expired(&self, now: Instant) -> bool {
        let age = now.duration_since(self.timers.started).as_secs();
        if age >= u64::from(self.limits.lifetime_secs) {
            return true;
        }
        let idle = now.duration_since(self.timers.activity).as_secs();
        if self.timers.detached.is_some() {
            self.cpu_usage.is_some() && idle >= u64::from(self.limits.detached_grace_secs)
        } else {
            idle >= u64::from(self.limits.idle_secs)
        }
    }

    fn start_close(&mut self, reason: TerminalState) {
        if self.live()
            && (self.snapshot().state != TerminalState::Closing || reason == TerminalState::Revoked)
        {
            let changed =
                self.snapshot().state != TerminalState::Closing || self.close_state != reason;
            self.snapshot_mut().state = TerminalState::Closing;
            self.close_state = reason;
            if reason == TerminalState::Revoked {
                self.output.clear();
                self.snapshot_mut().output_start = self.snapshot().output_end;
            }
            if changed {
                self.output_changes.send_replace(());
                self.audit_lifecycle("closing");
            }
        }
    }

    fn push_output(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        let end = self.snapshot().output_end;
        let end = next_block_offset(end, end, bytes.len()).map_err(|_| Refusal::Invalid)?;
        let capacity = self.limits.output_buffer_bytes as usize;
        let evicted = (self.output.len() + bytes.len()).saturating_sub(capacity);
        self.output.drain(..evicted);
        self.output.extend(bytes);
        self.snapshot_mut().output_start = end - self.output.len() as u64;
        self.snapshot_mut().output_end = end;
        if self.timers.detached.is_some() {
            self.timers.activity = Instant::now();
        }
        Ok(())
    }

    fn clear_output(&mut self) {
        self.output.clear();
        self.output.shrink_to_fit();
        self.snapshot_mut().output_start = self.snapshot().output_end;
    }

    fn ended(&mut self, outcome: ExitOutcome) {
        let recovered = self.recovery_pending;
        if self.timers.detached.is_some()
            || self.recovery_pending
            || self.close_state == TerminalState::Revoked
        {
            self.clear_output();
        }
        self.lease = None;
        self.activity_file = None;
        self.current = None;
        self.recovery_pending = false;
        self.snapshot_mut().state = self.close_state;
        match outcome {
            ExitOutcome::Exited(code) => self.snapshot_mut().exit_code = Some(code),
            ExitOutcome::Signaled { signal, .. } => self.snapshot_mut().signal = Some(signal),
            _ => {}
        }
        self.output_changes.send_replace(());
        self.audit_lifecycle(if recovered { "recovered" } else { "ended" });
    }

    fn input(&mut self, block: &TerminalBlock) -> Result<u64, Refusal> {
        let expected = self.snapshot().input_offset;
        next_block_offset(expected, block.offset, block.bytes.len())
            .map_err(|_| Refusal::Invalid)?;
        let elapsed = self.refreshed_credit.elapsed();
        let earned = (elapsed
            .as_micros()
            .saturating_mul(u128::from(INPUT_BYTES_PER_SECOND))
            / 1_000_000)
            .min(u128::from(self.limits.max_block_bytes));
        if earned > 0 {
            self.refreshed_credit = Instant::now();
            self.input_credit =
                (self.input_credit + earned as u64).min(u64::from(self.limits.max_block_bytes));
        }
        if self.input_credit < block.bytes.len() as u64 {
            return Err(Refusal::Backpressure);
        }
        let lease = self.lease.as_mut().ok_or(Refusal::Unavailable)?;
        let count = match lease.master.write(&block.bytes) {
            Ok(0) => return Err(Refusal::Backpressure),
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Err(Refusal::Backpressure);
            }
            Err(_) => {
                self.start_close(TerminalState::Lost);
                return Err(Refusal::Unavailable);
            }
        };
        self.input_credit -= count as u64;
        self.timers.activity = Instant::now();
        self.snapshot_mut().input_offset = expected + count as u64;
        Ok(self.snapshot().input_offset)
    }
}

/// A trusted node listener mounts this broker only on its typed Onion intake.
pub struct TerminalService {
    execution_scope: ExecutionScope,
    limits: TerminalLimits,
    node: NodeId,
    boot: String,
    profiles: BTreeMap<String, TerminalProfile>,
    grants: Arc<TerminalGrantTable>,
    state: state::State,
    sessions: Mutex<BTreeMap<String, Session>>,
    route_sockets: Mutex<RouteSockets>,
}

impl TerminalService {
    /// Bounds attached and directory sockets for one device. Twice the four
    /// windows of a client, because a planned renewal attaches its successor
    /// before the old socket ends.
    pub const SOCKETS_PER_DEVICE: usize = 8;

    /// A root-owned, bounded startup file referencing an independent root-owned grant file.
    pub fn from_file(path: &Path) -> io::Result<Arc<Self>> {
        let config: FileConfig = load_trusted(path)?;
        let limits = config.limits.resolve()?;
        let grants =
            TerminalGrantTable::from_terminal_file(config.grant_file, config.execution_scope)?;
        Self::start_scoped(
            TerminalServiceConfig {
                node: config.node,
                profiles: config.profiles,
                state_dir: config.state_dir,
                state_dir_identity: config.state_dir_identity,
                grants: Arc::new(grants),
            },
            config.execution_scope,
            limits,
        )
    }

    /// Look at the launchers and grants behind a gateway startup file.
    ///
    /// This never opens or locks the state directory, so it works next to a
    /// running gateway. It starts no broker and creates no session or grant.
    /// Callers must not derive authority from the result. The probes use a
    /// normal launcher worker slot and block up to the launcher socket
    /// timeouts per profile, so call this from a blocking context.
    pub fn inspect(path: &Path) -> io::Result<LauncherInspection> {
        let config: FileConfig = load_trusted(path)?;
        config.limits.resolve()?;
        let scope = config.execution_scope;
        let local_uid = check_catalog(&config.profiles, scope)?;
        let profiles = indexed_profiles(config.profiles, local_uid, scope)?;
        let grants = TerminalGrantTable::from_terminal_file(config.grant_file, scope).ok();
        Ok(LauncherInspection {
            profiles: profiles.len(),
            ready_profiles: profiles
                .values()
                .filter(|profile| {
                    local::probe(&profile.socket, profile.launcher_uid, scope).is_ok()
                })
                .count(),
            granted_profiles: grants.map(|grants| {
                profiles
                    .keys()
                    .filter(|id| grants.has_current_grant(&config.node, id))
                    .count()
            }),
        })
    }

    pub fn start(config: TerminalServiceConfig) -> io::Result<Arc<Self>> {
        Self::start_scoped(config, ExecutionScope::Isolated, DEFAULT_LIMITS)
    }

    fn start_scoped(
        config: TerminalServiceConfig,
        execution_scope: ExecutionScope,
        limits: TerminalLimits,
    ) -> io::Result<Arc<Self>> {
        let local_uid = check_catalog(&config.profiles, execution_scope)?;
        if execution_scope == ExecutionScope::OwnerHost {
            if config.state_dir == Path::new(harw_job_exec::OWNER_HOST_CWD) {
                return Err(io::Error::other(
                    "owner terminal requires a separate journal directory",
                ));
            }
            state::root_private_dir(&config.state_dir)?;
        }
        let profiles = indexed_profiles(config.profiles, local_uid, execution_scope)?;
        let state = state::State::open(config.state_dir, config.state_dir_identity)?;
        let boot = state::boot_id()?;
        let mut sessions = BTreeMap::new();
        for (id, mut record) in state.recover::<Record>()? {
            if record.execution_scope != execution_scope
                || !state::valid_id(&record.snapshot.open_request_id)
                || !record.snapshot.handle.is_valid()
                || record.snapshot.handle.id != id
                || record.owner.node != config.node
                || !profiles.contains_key(&record.snapshot.profile)
                || record.snapshot.size.validate().is_err()
                || record
                    .directory
                    .as_deref()
                    .is_some_and(|directory| validate_directory(directory).is_err())
            {
                return Err(io::Error::other(
                    "terminal recovery identity or profile changed",
                ));
            }
            if matches!(
                record.snapshot.state,
                TerminalState::Attached | TerminalState::Detached | TerminalState::Closing
            ) {
                record.snapshot.state = TerminalState::Closing;
            }
            let mut session = Session::new(record, None, None, limits);
            // No in-memory transcript survives the gateway restart.
            session.snapshot_mut().output_start = session.snapshot().output_end;
            if session.recovery_pending {
                session.close_state = TerminalState::Lost;
                session.audit_lifecycle("restart_recovery_pending");
            }
            sessions.insert(id, session);
        }
        let broker = Arc::new(Self {
            execution_scope,
            limits,
            node: config.node,
            boot,
            profiles,
            grants: config.grants,
            state,
            sessions: Mutex::new(sessions),
            route_sockets: Mutex::new(RouteSockets::default()),
        });
        let weak = Arc::downgrade(&broker);
        std::thread::Builder::new()
            .name("harw-terminal-broker".into())
            .spawn(move || {
                while let Some(broker) = weak.upgrade() {
                    broker.sweep();
                    drop(broker);
                    std::thread::sleep(TURN);
                }
            })?;
        Ok(broker)
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }

    pub fn requires_owner(&self) -> bool {
        self.execution_scope == ExecutionScope::OwnerHost
    }

    pub fn access(
        self: &Arc<Self>,
        identity: TerminalIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<TerminalAccess, Refusal> {
        self.access_scoped(identity, current, None)
    }

    pub fn access_with_owner_gate(
        self: &Arc<Self>,
        identity: TerminalIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        release_gate: Arc<OwnerExecutionGate>,
    ) -> Result<TerminalAccess, Refusal> {
        self.access_scoped(identity, current, Some(release_gate))
    }

    fn access_scoped(
        self: &Arc<Self>,
        identity: TerminalIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        release_gate: Option<Arc<OwnerExecutionGate>>,
    ) -> Result<TerminalAccess, Refusal> {
        if identity.node != self.node
            || identity.key_fingerprint == [0; 32]
            || !current()
            || self.state.check_path().is_err()
        {
            return Err(Refusal::Denied);
        }
        let access = TerminalAccess {
            broker: Arc::clone(self),
            identity,
            detached_current: Arc::clone(&current),
            current,
            release_gate,
        };
        if self.requires_owner() && !access.eligible() {
            return Err(Refusal::Denied);
        }
        Ok(access)
    }

    fn sweep(&self) {
        self.sweep_with_recovery(|profile, launcher, id| {
            local::recovery_complete(
                &profile.socket,
                profile.launcher_uid,
                self.execution_scope,
                launcher,
                id,
            )
            .is_ok()
        });
    }

    fn sweep_with_recovery(
        &self,
        mut recover: impl FnMut(&TerminalProfile, &local::LauncherIdentity, &str) -> bool,
    ) {
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        let now = Instant::now();
        let state_current = self.state.check_path().is_ok();
        let mut recoveries = Vec::new();
        for session in sessions.values_mut() {
            if !session.live() || session.opening {
                continue;
            }
            if session.recovery_pending {
                if now.duration_since(session.timers.current_check) >= Duration::from_secs(1) {
                    session.timers.current_check = now;
                    if session.record.boot != self.boot {
                        session.ended(ExitOutcome::Unknown);
                        self.persist(session);
                    } else if let Some(profile) = self.profiles.get(&session.snapshot().profile) {
                        recoveries.push((
                            profile,
                            session.snapshot().handle.clone(),
                            session.record.launcher,
                        ));
                    }
                }
                continue;
            }
            if now.duration_since(session.timers.current_check) >= Duration::from_millis(250) {
                session.timers.current_check = now;
                if !state_current
                    || !session.current.as_ref().is_some_and(|current| current())
                    || self
                        .grants
                        .revision(&session.record.owner, &session.record.snapshot.profile)
                        != Some(session.record.revision)
                {
                    session.start_close(TerminalState::Revoked);
                }
            }
            if tick(session) {
                self.persist(session);
            }
            session.sample_detached_activity(now);
            if session.deadline_expired(now) {
                session.start_close(TerminalState::Exited);
            }
        }
        drop(sessions);

        // An unrelated launcher socket can wait for cleanup without blocking
        // the input and output of attached sessions.
        for (profile, handle, launcher) in recoveries {
            if !recover(profile, &launcher, &handle.id) {
                continue;
            }
            let Ok(mut sessions) = self.sessions.lock() else {
                return;
            };
            if let Some(session) = sessions.get_mut(&handle.id)
                && session.recovery_pending
                && !session.opening
                && session.lease.is_none()
                && session.record.boot == self.boot
                && session.record.launcher == launcher
                && session.snapshot().handle == handle
                && session.snapshot().profile == profile.id
            {
                session.ended(ExitOutcome::Unknown);
                self.persist(session);
            }
        }
    }

    fn persist(&self, session: &Session) {
        if self
            .state
            .put(&session.snapshot().handle.id, &session.record)
            .is_err()
        {
            tracing::error!(
                terminal_id = session.snapshot().handle.id,
                "terminal recovery metadata update failed"
            );
        }
    }
}

/// Match this process account and the catalog size to the scope. Returns the gateway UID.
fn check_catalog(profiles: &[TerminalProfile], scope: ExecutionScope) -> io::Result<u32> {
    let local_uid = rustix::process::geteuid().as_raw();
    let owner_host = scope == ExecutionScope::OwnerHost;
    if owner_host != (local_uid == 0)
        || owner_host && rustix::process::getuid().as_raw() != 0
        || profiles.is_empty()
        || profiles.len() > MAX_PROFILES
    {
        return Err(io::Error::other(
            "terminal broker account and profile catalog do not match execution scope",
        ));
    }
    Ok(local_uid)
}

fn indexed_profiles(
    configured: Vec<TerminalProfile>,
    local_uid: u32,
    execution_scope: ExecutionScope,
) -> io::Result<BTreeMap<String, TerminalProfile>> {
    let owner_host = execution_scope == ExecutionScope::OwnerHost;
    let mut profiles = BTreeMap::new();
    let mut launchers = BTreeSet::new();
    for profile in configured {
        let label_matches_scope = if owner_host {
            profile.id == OWNER_HOST_PROFILE && profile.account == "root"
        } else {
            !is_owner_host_profile(&profile.id) && profile.account != "root"
        };
        if !state::valid_profile(&profile.id)
            || !state::valid_profile(&profile.account)
            || !execution_scope.permits_uid_pair(local_uid, profile.launcher_uid)
            || !label_matches_scope
            || !profile.socket.is_absolute()
            || profiles.contains_key(&profile.id)
            || !launchers.insert(profile.launcher_uid)
        {
            return Err(io::Error::other("invalid or overlapping terminal profile"));
        }
        if owner_host {
            local::check_owner_socket_path(&profile.socket)?;
        }
        profiles.insert(profile.id.clone(), profile);
    }
    Ok(profiles)
}

fn read_cpu_usage(file: &mut std::fs::File) -> Option<u64> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    file.take(1024).read_to_string(&mut text).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))?
        .parse()
        .ok()
}

fn tick(session: &mut Session) -> bool {
    let closing = session.snapshot().state == TerminalState::Closing;
    let Some(lease) = session.lease.as_mut() else {
        return false;
    };
    if closing {
        let _ = lease.close();
    }
    let outcome = if session.process_exit.is_none() {
        lease.outcome()
    } else {
        Ok(None)
    };
    let Ok(outcome) = outcome else {
        session.lease = None;
        session.recovery_pending = true;
        session.close_state = TerminalState::Lost;
        session.snapshot_mut().state = TerminalState::Closing;
        session.audit_lifecycle("launcher_lost");
        return true;
    };
    if outcome.is_some() {
        session.process_exit = outcome
    }
    let output_before = session.snapshot().output_end;
    if drain_output(session)
        && let Some(outcome) = session.process_exit.take()
    {
        session.ended(outcome);
        return true;
    }
    // The sweep can consume FD readiness before the attached reader sees it.
    // A reader draining its own output already knows there are bytes to send.
    if session.snapshot().output_end != output_before {
        session.output_changes.send_replace(());
    }
    false
}

/// Read one bounded block. Both the maintenance sweep and the attached reader
/// hold the session lock, so bytes enter the retained ring in PTY order.
fn drain_output(session: &mut Session) -> bool {
    let Some(lease) = session.lease.as_mut() else {
        return true;
    };
    let mut buffer = [0; MAX_TERMINAL_BLOCK_BYTES];
    match lease.master.read(&mut buffer) {
        Ok(0) => true,
        Ok(count) => {
            if session.close_state != TerminalState::Revoked
                && session.push_output(&buffer[..count]).is_err()
            {
                session.start_close(TerminalState::Lost);
            }
            false
        }
        Err(error) => !matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ),
    }
}

#[derive(Default)]
struct RouteSockets {
    next_id: u64,
    open: HashMap<u64, DeviceId>,
}

/// Retains one terminal socket slot for the lifetime of an upgraded route.
pub struct TerminalSocketPermit {
    access: TerminalAccess,
    id: u64,
}

impl TerminalSocketPermit {
    /// A denied idle connection releases only this socket's permit.
    pub fn revalidate(self) -> Result<Self, Refusal> {
        if self.access.eligible() {
            Ok(self)
        } else {
            Err(Refusal::Denied)
        }
    }
}

impl Drop for TerminalSocketPermit {
    fn drop(&mut self) {
        if let Ok(mut sockets) = self.access.broker.route_sockets.lock() {
            sockets.open.remove(&self.id);
        }
    }
}

/// A transport-verified connection's authority. Attachments retain its current-identity fence.
#[derive(Clone)]
pub struct TerminalAccess {
    broker: Arc<TerminalService>,
    identity: TerminalIdentity,
    detached_current: Arc<dyn Fn() -> bool + Send + Sync>,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    release_gate: Option<Arc<OwnerExecutionGate>>,
}

impl TerminalAccess {
    /// Bind this access to the exact socket registration. A sender dropped on
    /// normal disconnect retires the writer. Explicit revocation also follows
    /// a detached lease, alongside the original identity and route checks.
    pub fn bind_socket(
        &mut self,
        revoked: watch::Receiver<bool>,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let authorized = Arc::clone(&self.current);
        let retained = Arc::clone(&authorized);
        let decision = revoked.clone();
        self.detached_current = Arc::new(move || !*decision.borrow() && retained());
        self.current =
            Arc::new(move || !*revoked.borrow() && revoked.has_changed().is_ok() && authorized());
        Arc::clone(&self.current)
    }

    pub fn requires_owner(&self) -> bool {
        self.broker.requires_owner()
    }

    fn revision(&self, profile: &str) -> Result<u64, Refusal> {
        if !(self.current)() || self.broker.state.check_path().is_err() {
            return Err(Refusal::Denied);
        }
        self.broker
            .grants
            .revision(&self.identity, profile)
            .ok_or(Refusal::Denied)
    }

    fn eligible(&self) -> bool {
        if !(self.current)() || self.broker.state.check_path().is_err() {
            return false;
        }
        let Ok(mut grants) = self.broker.grants.policy.lock() else {
            return false;
        };
        if self.broker.grants.refresh(&mut grants).is_none() {
            return false;
        }
        self.broker
            .profiles
            .keys()
            .any(|id| grants.policy.revision_for(&self.identity, id).is_some())
    }

    /// Recheck eligibility before taking a bounded slot for the entire socket.
    /// Launcher health is negotiated in the separate Ready exchange.
    pub fn reserve_socket(&self) -> Result<TerminalSocketPermit, Refusal> {
        if !self.eligible() {
            return Err(Refusal::Denied);
        }
        let mut sockets = self
            .broker
            .route_sockets
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let device = &self.identity.device;
        if sockets.open.len() >= usize::from(TERMINAL_SOCKETS_PER_NODE)
            || sockets
                .open
                .values()
                .filter(|owner| *owner == device)
                .count()
                >= TerminalService::SOCKETS_PER_DEVICE
        {
            return Err(Refusal::Busy);
        }
        let id = sockets.next_id.checked_add(1).ok_or(Refusal::Unavailable)?;
        sockets.next_id = id;
        sockets.open.insert(id, device.clone());
        Ok(TerminalSocketPermit {
            access: self.clone(),
            id,
        })
    }

    pub fn ready(&self) -> Result<(Vec<TerminalProfileInfo>, TerminalLimits), Refusal> {
        let mut ready = Vec::new();
        let mut admitted = false;
        for profile in self.broker.profiles.values() {
            if self.revision(&profile.id).is_ok() {
                admitted = true;
                if local::probe(
                    &profile.socket,
                    profile.launcher_uid,
                    self.broker.execution_scope,
                )
                .is_ok()
                    && self.revision(&profile.id).is_ok()
                {
                    ready.push(TerminalProfileInfo {
                        id: profile.id.clone(),
                        account: profile.account.clone(),
                    });
                }
            }
        }
        ready.retain(|profile| self.revision(&profile.id).is_ok());
        if ready.is_empty() {
            return Err(if admitted {
                Refusal::Unavailable
            } else {
                Refusal::Denied
            });
        }
        Ok((ready, self.broker.limits))
    }

    pub fn open(
        &self,
        request_id: &str,
        profile: &str,
        size: TerminalSize,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal> {
        self.open_on_ingress(request_id, profile, size, &|| true)
    }

    pub fn open_on_ingress(
        &self,
        request_id: &str,
        profile: &str,
        size: TerminalSize,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal> {
        self.open_from(request_id, profile, size, None, ingress_current)
    }

    /// `open` with an absolute start folder on the host. Every other rule is
    /// the same. A refused folder starts nothing and leaves no receipt.
    pub fn open_in(
        &self,
        request_id: &str,
        profile: &str,
        size: TerminalSize,
        directory: &str,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal> {
        self.open_from(request_id, profile, size, Some(directory), &|| true)
    }

    /// The only path to a new shell, with or without a start folder.
    fn open_from(
        &self,
        request_id: &str,
        profile: &str,
        size: TerminalSize,
        directory: Option<&str>,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal> {
        if !state::valid_id(request_id) {
            return Err(Refusal::Invalid);
        }
        let size = size.validate().map_err(|_| Refusal::Invalid)?;
        let directory = directory
            .map(validate_directory)
            .transpose()
            .map_err(|_| Refusal::Invalid)?;
        let revision = self.revision(profile)?;
        let profile = self.broker.profiles.get(profile).ok_or(Refusal::Denied)?;
        let release_gate = if self.requires_owner() {
            Some(self.release_gate.as_deref().ok_or(Refusal::Denied)?)
        } else {
            None
        };
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let request_digest = match directory {
            None => open_digest(profile.id.as_str(), size),
            Some(directory) => open_in_digest(profile.id.as_str(), size, directory),
        };
        if let Some(session) = sessions.values().find(|item| {
            item.record.owner == self.identity && item.snapshot().open_request_id == request_id
        }) {
            if session.record.request_digest != request_digest {
                return Err(Refusal::Invalid);
            }
            if session.record.revision != revision
                || !session.recovery_pending && !session.admission_current()
            {
                return Err(Refusal::Stale);
            }
            if session.opening {
                return Err(Refusal::Busy);
            }
            return Ok((None, session.snapshot().clone()));
        }
        let limits = self.broker.limits;
        if sessions.values().filter(|item| item.live()).count() >= limits.sessions_per_node as usize
            || sessions
                .values()
                .filter(|item| item.live() && item.record.owner.device == self.identity.device)
                .count()
                >= limits.sessions_per_device as usize
        {
            return Err(Refusal::Busy);
        }
        if sessions.len() >= MAX_RECORDS {
            let evict = sessions
                .iter()
                .filter(|(_, item)| !item.live())
                .min_by_key(|(_, item)| item.timers.started)
                .map(|(id, _)| id.clone());
            let id = evict.ok_or(Refusal::Busy)?;
            self.broker
                .state
                .remove(&id)
                .map_err(|_| Refusal::Unavailable)?;
            sessions.remove(&id);
        }
        let reserved = uuid::Uuid::new_v4().simple().to_string();
        if sessions.contains_key(&reserved) {
            return Err(Refusal::Unavailable);
        }
        let record = Record {
            execution_scope: self.broker.execution_scope,
            owner: self.identity.clone(),
            revision,
            request_digest,
            launcher: [0; 32],
            boot: self.broker.boot.clone(),
            snapshot: TerminalSnapshot {
                handle: TerminalHandle {
                    id: reserved.clone(),
                    epoch: 1,
                },
                profile: profile.id.clone(),
                open_request_id: request_id.into(),
                state: TerminalState::Attached,
                size,
                input_offset: 0,
                output_start: 0,
                output_end: 0,
                exit_code: None,
                signal: None,
            },
            directory: directory.map(Into::into),
        };
        let mut session = Session::new(record, None, Some(Arc::clone(&self.current)), limits);
        session.opening = true;
        sessions.insert(reserved.clone(), session);
        drop(sessions);
        let scope = self.broker.execution_scope;
        let prepared = local::probe(&profile.socket, profile.launcher_uid, scope)
            .map_err(|_| Refusal::Unavailable)
            .and_then(|authority| {
                let prepared = match directory {
                    None => local::PreparedLease::prepare(
                        &profile.socket,
                        profile.launcher_uid,
                        scope,
                        &authority,
                        size,
                    )
                    .map_err(|_| Refusal::Unavailable),
                    Some(directory) => local::PreparedLease::prepare_in(
                        &profile.socket,
                        profile.launcher_uid,
                        scope,
                        &authority,
                        size,
                        directory,
                    ),
                }?;
                Ok((authority, prepared))
            });
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let mut session = sessions.remove(&reserved).ok_or(Refusal::Unavailable)?;
        let (authority, prepared) = prepared?;
        let id = prepared.id.clone();
        if sessions.contains_key(&id) {
            return Err(Refusal::Unavailable);
        }
        session.record.launcher = authority;
        session.snapshot_mut().handle.id = id.clone();
        // The launcher already reserved this ID. Persist the receipt before it
        // can receive COMMIT. A failed journal write only cancels preparation.
        self.broker
            .state
            .put(&id, &session.record)
            .map_err(|_| Refusal::Unavailable)?;
        sessions.insert(id.clone(), session);
        drop(sessions);
        let current =
            || (self.current)() && self.broker.state.check_path().is_ok() && ingress_current();
        let result = self.broker.grants.commit_at_revision(
            &self.identity,
            &profile.id,
            revision,
            current,
            || prepared.commit().map_err(|_| Refusal::Unavailable),
        );
        let started = match result {
            Ok(()) => (|| {
                let staged = prepared.staged().map_err(|_| Refusal::Unavailable)?;
                if let Some(gate) = release_gate {
                    self.broker.grants.commit_owner_at_revision(
                        &self.identity,
                        &profile.id,
                        revision,
                        gate,
                        || self.broker.state.check_path().is_ok() && ingress_current(),
                        || staged.release().map_err(|_| Refusal::Unavailable),
                    )?;
                }
                staged.started().map_err(|_| Refusal::Unavailable)
            })(),
            Err(refusal) => {
                prepared.cancel();
                Err(refusal)
            }
        };
        let activity_file = started.as_ref().ok().and_then(|_| {
            local::activity_file(
                &profile.socket,
                profile.launcher_uid,
                scope,
                &authority,
                &id,
            )
            .ok()
        });
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let session = sessions.get_mut(&id).ok_or(Refusal::Unavailable)?;
        session.opening = false;
        match started {
            Ok(mut lease) => {
                if let Some((file, observation)) = activity_file {
                    session.activity_file = Some(file);
                    lease.observation = observation;
                }
                session.lease = Some(lease);
            }
            Err(refusal) => {
                session.recovery_pending = true;
                session.close_state = if refusal == Refusal::Denied {
                    TerminalState::Revoked
                } else {
                    TerminalState::Lost
                };
                session.snapshot_mut().state = TerminalState::Closing;
                self.broker.persist(session);
                session.audit_lifecycle("open_interrupted");
                return Err(refusal);
            }
        }
        if self.revision(&profile.id) != Ok(revision) {
            session.start_close(TerminalState::Revoked);
            return Err(Refusal::Denied);
        }
        session.audit_lifecycle("opened");
        let snapshot = session.snapshot().clone();
        Ok((
            Some(TerminalAttachment {
                access: self.clone(),
                handle: snapshot.handle.clone(),
            }),
            snapshot,
        ))
    }

    fn owned<'a>(
        &self,
        handle: &TerminalHandle,
        sessions: &'a mut BTreeMap<String, Session>,
    ) -> Result<&'a mut Session, Refusal> {
        if !handle.is_valid() {
            return Err(Refusal::Invalid);
        }
        let session = sessions
            .get_mut(&handle.id)
            .filter(|session| session.record.owner == self.identity)
            .ok_or(Refusal::NotFound)?;
        if session.opening {
            return Err(Refusal::Busy);
        }
        // A retired caller must not revoke a session that already has a new writer.
        if !(self.current)() {
            return Err(Refusal::Denied);
        }
        // The attached writer and its caller normally hold the very same
        // live check, which can read the pinned enrollment from disk.
        let checked_session = session
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.current));
        if (!session.recovery_pending && !checked_session && !session.admission_current())
            || self.broker.state.check_path().is_err()
            || self
                .broker
                .grants
                .revision(&self.identity, &session.snapshot().profile)
                != Some(session.record.revision)
        {
            session.start_close(TerminalState::Revoked);
            return Err(Refusal::Denied);
        }
        let now = Instant::now();
        session.sample_detached_activity(now);
        if session.live() && !session.recovery_pending && session.deadline_expired(now) {
            session.start_close(TerminalState::Exited);
        }
        Ok(session)
    }

    pub fn attach(
        &self,
        handle: &TerminalHandle,
        output_offset: u64,
    ) -> Result<(TerminalAttachment, TerminalSnapshot), Refusal> {
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let session = self.owned(handle, &mut sessions)?;
        if session.snapshot().handle != *handle {
            return Err(Refusal::Stale);
        }
        if session.snapshot().state != TerminalState::Detached {
            return Err(Refusal::Busy);
        }
        if output_offset > session.snapshot().output_end {
            return Err(Refusal::Invalid);
        }
        let mut record = session.record.clone();
        record.snapshot.handle.epoch = handle.epoch.checked_add(1).ok_or(Refusal::Stale)?;
        record.snapshot.state = TerminalState::Attached;
        self.broker
            .state
            .put(&handle.id, &record)
            .map_err(|_| Refusal::Unavailable)?;
        let attachment = TerminalAttachment {
            access: self.clone(),
            handle: record.snapshot.handle.clone(),
        };
        session.record = record;
        session.timers.detached = None;
        session.timers.activity = Instant::now();
        session.current = Some(Arc::clone(&self.current));
        session.audit_lifecycle("reattached");
        Ok((attachment, session.snapshot().clone()))
    }

    pub fn list(&self) -> Result<Vec<TerminalSnapshot>, Refusal> {
        if !(self.current)() || self.broker.state.check_path().is_err() {
            return Err(Refusal::Denied);
        }
        let sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let mut visible: Vec<_> = sessions
            .values()
            .filter(|session| {
                !session.opening
                    && session.record.owner == self.identity
                    && (session.recovery_pending || session.admission_current())
                    && self.revision(&session.snapshot().profile) == Ok(session.record.revision)
            })
            .collect();
        visible.sort_by_key(|session| {
            (
                std::cmp::Reverse(session.live()),
                std::cmp::Reverse(session.timers.started),
            )
        });
        Ok(visible
            .into_iter()
            .take(MAX_LISTED)
            .map(|session| session.snapshot().clone())
            .collect())
    }

    /// Read the launcher's cgroup equality key for this exact live generation.
    /// This grants no control and never reopens a cgroup, drains output,
    /// refreshes the idle timer or recovers a persisted terminal receipt.
    #[must_use]
    pub fn session_observation(&self, handle: &TerminalHandle) -> Option<ContentDigest> {
        if !handle.is_valid() {
            return None;
        }
        let sample = || {
            let sessions = self.broker.sessions.try_lock().ok()?;
            let session = sessions.get(&handle.id)?;
            let snapshot = session.snapshot();
            let lease = session.lease.as_ref()?;
            if snapshot.handle != *handle
                || session.record.owner != self.identity
                || session.record.boot != self.broker.boot
                || !matches!(
                    snapshot.state,
                    TerminalState::Attached | TerminalState::Detached
                )
                || session.opening
                || session.recovery_pending
                || session.process_exit.is_some()
                || session.activity_file.is_none()
                || session.deadline_expired(Instant::now())
                || !lease.awaiting_exit()
            {
                return None;
            }
            Some((
                snapshot.profile.clone(),
                session.record.revision,
                Arc::clone(session.current.as_ref()?),
                lease.observation?,
            ))
        };
        // Enrollment and policy checks can consult disk. Never hold the
        // sessions mutex while they run, and fence a concurrent reattach.
        let (profile, revision, current, digest) = sample()?;
        if (!Arc::ptr_eq(&current, &self.current) && !current())
            || self.revision(&profile).ok()? != revision
        {
            return None;
        }
        let (next_profile, next_revision, next_current, next_digest) = sample()?;
        (profile == next_profile
            && revision == next_revision
            && Arc::ptr_eq(&current, &next_current)
            && digest == next_digest)
            .then_some(digest)
    }

    pub fn status(&self, handle: &TerminalHandle) -> Result<TerminalSnapshot, Refusal> {
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        Ok(self.owned(handle, &mut sessions)?.snapshot().clone())
    }

    pub fn close(&self, handle: &TerminalHandle) -> Result<TerminalSnapshot, Refusal> {
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let session = self.owned(handle, &mut sessions)?;
        if session.snapshot().handle != *handle {
            return Err(Refusal::Stale);
        }
        session.start_close(TerminalState::Exited);
        Ok(session.snapshot().clone())
    }
}

/// One attachment owns the sole input writer for its generation.
pub struct TerminalAttachment {
    access: TerminalAccess,
    handle: TerminalHandle,
}

pub enum TerminalOutput {
    Block(TerminalBlock),
    Gap { from: u64, to: u64 },
    State(TerminalSnapshot),
    Pending,
}

/// Result of a resize that reached the exact active PTY.
pub enum TerminalResizeOutcome {
    Applied(TerminalSize),
    /// The PTY readback still matches the previously confirmed grid.
    Unchanged(TerminalSize),
}

/// Readiness for one exact attachment. The descriptor only wakes the caller,
/// which still reads through the broker's grant, generation and offset checks.
pub struct TerminalOutputWatch {
    pty: Option<AsyncFd<std::fs::File>>,
    buffered: Option<watch::Receiver<()>>,
}

impl TerminalOutputWatch {
    /// Wake when the PTY is readable or broker maintenance made output available.
    pub async fn ready(&mut self) {
        let Self { pty, buffered } = self;
        tokio::select! {
            result = async {
                let Some(buffered) = buffered.as_mut() else {
                    return std::future::pending().await;
                };
                buffered.changed().await
            } => {
                if result.is_err() {
                    *buffered = None;
                }
            }
            closed = async {
                let Some(pty) = pty.as_ref() else {
                    return std::future::pending().await;
                };
                match pty.readable().await {
                    Ok(mut guard) => {
                        let readiness = guard.ready();
                        guard.clear_ready();
                        readiness.is_read_closed() || readiness.is_error()
                    }
                    Err(_) => true,
                }
            } => {
                if closed {
                    *pty = None;
                }
            }
        }
    }
}

impl TerminalAttachment {
    /// Subscribe to both the PTY and output the broker may have already read.
    /// The listener retains its periodic check for authority and final state.
    pub async fn watch_output(self: &Arc<Self>) -> Result<TerminalOutputWatch, Refusal> {
        let terminal = Arc::clone(self);
        let (pty, buffered) = tokio::task::spawn_blocking(move || {
            terminal.with_session(|session| {
                let pty = session
                    .lease
                    .as_ref()
                    .and_then(|lease| lease.master.try_clone().ok());
                Ok((pty, session.output_changes.subscribe()))
            })
        })
        .await
        .map_err(|_| Refusal::Unavailable)??;
        // tokio deprecates the safe constructors (RUSTSEC-2026-0386) for an
        // `inner` whose fd can change or close behind the reactor. This
        // cloned `File` is owned by the `AsyncFd` for its whole lifetime, and
        // the unsafe replacement is not allowed here.
        #[allow(deprecated)]
        let pty = pty.and_then(|pty| AsyncFd::with_interest(pty, Interest::READABLE).ok());
        Ok(TerminalOutputWatch {
            pty,
            buffered: Some(buffered),
        })
    }

    fn with_session<T>(
        &self,
        operation: impl FnOnce(&mut Session) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut sessions = self
            .access
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let session = self.access.owned(&self.handle, &mut sessions)?;
        if session.snapshot().handle != self.handle {
            return Err(Refusal::Stale);
        }
        operation(session)
    }

    pub fn input(&self, block: &TerminalBlock) -> Result<u64, Refusal> {
        self.with_session(|session| {
            if session.snapshot().state != TerminalState::Attached {
                return Err(Refusal::Stale);
            }
            session.input(block)
        })
    }

    pub fn resize(&self, size: TerminalSize) -> Result<TerminalSize, Refusal> {
        match self.resize_with_outcome(size)? {
            TerminalResizeOutcome::Applied(size) => Ok(size),
            TerminalResizeOutcome::Unchanged(_) => Err(Refusal::Unavailable),
        }
    }

    /// Apply a grid or read back the unchanged previous grid on the exact PTY.
    pub fn resize_with_outcome(
        &self,
        size: TerminalSize,
    ) -> Result<TerminalResizeOutcome, Refusal> {
        let size = size.validate().map_err(|_| Refusal::Invalid)?;
        self.with_session(|session| {
            if session.snapshot().state != TerminalState::Attached {
                return Err(Refusal::Stale);
            }
            let lease = session.lease.as_ref().ok_or(Refusal::Unavailable)?;
            if launcher::resize(&lease.master, size).is_err() {
                let previous = session.snapshot().size;
                if launcher::terminal_size(&lease.master).ok() == Some(previous)
                    && (self.access.current)()
                {
                    return Ok(TerminalResizeOutcome::Unchanged(previous));
                }
                return Err(Refusal::Unavailable);
            }
            session.snapshot_mut().size = size;
            session.timers.activity = Instant::now();
            Ok(TerminalResizeOutcome::Applied(size))
        })
    }

    pub fn output(&self, offset: u64) -> Result<TerminalOutput, Refusal> {
        self.with_session(|session| {
            if session.snapshot().state == TerminalState::Detached {
                return Err(Refusal::Stale);
            }
            if session.snapshot().state == TerminalState::Attached
                && offset == session.snapshot().output_end
            {
                drain_output(session);
            }
            let snapshot = session.snapshot();
            if offset < snapshot.output_start {
                return Ok(TerminalOutput::Gap {
                    from: offset,
                    to: snapshot.output_start,
                });
            }
            if offset > snapshot.output_end {
                return Err(Refusal::Invalid);
            }
            if offset < snapshot.output_end {
                let start = usize::try_from(offset - snapshot.output_start)
                    .map_err(|_| Refusal::Invalid)?;
                let bytes = session
                    .output
                    .iter()
                    .skip(start)
                    .take(MAX_TERMINAL_BLOCK_BYTES)
                    .copied()
                    .collect();
                return Ok(TerminalOutput::Block(TerminalBlock { offset, bytes }));
            }
            Ok(match snapshot.state {
                TerminalState::Attached | TerminalState::Closing => TerminalOutput::Pending,
                _ => TerminalOutput::State(snapshot.clone()),
            })
        })
    }

    pub fn detach(&self) -> Result<TerminalSnapshot, Refusal> {
        self.detach_inner("detached")
    }

    fn detach_inner(&self, transition: &'static str) -> Result<TerminalSnapshot, Refusal> {
        self.with_session(|session| {
            if session.snapshot().state == TerminalState::Attached {
                session.snapshot_mut().state = TerminalState::Detached;
                session.current = Some(Arc::clone(&self.access.detached_current));
                let now = Instant::now();
                session.timers.detached = Some(now);
                session.timers.activity = now;
                session.cpu_usage = session.activity_file.as_mut().and_then(read_cpu_usage);
                self.access.broker.persist(session);
                session.audit_lifecycle(transition);
            } else if !session.live() {
                session.clear_output();
            }
            Ok(session.snapshot().clone())
        })
    }
}

impl Drop for TerminalAttachment {
    fn drop(&mut self) {
        let _ = self.detach_inner("disconnected");
    }
}

pub(crate) fn load_trusted<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&read_config(&state::root_file(
        path,
    )?)?)?)
}

fn read_config(file: &std::fs::File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::other("terminal config too large"));
    }
    Ok(bytes)
}

fn open_digest(profile: &str, size: TerminalSize) -> [u8; 32] {
    let mut digest = blake3::Hasher::new_derive_key("harw terminal v1 open request");
    digest.update(profile.as_bytes());
    digest.update(&[0]);
    digest.update(&size.rows.to_be_bytes());
    digest.update(&size.cols.to_be_bytes());
    *digest.finalize().as_bytes()
}

/// A separate context keeps the receipts of plain opens unchanged and makes
/// the same request ID with another folder, or without one, a different request.
fn open_in_digest(profile: &str, size: TerminalSize, directory: &str) -> [u8; 32] {
    let mut digest = blake3::Hasher::new_derive_key("harw terminal v3 open in request");
    digest.update(profile.as_bytes());
    digest.update(&[0]);
    digest.update(&size.rows.to_be_bytes());
    digest.update(&size.cols.to_be_bytes());
    digest.update(directory.as_bytes());
    *digest.finalize().as_bytes()
}

#[cfg(test)]
mod tests;
