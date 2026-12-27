//! Composition root of the session WebSocket control plane for `harw gateway`.
//!
//! # Description
//! Opt-in (`harw gateway --session-socket[=PATH]`, default off) ingress that
//! the foreground gateway runs next to its agents and channels. This module
//! is composition only; protocol rules live in `harw-session-ws`, session and
//! policy rules in `harw-session-host`, the socket lifecycle (private
//! directory, peer-credential check, stale-socket handling, drain, socket
//! removal) in `harw-session-daemon`.
//!
//! ```text
//! harw gateway --session-socket
//!   `-- Daemon::start(HostConfig, DaemonServices { driver, transcripts, approvals }, UdsConfig)
//!        |-- driver      CoreTurnDriver::with_factory(.., GatewayCoreFactory)
//!        |-- transcripts DurableTranscripts::open(<state>/sessions)
//!        |-- approvals   DurableApprovals::open(<state>/sessions)
//!        `-- socket      0700 dir / 0600 socket, only the gateway's own uid
//! ```
//!
//! # What is wired
//! - Host, durable transcripts/approvals, the production `CoreTurnDriver`
//!   (`harw-core` durable turn loop) and the Unix-socket ingress are real.
//!   Transcripts and approvals open through
//!   `harw_local_host::open_durable_stores` (start-up tail repair included).
//! - The core session factory ([`GatewayCoreFactory`]) assembles (like
//!   `harw_local_host::LocalCoreFactory`, which the Android app uses; kept
//!   separate here because it adds the thread mapper and per-session cwd of
//!   shared-profile mode) one `RuntimeAssembly` per hosted session (the registry is
//!   single-use) with `EntryKind::SessionHost` (full registry, sandbox bound
//!   to the gateway's cwd and narrowed by the entry profile,
//!   `AskResolution::Interactive`: a tool that needs approval parks the
//!   turn), the local owner as `Principal`
//!   (`uid:<euid>`), the gateway's resolved model (the provider of the
//!   `GatewayDream` assembly) and a durable `TranscriptStateStore`. The
//!   spawn context's approval actor is set to `Operator { id: "uid:<euid>" }`,
//!   exactly the actor the socket's peer identity carries
//!   (`harw_session_com::local::local_identity`), so the durable approval
//!   record binds the actor that may resolve it (a `Principal` of surface
//!   Tui would otherwise yield `local-tui`, which never matches).
//! - Child agents of a hosted session run as durable jobs in the ledger next
//!   to the session store, for a shared profile the one of the profile. The
//!   ledger feeds nothing else and is not published to the session. A root
//!   agent the user chose replaces the default definition, not the rights.
//! - A chat names itself after its first completed turn when the factory knows
//!   the host's records ([`GatewayCoreFactory::with_title_records`]).
//! - Commands of hosted sessions run only through the process-wide command
//!   port. This module does not install it: that belongs to the process entry,
//!   once, before the first ingress starts (`crate::chat::install_command_port`,
//!   trusted `[jobs]` options). Without a port every command is refused. The
//!   port grants nothing: tier, sandbox and approval decide as before.
//! - The driver runs synchronous factory assembly on a blocking worker and
//!   rechecks execution admission after hydrating the durable transcript.
//! - The node transport listener is composed in `session_serve_remote`.
//!
//! # Jobs rule
//! Everything on the serve path is async (`Daemon::run` on the gateway's
//! runtime); the only synchronous work is directory creation at start.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_core::{
    AgentSession, ModelProvider, SessionThreadMapper, StateStore, TranscriptStateStore,
};
use harw_runtime::{
    EntryKind, ModelSource, RuntimeAssembly, RuntimeNarrowing, RuntimeStores, permissions_for_tier,
};
use harw_session_daemon::{Daemon, DaemonError, DaemonServices, UdsConfig};
use harw_session_driver::{
    CoreDriverConfig, CoreSession, CoreSessionFactory, CoreTurnDriver, DriverBridgeError,
    SessionWiring,
};
use harw_session_host::HostConfig;
use harw_session_host::driver::TurnDriver;
use harw_session_store::{HolderKind, JobStore, TranscriptStore};
use harw_types::{ApprovalActor, IngressSurface, PermissionTier, SessionId, ThreadRef};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Directory below the profile that holds the session host's state.
pub(crate) const STATE_DIR_NAME: &str = "session-host";
/// Transcripts and approvals of hosted sessions below the state directory.
const SESSIONS_DIR_NAME: &str = "sessions";
/// Host records below the state directory.
const HOST_DIR_NAME: &str = "host";

