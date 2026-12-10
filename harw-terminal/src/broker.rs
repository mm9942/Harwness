//! The gateway owns grant checks, the generation fence and bounded I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harw_job_core::ExitOutcome;
use harw_protocol::terminal::{
    MAX_TERMINAL_BLOCK_BYTES, TerminalBlock, TerminalErrorCode as Refusal, TerminalHandle,
    TerminalLimits, TerminalProfileInfo, TerminalSize, TerminalSnapshot, TerminalState,
    next_block_offset,
};
use harw_types::{DeviceId, NodeId, TenantId};
use serde::{Deserialize, Serialize};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::sync::watch;

use crate::{launcher, local, state};

const LIMITS: TerminalLimits = TerminalLimits {
    max_block_bytes: MAX_TERMINAL_BLOCK_BYTES as u32,
    output_buffer_bytes: 256 * 1024,
    detached_grace_secs: 60,
    idle_secs: 15 * 60,
    lifetime_secs: 8 * 60 * 60,
    sessions_per_device: 2,
    sessions_per_node: 8,
};
const MAX_RECORDS: usize = 32;
const MAX_LISTED: usize = 8;
const TERMINAL_SOCKETS_PER_NODE: u8 = 32;
const MAX_PROFILES: usize = 8;
const MAX_GRANTS: usize = 128;
const MAX_CONFIG_BYTES: u64 = 128 * 1024;
const INPUT_BYTES_PER_SECOND: u64 = 64 * 1024;
const TURN: Duration = Duration::from_millis(25);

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
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantPolicy {
    #[serde(default)]
    capability: GrantCapability,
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
            if grant.identity.key_fingerprint == [0; 32]
                || grant.expires_unix_secs == 0
                || !state::valid_profile(&grant.profile)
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

#[derive(PartialEq, Eq)]
struct GrantPublication {
    policy: GrantPolicy,
    file: Option<GrantFileStamp>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GrantFileStamp {
    identity: (u64, u64, i64, i64),
    digest: blake3::Hash,
}

impl GrantPublication {
    fn read(path: &Path) -> io::Result<Self> {
        let file = state::root_file(path)?;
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
            }),
        })
    }
}

/// Terminal grants managed independently from session roles and file grants.
pub struct TerminalGrantTable {
    file: Option<PathBuf>,
    policy: Mutex<GrantPublication>,
}

impl TerminalGrantTable {
    pub fn new(revision: u64, grants: Vec<TerminalGrant>) -> io::Result<Self> {
        let policy = GrantPolicy { capability: GrantCapability::Terminal, revision, grants };
        policy.validate()?;
        Ok(Self {
            file: None,
            policy: Mutex::new(GrantPublication { policy, file: None }),
        })
    }

    pub fn from_file(path: PathBuf) -> io::Result<Self> {
        Self::from_capability_file(path, GrantCapability::Terminal)
    }

    #[cfg(feature = "operator-command")]
    pub(crate) fn from_command_file(path: PathBuf) -> io::Result<Self> {
        Self::from_capability_file(path, GrantCapability::OperatorCommand)
    }

    fn from_capability_file(path: PathBuf, capability: GrantCapability) -> io::Result<Self> {
        let policy = GrantPublication::read(&path)?;
        if policy.policy.capability != capability {
            return Err(io::Error::other("grant file names a different capability"));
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
        let next = GrantPolicy { capability: GrantCapability::Terminal, revision, grants };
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

    pub(crate) fn commit_at_revision<T>(
        &self,
        identity: &TerminalIdentity,
        profile: &str,
        expected: u64,
        current: impl FnOnce() -> bool,
        commit: impl FnOnce() -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut policy = self.policy.lock().map_err(|_| Refusal::Denied)?;
        if self.revision_of(&mut policy, identity, profile) != Some(expected) {
            return Err(Refusal::Denied);
        }
        let observed = policy.file;
        if !current()
            || self.revision_of(&mut policy, identity, profile) != Some(expected)
            || policy.file != observed
        {
            return Err(Refusal::Denied);
        }
        // The same monotonically published file fenced the enrollment check.
        // The second snapshot follows all blocking authorization callbacks.
        // Only the nonblocking send follows it, under the in-memory policy lock.
        commit()
    }

    fn refresh(&self, current: &mut GrantPublication) -> Option<()> {
        if let Some(path) = &self.file {
            let next = GrantPublication::read(path).ok()?;
            if next.policy.capability != current.policy.capability
                || next.policy.revision < current.policy.revision
                || next.policy.revision == current.policy.revision && next != *current
            {
                return None;
            }
            *current = next;
        }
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
    pub profiles: Vec<TerminalProfile>,
    pub grants: Arc<TerminalGrantTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    node: NodeId,
    state_dir: PathBuf,
    profiles: Vec<TerminalProfile>,
    grant_file: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    owner: TerminalIdentity,
    revision: u64,
    request_digest: [u8; 32],
    launcher: local::LauncherIdentity,
    boot: String,
    snapshot: TerminalSnapshot,
}

struct Session {
    record: Record,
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
}

struct Timers {
    started: Instant,
    activity: Instant,
    detached: Option<Instant>,
    current_check: Instant,
}

impl Timers {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            activity: now,
            detached: None,
            current_check: now,
        }
    }
}

impl Session {
    fn new(
        record: Record,
        lease: Option<local::Lease>,
        current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        let now = Instant::now();
        Self {
            recovery_pending: lease.is_none() && record.snapshot.state == TerminalState::Closing,
            record,
            lease,
            current,
            output: VecDeque::new(),
            output_changes: watch::channel(()).0,
            timers: Timers::new(now),
            close_state: TerminalState::Exited,
            input_credit: u64::from(LIMITS.max_block_bytes),
            refreshed_credit: now,
            process_exit: None,
            opening: false,
        }
    }

