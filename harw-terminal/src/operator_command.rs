//! Durable admission and bounded output for independently granted fixed commands.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harw_job_core::ExitOutcome;
use harw_job_exec::TerminalDirectoryIdentity;
use harw_protocol::operator_command::{
    Channel, CommandSpec, CommandState, CommandStatus, MAX_BLOCK_BYTES, MAX_OUTPUT_BYTES,
    MAX_PROFILES, OutputBlock, ProfileInfo, Receipt, Refusal, is_owner_host_profile,
};
use harw_types::{DeviceId, NodeId, TenantId};
use serde::{Deserialize, Serialize};

use crate::broker::{TerminalGrantTable, TerminalIdentity, load_trusted};
use crate::state::{self, State};
use crate::{ExecutionScope, LauncherInspection, OwnerExecutionGate};

pub(crate) mod local;

const MAX_SOCKETS: usize = 32;
const MAX_DEVICE_SOCKETS: usize = 4;
const MAX_JOBS: usize = 8;
const MAX_DEVICE_JOBS: usize = 2;
const MAX_RECEIPTS: usize = 4096;
const TURN: Duration = Duration::from_millis(25);
const CLEANUP_GRACE: Duration = Duration::from_secs(4);

/// Human identity proved by the accepted Onion stream and enrollment mapper.
pub struct OperatorCommandIdentity {
    pub tenant: TenantId,
    pub device: DeviceId,
    pub peer_node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub node: NodeId,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(skip)]
    execution_scope: ExecutionScope,
    info: ProfileInfo,
    launcher_uid: u32,
    socket: PathBuf,
    custody: Option<[u8; 32]>,
}

impl Profile {
    fn fingerprint(&self) -> Result<[u8; 32], Refusal> {
        self.info.fingerprint()
    }

    fn probe(&self) -> Result<[u8; 32], Refusal> {
        let actual = local::probe(
            &self.socket,
            self.launcher_uid,
            self.execution_scope,
            &self.fingerprint()?,
        )
        .map_err(|_| Refusal::Unavailable)?;
        if actual == [0; 32] || self.custody.is_some_and(|expected| actual != expected) {
            return Err(Refusal::Unavailable);
        }
        Ok(actual)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    execution_scope: ExecutionScope,
    node: NodeId,
    state_dir: PathBuf,
    state_dir_identity: TerminalDirectoryIdentity,
    grant_file: PathBuf,
    profiles: Vec<Profile>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
    profile: [u8; 32],
    custody: [u8; 32],
    id: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    owner: TerminalIdentity,
    revision: u64,
    status: CommandStatus,
    recovery: Option<Recovery>,
}

#[derive(Default)]
struct Table {
    active: BTreeMap<String, Arc<OperatorCommandRun>>,
    sockets: HashMap<DeviceId, usize>,
    receipts: usize,
}

impl Table {
    fn check_capacity(&self, device: &DeviceId) -> Result<(), Refusal> {
        if self.receipts >= MAX_RECEIPTS
            || self.active.len() >= MAX_JOBS
            || self
                .active
                .values()
                .filter(|job| &job.device == device)
                .count()
                >= MAX_DEVICE_JOBS
        {
            return Err(Refusal::Busy);
        }
        Ok(())
    }
}

/// Service composed only from a root-owned startup file and separate grants.
pub struct OperatorCommandService {
    execution_scope: ExecutionScope,
    boot: Option<String>,
    node: NodeId,
    profiles: BTreeMap<String, Profile>,
    grants: TerminalGrantTable,
    journal: State,
    journal_unavailable: AtomicBool,
    table: Mutex<Table>,
}

impl OperatorCommandService {
    pub fn from_file(path: &std::path::Path) -> io::Result<Arc<Self>> {
        let config: Config = load_trusted(path)?;
        let uid = check_catalog(&config.profiles, config.execution_scope)?;
        let owner_host = config.execution_scope == ExecutionScope::OwnerHost;
        if owner_host {
            if config.state_dir == std::path::Path::new(harw_job_exec::OWNER_HOST_CWD) {
                return Err(io::Error::other(
                    "owner command requires a separate journal directory",
                ));
            }
            state::root_private_dir(&config.state_dir)?;
        }
        let boot = owner_host.then(state::boot_id).transpose()?;
        let profiles = indexed_profiles(config.profiles, uid, config.execution_scope)?;
        let grants =
            TerminalGrantTable::from_command_file(config.grant_file, config.execution_scope)?;
        let journal = State::open(config.state_dir, config.state_dir_identity)?;
        let receipts = recover(&journal, &profiles, &config.node)?;
        Ok(Arc::new(Self {
            execution_scope: config.execution_scope,
            boot,
            node: config.node,
            profiles,
            grants,
            journal,
            journal_unavailable: AtomicBool::new(false),
            table: Mutex::new(Table {
                receipts,
                ..Table::default()
            }),
        }))
    }