/// Where the session ingress keeps its state and socket.
#[derive(Debug, Clone)]
pub struct SessionServeConfig {
    /// State directory (host records, transcripts, approvals).
    pub state_dir: PathBuf,
    /// Socket path; its parent directory is created `0700` if missing.
    pub socket: PathBuf,
    /// The harw home (config, trust) the hosted sessions assemble from.
    pub home: PathBuf,
    /// Workspace the hosted sessions are bound to (the gateway's cwd).
    pub cwd: PathBuf,
    /// Tier the hosted sessions run at; it cuts their sandbox rights
    /// (`permissions_for_tier`). Default: operator, like `local_principal`.
    pub tier: PermissionTier,
    #[cfg(target_os = "linux")]
    local_dod: Option<LocalDodMount>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
struct LocalDodMount {
    owner: harw_runtime::dod_watch::DodOwnerHandle,
    allow_answer: bool,
}

impl SessionServeConfig {
    /// Layout for `profile_dir`; `socket` overrides the default location.
    ///
    /// Default socket: `$XDG_RUNTIME_DIR/harw/session.sock` (the place
    /// `harw attach` looks first), else `<profile>/session-host/run/session.sock`.
    #[must_use]
    pub fn for_profile(
        home: &Path,
        cwd: &Path,
        profile_dir: &Path,
        socket: Option<PathBuf>,
        xdg_runtime_dir: Option<&str>,
    ) -> Self {
        let state_dir = profile_dir.join(STATE_DIR_NAME);
        let socket =
            socket.unwrap_or_else(|| match xdg_runtime_dir.filter(|dir| !dir.is_empty()) {
                Some(dir) => Path::new(dir).join("harw").join("session.sock"),
                None => state_dir.join("run").join("session.sock"),
            });
        Self {
            state_dir,
            socket,
            home: home.to_path_buf(),
            cwd: cwd.to_path_buf(),
            tier: PermissionTier::Operator,
            #[cfg(target_os = "linux")]
            local_dod: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_local_dod(
        mut self,
        owner: Option<harw_runtime::dod_watch::DodOwnerHandle>,
        dispatch: &harw_config::DodDispatchSection,
    ) -> Self {
        self.local_dod = owner
            .filter(|owner| dispatch.local_read && owner.as_local().is_some())
            .map(|owner| LocalDodMount {
                owner,
                allow_answer: dispatch.local_answer,
            });
        self
    }

    fn local_dod(
        &self,
        uid: u32,
        tenant: Option<harw_types::TenantId>,
    ) -> Option<Arc<harw_session_host::dod_read::LocalDodService>> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (uid, tenant);
            None
        }
        #[cfg(target_os = "linux")]
        {
            use harw_session_host::dod_read::{DodAnswerProvider, LocalDodService};
            let mount = self.local_dod.as_ref()?;
            let answer: Option<DodAnswerProvider> = mount.allow_answer.then(|| {
                let owner = mount.owner.clone();
                let provider: DodAnswerProvider = Arc::new(move |actor, request, current| {
                    owner.answer(
                        actor,
                        request,
                        || current(),
                        |decision| current.decide(decision),
                    )
                });
                provider
            });
            let home = self.home.clone();
            let owner = mount.owner.clone();
            let read = Arc::new(move |request, options| {
                crate::dod_session_view::snapshot(&home, request, options, Some(&owner))
            });
            let observations = mount.owner.clone();
            Some(Arc::new(
                LocalDodService::new(uid, tenant, read, answer).with_workload_observations(
                    Arc::new(move |snapshot| observations.observed_workloads(snapshot)),
                ),
            ))
        }
    }
}

/// Core session factory over the gateway runtime assembly (see module docs).
pub struct GatewayCoreFactory {
    model: Arc<dyn ModelProvider>,
    store: Arc<dyn StateStore>,
    /// Root of `store`; its metadata says whether a session names a folder.
    sessions_root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    /// Approval actor of the local owner (`uid:<euid>`); the fallback.
    owner_actor: ApprovalActor,
    /// Tier of the connection the sessions are hosted for; it cuts the
    /// session's sandbox rights (`permissions_for_tier`), never widens them.
    tier: PermissionTier,
    /// Actor for new approval records. Without an override the creator's
    /// authenticated actor takes precedence over the local owner fallback.
    /// The host authorizes the responding connection separately.
    actor: Option<ApprovalActor>,
    /// Per-session working directory (shared-profile mode). Without an answer
    /// `harw_local_host::session_workdir` decides between `cwd` and a refusal.
    session_cwd: Option<SessionCwdResolver>,
    /// Ledger of the sessions' child agents.
    agent_jobs: Arc<JobStore>,
    /// Host state directory with the records a title job checks; `None` = the
    /// chats never name themselves.
    title_records: Option<PathBuf>,
}

/// Resolves the working directory of a session; `None` = no folder resolved:
/// a session that names one is then refused, one that names none keeps the
/// factory's default `cwd`.
pub type SessionCwdResolver = Arc<dyn Fn(&SessionId) -> Option<PathBuf> + Send + Sync>;

impl std::fmt::Debug for GatewayCoreFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayCoreFactory").finish_non_exhaustive()
    }
}

/// Binds the approval actor of the root session (see module docs).
///
/// Fails closed: a session without a spawn context would keep the core's own
/// actor, which differs from the socket peer's, and every approval would hang.
fn with_operator_actor(
    session: AgentSession,
    actor: ApprovalActor,
) -> Result<AgentSession, DriverBridgeError> {
    let mut context = session.spawn_context().cloned().ok_or_else(|| {
        DriverBridgeError::Runtime(
            "hosted session has no spawn context to bind the approval actor to".to_owned(),
        )
    })?;
    context.approval_actor = Some(actor);
    Ok(session.with_spawn_context(context))
}

/// Thread of the local CLI sessions, identical to the format `chat.rs` uses
/// (`cli-session:<id>`), so a TUI session continued over a host sees its
/// earlier entries.
pub(crate) fn cli_session_thread(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("cli-session:{}", session_id.as_str()))
}

fn hosted_thread(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("session-host:{}", session_id.as_str()))
}

/// The job ledger beside the session store `sessions_root`.
fn agent_jobs_beside(sessions_root: &Path) -> Arc<JobStore> {
    Arc::new(JobStore::new(
        sessions_root.parent().unwrap_or(sessions_root),
    ))
}

impl GatewayCoreFactory {
    /// Factory over `model`, persisting transcripts under `sessions_root`.
    /// `home` is the harw home, `cwd` the workspace the sessions are bound
    /// to and `uid` the effective uid of the socket's only permitted peer.
    #[must_use]
    pub fn new(
        model: Arc<dyn ModelProvider>,
        sessions_root: &Path,
        home: PathBuf,
        cwd: PathBuf,
        uid: u32,
    ) -> Self {
        Self {
            model,
            store: Arc::new(TranscriptStateStore::new(
                TranscriptStore::new(sessions_root),
                hosted_thread,
            )),
            sessions_root: sessions_root.to_path_buf(),
            home,
            cwd,
            // The local socket's peer is the gateway's own uid, mapped like
            // `local_principal`: an operator (the factory's default tier).
            owner_actor: ApprovalActor::Operator {
                id: format!("uid:{uid}"),
            },
            tier: PermissionTier::Operator,
            actor: None,
            session_cwd: None,
            agent_jobs: agent_jobs_beside(sessions_root),
            title_records: None,
        }
    }

    /// Lets a chat name itself after its first completed turn. The records
    /// below `host_state_dir`, the state directory of the host, say whether it
    /// is still open and untitled.
    #[must_use]
    pub fn with_title_records(mut self, host_state_dir: PathBuf) -> Self {
        self.title_records = Some(host_state_dir);
        self
    }

    /// Replaces the thread mapper (shared-profile mode: `cli_session_thread`)
    /// and rebuilds the store over `sessions_root`, writing as the gateway.
    /// The ledger of the child agents moves along.
    #[must_use]
    pub fn with_thread_mapper(mut self, mapper: SessionThreadMapper, sessions_root: &Path) -> Self {
        self.store = Arc::new(TranscriptStateStore::new(
            TranscriptStore::new(sessions_root).with_writer_kind(HolderKind::Gateway),
            mapper,
        ));
        self.sessions_root = sessions_root.to_path_buf();
        self.agent_jobs = agent_jobs_beside(sessions_root);
        self
    }

    /// Keeps the sessions' child agents in `jobs` instead of the ledger beside
    /// the session store. Call it after [`Self::with_thread_mapper`], which
    /// chooses that ledger again.
    #[must_use]
    pub fn with_agent_job_store(mut self, jobs: Arc<JobStore>) -> Self {
        self.agent_jobs = jobs;
        self
    }