    fn snapshot(&self) -> &TerminalSnapshot {
        &self.record.snapshot
    }
    fn snapshot_mut(&mut self) -> &mut TerminalSnapshot {
        &mut self.record.snapshot
    }
    fn live(&self) -> bool {
        self.lease.is_some() || self.recovery_pending || self.opening
    }

    fn admission_current(&self) -> bool {
        !self.live() || self.current.as_ref().is_some_and(|check| check())
    }

    fn deadline_expired(&self, now: Instant) -> bool {
        now.duration_since(self.timers.activity).as_secs() >= u64::from(LIMITS.idle_secs)
            || now.duration_since(self.timers.started).as_secs() >= u64::from(LIMITS.lifetime_secs)
            || self.timers.detached.is_some_and(|when| {
                now.duration_since(when).as_secs() >= u64::from(LIMITS.detached_grace_secs)
            })
    }

    fn start_close(&mut self, reason: TerminalState) {
        if self.live()
            && (self.snapshot().state != TerminalState::Closing || reason == TerminalState::Revoked)
        {
            let changed = self.snapshot().state != TerminalState::Closing || self.close_state != reason;
            self.snapshot_mut().state = TerminalState::Closing;
            self.close_state = reason;
            if reason == TerminalState::Revoked {
                self.output.clear();
                self.snapshot_mut().output_start = self.snapshot().output_end;
            }
            if changed {
                self.output_changes.send_replace(());
            }
        }
    }

    fn push_output(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        let end = self.snapshot().output_end;
        let end = next_block_offset(end, end, bytes.len()).map_err(|_| Refusal::Invalid)?;
        let capacity = LIMITS.output_buffer_bytes as usize;
        let evicted = (self.output.len() + bytes.len()).saturating_sub(capacity);
        self.output.drain(..evicted);
        self.output.extend(bytes);
        self.snapshot_mut().output_start = end - self.output.len() as u64;
        self.snapshot_mut().output_end = end;
        Ok(())
    }

    fn clear_output(&mut self) {
        self.output.clear();
        self.output.shrink_to_fit();
        self.snapshot_mut().output_start = self.snapshot().output_end;
    }