    /// Look at the launchers and grants behind a gateway startup file.
    ///
    /// This never opens or locks the state directory, so it works next to a
    /// running gateway. It starts no service and creates no receipt or grant.
    /// Callers must not derive authority from the result. The probes use a
    /// normal launcher worker slot and block up to the launcher socket
    /// timeouts per profile, so call this from a blocking context.
    pub fn inspect(path: &std::path::Path) -> io::Result<LauncherInspection> {
        let config: Config = load_trusted(path)?;
        let scope = config.execution_scope;
        let uid = check_catalog(&config.profiles, scope)?;
        let profiles = indexed_profiles(config.profiles, uid, scope)?;
        let grants = TerminalGrantTable::from_command_file(config.grant_file, scope).ok();
        Ok(LauncherInspection {
            profiles: profiles.len(),
            // The probe also refuses a launcher whose custody differs from its pin.
            ready_profiles: profiles
                .values()
                .filter(|profile| profile.probe().is_ok())
                .count(),
            granted_profiles: grants.map(|grants| {
                profiles
                    .keys()
                    .filter(|id| grants.has_current_grant(&config.node, id))
                    .count()
            }),
        })
    }

    fn check_journal(&self) -> Result<(), Refusal> {
        if self.journal_unavailable.load(Ordering::Acquire) {
            return Err(Refusal::Unavailable);
        }
        self.journal.check_path().map_err(|_| Refusal::Unavailable)
    }

    fn persist(&self, key: &str, record: &Record) -> Result<(), Refusal> {
        self.journal.put(key, record).map_err(|_| {
            // A partially durable receipt cannot authorize another attempt.
            self.journal_unavailable.store(true, Ordering::Release);
            Refusal::Unavailable
        })
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }

    pub fn requires_owner(&self) -> bool {
        self.execution_scope == ExecutionScope::OwnerHost
    }