    /// Working directory per session (shared-profile mode: from the profile
    /// index), so a session runs in its project folder. Without an answer a
    /// session that names a folder is refused; one that names none keeps `cwd`.
    #[must_use]
    pub fn with_session_cwd(mut self, resolver: SessionCwdResolver) -> Self {
        self.session_cwd = Some(resolver);
        self
    }

    /// Binds the sessions' approval actor to `actor` instead of the local
    /// owner (remote ingress, see `crate::session_serve_remote`).
    #[must_use]
    pub fn with_actor(mut self, actor: ApprovalActor) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Hosts the sessions for a connection of `tier` (rights are cut to
    /// `permissions_for_tier(tier)`).
    #[must_use]
    pub fn with_tier(mut self, tier: PermissionTier) -> Self {
        self.tier = tier;
        self
    }
}

impl CoreSessionFactory for GatewayCoreFactory {
    fn archive_state_store(&self) -> Option<&dyn StateStore> {
        Some(self.store.as_ref())
    }

    fn agent_job_store(&self) -> Option<Arc<JobStore>> {
        Some(Arc::clone(&self.agent_jobs))
    }

    fn build(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
        wiring: SessionWiring,
    ) -> Result<CoreSession, DriverBridgeError> {
        self.build_authorized(session_id, title, wiring, None)
    }

    fn build_with_execution(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
        wiring: SessionWiring,
        admission: &harw_session_host::driver::ExecutionAdmission,
    ) -> Result<CoreSession, DriverBridgeError> {
        self.build_authorized(session_id, title, wiring, Some(admission))
    }
}

/// A session bound to a project with its own memory names no folder.
const BOUND_FOLDER_UNKNOWN: &str =
    "the folder of this session is unknown; it belongs to a project with its own memory";

/// The binding of a session cannot be read.
const BINDING_UNREADABLE: &str = "the project of this session cannot be verified";

/// This host keeps its sessions outside the profile.
const FOREIGN_SESSION_STORE: &str =
    "a project with its own memory needs the session store of the profile";

impl GatewayCoreFactory {
    /// Refuses a session of an isolated project that names no folder: the
    /// default folder of the host is another project.
    fn check_bound_folder(
        &self,
        session_id: &SessionId,
        resolved: Option<&Path>,
    ) -> Result<(), String> {
        let bound = harw_session_store::session_part(&self.sessions_root, session_id)
            .map_err(|_| BINDING_UNREADABLE.to_owned())?;
        if bound.is_none() || resolved.is_some() {
            return Ok(());
        }
        // An unreadable assignment is refused by `session_workdir`.
        match harw_session_store::meta::assigned_folder(&self.sessions_root, session_id) {
            Ok(None) => Err(BOUND_FOLDER_UNKNOWN.to_owned()),
            Ok(Some(_)) | Err(_) => Ok(()),
        }
    }

    /// Refuses an isolated project if this host keeps its sessions elsewhere
    /// than the profile: the assembly binds a session in the profile's store,
    /// and the transcript of this host would not follow it.
    fn check_project_store(&self, cwd: &Path) -> Result<(), String> {
        // A project that cannot be resolved is refused by the assembly.
        let isolated = crate::runtime_entry::profile_memory_context(&self.home, cwd)
            .is_ok_and(|context| context.memory.state() == harw_home::ProjectMemoryState::Isolated);
        if !isolated {
            return Ok(());
        }
        let profile = crate::runtime_entry::profile_sessions_root(&self.home)
            .and_then(|root| std::fs::canonicalize(root).map_err(|error| error.to_string()));
        let own = std::fs::canonicalize(&self.sessions_root);
        match (profile, own) {
            (Ok(profile), Ok(own)) if profile == own => Ok(()),
            _ => Err(FOREIGN_SESSION_STORE.to_owned()),
        }
    }

    fn build_authorized(
        &self,
        session_id: &SessionId,
        _title: Option<&str>,
        wiring: SessionWiring,
        admission: Option<&harw_session_host::driver::ExecutionAdmission>,
    ) -> Result<CoreSession, DriverBridgeError> {
        let runtime = |error: String| DriverBridgeError::Runtime(error);
        let resolved = self
            .session_cwd
            .as_ref()
            .and_then(|resolve| resolve(session_id));
        self.check_bound_folder(session_id, resolved.as_deref())
            .map_err(runtime)?;
        let cwd =
            harw_local_host::session_workdir(&self.sessions_root, session_id, resolved, &self.cwd)?;
        self.check_project_store(&cwd).map_err(runtime)?;
        let mut spec = crate::runtime_entry::runtime_spec(
            EntryKind::SessionHost,
            &self.home,
            &cwd,
            admission
                .map(|admission| admission.principal_with_ceiling(self.tier))
                .unwrap_or_else(|| crate::runtime_entry::local_principal(IngressSurface::Tui)),
        );
        harw_local_host::choose_agent(&mut spec, wiring.agent.as_deref())?;
        #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
        let (spec, remote_dispatch) = {
            let (mut spec, remote_dispatch) =
                crate::gateway::attach_remote_child(spec, session_id, admission, self.tier)
                    .map_err(runtime)?;
            // The attachment may embed an agent of its own.
            harw_local_host::choose_agent(&mut spec, wiring.agent.as_deref())?;
            (spec, remote_dispatch)
        };
        // A hosted embedded UIA may have a narrower tool surface than
        // ordinary SessionHost. Its manifest remains an upper bound.
        let registry_profile = spec
            .embedded
            .as_ref()
            .map_or(harw_registry_defaults::RegistryProfile::Full, |agent| {
                harw_runtime::EntryProfile::for_embedded(agent.rights()).registry_profile
            });
        let builder = RuntimeAssembly::builder(spec);
        #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
        let builder = builder.remote_child_dispatch(remote_dispatch);
        #[cfg(all(
            target_os = "linux",
            any(feature = "eop-client-gateway", feature = "eop-dual-plane")
        ))]
        let builder = builder.embedded_transport(crate::embedded_uia::profiled::gateway_profile());
        let assembly = builder
            // The turn below runs on the model and the store of the assembly.
            // Both together stop released content once its release has ended.
            .released_sources(true)
            .model(ModelSource::Override(Arc::clone(&self.model)))
            .stores(RuntimeStores {
                state_store: Arc::clone(&self.store),
                job_store: None,
                approval_store: None,
            })
            .agent_job_store(Arc::clone(&self.agent_jobs))
            .session_events(wiring.event_tx.clone())
            .root_session_id(session_id.clone())
            // Rights follow the connection's tier: the entry's `{R, W, X}`
            // ceiling is cut, never widened.
            .narrowing(RuntimeNarrowing {
                write_scope: harw_authority::FileWriteScope::workspace(),
                registry_profile,
                identity: harw_registry_defaults::IdentityOverrides::default(),
                permissions: permissions_for_tier(admission.map_or(self.tier, |admission| {
                    self.tier.min(admission.maximum_tier())
                })),
                workspace_root: None,
            })
            .build()
            .map_err(|error| runtime(crate::runtime_jobs::withhold_parts(error)))?;
        harw_local_host::enable_child_relay(&assembly);
        let root = assembly
            .new_root_session(session_id.clone(), wiring.event_tx, wiring.turn_tx, None)
            .map_err(|error| runtime(crate::runtime_jobs::withhold_parts(error)))?;
        // A configured designated approver is host policy (remote ingress).
        // Otherwise bind approvals to the authenticated creator actor.
        let actor = self
            .actor
            .clone()
            .or_else(|| admission.map(|admission| admission.approval_actor().clone()))
            .unwrap_or_else(|| self.owner_actor.clone());
        let session = with_operator_actor(root.session, actor)?;
        let title_job = self.title_records.as_deref().and_then(|records| {
            harw_local_host::hosted_title_job(
                &assembly,
                assembly.model(),
                &self.sessions_root,
                records,
                session_id,
            )
        });
        Ok(CoreSession {
            session,
            model: Arc::clone(assembly.model()),
            store: Arc::clone(assembly.state_store()),
            spawner: assembly.spawner().cloned(),
            agent_jobs: assembly.agent_job_ledger().cloned(),
            title_job,
        })
    }
}