    fn ended(&mut self, outcome: ExitOutcome) {
        if self.timers.detached.is_some()
            || self.recovery_pending
            || self.close_state == TerminalState::Revoked
        {
            self.clear_output();
        }
        self.lease = None;
        self.current = None;
        self.recovery_pending = false;
        self.snapshot_mut().state = self.close_state;
        match outcome {
            ExitOutcome::Exited(code) => self.snapshot_mut().exit_code = Some(code),
            ExitOutcome::Signaled { signal, .. } => self.snapshot_mut().signal = Some(signal),
            _ => {}
        }
        self.output_changes.send_replace(());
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
            .min(u128::from(LIMITS.max_block_bytes));
        if earned > 0 {
            self.refreshed_credit = Instant::now();
            self.input_credit =
                (self.input_credit + earned as u64).min(u64::from(LIMITS.max_block_bytes));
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
    node: NodeId,
    boot: String,
    profiles: BTreeMap<String, TerminalProfile>,
    grants: Arc<TerminalGrantTable>,
    state: state::State,
    sessions: Mutex<BTreeMap<String, Session>>,
    route_sockets: Mutex<RouteSockets>,
}

impl TerminalService {
    /// Bounds attached and directory sockets for one device.
    pub const SOCKETS_PER_DEVICE: usize = 4;

    /// A root-owned, bounded startup file referencing an independent root-owned grant file.
    pub fn from_file(path: &Path) -> io::Result<Arc<Self>> {
        let config: FileConfig = load_trusted(path)?;
        let grants = TerminalGrantTable::from_file(config.grant_file)?;
        Self::start(TerminalServiceConfig {
            node: config.node,
            profiles: config.profiles,
            state_dir: config.state_dir,
            grants: Arc::new(grants),
        })
    }

    pub fn start(config: TerminalServiceConfig) -> io::Result<Arc<Self>> {
        let local_uid = rustix::process::geteuid().as_raw();
        if local_uid == 0 || config.profiles.is_empty() || config.profiles.len() > MAX_PROFILES {
            return Err(io::Error::other(
                "terminal broker requires a non-root account and a bounded profile catalog",
            ));
        }
        let mut profiles = BTreeMap::new();
        let mut launchers = BTreeSet::new();
        for profile in config.profiles {
            if !state::valid_profile(&profile.id)
                || !state::valid_profile(&profile.account)
                || profile.launcher_uid == 0
                || profile.launcher_uid == local_uid
                || !profile.socket.is_absolute()
                || profiles.contains_key(&profile.id)
                || !launchers.insert(profile.launcher_uid)
            {
                return Err(io::Error::other("invalid or overlapping terminal profile"));
            }
            profiles.insert(profile.id.clone(), profile);
        }
        let state = state::State::open(config.state_dir)?;
        let boot = state::boot_id()?;
        let mut sessions = BTreeMap::new();
        for (id, mut record) in state.recover::<Record>()? {
            if !state::valid_id(&record.snapshot.open_request_id)
                || !record.snapshot.handle.is_valid()
                || record.snapshot.handle.id != id
                || record.owner.node != config.node
                || !profiles.contains_key(&record.snapshot.profile)
                || record.snapshot.size.validate().is_err()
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
            let mut session = Session::new(record, None, None);
            // No in-memory transcript survives the gateway restart.
            session.snapshot_mut().output_start = session.snapshot().output_end;
            if session.recovery_pending {
                session.close_state = TerminalState::Lost
            }
            sessions.insert(id, session);
        }
        let broker = Arc::new(Self {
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

    pub fn access(
        self: &Arc<Self>,
        identity: TerminalIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<TerminalAccess, Refusal> {
        if identity.node != self.node || identity.key_fingerprint == [0; 32] || !current() {
            return Err(Refusal::Denied);
        }
        Ok(TerminalAccess {
            broker: Arc::clone(self),
            identity,
            current,
        })
    }

    fn sweep(&self) {
        self.sweep_with_recovery(|profile, launcher, id| {
            local::recovery_complete(&profile.socket, profile.launcher_uid, launcher, id).is_ok()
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
                        recoveries.push((profile, session.snapshot().handle.clone(), session.record.launcher));
                    }
                }
                continue;
            }
            if now.duration_since(session.timers.current_check) >= Duration::from_millis(250) {
                session.timers.current_check = now;
                if !session.current.as_ref().is_some_and(|current| current())
                    || self
                        .grants
                        .revision(&session.record.owner, &session.record.snapshot.profile)
                        != Some(session.record.revision)
                {
                    session.start_close(TerminalState::Revoked);
                }
            }
            if session.deadline_expired(now) {
                session.start_close(TerminalState::Exited)
            }
            if tick(session) {
                self.persist(session)
            }
        }
        drop(sessions);

        // A launcher cleanup request can wait without blocking unrelated PTY I/O.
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
    if session.snapshot().output_end != output_before {
        session.output_changes.send_replace(());
    }
    false
}

/// Read one block under the session lock, preserving the master PTY byte order.
fn drain_output(session: &mut Session) -> bool {
    let Some(lease) = session.lease.as_mut() else {
        return true;
    };
    let mut buffer = [0; MAX_TERMINAL_BLOCK_BYTES];
    match lease.master.read(&mut buffer) {
        Ok(count) if count > 0 => {
            if session.close_state != TerminalState::Revoked {
                let Some(bytes) = buffer.get(..count) else {
                    return false;
                };
                if session.push_output(bytes).is_err() {
                    session.start_close(TerminalState::Lost)
                }
            }
            false
        }
        Ok(_) => true,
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
    current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl TerminalAccess {
    fn revision(&self, profile: &str) -> Result<u64, Refusal> {
        if !(self.current)() {
            return Err(Refusal::Denied);
        }
        self.broker
            .grants
            .revision(&self.identity, profile)
            .ok_or(Refusal::Denied)
    }

    fn eligible(&self) -> bool {
        if !(self.current)() {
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
                if local::probe(&profile.socket, profile.launcher_uid).is_ok()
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
        Ok((ready, LIMITS))
    }

    pub fn open(
        &self,
        request_id: &str,
        profile: &str,
        size: TerminalSize,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal> {
        if !state::valid_id(request_id) {
            return Err(Refusal::Invalid);
        }
        let size = size.validate().map_err(|_| Refusal::Invalid)?;
        let revision = self.revision(profile)?;
        let profile = self.broker.profiles.get(profile).ok_or(Refusal::Denied)?;
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let request_digest = open_digest(profile.id.as_str(), size);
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
        if sessions.values().filter(|item| item.live()).count() >= LIMITS.sessions_per_node as usize
            || sessions
                .values()
                .filter(|item| item.live() && item.record.owner.device == self.identity.device)
                .count()
                >= LIMITS.sessions_per_device as usize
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
        };
        let mut session = Session::new(record, None, Some(Arc::clone(&self.current)));
        session.opening = true;
        sessions.insert(reserved.clone(), session);
        drop(sessions);
        let prepared = local::probe(&profile.socket, profile.launcher_uid).and_then(|authority| {
            local::PreparedLease::prepare(&profile.socket, profile.launcher_uid, &authority, size)
                .map(|prepared| (authority, prepared))
        });
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let mut session = sessions.remove(&reserved).ok_or(Refusal::Unavailable)?;
        let (authority, mut prepared) = prepared.map_err(|_| Refusal::Unavailable)?;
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
        let result = self.broker.grants.commit_at_revision(
            &self.identity,
            &profile.id,
            revision,
            || (self.current)(),
            || prepared.commit().map_err(|_| Refusal::Unavailable),
        );
        let started = match result {
            Ok(()) => prepared.started().map_err(|_| Refusal::Unavailable),
            Err(refusal) => {
                prepared.cancel();
                Err(refusal)
            }
        };
        let mut sessions = self
            .broker
            .sessions
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let session = sessions.get_mut(&id).ok_or(Refusal::Unavailable)?;
        session.opening = false;
        match started {
            Ok(lease) => session.lease = Some(lease),
            Err(refusal) => {
                session.recovery_pending = true;
                session.close_state = if refusal == Refusal::Denied {
                    TerminalState::Revoked
                } else {
                    TerminalState::Lost
                };
                session.snapshot_mut().state = TerminalState::Closing;
                self.broker.persist(session);
                return Err(refusal);
            }
        }
        if self.revision(&profile.id) != Ok(revision) {
            session.start_close(TerminalState::Revoked);
            return Err(Refusal::Denied);
        }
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
        let same_admission = session.current.as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.current));
        if !(self.current)() {
            // Withdraw this writer's own authority, never a replacement's.
            if same_admission {
                session.start_close(TerminalState::Revoked);
            }
            return Err(Refusal::Denied);
        }
        if (!session.recovery_pending && !same_admission && !session.admission_current())
            || self.broker.state.check_path().is_err()
            || self.broker.grants.revision(&self.identity, &session.snapshot().profile)
                != Some(session.record.revision)
        {
            session.start_close(TerminalState::Revoked);
            return Err(Refusal::Denied);
        }
        if session.live() && !session.recovery_pending && session.deadline_expired(Instant::now()) {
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
        Ok((attachment, session.snapshot().clone()))
    }

    pub fn list(&self) -> Result<Vec<TerminalSnapshot>, Refusal> {
        if !(self.current)() {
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

/// The result of attempting to resize the currently attached terminal.
pub enum TerminalResizeOutcome {
    /// The PTY accepted this grid.
    Applied(TerminalSize),
    /// The PTY refused the resize and independently reported its previous grid.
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
    /// Subscribe to both the PTY and output a maintenance sweep already read.
    pub async fn watch_output(self: &Arc<Self>) -> Result<TerminalOutputWatch, Refusal> {
        let terminal = Arc::clone(self);
        let (pty, buffered) = tokio::task::spawn_blocking(move || {
            terminal.with_session(|session| {
                let pty = session.lease.as_ref().and_then(|lease| lease.master.try_clone().ok());
                Ok((pty, session.output_changes.subscribe()))
            })
        })
        .await
        .map_err(|_| Refusal::Unavailable)??;
        Ok(TerminalOutputWatch {
            pty: pty.and_then(|pty| AsyncFd::with_interest(pty, Interest::READABLE).ok()),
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

    /// Resize the active PTY or verify that the previous grid is unchanged.
    pub fn resize_with_outcome(&self, size: TerminalSize) -> Result<TerminalResizeOutcome, Refusal> {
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
        self.detach_inner()
    }

    fn detach_inner(&self) -> Result<TerminalSnapshot, Refusal> {
        self.with_session(|session| {
            if session.snapshot().state == TerminalState::Attached {
                session.snapshot_mut().state = TerminalState::Detached;
                session.timers.detached = Some(Instant::now());
                self.access.broker.persist(session);
            } else if !session.live() {
                session.clear_output();
            }
            Ok(session.snapshot().clone())
        })
    }
}

impl Drop for TerminalAttachment {
    fn drop(&mut self) {
        let _ = self.detach_inner();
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

#[cfg(test)]
mod tests;