    pub fn admit(
        self: &Arc<Self>,
        identity: OperatorCommandIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<OperatorCommandAccess, Refusal> {
        self.admit_scoped(identity, current, None)
    }

    pub fn admit_with_owner_gate(
        self: &Arc<Self>,
        identity: OperatorCommandIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        release_gate: Arc<OwnerExecutionGate>,
    ) -> Result<OperatorCommandAccess, Refusal> {
        self.admit_scoped(identity, current, Some(release_gate))
    }

    fn admit_scoped(
        self: &Arc<Self>,
        identity: OperatorCommandIdentity,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        release_gate: Option<Arc<OwnerExecutionGate>>,
    ) -> Result<OperatorCommandAccess, Refusal> {
        let identity = TerminalIdentity {
            tenant: identity.tenant,
            device: identity.device,
            peer_node: identity.peer_node,
            key_fingerprint: identity.key_fingerprint,
            node: identity.node,
        };
        if identity.node != self.node
            || identity.key_fingerprint == [0; 32]
            || !current()
            || !self
                .profiles
                .keys()
                .any(|id| self.grants.revision(&identity, id).is_some())
        {
            return Err(Refusal::Denied);
        }
        self.check_journal()?;
        let mut table = self.table.lock().map_err(|_| Refusal::Unavailable)?;
        if table.sockets.values().sum::<usize>() >= MAX_SOCKETS
            || table
                .sockets
                .get(&identity.device)
                .copied()
                .unwrap_or_default()
                >= MAX_DEVICE_SOCKETS
        {
            return Err(Refusal::Busy);
        }
        let device = identity.device.clone();
        *table.sockets.entry(device.clone()).or_default() += 1;
        Ok(OperatorCommandAccess {
            authority: CommandAuthority {
                service: Arc::clone(self),
                identity,
                current,
                release_gate,
                fleet_release: None,
            },
            _permit: Arc::new(SocketPermit {
                service: Arc::clone(self),
                device,
            }),
        })
    }
}

/// Match this process account and the catalog size to the scope. Returns the gateway UID.
fn check_catalog(profiles: &[Profile], execution_scope: ExecutionScope) -> io::Result<u32> {
    let uid = rustix::process::geteuid().as_raw();
    let owner_host = execution_scope == ExecutionScope::OwnerHost;
    if owner_host != (uid == 0)
        || rustix::process::getuid().as_raw() != uid
        || profiles.is_empty()
        || profiles.len() > MAX_PROFILES
    {
        return Err(io::Error::other(
            "invalid operator command gateway identity or profiles",
        ));
    }
    Ok(uid)
}

fn indexed_profiles(
    configured: Vec<Profile>,
    gateway_uid: u32,
    execution_scope: ExecutionScope,
) -> io::Result<BTreeMap<String, Profile>> {
    let mut profiles = BTreeMap::new();
    let mut sockets = BTreeSet::new();
    let mut launcher_uids = BTreeSet::new();
    let owner_host = execution_scope == ExecutionScope::OwnerHost;
    for mut profile in configured {
        if !profile.info.is_valid()
            || profile.custody == Some([0; 32])
            || !owner_host && profile.custody.is_none()
            || is_owner_host_profile(&profile.info.id) != owner_host
            || !profile.socket.is_absolute()
            || !execution_scope.permits_uid_pair(gateway_uid, profile.launcher_uid)
            || !sockets.insert(profile.socket.clone())
            || !owner_host && !launcher_uids.insert(profile.launcher_uid)
            || profiles.contains_key(&profile.info.id)
        {
            return Err(io::Error::other(
                "invalid or duplicate operator command profile",
            ));
        }
        if owner_host {
            crate::local::check_owner_socket_path(&profile.socket)?;
        }
        profile.execution_scope = execution_scope;
        profiles.insert(profile.info.id.clone(), profile);
    }
    Ok(profiles)
}

struct SocketPermit {
    service: Arc<OperatorCommandService>,
    device: DeviceId,
}

impl Drop for SocketPermit {
    fn drop(&mut self) {
        if let Ok(mut table) = self.service.table.lock()
            && let Some(sockets) = table.sockets.get_mut(&self.device)
        {
            *sockets -= 1;
            if *sockets == 0 {
                table.sockets.remove(&self.device);
            }
        }
    }
}

#[derive(Clone)]
pub struct OperatorCommandAccess {
    authority: CommandAuthority,
    _permit: Arc<SocketPermit>,
}

impl OperatorCommandAccess {
    pub fn ready(&self) -> Result<Vec<ProfileInfo>, Refusal> {
        self.authority.ready()
    }

    pub fn submit(
        &self,
        spec: CommandSpec,
        receipt: Receipt,
    ) -> Result<OperatorCommandSubmission, Refusal> {
        self.authority.submit(spec, receipt, &|| true)
    }