/// A running session ingress.
#[derive(Debug)]
pub struct SessionIngress {
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Result<(), DaemonError>>,
    socket: PathBuf,
    /// The host behind the socket.
    pub(crate) host: harw_session_host::SessionHost,
}

impl SessionIngress {
    /// The bound socket path.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Stop accepting, drain the host (live sessions get the `Draining`
    /// reason) and remove the socket; logs instead of failing.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        match self.task.await {
            Ok(Ok(())) => {
                tracing::info!(socket = %self.socket.display(), "session ingress stopped");
            }
            Ok(Err(error)) => tracing::warn!(%error, "session ingress stopped with an error"),
            Err(error) => tracing::error!(%error, "session ingress task failed"),
        }
    }
}

/// The gateway's effective uid: the only peer the socket serves.
fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

pub(crate) use harw_local_host::private_dir;

/// Attach an owner-only Unix socket to the same host and tenant as the phone.
pub(crate) async fn start_shared(
    config: &SessionServeConfig,
    host: harw_session_host::SessionHost,
    tenant: harw_types::TenantId,
) -> Result<SessionIngress, String> {
    if let Some(parent) = config.socket.parent() {
        private_dir(parent)?;
    }
    let uid = own_uid();
    let mut uds = UdsConfig::new(&config.socket, uid);
    let local_dod = config.local_dod(uid, Some(tenant.clone()));
    uds.tenant = Some(tenant);
    let server = harw_session_daemon::UdsServer::bind(uds)
        .await
        .map_err(|error| error.to_string())?
        .with_local_dod(local_dod);
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(server.run(host.clone(), rx));
    Ok(SessionIngress {
        shutdown,
        task,
        socket: config.socket.clone(),
        host,
    })
}

/// Compose and start the ingress with the production driver over `model`.
///
/// # Errors
/// A readable message when a directory, the durable adapters, the driver, the
/// host or the socket cannot be set up.
pub async fn start(
    config: &SessionServeConfig,
    model: Arc<dyn ModelProvider>,
) -> Result<SessionIngress, String> {
    let sessions_root = config.state_dir.join(SESSIONS_DIR_NAME);
    private_dir(&sessions_root)?;
    let factory = Arc::new(
        GatewayCoreFactory::new(
            model,
            &sessions_root,
            config.home.clone(),
            config.cwd.clone(),
            own_uid(),
        )
        .with_tier(config.tier)
        .with_title_records(config.state_dir.join(HOST_DIR_NAME)),
    );
    let driver = CoreTurnDriver::with_factory(CoreDriverConfig::new(sessions_root), factory)
        .and_then(|driver| driver.with_media_root(&config.home.join("media")))
        .map_err(|error| format!("session driver: {error}"))?;
    start_with_driver(config, Arc::new(driver)).await
}

/// Compose and start the ingress around an injected `driver` (tests use a
/// fake one).
///
/// # Errors
/// See [`start`].
pub async fn start_with_driver(
    config: &SessionServeConfig,
    driver: Arc<dyn TurnDriver>,
) -> Result<SessionIngress, String> {
    let sessions_root = config.state_dir.join(SESSIONS_DIR_NAME);
    private_dir(&sessions_root)?;
    if let Some(parent) = config.socket.parent() {
        private_dir(parent)?;
    }
    let uid = own_uid();
    let host_state_dir = config.state_dir.join(HOST_DIR_NAME);
    let stores = harw_local_host::open_durable_stores(&sessions_root, &host_state_dir)?;
    let services = DaemonServices::new(driver, stores.transcripts, stores.approvals);
    let daemon = Daemon::start(
        HostConfig::new(host_state_dir),
        services,
        UdsConfig::new(&config.socket, uid),
    )
    .await
    .map_err(|error| format!("session ingress {}: {error}", config.socket.display()))?
    .with_local_dod(config.local_dod(uid, None));
    let host = daemon.host().clone();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(daemon.run(rx));
    Ok(SessionIngress {
        shutdown,
        task,
        socket: config.socket.clone(),
        host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::SessionPort;
    use harw_session_host::driver::{
        CancelSignal, DriverFuture, EventSink, Setting, TurnInput, TurnOutcome,
    };
    use harw_session_remote::{ConnectOptions, RemotePort, connect_unix};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    struct NoopDriver;

    impl TurnDriver for NoopDriver {
        // This test double performs no privileged runtime/tool effects.
        fn prepare_execution(
            &self,
            _: &harw_types::SessionId,
            _: harw_session_host::driver::ExecutionAdmission,
        ) -> harw_session_host::driver::DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    #[test]
    fn default_layout_prefers_xdg_runtime_dir() {
        let profile = Path::new("/p");
        let xdg =
            SessionServeConfig::for_profile(profile, profile, profile, None, Some("/run/user/1"));
        assert_eq!(xdg.socket, Path::new("/run/user/1/harw/session.sock"));
        let fallback = SessionServeConfig::for_profile(profile, profile, profile, None, None);
        assert_eq!(
            fallback.socket,
            Path::new("/p/session-host/run/session.sock")
        );
        let explicit = SessionServeConfig::for_profile(
            profile,
            profile,
            profile,
            Some("/x/s.sock".into()),
            None,
        );
        assert_eq!(explicit.socket, Path::new("/x/s.sock"));
        assert_eq!(explicit.state_dir, Path::new("/p/session-host"));
    }

    #[tokio::test]
    async fn composed_ingress_answers_hello_and_list_then_removes_socket() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let config =
            SessionServeConfig::for_profile(temp.path(), temp.path(), temp.path(), None, None);
        let ingress = start_with_driver(&config, Arc::new(NoopDriver)).await?;
        let socket = ingress.socket().to_path_buf();

        let socket_mode = std::fs::metadata(&socket)?.permissions().mode() & 0o777;
        assert_eq!(socket_mode, 0o600);
        let dir_mode = std::fs::metadata(socket.parent().ok_or("no parent")?)?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let connection =
            connect_unix(socket.clone(), ConnectOptions::new("session_serve test")).await?;
        // `connect_unix` has completed `session.hello`.
        let _epoch = connection.hello_ack().host_epoch;
        let port = RemotePort::new(connection);
        let sessions = port.list().await?;
        assert!(sessions.is_empty());
        drop(port);

        ingress.shutdown().await;
        assert!(!socket.exists(), "shutdown must remove the socket");
        Ok(())
    }

    #[tokio::test]
    async fn second_start_on_a_live_socket_is_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config =
            SessionServeConfig::for_profile(temp.path(), temp.path(), temp.path(), None, None);
        let first = start_with_driver(&config, Arc::new(NoopDriver)).await?;
        let second = start_with_driver(&config, Arc::new(NoopDriver)).await;
        assert!(second.is_err());
        first.shutdown().await;
        Ok(())
    }

    /// The Tui entry requires an active UIA: write the same fixture the
    /// runtime tests use (`<home>/profiles/default`).
    fn write_fixture_uia(home: &Path) -> TestResult {
        let profile_dir = home.join("profiles").join("default");
        let agent_dir = profile_dir.join("agents").join("fixture-uia");
        std::fs::create_dir_all(&agent_dir)?;
        std::fs::write(
            agent_dir.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
        )?;
        std::fs::write(
            profile_dir.join("config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
        )?;
        Ok(())
    }

    fn factory_in(dir: &Path, uid: u32) -> GatewayCoreFactory {
        GatewayCoreFactory::new(
            Arc::new(harw_core::EchoModelProvider::new("hello from the core")),
            &dir.join("sessions"),
            dir.to_path_buf(),
            dir.to_path_buf(),
            uid,
        )
    }

    #[test]
    fn cli_session_thread_matches_chat_format() {
        assert_eq!(
            cli_session_thread(&SessionId::from_str("sess-a1")).as_str(),
            "cli-session:sess-a1"
        );
    }

    #[test]
    fn with_thread_mapper_and_cwd_resolver_are_applied() -> TestResult {
        let dir = tempfile::tempdir()?;
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&seen);
        let project = dir.path().join("proj");
        let expected = project.clone();
        let factory = factory_in(dir.path(), 1000)
            .with_thread_mapper(cli_session_thread, &dir.path().join("shared"))
            .with_session_cwd(Arc::new(move |id: &SessionId| {
                log.lock().ok()?.push(id.as_str().to_owned());
                Some(expected.clone())
            }));
        assert!(factory.session_cwd.is_some());
        assert_eq!(
            factory
                .session_cwd
                .as_ref()
                .and_then(|resolve| resolve(&SessionId::from_str("sess-a1"))),
            Some(project)
        );
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or(0), 1);
        Ok(())
    }

    fn wiring() -> SessionWiring {
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel();
        SessionWiring {
            event_tx,
            turn_tx,
            agent: None,
        }
    }

    #[test]
    fn child_agents_run_as_jobs_below_the_chosen_root() -> TestResult {
        use harw_extension_api::AgentSpawner;
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let factory = factory_in(temp.path(), 4242);
        let id = SessionId::new();
        let targets = |built: &CoreSession| -> TestResult<Vec<String>> {
            Ok(built
                .spawner
                .as_ref()
                .ok_or("hosted session has a spawner")?
                .delegation_targets(&id, false)
                .map_err(|_| "no delegation targets")?
                .names())
        };
        let rights = |built: &CoreSession| -> TestResult<Vec<harw_authority::Permission>> {
            let context = built.session.spawn_context().ok_or("no spawn context")?;
            Ok(context.sandbox.permissions().iter().collect())
        };

        let default = factory.build(&id, None, wiring())?;
        assert!(default.session.registry().agent_job_submitter().is_some());

        let mut chosen = wiring();
        chosen.agent = Some("coding-orchestrator".to_owned());
        let chosen = factory.build(&id, None, chosen)?;
        let names = targets(&chosen)?;
        assert!(names.iter().any(|name| name == "explorer"), "{names:?}");
        assert!(!names.iter().any(|name| name == "memory-steward"));
        // A definition is chosen, no right comes with it.
        assert_eq!(rights(&chosen)?, rights(&default)?);
        Ok(())
    }

    /// The ledger runs child agents only: a job tool of the session finds none.
    #[tokio::test]
    async fn the_child_ledger_is_no_service_of_the_session() -> TestResult {
        use harw_extension_api::{ToolCall, ToolExecutionContext, ToolName};
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let id = SessionId::new();
        let built = factory_in(temp.path(), 4242).build(&id, None, wiring())?;
        assert!(built.session.registry().agent_job_submitter().is_some());

        let spawn = built.session.spawn_context().ok_or("no spawn context")?;
        let context =
            ToolExecutionContext::new(id, harw_types::TurnId::new(), spawn.sandbox.clone());
        let call = ToolCall {
            id: harw_types::ToolCallId::new(),
            name: ToolName::new("cancel"),
            arguments: serde_json::json!({"work_id": "unknown"}),
        };
        let executor = built
            .session
            .registry()
            .tool_providers()
            .iter()
            .find_map(|provider| provider.executor(&call.name))
            .ok_or("a hosted session has the cancel tool")?;
        let Err(error) = executor.execute(&context, &call).await else {
            return Err("the session reached a job ledger".into());
        };
        let error = error.to_string();
        assert!(error.contains("job store is not configured"), "{error}");
        Ok(())
    }

    #[test]
    fn an_embedded_agent_cannot_be_replaced() -> TestResult {
        let irs = harw_registry_defaults::embedded_agents::builtin_agent_irs(
            time::OffsetDateTime::UNIX_EPOCH,
        )?;
        let ir = irs.get("explorer").ok_or("explorer is built in")?;
        let artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: ir.id.to_string(),
            name: "explorer".to_owned(),
            ir: serde_json::to_value(ir)?,
            files: Vec::new(),
            children: Vec::new(),
        })
        .build()?;
        let bundle = harw_agent_artifact::Bundle::from_artifact(&artifact)?;
        let mut spec = crate::runtime_entry::runtime_spec(
            EntryKind::SessionHost,
            Path::new("/h"),
            Path::new("/w"),
            crate::runtime_entry::local_principal(IngressSurface::Tui),
        );
        spec.embedded = Some(Arc::new(harw_runtime::EmbeddedAgent::from_bundle(
            bundle, &artifact,
        )?));
        harw_local_host::choose_agent(&mut spec, None)?;
        let refused = harw_local_host::choose_agent(&mut spec, Some("planner"));
        assert!(matches!(refused, Err(DriverBridgeError::Runtime(_))));
        assert!(spec.active_agent.is_none());
        Ok(())
    }

    #[test]
    fn the_job_ledger_follows_the_session_store() {
        let root_of = |factory: GatewayCoreFactory| factory.agent_jobs.root().to_path_buf();
        let factory = || factory_in(Path::new("/own"), 1);
        assert_eq!(root_of(factory()), JobStore::new(Path::new("/own")).root());
        let shared = factory().with_thread_mapper(cli_session_thread, Path::new("/profile/s"));
        assert_eq!(root_of(shared), JobStore::new(Path::new("/profile")).root());
    }

    #[test]
    fn factory_binds_the_peer_identity_actor_and_builds_per_session() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let factory = factory_in(temp.path(), 4242);
        let first = SessionId::new();
        let second = SessionId::new();
        let built = factory.build(&first, None, wiring())?;
        // Same actor the socket peer identity carries for this uid.
        let expected = ApprovalActor::Operator {
            id: "uid:4242".to_owned(),
        };
        let actor = built
            .session
            .spawn_context()
            .and_then(|context| context.approval_actor.clone());
        assert_eq!(actor, Some(expected));
        // One assembly per session: a second session builds independently.
        let other = factory.build(&second, None, wiring())?;
        assert_eq!(other.session.id(), &second);
        Ok(())
    }

    #[test]
    fn only_a_factory_with_host_records_names_its_chats() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let plain = factory_in(temp.path(), 4242).build(&SessionId::new(), None, wiring())?;
        assert!(plain.title_job.is_none());
        let titled = factory_in(temp.path(), 4242)
            .with_title_records(temp.path().join(HOST_DIR_NAME))
            .build(&SessionId::new(), None, wiring())?;
        assert!(titled.title_job.is_some());
        Ok(())
    }

    /// The text a session was refused with ([`CoreSession`] has no `Debug`).
    fn refusal(result: Result<CoreSession, DriverBridgeError>) -> TestResult<String> {
        match result {
            Err(error) => Ok(error.to_string()),
            Ok(_) => Err("the session was not refused".into()),
        }
    }

    #[test]
    fn a_session_whose_folder_is_gone_is_refused_and_an_old_one_still_builds() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let factory = factory_in(temp.path(), 4242)
            .with_session_cwd(Arc::new(|_: &SessionId| None::<PathBuf>));
        let gone = temp.path().join("gone");
        let assigned = SessionId::new();
        harw_session_store::meta::set_project(
            &temp.path().join("sessions"),
            &assigned,
            Some(&gone),
            Some(&gone),
            Some("gone"),
        )?;
        let text = refusal(factory.build(&assigned, None, wiring()))?;
        assert!(
            text.contains("the folder of this session is missing"),
            "{text}"
        );
        // A session without metadata never named a folder.
        factory.build(&SessionId::new(), None, wiring())?;
        Ok(())
    }

    fn factory_of(home: &Path, sessions: &Path, cwd: &Path) -> GatewayCoreFactory {
        GatewayCoreFactory::new(
            Arc::new(harw_core::EchoModelProvider::new("hello from the core")),
            sessions,
            home.to_path_buf(),
            cwd.to_path_buf(),
            4242,
        )
    }

    #[test]
    fn a_bound_session_without_a_folder_is_refused_and_an_ordinary_one_builds() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let sessions = world.sessions()?;
        let bound = SessionId::from_str("bound");
        harw_runtime::bind_new_session(world.memory(&garden)?.context(), &sessions, &bound)?;
        let factory = factory_of(&world.home, &sessions, &shop);

        let text = refusal(factory.build(&bound, None, wiring()))?;
        assert!(text.contains(BOUND_FOLDER_UNKNOWN), "{text}");

        factory.build(&SessionId::new(), None, wiring())?;
        Ok(())
    }

    #[test]
    fn an_isolated_project_is_refused_with_a_session_store_of_its_own() -> TestResult {
        use crate::runtime_entry::memory_fixture::{World, tree};
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let parts = world.profile_dir().join("project-parts");
        let before = tree(&parts)?;
        let own = world.folder("host-sessions")?;

        let factory = factory_of(&world.home, &own, &garden);
        let text = refusal(factory.build(&SessionId::new(), None, wiring()))?;
        assert!(text.contains(FOREIGN_SESSION_STORE), "{text}");
        assert_eq!(tree(&parts)?, before);

        // An ordinary project does not care where its sessions lie.
        let shop = world.folder("shop")?;
        factory_of(&world.home, &own, &shop).build(&SessionId::new(), None, wiring())?;
        Ok(())
    }

    #[test]
    fn unreadable_metadata_is_looked_up_in_the_shared_store() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let own = temp.path().join("sessions");
        let shared = temp.path().join("shared");
        let factory = factory_in(temp.path(), 4242).with_thread_mapper(cli_session_thread, &shared);
        let broken = SessionId::new();
        let elsewhere = SessionId::new();
        for (root, id) in [(&shared, &broken), (&own, &elsewhere)] {
            std::fs::create_dir_all(root)?;
            std::fs::write(harw_session_store::meta::meta_path(root, id), b"{ not json")?;
        }
        let text = refusal(factory.build(&broken, None, wiring()))?;
        assert!(text.contains("its project is unknown"), "{text}");
        factory.build(&elsewhere, None, wiring())?;
        Ok(())
    }

    #[test]
    fn hosted_session_rights_follow_the_connection_tier() -> TestResult {
        use harw_authority::Permission;
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let rights_for = |tier: PermissionTier| -> TestResult<Vec<Permission>> {
            let factory = factory_in(temp.path(), 4242).with_tier(tier);
            let built = factory.build(&SessionId::new(), None, wiring())?;
            let context = built
                .session
                .spawn_context()
                .ok_or("hosted session has a spawn context")?;
            Ok(context.sandbox.permissions().iter().collect())
        };
        // The entry's `{R, W, X}` ceiling is cut, never widened, and never
        // grants network, secrets, plugins or containers.
        let observer = rights_for(PermissionTier::Observer)?;
        assert_eq!(observer, vec![Permission::ReadWorkspace]);
        let operator = rights_for(PermissionTier::Operator)?;
        assert!(operator.contains(&Permission::WriteWorkspace));
        assert!(!operator.contains(&Permission::ExecuteProcess));
        let owner = rights_for(PermissionTier::Owner)?;
        assert!(owner.contains(&Permission::ExecuteProcess));
        for rights in [&observer, &operator, &owner] {
            assert!(!rights.contains(&Permission::NetworkAccess));
            assert!(!rights.contains(&Permission::ManageContainers));
            assert!(!rights.contains(&Permission::ReadSecrets));
        }
        Ok(())
    }

    /// The whole chain over a real socket: production `CoreTurnDriver` +
    /// `GatewayCoreFactory` (scripted echo model), durable adapters; one
    /// client runs a turn, a second client sees the durable transcript.
    #[tokio::test]
    async fn e2e_turn_through_the_core_is_visible_to_a_second_client() -> TestResult {
        use harw_protocol::session_wire::{AttachParams, CreateParams, SubmitParams, SubmitResult};
        let temp = tempfile::tempdir()?;
        write_fixture_uia(temp.path())?;
        let config =
            SessionServeConfig::for_profile(temp.path(), temp.path(), temp.path(), None, None);
        let model: Arc<dyn ModelProvider> =
            Arc::new(harw_core::EchoModelProvider::new("hello from the core"));
        let ingress = start(&config, model).await?;
        let socket = ingress.socket().to_path_buf();

        let first =
            RemotePort::new(connect_unix(socket.clone(), ConnectOptions::new("one")).await?);
        let created = first
            .create(CreateParams {
                workspace: None,
                title: Some("e2e".to_owned()),
                fork_from: None,
            })
            .await?;
        let session = created.session_id;
        let (ack, _frames) = first
            .attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 50,
            })
            .await?;
        let submitted = first
            .submit(SubmitParams {
                files: Vec::new(),
                session_id: session.clone(),
                text: "hi".to_owned(),
                expect_head: ack.head,
                client_msg_id: "m1".to_owned(),
                force: false,
                images: Vec::new(),
                rewind_before: None,
            })
            .await?;
        assert!(
            matches!(submitted, SubmitResult::Accepted { .. }),
            "{submitted:?}"
        );

        let second = RemotePort::new(connect_unix(socket, ConnectOptions::new("two")).await?);
        let mut seen = 0_u64;
        for _ in 0..100 {
            let (ack, _frames) = second
                .attach(AttachParams {
                    session_id: session.clone(),
                    from: None,
                    profile: Default::default(),
                    tail_items: 50,
                })
                .await?;
            seen = ack.head.durable;
            let _ = second.detach(session.clone()).await;
            if seen > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            seen > 0,
            "the second client must see the durable transcript"
        );
        drop((first, second));
        ingress.shutdown().await;
        Ok(())
    }

    /// `shell.exec` of a hosted session over a real socket: approval, command
    /// port and sandbox. Linux only, like the Bubblewrap backends.
    #[cfg(target_os = "linux")]
    mod hosted_commands {
        use super::*;
        use std::time::Duration;

        use harw_command::{
            CommandRequest, CommandSandbox, JobCommandPort, ResourceRequest, SandboxProfileName,
            SandboxRequirement, WorkspaceSandbox,
        };
        use harw_config::harness_config::JobsToml;
        use harw_core::model::StopReason;
        use harw_core::{ModelFuture, ModelRequest, ModelResponse};
        use harw_protocol::session_wire::{
            ApprovalRespondParams, AttachParams, CreateParams, RespondResult, SubmitParams,
            SubmitResult,
        };
        use harw_protocol::{
            FrameSource, SessionEvent, SessionFrame, ToolCallResult, TurnEvent, TurnItem,
        };
        use harw_tools::{ToolCall, ToolName};
        use harw_types::ReviewDecision;

        /// Asks once for `command`, then ends the turn.
        struct RunCommand {
            command: String,
        }

        impl ModelProvider for RunCommand {
            fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
                let asked = request
                    .history
                    .items()
                    .iter()
                    .any(|item| matches!(item, TurnItem::ToolCall(_)));
                let response = if asked {
                    ModelResponse::text("done")
                } else {
                    ModelResponse {
                        tool_calls: vec![ToolCall {
                            id: Default::default(),
                            name: ToolName::new("shell.exec"),
                            arguments: serde_json::json!({"command": self.command}),
                        }],
                        stop: StopReason::ToolUse,
                        ..Default::default()
                    }
                };
                Box::pin(async move { Ok(response) })
            }
        }

        /// What one hosted turn left behind.
        struct Hosted {
            results: Vec<ToolCallResult>,
            /// Content of `ran.txt`; `None` = the command never ran.
            ran: Option<String>,
            approvals: usize,
        }

        /// The gateway's installer, with a home that outlives the test: the
        /// port is global in this test binary.
        fn install_test_port() -> TestResult {
            let home = std::env::temp_dir()
                .join(format!("harw-cli-hosted-commands-{}", std::process::id()));
            std::fs::create_dir_all(&home)?;
            let jobs = JobsToml::default();
            crate::chat::install_command_port(&home, &jobs);
            assert!(harw_command::installed().is_some());
            // The first installer wins, and another test may have installed a
            // port whose store went away with its temporary home.
            let port = JobCommandPort::host_with(
                &harw_runtime::job_wiring::command_jobs_dir(&home),
                &harw_runtime::job_wiring::host_port_options(&jobs),
            )?;
            harw_command::replace(Arc::new(port));
            Ok(())
        }

        /// Whether this machine runs a sandboxed command at all, asked of the
        /// port directly: a broken session path must not count as a skip.
        async fn sandbox_available() -> TestResult<bool> {
            let port = harw_command::installed().ok_or("no command port")?;
            if !port
                .workspace_backend(SandboxProfileName::NoNetwork)
                .is_some_and(harw_command::BackendKind::uses_bwrap)
            {
                eprintln!("skipped: no Bubblewrap backend on this machine");
                return Ok(false);
            }
            let temp = tempfile::tempdir()?;
            let dir = std::fs::canonicalize(temp.path())?;
            let mut request = CommandRequest::new("/bin/true", &dir, Duration::from_secs(20));
            request.sandbox = CommandSandbox::Workspace(Box::new(WorkspaceSandbox::new(
                &dir,
                SandboxProfileName::NoNetwork,
                SandboxRequirement::BestEffort,
            )));
            // The process limits of `shell.exec`: uid 0 without a job cgroup
            // cannot enforce them, and the runtime then refuses the command.
            request.limits = ResourceRequest {
                process_count_max: Some(4096),
                pids_max: Some(4096),
                require_rlimits: true,
                ..Default::default()
            };
            let outcome = port
                .run(request, harw_types::cancel::CancelToken::new())
                .await;
            if !outcome.is_success() {
                eprintln!("skipped: the sandbox does not run here: {:?}", outcome.end);
            }
            Ok(outcome.is_success())
        }

        /// Reads one turn to its end and approves whatever it asks for.
        async fn approve_turn(
            port: &RemotePort,
            frames: &mut dyn FrameSource,
        ) -> TestResult<(Vec<ToolCallResult>, usize)> {
            let mut results = Vec::new();
            let mut approvals = 0;
            while let Some(frame) = frames.next().await? {
                match frame.frame {
                    SessionFrame::ApprovalRequested(request) => {
                        approvals += 1;
                        let answer = port
                            .respond(ApprovalRespondParams {
                                request_id: request.id,
                                decision: ReviewDecision::Approved,
                                reason: None,
                            })
                            .await?;
                        assert_eq!(answer, RespondResult::Resolved);
                    }
                    SessionFrame::Turn(TurnEvent::ToolCallCompleted { result, .. }) => {
                        results.push(result);
                    }
                    SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                        return Ok((results, approvals));
                    }
                    SessionFrame::Turn(TurnEvent::TurnFailed { reason, .. })
                    | SessionFrame::Session(SessionEvent::SessionError {
                        message: reason, ..
                    })
                    | SessionFrame::Session(SessionEvent::SessionFailed { reason, .. }) => {
                        return Err(reason.into());
                    }
                    _ => {}
                }
            }
            Err("the stream ended before the turn".into())
        }

        /// Hosts one session for a connection of `tier` whose model asks for
        /// one command.
        async fn hosted_command(tier: PermissionTier) -> TestResult<Hosted> {
            let temp = tempfile::tempdir()?;
            let root = std::fs::canonicalize(temp.path())?;
            let (home, project) = (root.join("home"), root.join("project"));
            std::fs::create_dir(&home)?;
            std::fs::create_dir(&project)?;
            write_fixture_uia(&home)?;
            // Next to the workspace, so the sandbox must not show it.
            let outside = root.join("outside.txt");
            std::fs::write(&outside, "outside")?;
            let model = RunCommand {
                command: format!(
                    "printf x >> ran.txt; if test -e '{}'; then printf leaked >> ran.txt; fi",
                    outside.display()
                ),
            };

            // Like `start`, whose socket always serves an operator.
            let config = SessionServeConfig::for_profile(&home, &project, &home, None, None);
            let sessions_root = config.state_dir.join(SESSIONS_DIR_NAME);
            private_dir(&sessions_root)?;
            private_dir(config.socket.parent().ok_or("no parent")?)?;
            let factory = GatewayCoreFactory::new(
                Arc::new(model),
                &sessions_root,
                home.clone(),
                project.clone(),
                own_uid(),
            )
            .with_tier(tier);
            let driver = CoreTurnDriver::with_factory(
                CoreDriverConfig::new(sessions_root.clone()),
                Arc::new(factory),
            )?;
            let host_state_dir = config.state_dir.join(HOST_DIR_NAME);
            let stores = harw_local_host::open_durable_stores(&sessions_root, &host_state_dir)?;
            let services =
                DaemonServices::new(Arc::new(driver), stores.transcripts, stores.approvals);
            let mut uds = UdsConfig::new(&config.socket, own_uid());
            uds.tier = tier;
            let daemon = Daemon::start(HostConfig::new(host_state_dir), services, uds).await?;
            let (shutdown, rx) = watch::channel(false);
            let task = tokio::spawn(daemon.run(rx));

            let turn = tokio::time::timeout(Duration::from_secs(60), async {
                let options = ConnectOptions::new("hosted command");
                let port = RemotePort::new(connect_unix(config.socket.clone(), options).await?);
                let session = port.create(CreateParams::default()).await?.session_id;
                let (ack, mut frames) = port
                    .attach(AttachParams {
                        session_id: session.clone(),
                        from: None,
                        profile: Default::default(),
                        tail_items: 50,
                    })
                    .await?;
                let submitted = port
                    .submit(SubmitParams {
                        session_id: session,
                        text: "run it".to_owned(),
                        expect_head: ack.head,
                        client_msg_id: "m1".to_owned(),
                        force: false,
                        images: Vec::new(),
                        files: Vec::new(),
                        rewind_before: None,
                    })
                    .await?;
                assert!(
                    matches!(submitted, SubmitResult::Accepted { .. }),
                    "{submitted:?}"
                );
                approve_turn(&port, frames.as_mut()).await
            })
            .await;
            let _ = shutdown.send(true);
            task.await??;
            let (results, approvals) = turn??;

            let ran = match std::fs::read_to_string(project.join("ran.txt")) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            Ok(Hosted {
                results,
                ran,
                approvals,
            })
        }

        #[tokio::test]
        async fn a_permitted_command_runs_once_in_the_sandbox_and_an_unpermitted_one_is_refused()
        -> TestResult {
            install_test_port()?;

            // The port is there and the request is approved if one is asked:
            // neither replaces the missing right.
            let operator = hosted_command(PermissionTier::Operator).await?;
            assert!(!operator.results.is_empty(), "the call was never answered");
            assert!(
                !operator.results.iter().any(ToolCallResult::is_success),
                "{:?}",
                operator.results
            );
            assert_eq!(operator.ran, None);

            if !sandbox_available().await? {
                return Ok(());
            }
            let owner = hosted_command(PermissionTier::Owner).await?;
            assert_eq!(owner.approvals, 1);
            let [ToolCallResult::Success { value }] = owner.results.as_slice() else {
                return Err(format!("unexpected results: {:?}", owner.results).into());
            };
            assert_eq!(value["exit_code"], 0, "{value}");
            // Exactly once, and without a view of the file outside.
            assert_eq!(owner.ran.as_deref(), Some("x"));
            Ok(())
        }
    }
}