    pub fn submit_on_ingress(
        &self,
        spec: CommandSpec,
        receipt: Receipt,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<OperatorCommandSubmission, Refusal> {
        self.authority.submit(spec, receipt, ingress_current)
    }

    /// The Fleet role can only narrow an otherwise authorized C1 submission.
    /// Keep its expiry and withdrawal checks until the actual exec release.
    pub fn submit_on_fleet_ingress(
        &self,
        spec: CommandSpec,
        receipt: Receipt,
        ingress_current: &dyn Fn() -> bool,
        release_checks: harw_protocol::fleet_process::ProcessRelease,
    ) -> Result<OperatorCommandSubmission, Refusal> {
        let mut authority = self.authority.clone();
        authority.fleet_release = Some(release_checks);
        authority.submit(spec, receipt, ingress_current)
    }

    pub fn status(&self, receipt: &Receipt) -> Result<CommandStatus, Refusal> {
        self.authority.status(receipt)
    }

    pub fn cancel(&self, receipt: &Receipt) -> Result<CommandStatus, Refusal> {
        self.authority.lookup(receipt, true, &|| true)
    }

    pub fn cancel_on_ingress(
        &self,
        receipt: &Receipt,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<CommandStatus, Refusal> {
        self.authority.lookup(receipt, true, ingress_current)
    }

    pub fn progress(
        &self,
        run: &OperatorCommandRun,
        stdout: u64,
        stderr: u64,
    ) -> Result<OperatorCommandProgress, Refusal> {
        self.authority.progress(run, stdout, stderr)
    }
}

/// A detached execution owns its policy/recovery and job quota, never the
/// socket admission permit belonging to the actual WebSocket handler.
#[derive(Clone)]
struct CommandAuthority {
    service: Arc<OperatorCommandService>,
    identity: TerminalIdentity,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    release_gate: Option<Arc<OwnerExecutionGate>>,
    fleet_release: Option<harw_protocol::fleet_process::ProcessRelease>,
}

impl CommandAuthority {
    fn revision(&self, profile: &str) -> Result<u64, Refusal> {
        if !(self.current)() || !self.service.profiles.contains_key(profile) {
            return Err(Refusal::Denied);
        }
        self.service.check_journal()?;
        self.service
            .grants
            .revision(&self.identity, profile)
            .ok_or(Refusal::Denied)
    }

    pub fn ready(&self) -> Result<Vec<ProfileInfo>, Refusal> {
        let mut profiles = Vec::new();
        for profile in self.service.profiles.values() {
            if let Ok(revision) = self.revision(&profile.info.id)
                && profile.probe().is_ok()
            {
                profiles.push((profile.info.clone(), revision));
            }
        }
        profiles.retain(|(profile, revision)| self.revision(&profile.id) == Ok(*revision));
        // Metadata reconciliation stays available even if execution is offline.
        if !self
            .service
            .profiles
            .keys()
            .any(|id| self.revision(id).is_ok())
        {
            return Err(Refusal::Denied);
        }
        Ok(profiles.into_iter().map(|(profile, _)| profile).collect())
    }

    pub fn submit(
        &self,
        spec: CommandSpec,
        receipt: Receipt,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<OperatorCommandSubmission, Refusal> {
        if self.service.requires_owner() && self.release_gate.is_none() {
            return Err(Refusal::Denied);
        }
        if spec.node != self.identity.node
            || !receipt.is_valid()
            || spec.digest()? != receipt.digest
        {
            return Err(Refusal::Invalid);
        }
        let revision = self.revision(&spec.profile)?;
        let key = record_key(&self.identity, &receipt).map_err(|_| Refusal::Unavailable)?;
        if !ingress_current() {
            return Err(Refusal::Unavailable);
        }
        let Some(profile) = self.service.profiles.get(&spec.profile) else {
            return Err(Refusal::Denied);
        };
        let available = profile.info.matches(&spec) && profile.probe().is_ok();
        let mut table = self
            .service
            .table
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        if !ingress_current() {
            return Err(Refusal::Unavailable);
        }
        if let Some(record) = self
            .service
            .journal
            .get::<Record>(&key)
            .map_err(|_| Refusal::Unavailable)?
        {
            self.check_record(&receipt, &record)?;
            let status = if let Some(job) = table.active.get(&key) {
                let data = job.inner.lock().map_err(|_| Refusal::Unavailable)?;
                self.check_record(&receipt, &data.record)?;
                data.snapshot()
            } else {
                record.status
            };
            return Ok(OperatorCommandSubmission { status, run: None });
        }
        if !profile.info.matches(&spec) {
            return Err(Refusal::Denied);
        }
        if !available {
            return Err(Refusal::Unavailable);
        }
        table.check_capacity(&self.identity.device)?;
        if !ingress_current() {
            return Err(Refusal::Unavailable);
        }
        let status = CommandStatus {
            receipt,
            profile: spec.profile,
            cwd: spec.cwd,
            state: CommandState::Pending,
            exit_code: None,
            signal: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let record = Record {
            owner: self.identity.clone(),
            revision,
            status: status.clone(),
            recovery: None,
        };
        self.service.persist(&key, &record)?;
        table.receipts += 1;
        let run = Arc::new(OperatorCommandRun {
            device: self.identity.device.clone(),
            inner: Mutex::new(RunData {
                record,
                stop: None,
                capture: Capture::default(),
            }),
        });
        table.active.insert(key.clone(), Arc::clone(&run));
        let task = Arc::clone(&run);
        let access = self.clone();
        let profile = profile.clone();
        let task_key = key.clone();
        if std::thread::Builder::new()
            .name("harw-operator-command".into())
            .spawn(move || {
                access.execute(&task_key, &task, &profile, revision);
            })
            .is_err()
        {
            self.finish(&key, &run, CommandState::Refused, None, true);
            table.active.remove(&key);
            return Ok(OperatorCommandSubmission {
                status: run.status()?,
                run: None,
            });
        }
        Ok(OperatorCommandSubmission {
            status,
            run: Some(run),
        })
    }

    fn check_record(&self, receipt: &Receipt, record: &Record) -> Result<(), Refusal> {
        if record.owner != self.identity || record.status.receipt.request_id != receipt.request_id {
            return Err(Refusal::NotFound);
        }
        if self.revision(&record.status.profile)? != record.revision {
            return Err(Refusal::Denied);
        }
        if record.status.receipt.digest != receipt.digest {
            return Err(Refusal::Conflict);
        }
        Ok(())
    }

    pub fn status(&self, receipt: &Receipt) -> Result<CommandStatus, Refusal> {
        self.lookup(receipt, false, &|| true)
    }

    fn lookup(
        &self,
        receipt: &Receipt,
        cancel: bool,
        ingress_current: &dyn Fn() -> bool,
    ) -> Result<CommandStatus, Refusal> {
        if !receipt.is_valid() {
            return Err(Refusal::Invalid);
        }
        let key = record_key(&self.identity, receipt).map_err(|_| Refusal::Unavailable)?;
        let table = self
            .service
            .table
            .lock()
            .map_err(|_| Refusal::Unavailable)?;
        let record: Record = self
            .service
            .journal
            .get(&key)
            .map_err(|_| Refusal::Unavailable)?
            .ok_or(Refusal::NotFound)?;
        self.check_record(receipt, &record)?;
        if let Some(run) = table.active.get(&key) {
            let mut data = run.inner.lock().map_err(|_| Refusal::Unavailable)?;
            self.check_record(receipt, &data.record)?;
            if cancel && !data.record.status.state.is_final() {
                if !ingress_current() {
                    return Err(Refusal::Unavailable);
                }
                data.stop.get_or_insert(CommandState::Cancelled);
                data.record.status.state = CommandState::Cancelling;
                self.service.persist(&key, &data.record)?;
            }
            Ok(data.snapshot())
        } else {
            Ok(record.status)
        }
    }

    pub fn progress(
        &self,
        run: &OperatorCommandRun,
        stdout: u64,
        stderr: u64,
    ) -> Result<OperatorCommandProgress, Refusal> {
        let data = run.inner.lock().map_err(|_| Refusal::Unavailable)?;
        if data.record.owner != self.identity
            || self.revision(&data.record.status.profile)? != data.record.revision
        {
            return Err(Refusal::Denied);
        }
        Ok(OperatorCommandProgress {
            stdout: data.capture.block(Channel::Stdout, stdout),
            stderr: data.capture.block(Channel::Stderr, stderr),
            status: data.snapshot(),
        })
    }

    fn execute(&self, key: &str, run: &OperatorCommandRun, profile: &Profile, revision: u64) {
        let done = self.execute_inner(key, run, profile, revision);
        self.finish(key, run, done.0, done.1, done.2);
        // An unknown cleanup still owns its node/device quota. The launcher
        // independently fences and reaps this exact custody/lease; never
        // interpret a lost reply as proof that its process has disappeared.
        while !self.retire_cleaned(key, run, profile) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn retire_cleaned(&self, key: &str, run: &OperatorCommandRun, profile: &Profile) -> bool {
        self.retire_cleaned_with(key, run, |recovery| try_recover(profile, recovery))
    }

    fn retire_cleaned_with(
        &self,
        key: &str,
        run: &OperatorCommandRun,
        cleanup: impl FnOnce(&Recovery) -> bool,
    ) -> bool {
        if !self.reconcile_cleanup(key, run, cleanup) {
            return false;
        }
        let Ok(mut table) = self.service.table.lock() else {
            self.service
                .journal_unavailable
                .store(true, Ordering::Release);
            return false;
        };
        if table
            .active
            .get(key)
            .is_some_and(|active| !std::ptr::eq(active.as_ref(), run))
        {
            self.service
                .journal_unavailable
                .store(true, Ordering::Release);
            return false;
        }
        table.active.remove(key);
        true
    }

    fn reconcile_cleanup(
        &self,
        key: &str,
        run: &OperatorCommandRun,
        cleanup: impl FnOnce(&Recovery) -> bool,
    ) -> bool {
        let recovery = match run.inner.lock() {
            Ok(data) => data.record.recovery.clone(),
            Err(_) => {
                self.service
                    .journal_unavailable
                    .store(true, Ordering::Release);
                return false;
            }
        };
        let Some(recovery) = recovery else {
            return true;
        };
        if !cleanup(&recovery) {
            return false;
        }
        let Ok(mut data) = run.inner.lock() else {
            self.service
                .journal_unavailable
                .store(true, Ordering::Release);
            return false;
        };
        // Keep the uncertain command outcome. Cleanup confirmation proves
        // containment completion, never that the command had no effects.
        let retained = data.record.recovery.take();
        if self.service.persist(key, &data.record).is_err() {
            data.record.recovery = retained;
            return false;
        }
        true
    }

    fn execute_inner(
        &self,
        key: &str,
        run: &OperatorCommandRun,
        profile: &Profile,
        revision: u64,
    ) -> (CommandState, Option<ExitOutcome>, bool) {
        let finish = |state, clean| (state, None, clean);
        if let Some(stop) = self.stop_state(run, profile, revision) {
            return finish(stop, true);
        }
        let prepared = (|| {
            let fingerprint = profile.fingerprint()?;
            let custody = profile.probe()?;
            let lease = local::Prepared::open(
                &profile.socket,
                profile.launcher_uid,
                profile.execution_scope,
                &fingerprint,
                &custody,
            )
            .map_err(|_| Refusal::Unavailable)?;
            let recovery = Recovery {
                boot: self.service.boot.clone(),
                profile: fingerprint,
                custody,
                id: lease.id.clone(),
            };
            Ok::<_, Refusal>((lease, recovery))
        })();
        let Ok((prepared, recovery)) = prepared else {
            return finish(CommandState::Refused, true);
        };
        let persist_recovery = (|| {
            let mut data = run.inner.lock().map_err(|_| Refusal::Unavailable)?;
            data.record.recovery = Some(recovery.clone());
            self.service.persist(key, &data.record)
        })();
        let denial = || {
            self.stop_state(run, profile, revision)
                .unwrap_or(CommandState::Refused)
        };
        if persist_recovery
            .and_then(|()| {
                self.authorize_gate(run, profile, revision, false, || prepared.stage_exec())
            })
            .is_err()
        {
            return finish(denial(), prepared.abort().is_ok());
        }
        let staged = match prepared.staged() {
            Ok(staged) => staged,
            Err(_) => return finish(denial(), try_recover(profile, &recovery)),
        };
        match self.authorize_gate(run, profile, revision, true, || staged.release()) {
            Ok(()) => {}
            Err(Refusal::Denied | Refusal::Busy) => {
                return finish(denial(), staged.abort().is_ok());
            }
            Err(_) => {
                drop(staged);
                return finish(
                    CommandState::OutcomeUnknown,
                    try_recover(profile, &recovery),
                );
            }
        }
        let lease = match staged.started() {
            Ok(lease) => lease,
            Err(_) => {
                return finish(
                    CommandState::OutcomeUnknown,
                    try_recover(profile, &recovery),
                );
            }
        };
        if let Ok(mut data) = run.inner.lock()
            && data.record.status.state == CommandState::Pending
        {
            data.record.status.state = CommandState::Running;
        }
        // The launcher alone measures execution from release. The broker bounds
        // how long it waits for an outcome with confirmed cleanup.
        let confirmation_deadline = Instant::now() + local::MAX_RUNTIME + CLEANUP_GRACE;
        match self.await_completion(run, profile, revision, lease, confirmation_deadline) {
            Some((state, outcome)) => (state, Some(outcome), true),
            None => finish(
                CommandState::OutcomeUnknown,
                try_recover(profile, &recovery),
            ),
        }
    }

    fn await_completion(
        &self,
        run: &OperatorCommandRun,
        profile: &Profile,
        revision: u64,
        mut lease: local::Lease,
        confirmation_deadline: Instant,
    ) -> Option<(CommandState, ExitOutcome)> {
        let mut stopping = None;
        let mut stdout_eof = false;
        let mut stderr_eof = false;
        let mut outcome = None;
        loop {
            let now = Instant::now();
            if stopping.is_none()
                && let Some(reason) = self.stop_state(run, profile, revision)
            {
                let _ = lease.stop();
                stopping = Some((reason, now + Duration::from_secs(3)));
            }
            let polled = (|| {
                let mut data = run
                    .inner
                    .lock()
                    .map_err(|_| io::Error::other("command run state unavailable"))?;
                if !stdout_eof {
                    stdout_eof = data.capture.drain(Channel::Stdout, &mut lease.stdout)?;
                }
                if !stderr_eof {
                    stderr_eof = data.capture.drain(Channel::Stderr, &mut lease.stderr)?;
                }
                if outcome.is_none() {
                    outcome = lease.outcome()?;
                }
                Ok::<_, io::Error>(())
            })();
            if polled.is_ok()
                && stdout_eof
                && stderr_eof
                && let Some(completion) = outcome.take()
            {
                let state = match completion.cause {
                    local::CompletionCause::Observed => {
                        stopping.map_or(CommandState::Exited, |(reason, _)| reason)
                    }
                    local::CompletionCause::TimedOut => CommandState::TimedOut,
                };
                return Some((state, completion.outcome));
            }
            if polled.is_err()
                || stopping.is_some_and(|(_, deadline)| now >= deadline)
                || now >= confirmation_deadline
            {
                return None;
            }
            std::thread::sleep(TURN);
        }
    }

    fn authorize_gate(
        &self,
        run: &OperatorCommandRun,
        profile: &Profile,
        revision: u64,
        releasing: bool,
        send: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), Refusal> {
        use harw_protocol::terminal::TerminalErrorCode as PolicyRefusal;
        if self.fleet_release.as_ref().is_some_and(|checks| {
            std::time::Instant::now() >= checks.deadline || !(checks.preflight)()
        }) {
            return Err(Refusal::Denied);
        }
        let data = run.inner.lock().map_err(|_| Refusal::Unavailable)?;
        if data.stop.is_some() {
            return Err(Refusal::Busy);
        }
        let grants = &self.service.grants;
        let current = || {
            self.service.check_journal().is_ok()
                && self
                    .fleet_release
                    .as_ref()
                    .is_none_or(|checks| (checks.local)())
        };
        let send = || {
            if self
                .fleet_release
                .as_ref()
                .is_some_and(|checks| std::time::Instant::now() >= checks.deadline)
            {
                return Err(PolicyRefusal::Denied);
            }
            send().map_err(|_| PolicyRefusal::Unavailable)
        };
        let result = if releasing && self.service.requires_owner() {
            let gate = self.release_gate.as_deref().ok_or(Refusal::Denied)?;
            grants.commit_owner_at_revision(
                &self.identity,
                &profile.info.id,
                revision,
                gate,
                current,
                send,
            )
        } else {
            grants.commit_at_revision(
                &self.identity,
                &profile.info.id,
                revision,
                || (self.current)() && current(),
                send,
            )
        };
        result.map_err(|error| match error {
            PolicyRefusal::Denied => Refusal::Denied,
            _ => Refusal::Unavailable,
        })
    }

    fn stop_state(
        &self,
        run: &OperatorCommandRun,
        profile: &Profile,
        revision: u64,
    ) -> Option<CommandState> {
        if self.revision(&profile.info.id) != Ok(revision) {
            return Some(CommandState::Revoked);
        }
        run.inner
            .lock()
            .map_or(Some(CommandState::Revoked), |data| data.stop)
    }

    fn finish(
        &self,
        key: &str,
        run: &OperatorCommandRun,
        state: CommandState,
        outcome: Option<ExitOutcome>,
        clean: bool,
    ) {
        let Ok(mut data) = run.inner.lock() else {
            return;
        };
        let mut status = data.snapshot();
        status.state = state;
        match outcome {
            Some(ExitOutcome::Exited(code)) => status.exit_code = Some(code),
            Some(ExitOutcome::Signaled { signal, .. }) => status.signal = Some(signal),
            _ => {}
        }
        data.record.status = status;
        if clean {
            data.record.recovery = None;
        }
        if self.service.persist(key, &data.record).is_err() {
            data.record.status.state = CommandState::OutcomeUnknown;
            data.record.status.exit_code = None;
            data.record.status.signal = None;
        }
    }
}

fn try_recover(profile: &Profile, recovery: &Recovery) -> bool {
    if profile.execution_scope == ExecutionScope::OwnerHost
        && let Some(original) = &recovery.boot
        && state::boot_id().is_ok_and(|current| &current != original)
    {
        // The old cgroup and all of its processes are gone on a new boot.
        // The journal still records OutcomeUnknown for incomplete commands.
        return true;
    }
    local::recovered(
        &profile.socket,
        profile.launcher_uid,
        profile.execution_scope,
        &recovery.profile,
        &recovery.custody,
        &recovery.id,
    )
    .is_ok()
}

fn record_key(owner: &TerminalIdentity, receipt: &Receipt) -> io::Result<String> {
    let data = serde_json::to_vec(&(owner, &receipt.request_id))?;
    Ok(blake3::Hasher::new_derive_key("harw command ledger key v1")
        .update(&data)
        .finalize()
        .to_hex()[..32]
        .to_owned())
}

fn recover(
    journal: &State,
    profiles: &BTreeMap<String, Profile>,
    node: &NodeId,
) -> io::Result<usize> {
    recover_with(journal, profiles, node, try_recover)
}

fn recover_with(
    journal: &State,
    profiles: &BTreeMap<String, Profile>,
    node: &NodeId,
    mut cleanup: impl FnMut(&Profile, &Recovery) -> bool,
) -> io::Result<usize> {
    let mut rows = Vec::new();
    let mut unresolved = false;
    let owner_host = profiles
        .values()
        .any(|profile| profile.execution_scope == ExecutionScope::OwnerHost);
    for (index, row) in journal.records::<Record>()?.enumerate() {
        if index >= MAX_RECEIPTS {
            unresolved = true;
            break;
        }
        let (key, record) = match row {
            Ok(row) => row,
            Err(_) => {
                unresolved = true;
                continue;
            }
        };
        if record.owner.node != *node
            || record.revision == 0
            || !record.status.is_valid()
            || is_owner_host_profile(&record.status.profile) != owner_host
            || key != record_key(&record.owner, &record.status.receipt)?
            || record.recovery.as_ref().is_some_and(|lease| {
                !state::valid_id(&lease.id)
                    || lease.boot.is_some() != owner_host
                    || lease
                        .boot
                        .as_ref()
                        .is_some_and(|boot| uuid::Uuid::parse_str(boot).is_err())
            })
        {
            unresolved = true;
            continue;
        }
        rows.push((key, record));
    }
    let count = rows.len();
    for (key, mut record) in rows {
        if !record.status.state.is_final() {
            record.status.state = CommandState::OutcomeUnknown;
            unresolved |= journal.put(&key, &record).is_err();
        }
        if let Some(lease) = &record.recovery {
            match profiles.get(&record.status.profile) {
                Some(profile) if cleanup(profile, lease) => {
                    record.recovery = None;
                    unresolved |= journal.put(&key, &record).is_err();
                }
                _ => unresolved = true,
            }
        }
    }
    if unresolved {
        Err(io::Error::other(
            "operator command recovery remains unconfirmed",
        ))
    } else {
        Ok(count)
    }
}

pub struct OperatorCommandSubmission {
    pub status: CommandStatus,
    pub run: Option<Arc<OperatorCommandRun>>,
}

pub struct OperatorCommandRun {
    device: DeviceId,
    inner: Mutex<RunData>,
}

impl OperatorCommandRun {
    fn status(&self) -> Result<CommandStatus, Refusal> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Refusal::Unavailable)?
            .snapshot())
    }
}

pub struct OperatorCommandProgress {
    pub stdout: Option<OutputBlock>,
    pub stderr: Option<OutputBlock>,
    pub status: CommandStatus,
}

struct RunData {
    record: Record,
    stop: Option<CommandState>,
    capture: Capture,
}

impl RunData {
    fn snapshot(&self) -> CommandStatus {
        let mut status = self.record.status.clone();
        status.stdout_bytes = self.capture.stdout.len() as u64;
        status.stderr_bytes = self.capture.stderr.len() as u64;
        status.stdout_truncated = self.capture.stdout_truncated;
        status.stderr_truncated = self.capture.stderr_truncated;
        status
    }
}

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

impl Capture {
    fn push(&mut self, channel: Channel, bytes: &[u8]) {
        let (output, truncated) = match channel {
            Channel::Stdout => (&mut self.stdout, &mut self.stdout_truncated),
            Channel::Stderr => (&mut self.stderr, &mut self.stderr_truncated),
        };
        let retain = (MAX_OUTPUT_BYTES - output.len()).min(bytes.len());
        output.extend_from_slice(&bytes[..retain]);
        *truncated |= retain < bytes.len();
    }

    fn block(&self, channel: Channel, offset: u64) -> Option<OutputBlock> {
        let output = match channel {
            Channel::Stdout => &self.stdout,
            Channel::Stderr => &self.stderr,
        };
        let start = usize::try_from(offset).ok()?;
        if start >= output.len() {
            return None;
        }
        let end = (start + MAX_BLOCK_BYTES).min(output.len());
        Some(OutputBlock {
            channel,
            offset,
            bytes: output[start..end].to_vec(),
        })
    }

    fn drain(&mut self, channel: Channel, pipe: &mut File) -> io::Result<bool> {
        let mut buffer = [0; MAX_BLOCK_BYTES];
        for _ in 0..16 {
            match pipe.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(read) => self.push(channel, &buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
