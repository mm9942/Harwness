//! Composition root of the own-cloud (remote) session ingress.
//!
//! # Description
//! The counterpart of [`crate::session_serve`] for remote devices: a node
//! transport server (mutual, pinned ML-DSA-65 handshake) plus the
//! `harw-node-listener` upgrade handler on a TCP listener. Composition only;
//! identity rules live in `harw-node-listener`, session rules in
//! `harw-session-host`.
//!
//! ```text
//! start_remote_ingress(config, model, LocalNode, verifier, Option<TcpListener>)
//!   |-- SessionHost  own records    <profile>/session-host/remote/host
//!   |-- transcripts  share off:     <profile>/session-host/remote/sessions
//!   |                share on:      <profile>/sessions (the TUI's store)
//!   |-- driver       CoreTurnDriver + GatewayCoreFactory (tier = config.tier)
//!   |-- identity     RegistryIdentityMapper (<state>/remote/node-devices.conf)
//!   `-- listener     NodeListener::serve (revocation closes live connections)
//! ```
//!
//! # Why a separate host
//! A hosted session's rights come from the factory, which does not see who
//! created the session. The local socket's peer is the gateway's own uid
//! (an operator); remote devices are different principals. They therefore get
//! their **own host, records and factory**: the sandbox rights are cut to
//! [`RemoteServeConfig::tier`] (default observer), and a device's registry tier
//! only decides its host caps.
//!
//! # Sharing the TUI's sessions
//! [`RemoteServeConfig::share`] (`[session_listener] share_profile_sessions`,
//! default `off`) decides whether remote devices see the profile's own
//! sessions. With `off` the remote host keeps its private transcript store and
//! nothing of the profile is visible. With `read` or `continue` the transcript
//! and approval store is the profile store `<profile>/sessions`, the core
//! writes with the `cli-session:<id>` thread (the same one `harw` uses, so a
//! continued TUI session sees its earlier entries), a read-only
//! [`crate::profile_index::FsProfileIndex`] lists the profile's sessions and
//! projects for the host, and every session runs in its checked working
//! directory (`project_root`/`cwd` of its meta, only inside the known project
//! roots, narrowed by `share_roots`). Host records stay in the remote
//! directory. Leases, meta writes on adopt and turn end, and the read/continue
//! gates are the host's (`harw-session-host`); this module only composes.
//! Startup tail repair runs for the host's own record ids only, never for all
//! profile sessions (another process may be writing them).
//!
//! # Approvals
//! Remote sessions bind new approval requests to the configured actor.
//! A hosted response also records the authenticated responder. The current
//! tenant, capability and registry opt-in determine which devices can reply.
//! Changing the actor does not reassign existing approval records.
//!
//! # Wiring
//! `harw gateway` starts this from `[session_listener]` (global-only, default
//! off) via `crate::session_listener::start_from_config`: the node signer is
//! the AuthHub key `harw.node-identity/<node_id>`, trust comes from
//! `node-peers.conf`, authorisation from `node-devices.conf`. This module
//! itself takes the node, verifier and listener as parameters so the chain is
//! tested over a real loopback socket with in-process keys.
//!
//! # Optional direct owner status
//! `HARW_DIRECT_OWNER_STATUS_INSTANCE` is a startup-only operator setting.
//! When absent, direct owner status is not offered. Its validated value labels
//! this SessionHost instance; it is not a process key or remote Hub proof.
//! Bootstrap pins the actual AuthHub node and the newly opened host's native
//! epoch. The independent direct listener still verifies the exact originating
//! device, key, current membership and creator-bound session on every read.
//! The optional `direct-owner-placement` build feature and explicit
//! `HARW_DIRECT_OWNER_PLACEMENT=1` additionally require private
//! `owner-placement-hub.toml` in the remote ingress directory:
//! its independently selected Hub `onion_locator` (v3 service with port)
//! or explicit `loopback_address` (literal loopback SocketAddr, laboratory only),
//! `node_id` and `public_key_hex` plus the process's `owner_epoch` and separate
//! `process_public_key_hex` (both public keys lowercase hex). The operator
//! supplies the matching one-incarnation 32-byte ML-DSA-65 process seed
//! as the fixed private systemd credential `harw-owner-observe-ml-dsa-65`.
//! The Hub must be pinned in the actual node transport but is not a device.
//! Onion requires the actual owner Onion ingress; its backing TCP listener
//! will not issue proof reservations or serve proofs. No route fallback.
//! The dedicated Arti client bootstraps independently of scoped requests;
//! an unready client or an exceeded proof deadline fails closed.
//! An optional bounded list of `[[report_assignments]]` names already
//! authorized exact `tenant`, `session` and Hub `generation` rows for this
//! configured incarnation. The local host record is verified before
//! sending; the Hub must still have the independently provisioned row.
//! Omit the list to send no report. Nothing auto-assigns or migrates ownership.
//! Optional `managed_status` and `genesis_status` select the signed status
//! lanes. Both default to false. The second one serves only until the first
//! signed Client Commit.
//!
//! # Isolated private remote writer (Linux, opt-in)
//!
//! `HARW_PRIVATE_REMOTE_WRITER=1` selects a new remote-only namespace under
//! `<profile>/session-host/remote/private-writer-v1`. The fixed writer lock is
//! held from before recovery until process exit, including listener shutdown.
//! It guards hosted records, transcripts and approvals, not other profile
//! stores such as media. A pre-existing unmarked or partially initialized
//! directory fails closed. No automatic import, legacy migration, cloud
//! custody, provider linking, sharing or Hub status/report is enabled.
//! This is local exclusion for cooperating processes in a protected deployment,
//! not proof that another account, host or legacy writer has been fenced.
//!
//! # Live owner policy
//!
//! Registry rights and retained creator identities are revalidated every
//! `revocation_poll` (default five seconds). Device removal, ambiguous or
//! unreadable policy invalidates existing authority without banning a future
//! valid authentication. Explicit `revoked` rows remain permanent host bans.
//! Peer pins are bound to the verifier's exact owner file at startup. A new
//! device that this gateway adds itself takes effect at once, without touching
//! another connection (`PeerPolicyGate::commit_addition`). Every other pin file
//! edit and every read failure cuts retained authority and blocks
//! authentication until the ingress restarts with verified fresh pins.
//!
//! # Jobs rule
//! Everything on the serve path is async on the caller's runtime.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use harw_core::ModelProvider;
use harw_node_listener::{
    DeviceRecord, DeviceRegistry, HostRevoker, IdentityMapper, NodeListener,
    RegistryIdentityMapper, RevocationSink,
};
use harw_node_transport::{
    LocalNode, NodeTransportServer, NodeVerifier, ServerOptions, node_key_fingerprint,
};
use harw_session_driver::{CoreDriverConfig, CoreTurnDriver};
use harw_session_host::driver::TurnDriver;
use harw_session_host::index::{ProfileIndex, ProfileShare, ShareMode, ShareSettings};
use harw_session_host::{HostConfig, SessionHost, ToolHost};
use harw_session_ws::WsLimits;
use harw_types::{ApprovalActor, DeviceId, NodeId, PermissionTier};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::profile_index::{FsProfileIndex, IndexOptions};
use crate::session_listener::SharePlan;
use crate::session_serve::{GatewayCoreFactory, SessionCwdResolver, private_dir};

#[cfg(all(unix, feature = "direct-owner-placement"))]
mod owner_placement;
#[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
pub(crate) use owner_placement::check_static_recovery_pin;

#[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
mod writer_namespace;

#[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
mod writer_creation;

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod app_adapter;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod device_join;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod dod_wake;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod personal_uia;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod plan_status;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod uia_model_owner;
#[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
mod writer_readiness_lane;

#[cfg(all(unix, feature = "onion-agent-tools"))]
pub(crate) mod agent_tools;

/// Directory below the profile's session-host state that belongs to the
/// remote ingress.
const REMOTE_DIR_NAME: &str = "remote";

/// The remote ingress state directory of the active profile:
/// `<profile>/session-host/remote/` (where `node-devices.conf` and
/// `node-peers.conf` live). Resolved exactly as `harw gateway` does; nothing
/// is created.
///
/// # Errors
/// An invalid active profile name.
pub(crate) fn remote_state_dir(home: &Path) -> Result<PathBuf, String> {
    remote_state_dir_for_profile(home, &harw_home::active_profile_name(home))
}

pub(crate) fn remote_state_dir_for_profile(home: &Path, profile: &str) -> Result<PathBuf, String> {
    let dir = harw_home::profile_dir(home, profile)
        .map_err(|error| format!("Profilverzeichnis '{profile}' nicht auflösbar: {error}"))?;
    Ok(dir
        .join(crate::session_serve::STATE_DIR_NAME)
        .join(REMOTE_DIR_NAME))
}
/// Export exact historical creation evidence for the active profile, locally.
#[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
pub(crate) fn export_private_writer_creation(
    home: &Path,
    tenant: &str,
    session: &str,
) -> Result<(), String> {
    use std::io::Write as _;
    let remote = remote_state_dir(home)?;
    let tenant = harw_types::TenantId::parse(tenant).map_err(|_| "invalid tenant")?;
    let session = harw_types::SessionId::parse(session).map_err(|_| "invalid session")?;
    let receipt = writer_namespace::read_committed(&remote, |state, namespace| {
        let receipt = harw_session_host::owner_creation::read_owner_creation_receipt(
            state, &tenant, &session,
        )
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no matching durable row and creation receipt for the exact session",
            )
        })?;
        if receipt.claims().namespace_id != namespace {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "receipt belongs to a different namespace",
            ));
        }
        Ok(receipt)
    })
    .map_err(|error| format!("private writer creation evidence unavailable: {error}"))?;
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, &receipt)
        .map_err(|error| format!("creation receipt output: {error}"))?;
    output
        .write_all(b"\n")
        .map_err(|error| format!("creation receipt output: {error}"))
}

/// Hosted sessions' transcripts and approvals below the remote directory.
const SESSIONS_DIR_NAME: &str = "sessions";
/// Actor of remote sessions when no approving device is configured: no
/// connection ever carries it.
const NO_APPROVER: &str = "remote:no-approver";

/// Where the remote ingress keeps its state and what it may do.
#[derive(Debug, Clone)]
pub struct RemoteServeConfig {
    /// `<profile>/session-host` (the remote ingress uses `<state_dir>/remote`).
    pub state_dir: PathBuf,
    /// The harw home hosted sessions assemble from.
    pub home: PathBuf,
    /// Workspace hosted sessions are bound to.
    pub cwd: PathBuf,
    /// Tier the remote sessions' sandbox rights are cut to. Default observer.
    pub tier: PermissionTier,
    /// Actor for newly issued requests. Authorization to respond is a
    /// separate tenant and device policy with the registry opt-in.
    pub approval_device: Option<DeviceId>,
    /// Device permitted to link the gateway provider account.
    pub provider_link_device: Option<DeviceId>,
    /// Separate operator opt-in for one Owner to confirm the UIA role.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) uia_model_owner: Option<DeviceId>,
    /// How often registry and pin policy is revalidated (live invalidation).
    /// Default 5 s; values below 10 ms are clamped to 10 ms.
    pub revocation_poll: Duration,
    /// Sharing of the profile's own sessions (`[session_listener]
    /// share_*`). Default off: the remote host keeps its private store.
    pub share: SharePlan,
    /// Optional, operator-configured custody paths. Snapshotted by the gateway
    /// launcher; never supplied by a session client.
    pub(crate) cloud_keys: CloudServiceKeys,
    /// Digest of the exact owner pin file used to build the transport verifier.
    pub(crate) peer_pins_digest: Option<[u8; 32]>,
    /// The pin set of that verifier. With it the running gateway can add a new
    /// device. `None` where every pin change needs a restart.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) live_peers: Option<LivePeers>,
    /// Explicit owner-process label from the trusted service environment.
    pub(crate) direct_owner_status_instance: Option<DirectOwnerStatusInstance>,
    /// Explicit scoped owner-to-Hub verifier selection. Default off.
    pub(crate) direct_owner_placement: bool,
    /// Opt in to an isolated, process-guarded private remote writer store.
    pub(crate) private_remote_writer: bool,
    /// Explicit startup opt-in to dedicated evidence for fresh private creates.
    pub(crate) private_writer_creation_receipts: bool,
    /// Separate, opted-in co-located Unix proof-only endpoint.
    pub(crate) private_writer_readiness: bool,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
    /// Root-owned terminal policy selected by trusted startup on the Onion inlet.
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    pub(crate) terminal_config: Option<PathBuf>,
    /// Root-owned human command policy selected explicitly on the client Onion ingress.
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    pub(crate) operator_command_config: Option<PathBuf>,
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    pub(crate) agent_tools: Option<agent_tools::ConfiguredAgentTools>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) mounted_agent_tools: Option<crate::agent_tool_policy::mounted::MountedLeases>,
    /// The launcher must have selected the actual Onion inlet for owner proof.
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    pub(crate) owner_onion_ingress: bool,
    /// Fingerprint of the actual startup-verified managed Client authority.
    #[cfg(all(
        target_os = "linux",
        feature = "onion",
        feature = "direct-owner-placement"
    ))]
    pub(crate) owner_observer_client_authority: Option<[u8; 32]>,
    #[cfg(test)]
    injected_peer_trust: bool,
}

/// Owner startup configuration; never taken from a peer, request, or report.
#[derive(Clone, Debug)]
pub(crate) struct DirectOwnerStatusInstance(String);

impl DirectOwnerStatusInstance {
    pub(crate) fn valid_label(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 255
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
    }

    pub(crate) fn from_gateway_environment() -> Result<Option<Self>, String> {
        const ENV: &str = "HARW_DIRECT_OWNER_STATUS_INSTANCE";
        let Some(raw) = std::env::var_os(ENV) else {
            return Ok(None);
        };
        let valid = raw.to_str().filter(|value| Self::valid_label(value));
        let Some(value) = valid else {
            return Err(format!(
                "{ENV} must be a nonempty owner instance label (max 255 ASCII letters, digits, -, _, . or :)"
            ));
        };
        Ok(Some(Self(value.to_owned())))
    }
}

pub(crate) fn direct_owner_placement_requested() -> Result<bool, String> {
    match std::env::var_os("HARW_DIRECT_OWNER_PLACEMENT") {
        None => Ok(false),
        Some(value) if value.to_str() == Some("0") => Ok(false),
        Some(value)
            if value.to_str() == Some("1")
                && cfg!(all(unix, feature = "direct-owner-placement")) =>
        {
            Ok(true)
        }
        Some(value) if value.to_str() == Some("1") => Err(
            "direct owner placement needs a build with the direct-owner-placement feature".into(),
        ),
        Some(_) => Err("HARW_DIRECT_OWNER_PLACEMENT must be 0 or 1".into()),
    }
}

#[derive(Clone, Default)]
pub(crate) struct CloudServiceKeys {
    library: Option<PathBuf>,
    assistant: Option<PathBuf>,
}

impl std::fmt::Debug for CloudServiceKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudServiceKeys")
            .field("library_configured", &self.library.is_some())
            .field("assistant_configured", &self.assistant.is_some())
            .finish()
    }
}

impl CloudServiceKeys {
    pub(crate) fn from_gateway_environment() -> Self {
        Self {
            library: std::env::var_os("HARW_CLOUD_LIBRARY_KEY_FILE").map(PathBuf::from),
            assistant: std::env::var_os("HARW_CLOUD_ASSISTANT_KEY_FILE").map(PathBuf::from),
        }
    }
}

struct AccountLink {
    owner: DeviceId,
    home: PathBuf,
}

impl harw_node_listener::ProviderLink for AccountLink {
    fn handle<'a>(
        &'a self,
        identity: harw_session_host::ClientIdentity,
        method: http::Method,
        body: bytes::Bytes,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = http::StatusCode> + Send + 'a>> {
        Box::pin(async move {
            use harw_oauth::chatgpt_plan::{ChatGptPlanError, ChatGptPlanStore};
            use http::StatusCode;
            if identity.device.as_ref() != Some(&self.owner) {
                return StatusCode::FORBIDDEN;
            }
            let store = ChatGptPlanStore::new(&self.home);
            let result = match method {
                http::Method::GET if body.is_empty() => store.linked().await.map(|linked| {
                    if linked {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::NOT_FOUND
                    }
                }),
                http::Method::DELETE if body.is_empty() => {
                    store.disconnect().await.map(|confirmed| {
                        if confirmed {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::ACCEPTED
                        }
                    })
                }
                http::Method::POST => {
                    let Ok(record) = serde_json::from_slice(&body) else {
                        return StatusCode::BAD_REQUEST;
                    };
                    store
                        .store_verified(&record)
                        .await
                        .map(|()| StatusCode::NO_CONTENT)
                }
                _ => return StatusCode::BAD_REQUEST,
            };
            result.unwrap_or_else(|error| match error {
                ChatGptPlanError::DifferentRegistration => StatusCode::CONFLICT,
                ChatGptPlanError::OpenAiUnavailable => StatusCode::SERVICE_UNAVAILABLE,
                ChatGptPlanError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            })
        })
    }
}

pub(crate) fn private_remote_writer_requested() -> Result<bool, String> {
    const ENV: &str = "HARW_PRIVATE_REMOTE_WRITER";
    match std::env::var_os(ENV) {
        None => Ok(false),
        Some(value) if value.to_str() == Some("0") => Ok(false),
        Some(value)
            if value.to_str() == Some("1")
                && cfg!(all(target_os = "linux", feature = "direct-owner-placement")) =>
        {
            Ok(true)
        }
        Some(value) if value.to_str() == Some("1") => Err(format!(
            "{ENV} needs Linux and the direct-owner-placement build feature"
        )),
        Some(_) => Err(format!("{ENV} must be 0 or 1")),
    }
}

pub(crate) fn private_writer_creation_receipts_requested() -> Result<bool, String> {
    const ENV: &str = "HARW_PRIVATE_WRITER_CREATE_RECEIPTS";
    match std::env::var_os(ENV) {
        None => Ok(false),
        Some(value) if value.to_str() == Some("0") => Ok(false),
        Some(value)
            if value.to_str() == Some("1")
                && cfg!(all(target_os = "linux", feature = "direct-owner-placement")) =>
        {
            Ok(true)
        }
        Some(value) if value.to_str() == Some("1") => Err(format!(
            "{ENV} needs Linux and the direct-owner-placement build feature"
        )),
        Some(_) => Err(format!("{ENV} must be 0 or 1")),
    }
}

pub(crate) fn private_writer_readiness_requested() -> Result<bool, String> {
    const ENV: &str = "HARW_PRIVATE_WRITER_READINESS";
    match std::env::var_os(ENV) {
        None => Ok(false),
        Some(value) if value.to_str() == Some("0") => Ok(false),
        Some(value)
            if value.to_str() == Some("1")
                && cfg!(all(target_os = "linux", feature = "direct-owner-placement")) =>
        {
            Ok(true)
        }
        Some(value) if value.to_str() == Some("1") => Err(format!(
            "{ENV} needs Linux and the direct-owner-placement build feature"
        )),
        Some(_) => Err(format!("{ENV} must be 0 or 1")),
    }
}

impl RemoteServeConfig {
    /// Conservative defaults: observer sandbox, nobody approves.
    #[must_use]
    pub fn new(state_dir: &Path, home: &Path, cwd: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            home: home.to_path_buf(),
            cwd: cwd.to_path_buf(),
            tier: PermissionTier::Observer,
            approval_device: None,
            provider_link_device: None,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            uia_model_owner: None,
            revocation_poll: Duration::from_secs(5),
            share: SharePlan::off(),
            cloud_keys: CloudServiceKeys::default(),
            peer_pins_digest: None,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            live_peers: None,
            direct_owner_status_instance: None,
            direct_owner_placement: false,
            private_remote_writer: false,
            private_writer_creation_receipts: false,
            private_writer_readiness: false,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            dod_watch: None,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            mounted_agent_tools: None,
            #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
            terminal_config: None,
            #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
            operator_command_config: None,
            #[cfg(all(unix, feature = "onion-agent-tools"))]
            agent_tools: None,
            #[cfg(all(unix, feature = "direct-owner-placement"))]
            owner_onion_ingress: false,
            #[cfg(all(
                target_os = "linux",
                feature = "onion",
                feature = "direct-owner-placement"
            ))]
            owner_observer_client_authority: None,
            #[cfg(test)]
            injected_peer_trust: false,
        }
    }

    fn remote_dir(&self) -> PathBuf {
        self.state_dir.join(REMOTE_DIR_NAME)
    }

    fn actor(&self) -> ApprovalActor {
        let id = self.approval_device.as_ref().map_or_else(
            || NO_APPROVER.to_owned(),
            |device| format!("device:{}", device.as_str()),
        );
        ApprovalActor::Operator { id }
    }
}

/// The profile store shared with remote devices (`share.mode != off`).
struct SharedProfile {
    /// `<profile>/sessions` (transcripts, metas, approvals, leases).
    sessions_root: PathBuf,
    index: Arc<FsProfileIndex>,
    settings: ShareSettings,
}

/// Resolves the shared profile store of `config`; `None` when sharing is off.
///
/// # Errors
/// Sharing without a tenant (never a panic, although `SharePlan` validation
/// already rejects it) or an unresolvable profile sessions directory.
fn open_share(config: &RemoteServeConfig) -> Result<Option<SharedProfile>, String> {
    let share = &config.share;
    if matches!(share.mode, ShareMode::Off) {
        return Ok(None);
    }
    let tenant = share.tenant.clone().ok_or_else(|| {
        "[session_listener] share_tenant fehlt für share_profile_sessions".to_owned()
    })?;
    let sessions_root = crate::runtime_entry::profile_sessions_root(&config.home)?;
    let index = FsProfileIndex::open(
        sessions_root.clone(),
        IndexOptions {
            since: share.since,
            share_roots: share.roots.clone(),
            new_project_root: share.new_project_root.clone(),
        },
    )
    .with_project_memory(
        &config.home,
        vec![
            config.state_dir.join(SESSIONS_DIR_NAME),
            config.remote_dir().join(SESSIONS_DIR_NAME),
        ],
    );
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let index = index.with_hosted_assistants(config.remote_dir(), tenant.clone());
    let index = Arc::new(index);
    Ok(Some(SharedProfile {
        sessions_root,
        index,
        settings: ShareSettings {
            mode: share.mode,
            tenant,
            legacy_rows: share.legacy_rows,
            listener_tier: config.tier,
        },
    }))
}

/// Working directory of a shared session: the index's checked
/// `project_root`/`cwd`. `None` means no folder resolved: the factory then
/// refuses a session that names one and keeps its default `cwd` only for a
/// session that names none. Paths are never logged.
fn workdir_resolver(index: Arc<dyn ProfileIndex>) -> SessionCwdResolver {
    Arc::new(move |id: &harw_types::SessionId| match index.workdir(id) {
        Ok(dir) => dir,
        Err(_) => {
            tracing::warn!(session = %id, "profile index: working directory lookup failed");
            None
        }
    })
}

/// Owner policy files are bounded regular files and are never followed through
/// symlinks. Only the pins this gateway adds itself are live. Every other pin
/// change requires a restart.
const POLICY_MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn read_peer_pins(path: &Path) -> Result<String, String> {
    let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only())
        .map_err(|error| format!("remote peer pins unavailable: {error}"))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > POLICY_MAX_BYTES as u64 {
        return Err("remote peer pins exceed their read limit or are not a regular file".into());
    }
    let mut text = String::new();
    file.take(POLICY_MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() > POLICY_MAX_BYTES {
        return Err("remote peer pins exceed their read limit".into());
    }
    validate_peer_pin_text(text)
}

/// Path-bound trust source for every hosted session, including direct
/// transports built without any Onion feature.
#[cfg(unix)]
pub(crate) fn read_private_peer_pins(directory: &Path) -> Result<String, String> {
    use std::fs::File;
    use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
    let unavailable = || "Private profile peer pins unavailable".to_owned();
    let dir = File::from(harw_fsutil::open_dir_nofollow(directory).map_err(|_| unavailable())?);
    harw_fsutil::ensure_owned_directory(&dir).map_err(|_| unavailable())?;
    if dir.metadata().map_err(|_| unavailable())?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    let name = Path::new(crate::session_listener::PEERS_FILE);
    let file = harw_fsutil::open_beneath(dir.as_fd(), name, harw_fsutil::OpenMode::read_only())
        .map_err(|_| unavailable())?;
    harw_fsutil::ensure_private_regular(&file).map_err(|_| unavailable())?;
    let before = file.metadata().map_err(|_| unavailable())?;
    if before.nlink() != 1 || before.len() > POLICY_MAX_BYTES as u64 {
        return Err(unavailable());
    }
    let mut text = String::new();
    (&file)
        .take(POLICY_MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| unavailable())?;
    let after = file.metadata().map_err(|_| unavailable())?;
    if text.len() as u64 != before.len()
        || after.len() != before.len()
        || after.nlink() != 1
        || after.ctime() != before.ctime()
        || after.ctime_nsec() != before.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), name, &file).map_err(|_| unavailable())?
    {
        return Err(unavailable());
    }
    validate_peer_pin_text(text).map_err(|_| unavailable())
}

#[cfg(not(unix))]
pub(crate) fn read_private_peer_pins(_directory: &Path) -> Result<String, String> {
    Err("Private profile peer pins require a supported Unix host".into())
}

fn validate_peer_pin_text(text: String) -> Result<String, String> {
    let (peers, skipped) = crate::session_listener::parse_peers(&text);
    let lines = text
        .lines()
        .filter(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
        .count();
    if skipped != 0 || peers.len() != lines {
        return Err("remote peer pins are malformed or ambiguous".into());
    }
    Ok(text)
}

/// The transport verifier's own pin set, shared with the gate that may add to
/// it. Its contents are never printed.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Clone)]
pub(crate) struct LivePeers(pub(crate) harw_node_transport::LivePinnedPeers);

#[cfg(all(target_os = "linux", feature = "onion"))]
impl std::fmt::Debug for LivePeers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LivePeers(..)")
    }
}

/// Digest and keys of one peer pin file, always replaced together.
struct PeerState {
    expected: Option<[u8; 32]>,
    fingerprints: BTreeMap<String, [u8; 32]>,
}

/// Nodes and keys of this gateway's own services. The start refuses to run
/// with one of them among the devices, so a later addition refuses them too.
#[derive(Default)]
struct Reserved {
    nodes: HashSet<String>,
    keys: HashSet<[u8; 32]>,
}

/// The one judge of the peer pins. Lock order: device policy lock, `state`,
/// then the short locks of `reserved` and `own`. Nobody waits for the policy
/// lock while holding one of them.
struct PeerPolicyGate {
    path: PathBuf,
    state: RwLock<PeerState>,
    stale: AtomicBool,
    reserved: Mutex<Reserved>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    live: Option<LivePeers>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    own: dod_wake::policy::OwnChanges,
}

impl PeerPolicyGate {
    fn open(config: &RemoteServeConfig) -> Result<Self, String> {
        let path = config
            .remote_dir()
            .join(crate::session_listener::PEERS_FILE);
        #[cfg(test)]
        if config.injected_peer_trust {
            return Ok(Self::with_state(
                config,
                path,
                PeerState {
                    expected: None,
                    fingerprints: BTreeMap::new(),
                },
            ));
        }
        let text = read_peer_pins(&path)?;
        let digest = *blake3::hash(text.as_bytes()).as_bytes();
        if config.peer_pins_digest != Some(digest) {
            return Err("remote peer pins are not bound to the transport verifier".into());
        }
        let state = PeerState {
            expected: Some(digest),
            fingerprints: crate::session_listener::peer_key_fingerprints(&text),
        };
        Ok(Self::with_state(config, path, state))
    }

    #[cfg_attr(
        not(all(target_os = "linux", feature = "onion")),
        allow(unused_variables, reason = "only an Onion gateway adds pins")
    )]
    fn with_state(config: &RemoteServeConfig, path: PathBuf, state: PeerState) -> Self {
        Self {
            path,
            state: RwLock::new(state),
            stale: AtomicBool::new(false),
            reserved: Mutex::default(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            live: config.live_peers.clone(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            own: Default::default(),
        }
    }

    /// Whether the pins come from the owner's file. Only a test omits it.
    fn bound(&self) -> bool {
        self.state
            .read()
            .is_ok_and(|state| state.expected.is_some())
    }

    fn fingerprint(&self, node: &str) -> Option<[u8; 32]> {
        self.state.read().ok()?.fingerprints.get(node).copied()
    }

    /// A snapshot, so that no caller iterates while it holds the guard.
    fn fingerprints(&self) -> BTreeMap<String, [u8; 32]> {
        self.state
            .read()
            .map(|state| state.fingerprints.clone())
            .unwrap_or_default()
    }

    /// Keep a node, and its key if given, for a service of this gateway.
    fn reserve(&self, node: &NodeId, key: Option<[u8; 32]>) {
        self.with_reserved(|reserved| {
            reserved.nodes.insert(node.as_str().to_owned());
            reserved.keys.extend(key);
        });
    }

    /// Keep a key that belongs to no node, such as a process key.
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn reserve_key(&self, key: [u8; 32]) {
        self.with_reserved(|reserved| {
            reserved.keys.insert(key);
        });
    }

    fn with_reserved<T>(&self, use_it: impl FnOnce(&mut Reserved) -> T) -> T {
        // The sets only grow, so a poisoned one is still a valid refusal list.
        use_it(&mut self.reserved.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn current(&self) -> bool {
        self.current_with(|| read_peer_pins(&self.path))
    }

    /// Read and compare under one guard: an addition replaces file and state
    /// while it holds the write guard, so no reader sees only one of them.
    fn current_with(&self, read: impl FnOnce() -> Result<String, String>) -> bool {
        #[cfg(all(unix, feature = "onion"))]
        if !crate::embedded_uia::gateway_mounted() {
            return false;
        }
        if self.stale.load(Ordering::Acquire) {
            return false;
        }
        let Ok(state) = self.state.read() else {
            return false;
        };
        let Some(expected) = state.expected else {
            // Only an explicit cfg(test) fixture can omit disk trust.
            return true;
        };
        let current =
            read().is_ok_and(|text| *blake3::hash(text.as_bytes()).as_bytes() == expected);
        if !current {
            self.stale.store(true, Ordering::Release);
        }
        current && !self.stale.load(Ordering::Acquire)
    }
}

/// Live additions. Everything the start checks for the whole file is checked
/// here for the one new pin, before anything is written.
#[cfg(all(target_os = "linux", feature = "onion"))]
impl PeerPolicyGate {
    /// Check one new pin without writing.
    ///
    /// # Errors
    /// `IDENTITY_TAKEN` is final. `RESTART_REQUIRED` means that this process
    /// can never add the pin, but the next start can.
    fn check_addition(&self, node: &NodeId, public_key: &[u8]) -> Result<(), String> {
        self.checked_addition(node, public_key).map(drop)
    }

    /// The key fingerprint and whether exactly this pin already exists.
    fn checked_addition(
        &self,
        node: &NodeId,
        public_key: &[u8],
    ) -> Result<([u8; 32], bool), String> {
        use crate::device_access::{IDENTITY_TAKEN, RESTART_REQUIRED};
        let key = node_key_fingerprint(public_key).ok_or(IDENTITY_TAKEN)?;
        let reserved = self.with_reserved(|reserved| {
            reserved.nodes.contains(node.as_str()) || reserved.keys.contains(&key)
        });
        if reserved {
            return Err(IDENTITY_TAKEN.into());
        }
        if self.live.is_none()
            || crate::embedded_uia::gateway_selected()
            || self.stale.load(Ordering::Acquire)
        {
            return Err(RESTART_REQUIRED.into());
        }
        let state = self.state.read().map_err(|_| RESTART_REQUIRED)?;
        if state.expected.is_none() {
            return Err(RESTART_REQUIRED.into());
        }
        let exists = match state.fingerprints.get(node.as_str()) {
            Some(pinned) if *pinned == key => true,
            Some(_) => return Err(IDENTITY_TAKEN.into()),
            None if state.fingerprints.values().any(|pinned| *pinned == key) => {
                return Err(IDENTITY_TAKEN.into());
            }
            None => false,
        };
        Ok((key, exists))
    }

    /// Add exactly one pin to file, gate and transport verifier. Existing
    /// connections keep their authority. A repeated call completes an
    /// interrupted one.
    ///
    /// The caller holds no policy guard. A foreign edit is never overwritten.
    ///
    /// # Errors
    /// As [`Self::check_addition`]. Any other text can be tried again.
    fn commit_addition(&self, node: &NodeId, public_key: &[u8]) -> Result<(), String> {
        use std::os::fd::AsFd as _;

        use crate::device_access::RESTART_REQUIRED;
        use dod_wake::policy::PolicyFile;
        use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome};

        const UNWRITTEN: &str = "the peer pins could not be written";
        let (key, exists) = self.checked_addition(node, public_key)?;
        let live = &self.live.as_ref().ok_or(RESTART_REQUIRED)?.0;
        let directory = self.path.parent().ok_or(UNWRITTEN)?;
        let registry = DeviceRegistry::new(directory);
        if exists {
            // Written before, but perhaps not durable or not live yet.
            let policy = registry.lock_policy_for_write().map_err(|_| UNWRITTEN)?;
            let state = self.state.read().map_err(|_| RESTART_REQUIRED)?;
            self.owned_text(&state)?;
            policy.sync_all().map_err(|_| UNWRITTEN)?;
            return if live.is_known(node) || live.pin_new(node.clone(), public_key.to_vec()) {
                Ok(())
            } else {
                Err(RESTART_REQUIRED.into())
            };
        }
        // Prepared before the exclusive lock, because readers of the policy
        // wait only shortly for it.
        let (old, next) = {
            let state = self.state.read().map_err(|_| RESTART_REQUIRED)?;
            let old = self.owned_text(&state)?;
            let next = extended_pins(&old, &state.fingerprints, node, public_key, key)?;
            (old, next)
        };
        let digest = *blake3::hash(next.text.as_bytes()).as_bytes();

        let policy = registry.lock_policy_for_write().map_err(|_| UNWRITTEN)?;
        let mut state = self.state.write().map_err(|_| RESTART_REQUIRED)?;
        if self.stale.load(Ordering::Acquire) || self.owned_text(&state)? != old {
            return Err(RESTART_REQUIRED.into());
        }
        let step = self.own.begin(&policy, PolicyFile::Peers);
        let written = harw_fsutil::write_atomic_at_with_outcome(
            policy.as_fd(),
            crate::session_listener::PEERS_FILE.as_ref(),
            next.text.as_bytes(),
            AtomicWriteOptions::private(),
        )
        // An error means that the file was not replaced.
        .map_err(|_| UNWRITTEN)?;
        if let Some(step) = step {
            step.finish(&policy, true);
        }
        let pinned = live.pin_new(node.clone(), public_key.to_vec());
        *state = PeerState {
            expected: Some(digest),
            fingerprints: next.fingerprints,
        };
        match written {
            _ if !pinned => Err(RESTART_REQUIRED.into()),
            AtomicWriteOutcome::Committed => Ok(()),
            // The new file is visible. The next attempt only syncs it.
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(UNWRITTEN.into()),
        }
    }

    /// The pin file as this gate knows it. Any other content is a foreign
    /// edit, which only a restart accepts.
    fn owned_text(&self, state: &PeerState) -> Result<String, String> {
        use crate::device_access::RESTART_REQUIRED;
        let directory = self.path.parent().ok_or(RESTART_REQUIRED)?;
        let text = read_private_peer_pins(directory).map_err(|_| RESTART_REQUIRED)?;
        if state.expected != Some(*blake3::hash(text.as_bytes()).as_bytes()) {
            self.stale.store(true, Ordering::Release);
            return Err(RESTART_REQUIRED.into());
        }
        Ok(text)
    }
}

/// A complete pin file with one more line.
#[cfg(all(target_os = "linux", feature = "onion"))]
struct ExtendedPins {
    text: String,
    fingerprints: BTreeMap<String, [u8; 32]>,
}

/// `old` with one new pin. Everything else stays byte for byte, and the result
/// must read back as exactly the old pins and the new one.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn extended_pins(
    old: &str,
    fingerprints: &BTreeMap<String, [u8; 32]>,
    node: &NodeId,
    public_key: &[u8],
    key: [u8; 32],
) -> Result<ExtendedPins, String> {
    let refused = || "the new peer pin cannot be stored".to_owned();
    let mut text = old.to_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(node.as_str());
    text.push('|');
    text.push_str(&data_encoding::HEXLOWER.encode(public_key));
    text.push('\n');
    if text.len() > POLICY_MAX_BYTES {
        return Err(refused());
    }
    let text = validate_peer_pin_text(text).map_err(|_| refused())?;
    let mut expected = fingerprints.clone();
    expected.insert(node.as_str().to_owned(), key);
    if crate::session_listener::peer_key_fingerprints(&text) != expected {
        return Err(refused());
    }
    Ok(ExtendedPins {
        text,
        fingerprints: expected,
    })
}

struct PolicyIdentityMapper {
    mapper: RegistryIdentityMapper,
    pins: Arc<PeerPolicyGate>,
    // The optional pinned Hub handshakes only for its fixed proof route;
    // a later registry edit must not make it a normal device connection.
    proof_only_hub: Option<NodeId>,
}

impl IdentityMapper for PolicyIdentityMapper {
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    fn terminal_identity_current(&self, identity: &harw_session_host::ClientIdentity) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        let Some(key) = identity.authenticated_key_fingerprint else {
            return false;
        };
        self.proof_only_hub.as_ref() != Some(node)
            && self.pins.current()
            && self.pins.fingerprint(node.as_str()) == Some(key)
            && self.mapper.enrolled_terminal_identity(identity)
    }

    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    fn operator_command_identity_current(
        &self,
        identity: &harw_session_host::ClientIdentity,
    ) -> bool {
        self.personal_uia_submit_identity_current(identity)
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn client_domain_identity_current(&self, identity: &harw_session_host::ClientIdentity) -> bool {
        self.personal_uia_submit_identity_current(identity)
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn personal_uia_submit_identity_current(
        &self,
        identity: &harw_session_host::ClientIdentity,
    ) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        let Some(key) = identity.authenticated_key_fingerprint else {
            return false;
        };
        self.proof_only_hub.as_ref() != Some(node)
            && self.pins.current()
            && self.pins.fingerprint(node.as_str()) == Some(key)
            && self.mapper.enrolled_human_identity(identity)
    }

    fn files_current(&self, identity: &harw_session_host::ClientIdentity) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        let Some(key) = identity.authenticated_key_fingerprint else {
            return false;
        };
        self.proof_only_hub.as_ref() != Some(node)
            && self.pins.current()
            && self.pins.fingerprint(node.as_str()) == Some(key)
            && self.mapper.enrolled_for_files(identity)
    }

    fn files_owner_current(&self, identity: &harw_session_host::ClientIdentity) -> bool {
        self.files_current(identity) && self.mapper.enrolled_owner_for_files(identity)
    }

    fn dod_owner_current(&self, identity: &harw_session_host::ClientIdentity) -> bool {
        // Identity/pin revalidation only; the independently installed DoD grant
        // is checked in the host, never inherited from Cloud Files.
        self.files_owner_current(identity)
    }

    #[cfg(target_os = "linux")]
    fn with_human_policy(
        &self,
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        let _policy = self.mapper.try_lock_human_policy()?;
        write()
    }

    fn map(
        &self,
        peer: &harw_node_transport::AuthenticatedPeer,
        connection: harw_session_host::ConnectionId,
    ) -> harw_node_listener::MapFuture<'_> {
        if self.proof_only_hub.as_ref() == Some(&peer.node_id) || !self.pins.current() {
            return Box::pin(async { Err(harw_node_listener::ListenerError::UnknownPeer) });
        }
        let fingerprint = self.pins.fingerprint(peer.node_id.as_str());
        if self.pins.bound() && fingerprint.is_none() {
            return Box::pin(async { Err(harw_node_listener::ListenerError::UnknownPeer) });
        }
        let mapped = self.mapper.map(peer, connection);
        Box::pin(async move {
            let mut identity = mapped.await?;
            if !self.pins.current() {
                return Err(harw_node_listener::ListenerError::UnknownPeer);
            }
            identity.authenticated_key_fingerprint = fingerprint;
            Ok(identity)
        })
    }
}

/// The live publication of a managed address, or nothing.
#[cfg(all(
    target_os = "linux",
    any(feature = "eop-client-gateway", feature = "eop-dual-plane")
))]
pub(crate) type EmbeddedSource =
    Arc<dyn Fn() -> Option<harw_onion::OnionPublication> + Send + Sync>;

/// One publisher for the embedded gateway. `managed` carries the deployed
/// genesis and the source that follows signed address changes.
#[cfg(all(
    target_os = "linux",
    any(feature = "eop-client-gateway", feature = "eop-dual-plane")
))]
pub(crate) struct EmbeddedPublication {
    pub(crate) status: crate::session_listener::OnionPublicationStatus,
    pub(crate) managed: Option<(harw_protocol::onion_rollover::RouteVersion, EmbeddedSource)>,
}

/// A running remote ingress.
pub struct RemoteIngress {
    pub(crate) host: SessionHost,
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    pub(crate) child_info_core: Option<Arc<harw_session_driver::HarwCoreRuntime>>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
    watcher: JoinHandle<()>,
    addr: Option<SocketAddr>,
    intake: harw_node_listener::StreamIntake,
    guards: Vec<Box<dyn std::any::Any + Send + Sync>>,
    #[cfg(feature = "onion")]
    onion: Vec<harw_onion::OnionSupervisor>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    rollover: Option<crate::onion_rollover::RunningRollover>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    profile_watch: Option<personal_uia::RunningWatch>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    personal_events: Option<personal_uia::EventDrivers>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    wake_driver: Option<JoinHandle<()>>,
    // Local owner lifetime only. Never place the issuer in the RPC service.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    paired_worker: Option<app_adapter::mount::gateway::Gateway>,
    /// Applies recorded device decisions.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    device_worker: Option<JoinHandle<()>>,
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    fleet: Option<crate::fleet_cmd::MountedFleetWorker>,
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    pending_owner_reporter: Option<owner_placement::ConfiguredOwnerReporter>,
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    owner_reporter: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RemoteIngress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteIngress")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl RemoteIngress {
    /// The bound address.
    #[must_use]
    pub fn addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    /// A cloneable handle that feeds already-established byte streams
    /// (for example from an onion service) into the same node listener.
    #[must_use]
    pub(crate) fn intake(&self) -> harw_node_listener::StreamIntake {
        self.intake.clone()
    }

    /// Retain the registration, publisher pair or publication fence for this ingress.
    pub(crate) fn attach(&mut self, guard: Box<dyn std::any::Any + Send + Sync>) {
        self.guards.push(guard);
    }

    #[cfg(feature = "onion")]
    pub(crate) fn attach_onion(&mut self, publisher: harw_onion::OnionSupervisor) {
        self.onion.push(publisher);
    }

    /// Return the real publishers only for one fixed or managed Client, or for
    /// exactly one Client and Internal pair. Everything else is refused.
    #[cfg(all(
        target_os = "linux",
        any(feature = "eop-client-gateway", feature = "eop-dual-plane")
    ))]
    pub(crate) fn embedded_publications(
        &self,
    ) -> Option<(EmbeddedPublication, Option<EmbeddedPublication>)> {
        if self.addr.is_some()
            || *self.shutdown.borrow()
            || self.task.is_finished()
            || self.host.is_draining()
        {
            return None;
        }
        let fixed = |status| EmbeddedPublication {
            status,
            managed: None,
        };
        let mut pairs = self.guards.iter().filter_map(|guard| {
            #[cfg(feature = "onion-internal-probe")]
            if let Some(pair) = guard.downcast_ref::<crate::session_listener::ManagedProbePair>() {
                return Some(pair.embedded_publications());
            }
            guard
                .downcast_ref::<harw_onion::IsolatedOnionPair>()
                .map(|pair| {
                    let (client, internal) = pair.initial_statuses();
                    (fixed(client), fixed(internal))
                })
        });
        match (
            self.onion.as_slice(),
            &self.rollover,
            pairs.next(),
            pairs.next(),
        ) {
            ([client], None, None, None) => Some((fixed(client.status()), None)),
            ([], Some(rollover), None, None) => Some((rollover.embedded_publication(), None)),
            ([], None, Some((client, internal)), None) => Some((client, Some(internal))),
            _ => None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn attach_rollover(&mut self, controller: crate::onion_rollover::RunningRollover) {
        self.rollover = Some(controller);
    }

    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    pub(crate) async fn attach_fleet_worker(
        &mut self,
        home: &Path,
        remote_dir: &Path,
        config: &Path,
        identity: &harw_node_transport::NodeIdentity,
        startup: crate::session_listener::InitialOnionDispatch,
    ) -> Result<(), String> {
        use harw_onion::{OnionPlane, OnionPublisherStatus};

        let binding = self.rollover.as_ref().map(|rollover| {
            let (logical, current) = rollover.fleet_binding();
            (logical, current, true)
        });
        #[cfg(feature = "onion-internal-probe")]
        let binding = binding.or_else(|| {
            self.guards.iter().find_map(|guard| {
                guard
                    .downcast_ref::<crate::session_listener::ManagedProbePair>()?
                    .fleet_binding()
            })
        });
        if let Some((logical, current, managed)) = binding {
            let owner = self.task.abort_handle();
            let shutdown = self.shutdown.subscribe();
            let live = Arc::new(move || !*shutdown.borrow() && !owner.is_finished() && current());
            self.fleet = Some(
                crate::fleet_cmd::mount_hosted_worker(
                    home,
                    remote_dir,
                    config,
                    identity,
                    logical,
                    live,
                    self.host.clone(),
                    &self.intake,
                    managed,
                    startup,
                )
                .await?,
            );
            return Ok(());
        }
        for publisher in self.onion.iter().rev() {
            let Some(publication) = publisher.wait_published(Duration::from_secs(8)).await else {
                continue;
            };
            if publication.plane() != OnionPlane::Client {
                continue;
            }
            let locator = publication.locator().clone();
            let status = publisher.status();
            let expected = locator.clone();
            let owner = self.task.abort_handle();
            let shutdown = self.shutdown.subscribe();
            let live = Arc::new(move || {
                !*shutdown.borrow()
                    && !owner.is_finished()
                    && matches!(&*status.borrow(), OnionPublisherStatus::Published(current)
                    if current.plane() == OnionPlane::Client && current.is_live() && current.locator() == &expected)
            });
            self.fleet = Some(
                crate::fleet_cmd::mount_hosted_worker(
                    home,
                    remote_dir,
                    config,
                    identity,
                    locator,
                    live,
                    self.host.clone(),
                    &self.intake,
                    false,
                    startup,
                )
                .await?,
            );
            return Ok(());
        }
        Err(
            "a hosted-turn fleet worker requires the gateway's live client Onion publication"
                .into(),
        )
    }

    /// Each selected publisher has completed its own startup. Recheck all
    /// of them under their status guards before opening the shared gate.
    #[cfg(all(unix, feature = "onion"))]
    pub(crate) fn release_additional_publishers(
        &self,
        release: watch::Sender<bool>,
    ) -> Result<(), String> {
        use crate::session_listener::{OnionPublicationStatus, release_onion_group};

        let invalid = "incomplete Onion publication group";
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        let fleet = self
            .fleet
            .as_ref()
            .map(crate::fleet_cmd::MountedFleetWorker::initial_status);
        #[cfg(not(all(target_os = "linux", feature = "onion-fleet")))]
        let fleet: Option<OnionPublicationStatus> = None;
        #[cfg(feature = "onion-agent-tools")]
        let workspace = self.guards.iter().find_map(|guard| {
            guard
                .downcast_ref::<agent_tools::AgentToolsPublication>()?
                .initial_status()
        });
        #[cfg(not(feature = "onion-agent-tools"))]
        let workspace: Option<OnionPublicationStatus> = None;
        let peer = match (fleet, workspace) {
            (Some(control), None) | (None, Some(control)) => control,
            _ => return Err(invalid.into()),
        };
        let single = match self.onion.as_slice() {
            [client] => Some((client.status(), None::<OnionPublicationStatus>)),
            [] => None,
            _ => return Err(invalid.into()),
        };
        #[cfg(target_os = "linux")]
        let single = single.or_else(|| {
            self.rollover
                .as_ref()
                .map(|rollover| (rollover.initial_status(), None))
        });
        #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
        let single = single.or_else(|| {
            self.guards.iter().find_map(|guard| {
                let (client, internal) = guard
                    .downcast_ref::<crate::session_listener::ManagedProbePair>()?
                    .initial_statuses();
                Some((client, Some(internal)))
            })
        });
        let (client, probe) = single.ok_or(invalid)?;
        if *self.shutdown.borrow() || self.task.is_finished() {
            return Err(invalid.into());
        }
        let client = client.borrow();
        let peer = peer.borrow();
        let probe = probe.as_ref().map(watch::Receiver::borrow);
        release_onion_group(&release, &client, &peer, probe.as_deref())
    }

    /// Start reporting only after the configured owner inlet is installed.
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    pub(crate) fn start_owner_reporter(&mut self) {
        if let Some(reporter) = self.pending_owner_reporter.take() {
            self.owner_reporter = Some(tokio::spawn(
                reporter.run(self.task.abort_handle(), self.shutdown.subscribe()),
            ));
        }
    }

    /// A gateway stop retires the entire host. Closing a listener alone
    /// can leave other listeners and reconnectable turns on the same host.
    pub(crate) async fn shutdown_gateway(self) {
        if !self.host.is_draining() {
            // Match the Unix daemon's client retry hint when no shared
            // socket has already drained this host.
            self.host.drain(1_000);
        }
        self.shutdown().await;
    }

    /// Stops accepting, closes live connections and waits for the listener
    /// and any in-flight profile reconciliation.
    pub async fn shutdown(self) {
        let Self {
            shutdown,
            task,
            watcher,
            addr,
            guards,
            #[cfg(feature = "onion")]
            onion,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            rollover,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            profile_watch,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            personal_events,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            wake_driver,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            device_worker,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            paired_worker,
            #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
            fleet,
            #[cfg(all(unix, feature = "direct-owner-placement"))]
            owner_reporter,
            ..
        } = self;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        drop(paired_worker);
        let _ = shutdown.send(true);
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(driver) = wake_driver {
            let _ = driver.await;
        }
        // A started device change is finished first.
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(worker) = device_worker {
            let _ = worker.await;
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(drivers) = personal_events {
            drivers.join().await;
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(watch) = profile_watch {
            watch.stop_and_join().await;
        }
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        if let Some(worker) = fleet {
            worker.shutdown().await;
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(rollover) = rollover {
            rollover.stop_and_join().await;
        }
        #[cfg(feature = "onion")]
        for service in onion {
            service.stop_and_join().await;
        }
        // Release legacy identity fences after their publishers are stopped.
        for guard in guards {
            #[cfg(all(unix, feature = "onion-agent-tools"))]
            let guard = match guard.downcast::<agent_tools::AgentToolsPublication>() {
                Ok(publisher) => {
                    (*publisher).stop_and_join().await;
                    continue;
                }
                Err(guard) => guard,
            };
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let guard = match guard.downcast::<crate::onion_rollover::RunningRollover>() {
                Ok(controller) => {
                    (*controller).stop_and_join().await;
                    continue;
                }
                Err(guard) => guard,
            };
            #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
            let guard = match guard.downcast::<crate::session_listener::ManagedProbePair>() {
                Ok(pair) => {
                    (*pair).stop_and_join().await;
                    continue;
                }
                Err(guard) => guard,
            };
            #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
            let guard = match guard.downcast::<harw_onion::IsolatedOnionPair>() {
                Ok(pair) => {
                    (*pair).shutdown().await;
                    continue;
                }
                Err(guard) => guard,
            };
            drop(guard);
        }
        #[cfg(all(unix, feature = "direct-owner-placement"))]
        if let Some(reporter) = owner_reporter {
            let _ = reporter.await;
        }
        if let Err(error) = watcher.await {
            tracing::error!(%error, "remote revocation watcher failed");
        }
        if let Err(error) = task.await {
            tracing::error!(%error, "remote session ingress task failed");
        } else {
            tracing::info!(?addr, "remote session ingress stopped");
        }
    }
}

/// [`start_remote_ingress`] on a TCP listener, as the tests use it. The gateway
/// calls [`start_remote_ingress`] itself.
///
/// # Errors
/// See [`start_remote_ingress`].
#[cfg(test)]
pub async fn start_remote(
    config: &RemoteServeConfig,
    model: Arc<dyn ModelProvider>,
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
    listener: TcpListener,
) -> Result<RemoteIngress, String> {
    start_remote_ingress(config, model, local, verifier, Some(listener)).await
}

/// Compose and start the remote ingress with the production driver over
/// `model`: TCP+accepted ingress, or a logical accepted-only listener.
///
/// # Errors
/// A readable message when a directory, an adapter, the driver, the host or
/// the transport cannot be set up.
pub(crate) async fn start_remote_ingress(
    config: &RemoteServeConfig,
    model: Arc<dyn ModelProvider>,
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
    listener: Option<TcpListener>,
) -> Result<RemoteIngress, String> {
    if config.private_writer_readiness
        && (!config.private_writer_creation_receipts || !config.private_remote_writer)
    {
        return Err(
            "private writer readiness requires the isolated writer and its creation receipts"
                .into(),
        );
    }
    if config.private_writer_creation_receipts && !config.private_remote_writer {
        return Err(
            "private writer creation receipts require the isolated private remote writer".into(),
        );
    }
    if config.private_remote_writer {
        if !matches!(config.share.mode, ShareMode::Off)
            || config.direct_owner_placement
            || config.direct_owner_status_instance.is_some()
            || config.cloud_keys.library.is_some()
            || config.cloud_keys.assistant.is_some()
            || config.provider_link_device.is_some()
        {
            return Err("private remote writer cannot share or expose placement, cloud custody, or provider linking".into());
        }
        #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
        writer_namespace::acquire(&config.remote_dir()).map_err(|error| error.to_string())?;
        #[cfg(not(all(target_os = "linux", feature = "direct-owner-placement")))]
        return Err("private remote writer unavailable in this build".into());
    }
    let share = open_share(config)?;
    let sessions_root = transcript_root(config, share.as_ref())?;
    let factory = GatewayCoreFactory::new(
        Arc::clone(&model),
        &sessions_root,
        config.home.clone(),
        config.cwd.clone(),
        0,
    )
    .with_tier(config.tier)
    .with_actor(config.actor());
    let factory = match &share {
        // The TUI's thread and store, and the session's own project folder.
        Some(shared) => factory
            .with_thread_mapper(
                crate::session_serve::cli_session_thread,
                &shared.sessions_root,
            )
            .with_session_cwd(workdir_resolver(shared.index.clone())),
        None => factory,
    };
    // Child jobs go to the ledger that the overview reads. The private writer
    // has no approved directory for them, so delegation stays refused there.
    let factory = if config.private_remote_writer {
        factory
    } else {
        let profile_dir =
            harw_home::profile_dir(&config.home, &harw_home::active_profile_name(&config.home))
                .map_err(|error| format!("remote session jobs: profile directory: {error}"))?;
        factory.with_agent_job_store(Arc::new(harw_session_store::JobStore::new(&profile_dir)))
    };
    // A chat names itself. The private writer never gets this extra request.
    let factory = if config.private_remote_writer {
        factory
    } else {
        factory.with_title_records(config.remote_dir().join("host"))
    };
    let driver_config = CoreDriverConfig::new(sessions_root);
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let (driver, child_info_core) = {
        let core = Arc::new(harw_session_driver::HarwCoreRuntime::new(
            Arc::new(factory),
            &driver_config.sessions_root,
        ));
        let driver = CoreTurnDriver::with_runtime(driver_config, core.clone());
        (driver, core)
    };
    #[cfg(not(all(target_os = "linux", feature = "onion-internal-probe")))]
    let driver = CoreTurnDriver::with_factory(driver_config, Arc::new(factory));
    let driver = driver
        .and_then(|driver| driver.with_media_root(&config.home.join("media")))
        .map_err(|error| format!("remote session driver: {error}"))?;
    start_remote_composed(
        config,
        share,
        Arc::new(driver),
        Some(model),
        local,
        verifier,
        listener,
    )
    .await
    .map(|ingress| {
        #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
        let ingress = RemoteIngress {
            child_info_core: Some(child_info_core),
            ..ingress
        };
        ingress
    })
}

struct GatewayAssistantModel(Arc<dyn ModelProvider>, Vec<String>);

/// The gateway operator explicitly admits model routes to this isolated room.
/// A device cannot select arbitrary configured credentials or provider URLs.
fn cloud_assistant_model_allowlist() -> Vec<String> {
    let Ok(raw) = std::env::var("HARW_CLOUD_ASSISTANT_MODELS") else {
        return Vec::new();
    };
    if raw.len() > 32 * 1024 {
        return Vec::new();
    }
    let mut routes: Vec<_> = raw
        .split(',')
        .map(str::trim)
        .filter(|route| harw_protocol::session_wire::valid_cloud_assistant_model_route(route))
        .map(str::to_owned)
        .collect();
    routes.sort_unstable();
    routes.dedup();
    routes.truncate(128);
    routes
}

impl harw_session_host::cloud_assistant::CloudAssistantModel for GatewayAssistantModel {
    fn answer<'a>(
        &'a self,
        turns: &'a [harw_protocol::session_wire::CloudAssistantTurn],
        text: &'a str,
    ) -> harw_session_host::driver::DriverFuture<'a, String> {
        self.answer_selected(turns, text, None)
    }

    fn model_choices(&self) -> Vec<String> {
        self.1.clone()
    }

    fn answer_selected<'a>(
        &'a self,
        turns: &'a [harw_protocol::session_wire::CloudAssistantTurn],
        text: &'a str,
        selected: Option<&'a str>,
    ) -> harw_session_host::driver::DriverFuture<'a, String> {
        use harw_core::{
            ConversationHistory,
            model::{ModelRequest, StopReason},
        };
        use harw_session_host::HostError;

        let mut history = ConversationHistory::new();
        // The scoped store already budgeted the union of selected and recent
        // pairs. Trimming again here would drop an explicitly recalled pair.
        for turn in turns {
            history.push_user_text(&turn.text);
            history.push_assistant_text(&turn.answer, None);
        }
        history.push_user_text(text);
        let request = ModelRequest::new(
            harw_extension_api::LoadedInstructions {
                system_prompt: "You are the Harw Cloud Assistant, not a coding agent. Reply in the user's language. You have no tools, file access, local device state or ability to act outside this conversation. Never claim to have performed an external action.".into(),
                fragments: Vec::new(),
            },
            Vec::new(),
            history,
            Vec::new(),
        ).with_max_output_tokens(Some(1024));
        Box::pin(async move {
            let mut request = request;
            if let Some(selected) = selected {
                if !self.1.iter().any(|route| route == selected) {
                    return Err(HostError::Denied(
                        "Selected Assistant model unavailable".into(),
                    ));
                }
                let (provider, model) = selected
                    .split_once('/')
                    .ok_or_else(|| HostError::Denied("Invalid Assistant model".into()))?;
                if self.0.pinned_provider_id().is_some_and(|id| id != provider)
                    || self.0.pinned_model_id().is_some_and(|id| id != model)
                {
                    return Err(HostError::Denied(
                        "Gateway model is pinned to a different route".into(),
                    ));
                }
                request = request
                    .with_provider_id(Some(harw_types::ProviderId::from(provider)))
                    .with_model_id(Some(harw_types::ModelId::from(model)));
            }
            let response =
                self.0.respond(request).await.map_err(|_| {
                    HostError::Driver("Cloud Assistant model request failed".into())
                })?;
            if !response.tool_calls.is_empty() {
                return Err(HostError::Driver(
                    "Cloud Assistant does not execute tools".into(),
                ));
            }
            let stopped = match response.stop {
                StopReason::EndTurn | StopReason::StopSequence => None,
                StopReason::ContentFilter | StopReason::Refusal { .. } => {
                    Some("Cloud Assistant reply stopped by provider policy")
                }
                StopReason::MaxTokens => {
                    Some("Cloud Assistant reply reached the provider output limit")
                }
                StopReason::ContextWindowExceeded => {
                    Some("Cloud Assistant model context limit exceeded")
                }
                StopReason::StreamInterrupted => {
                    Some("Cloud Assistant provider stream interrupted")
                }
                _ => Some("Cloud Assistant model did not finish the reply"),
            };
            if let Some(reason) = stopped {
                return Err(HostError::Driver(reason.into()));
            }
            response
                .message
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| HostError::Driver("Cloud Assistant model returned no text".into()))
        })
    }
}

/// Like [`start_remote`] around an injected `driver` (tests use a fake one).
///
/// # Errors
/// See [`start_remote`].
#[cfg(test)]
pub async fn start_remote_with_driver(
    config: &RemoteServeConfig,
    driver: Arc<dyn TurnDriver>,
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
    listener: TcpListener,
) -> Result<RemoteIngress, String> {
    if config.private_remote_writer
        || config.private_writer_creation_receipts
        || config.private_writer_readiness
    {
        return Err("private remote writer requires the production factory".into());
    }
    let share = open_share(config)?;
    start_remote_composed(config, share, driver, None, local, verifier, Some(listener)).await
}

/// Transcript and approval root: the profile store when sharing, otherwise
/// the remote ingress's private `<remote>/sessions` (created owner-only).
fn transcript_root(
    config: &RemoteServeConfig,
    share: Option<&SharedProfile>,
) -> Result<PathBuf, String> {
    if config.private_remote_writer {
        return private_writer_paths(config).map(|(_, sessions)| sessions);
    }
    match share {
        Some(shared) => Ok(shared.sessions_root.clone()),
        None => {
            let root = config.remote_dir().join(SESSIONS_DIR_NAME);
            private_dir(&root)?;
            Ok(root)
        }
    }
}

fn private_writer_paths(config: &RemoteServeConfig) -> Result<(PathBuf, PathBuf), String> {
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    {
        writer_namespace::active_paths(&config.remote_dir()).map_err(|error| error.to_string())
    }
    #[cfg(not(all(target_os = "linux", feature = "direct-owner-placement")))]
    {
        let _ = config;
        Err("private remote writer unavailable in this build".into())
    }
}

/// Memory and chats of projects with their own memory lie in the Harwness
/// home. The publisher keeps that whole home private because it finds it from
/// the place of its own store, `<home>/profiles/<profile>/session-host/remote/..`.
/// Anywhere else the version that searches and changes files is not offered.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn cloud_files_hide_home(config: &RemoteServeConfig) -> bool {
    let state = config.state_dir.as_path();
    state.file_name() == Some(std::ffi::OsStr::new(crate::session_serve::STATE_DIR_NAME))
        && state.parent().and_then(Path::parent) == Some(config.home.join("profiles").as_path())
}

/// Install each optional capability only after custody and profile scope are
/// validated. A bad key cannot turn a healthy gateway into an outage or cause
/// a fallback to plaintext, another service's key, or the local host.
fn mount_cloud_services(
    config: &RemoteServeConfig,
    host: &SessionHost,
    assistant_model: Option<Arc<dyn ModelProvider>>,
) {
    let CloudServiceKeys { library, assistant } = &config.cloud_keys;
    if library.is_none() && assistant.is_none() {
        return;
    }
    if library
        .as_ref()
        .is_some_and(|path| Some(path) == assistant.as_ref())
    {
        tracing::warn!(
            "Cloud Library and Assistant unavailable: configure distinct credential files"
        );
        return;
    }

    // The listener's state directory was selected by the gateway launcher.
    // If the active-profile selector moved since then, never combine the
    // old state directory with another profile's encryption context.
    let profile = harw_home::active_profile_name(&config.home);
    let valid_profile = harw_home::profile_dir(&config.home, &profile)
        .ok()
        .filter(|dir| dir.join(crate::session_serve::STATE_DIR_NAME) == config.state_dir);
    let Some(profile_dir) = valid_profile else {
        tracing::warn!(
            "Cloud Library and Assistant unavailable: active profile does not match listener state"
        );
        return;
    };

    if let Some(path) = library {
        if host.install_cloud_library(&profile_dir, path).is_ok() {
            tracing::info!("Cloud Library available to eligible enrolled remote devices");
        } else {
            tracing::warn!("Cloud Library unavailable: cannot open private store and credential");
        }
    }
    if let Some(path) = assistant {
        let Some(model) = assistant_model else {
            tracing::warn!("Cloud Assistant unavailable: no gateway model is configured");
            return;
        };
        let root = config.remote_dir().join("cloud-assistant-v1");
        let backend = private_dir(&root).ok().and_then(|()| {
            harw_session_host::cloud_assistant::CloudAssistant::open(
                root,
                path,
                profile,
                Arc::new(GatewayAssistantModel(
                    model,
                    cloud_assistant_model_allowlist(),
                )),
            )
            .ok()
        });
        if backend.is_some_and(|backend| host.install_cloud_assistant(Arc::new(backend)).is_ok()) {
            tracing::info!("Cloud Assistant available to eligible enrolled remote devices");
        } else {
            tracing::warn!("Cloud Assistant unavailable: cannot open private store and credential");
        }
    }
}

async fn start_remote_composed(
    config: &RemoteServeConfig,
    share: Option<SharedProfile>,
    driver: Arc<dyn TurnDriver>,
    assistant_model: Option<Arc<dyn ModelProvider>>,
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
    listener: Option<TcpListener>,
) -> Result<RemoteIngress, String> {
    let remote_dir = config.remote_dir();
    if config.direct_owner_placement
        && (config.direct_owner_status_instance.is_none()
            || !cfg!(all(unix, feature = "direct-owner-placement")))
    {
        return Err("fenced direct status requires an explicit owner instance and the direct-owner-placement feature".into());
    }
    let addr = listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()
        .map_err(|error| format!("remote listener address: {error}"))?;
    let pins = Arc::new(PeerPolicyGate::open(config)?);
    pins.reserve(
        local.node_id(),
        node_key_fingerprint(&local.identity.public_key),
    );
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    let placement_authority = config
        .direct_owner_status_instance
        .as_ref()
        .filter(|_| config.direct_owner_placement)
        .map(|instance| {
            owner_placement::ConfiguredPlacementAuthority::open(
                &remote_dir,
                local.clone(),
                Arc::clone(&pins),
                &instance.0,
                addr,
                config.owner_onion_ingress,
                #[cfg(all(target_os = "linux", feature = "onion"))]
                config.owner_observer_client_authority,
            )
        })
        .transpose()?;
    let (host_dir, sessions_root) = if config.private_remote_writer {
        if share.is_some() {
            return Err("private remote writer cannot share the profile store".into());
        }
        private_writer_paths(config)?
    } else {
        let sessions_root = transcript_root(config, share.as_ref())?;
        let host_dir = remote_dir.join("host");
        private_dir(&host_dir)?;
        (host_dir, sessions_root)
    };
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    let creation_authority = config
        .private_writer_creation_receipts
        .then(|| writer_creation::open(&remote_dir, &local))
        .transpose()?;
    let manage = share.is_some();
    let tool_host = ToolHost::disabled();
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    let tool_host = match &config.agent_tools {
        Some(agent) => agent.tool_host(&host_dir, &config.cwd)?,
        None => tool_host,
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let tool_host = match &config.mounted_agent_tools {
        Some(leases) => leases.tool_host()?,
        None => tool_host,
    };
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    if let Some((authority, _)) = &placement_authority {
        authority.check_before_host_open(&host_dir)?;
    }
    if let Some(shared) = &share {
        // Before a client can reach a project whose change was interrupted.
        let index = Arc::clone(&shared.index);
        if tokio::task::spawn_blocking(move || index.resume_project_memory())
            .await
            .is_err()
        {
            tracing::warn!("profile index: interrupted project changes were not resumed");
        }
    }
    // Before the host is opened, which ends every earlier one. Without the
    // lease only the conversation on this server itself stays closed.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let local_lease = if config.private_remote_writer {
        None
    } else {
        crate::personal_uia_local_access::claim_gateway(&remote_dir).await
    };
    let project_jobs = share.as_ref().map(|shared| Arc::clone(&shared.index));
    let host = SessionHost::open_with_journals(
        HostConfig::new(host_dir),
        driver,
        &sessions_root,
        tool_host,
        share.map(|shared| ProfileShare {
            settings: shared.settings,
            index: shared.index,
        }),
    );
    let host = Arc::new(host.map_err(|error| format!("remote host: {error}"))?);
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    if let Some((authority, namespace)) = creation_authority {
        let remote = remote_dir.clone();
        let guarded = Arc::new(move || {
            writer_namespace::active_namespace_id(&remote).ok() == Some(namespace)
        });
        host.install_owner_creation_authority(authority, guarded)
            .map_err(|error| format!("private writer creation authority: {error}"))?;
    }
    if std::env::var_os("HARW_DOD_ADVISORY_MODEL").is_some()
        && !cfg!(all(target_os = "linux", feature = "onion"))
    {
        return Err("DoD advisory model needs the Linux Onion dispatcher build".into());
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        if std::env::var_os("HARW_DOD_ADVISORY_MODEL").is_some() && config.dod_watch.is_none() {
            return Err("The exact configured DoD advisory owner is unavailable".into());
        }
        let files = remote_dir.join("cloud-files-v1");
        if files.try_exists().unwrap_or(false) {
            let install = if std::env::var("HARW_CLOUD_FILES_OWNER_ROOT").as_deref() == Ok("1") {
                host.install_owner_root_files(&files, local.node_id().as_str())
            } else {
                host.install_cloud_files(&files, local.node_id().as_str())
            };
            match install {
                Err(_) => {
                    tracing::warn!("Cloud Files unavailable: could not open configured publisher");
                }
                Ok(()) if !cloud_files_hide_home(config) => {
                    tracing::warn!(
                        "Cloud Files offer reading only: the store is outside this Harwness home"
                    );
                }
                Ok(()) => {
                    let key = node_key_fingerprint(&local.identity.public_key);
                    let started = key.is_some_and(|key| {
                        host.start_sealed_files(&files, local.node_id().clone(), key)
                            .is_ok()
                    });
                    if !started {
                        tracing::warn!(
                            "Cloud Files offer reading only: file keys or store are not available"
                        );
                    }
                    if let (true, Some(fingerprint), Some(publisher)) =
                        (started, key, host.files_publisher())
                    {
                        crate::host_files::install_own_machine(
                            &config.home,
                            crate::host_files::OwnMachine {
                                node: local.node_id().clone(),
                                fingerprint,
                                name: local.node_id().as_str().to_owned(),
                                publisher: Arc::downgrade(&publisher),
                                state_dir: files.clone(),
                                owner_root: std::env::var("HARW_CLOUD_FILES_OWNER_ROOT").as_deref()
                                    == Ok("1"),
                            },
                        );
                    }
                }
            }
        }
    }
    #[cfg(all(unix, feature = "onion-files-client"))]
    crate::host_files::resume_at_start(&config.home);
    // Both services remain exclusive to this authenticated node ingress.
    mount_cloud_services(config, &host, assistant_model);
    // Management ops only with a shared profile (contract K-W3c WR-7).
    if manage {
        let ops = crate::session_ops::HostedOps::open(config.home.clone())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let ops = uia_model_owner::configure(ops, config, &pins, &host);
        host.install_ops(Arc::new(ops))
            .map_err(|error| format!("remote ops: {error}"))?;
        // Global jobs and agents views over the profile's durable job store and
        // agent library (feature `overview`); tenants are checked by the host.
        let profile = harw_home::active_profile_name(&config.home);
        let profile_dir = harw_home::profile_dir(&config.home, &profile)
            .map_err(|error| format!("remote overview: profile directory: {error}"))?;
        let layers = vec![config.home.clone(), profile_dir.clone()];
        let library: harw_session_host::overview::AgentLibrary =
            Arc::new(move || harw_local_host::agent_library(&layers));
        let mut overview = harw_session_host::overview::Overview::new(
            Some(Arc::new(harw_session_store::JobStore::new(&profile_dir))),
            Some(library),
        );
        if let Some(index) = project_jobs {
            overview = overview.with_project_jobs(index);
        }
        host.install_overview(Arc::new(overview))
            .map_err(|error| format!("remote overview: {error}"))?;
    }
    // The private writer runs only what its owner placed there.
    if !config.private_remote_writer {
        host.resume_handoffs();
    }
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    let readiness = config
        .private_writer_readiness
        .then(|| writer_readiness_lane::prepare(host.as_ref().clone(), &remote_dir, &local))
        .transpose()?;
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    let proof_hub = placement_authority
        .as_ref()
        .map(|(authority, _)| authority.hub_node().clone());
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    let proof_hub = proof_hub.or_else(|| readiness.as_ref().map(|lane| lane.hub().clone()));
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    if let Some(hub) = &proof_hub {
        pins.reserve(hub, None);
    }
    // Validate bounded owner policy before accepting authenticated connections.
    let devices = DeviceRegistry::new(&remote_dir)
        .scan_bounded(POLICY_MAX_BYTES)
        .map_err(|error| format!("remote device policy: {error}"))?;
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    let agent_owner = config
        .agent_tools
        .as_ref()
        .map(|agent| (agent, local.clone()));
    let authenticated_local_node = local.node_id().clone();
    let server = NodeTransportServer::new(local, verifier, ServerOptions::default())
        .map_err(|error| format!("node transport: {error}"))?;
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    if let Some(lane) = &readiness
        && (!devices.rejected.is_empty() || devices.known().any(|row| &row.node_id == lane.hub()))
    {
        return Err("the proof-only Hub must not appear in the session device registry".into());
    }
    let keys = pins.fingerprints();
    if config.direct_owner_status_instance.is_some()
        && (!pins.bound()
            || !pins.current()
            || !devices.rejected.is_empty()
            || !devices.records.iter().any(|row| {
                !row.revoked
                    && keys
                        .get(row.node_id.as_str())
                        .is_some_and(|fingerprint| *fingerprint != [0; 32])
            }))
    {
        return Err(
            "direct owner status requires verified peer pins and an active enrolled device".into(),
        );
    }
    // Current membership is host-internal metadata, not a new admission path.
    // Bind the authority to the exact mounted ingress, not a mutable active selector.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut personal_uia_submit = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut personal_uia_follow = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut personal_uia_events = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut personal_uia_local = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut assigned = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut paired_worker = None;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let mut device_requests = None;
    match crate::admin::membership::Registry::open(remote_dir.clone()) {
        Ok(resolver) => {
            let resolver = Arc::new(resolver);
            host.install_user_memberships(resolver.clone())
                .map_err(|error| format!("remote membership composition: {error}"))?;
            #[cfg(all(target_os = "linux", feature = "onion"))]
            if !config.private_remote_writer {
                match app_adapter::mount(
                    config, &host, resolver.clone(), Arc::clone(&pins),
                    &authenticated_local_node, server.local_public_key(),
                ).and_then(|issuer| issuer.map(app_adapter::mount::gateway::Gateway::register).transpose()) {
                    Ok(worker) => paired_worker = worker,
                    Err(_) => tracing::warn!("Paired application jobs unavailable"),
                }
                let worker = device_join::GatewayEffects::live(
                    config,
                    Arc::clone(&pins),
                    &authenticated_local_node,
                    server.local_public_key(),
                )
                .and_then(|effects| {
                    crate::device_access::mount(&config.home, &remote_dir, &host, Arc::new(effects))
                });
                match worker {
                    Ok(worker) => device_requests = Some(worker),
                    Err(_) => tracing::warn!("Device access requests could not be mounted"),
                }
            }
            #[cfg(all(target_os = "linux", feature = "onion"))]
            plan_status::mount(
                config,
                &host,
                resolver.clone(),
                Arc::clone(&pins),
                &authenticated_local_node,
                server.local_public_key(),
            );
            #[cfg(all(target_os = "linux", feature = "onion"))]
            match personal_uia::mount_services(
                &host,
                &remote_dir,
                &config.home,
                &authenticated_local_node,
                server.local_public_key(),
                resolver,
                config.dod_watch.as_ref(),
            ) {
                Ok(Some(mount)) => {
                    personal_uia_submit = mount.submit;
                    personal_uia_follow = mount.follow;
                    personal_uia_events = mount.events;
                    personal_uia_local = mount.local;
                    assigned = mount.assigned;
                }
                Ok(None) => {}
                Err(_) => tracing::warn!("Personal UIA presentation could not be mounted"),
            }
        }
        Err(_) if config.direct_owner_status_instance.is_some() => {
            return Err(
                "direct owner status requires the current user membership authority".into(),
            );
        }
        Err(_) => tracing::warn!("Current user membership lookup unavailable"),
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    mount_mobile_dod(
        config,
        &host,
        assigned,
        &authenticated_local_node,
        server.local_public_key(),
    )?;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let wake = dod_wake::mount(
        config,
        &host,
        Arc::clone(&pins),
        &authenticated_local_node,
        server.local_public_key(),
    );
    let mapper: Arc<dyn IdentityMapper> = Arc::new(PolicyIdentityMapper {
        mapper: RegistryIdentityMapper::new(&remote_dir),
        pins: Arc::clone(&pins),
        #[cfg(all(unix, feature = "direct-owner-placement"))]
        proof_only_hub: proof_hub,
        #[cfg(not(all(unix, feature = "direct-owner-placement")))]
        proof_only_hub: None,
    });
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let diagnostics = if config.private_remote_writer {
        None
    } else {
        crate::diagnose::server::mount(
            Arc::clone(&host),
            &remote_dir,
            &authenticated_local_node,
            server.local_public_key(),
        )
    };
    let node_listener = NodeListener::new(server, Arc::clone(&host), mapper, WsLimits::default());
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let node_listener = match diagnostics {
        Some(source) => node_listener.with_endpoint_diagnostics(source),
        None => node_listener,
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let node_listener = match personal_uia_submit {
        Some(submit) => node_listener.with_personal_uia_submit(submit),
        None => node_listener,
    };
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    let node_listener = if let Some(path) = &config.terminal_config {
        let path = path.clone();
        let broker =
            tokio::task::spawn_blocking(move || harw_terminal::TerminalService::from_file(&path))
                .await
                .map_err(|_| "terminal broker startup task failed".to_owned())?
                .map_err(|error| format!("terminal broker startup: {error}"))?;
        node_listener
            .with_terminal(broker)
            .map_err(|error| error.to_string())?
    } else {
        node_listener
    };
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    let node_listener = if let Some(path) = &config.operator_command_config {
        let path = path.clone();
        let service = tokio::task::spawn_blocking(move || {
            harw_terminal::operator_command::OperatorCommandService::from_file(&path)
        })
        .await
        .map_err(|_| "operator command startup task failed".to_owned())?
        .map_err(|error| format!("operator command startup: {error}"))?;
        node_listener
            .with_operator_commands(service)
            .map_err(|error| error.to_string())?
    } else {
        node_listener
    };
    // Answers nothing until the listener is active.
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    crate::host_files::install_own_commands(&config.home, node_listener.device_commands());
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    let mut pending_owner_reporter = None;
    let node_listener = if let Some(instance) = &config.direct_owner_status_instance {
        // This is the exact newly opened host, not a configured epoch or a
        // remote report. OwnerProcessPin resolves this host's native epoch.
        let pin = Arc::new(
            host.pin_owner_process(authenticated_local_node.as_str(), &instance.0)
                .map_err(|_| {
                    "direct owner status could not bind the local SessionHost".to_owned()
                })?,
        );
        #[cfg(all(unix, feature = "direct-owner-placement"))]
        let node_listener = if let Some((authority, custody)) = placement_authority {
            if devices
                .known()
                .any(|row| !row.revoked && &row.node_id == authority.hub_node())
            {
                return Err(
                    "the pinned Root-Hub node must not be enrolled as an owner device".into(),
                );
            }
            if let Some(proof) = authority.compose_proof(&host, custody)? {
                let selected_ingress = authority.ingress();
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let managed_status = authority.managed_status_selected();
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let genesis_status = authority.genesis_status_selected();
                pending_owner_reporter = authority.reporter(Arc::clone(&pin));
                host.install_direct_owner_placement_authority(Arc::new(authority))
                    .map_err(|_| {
                        "could not mount the pinned direct owner placement authority".to_owned()
                    })?;
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let node_listener = if proof.has_observer_successor() {
                    node_listener.with_hub_successor_proof(proof.clone())
                } else {
                    node_listener
                };
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let node_listener = if managed_status || genesis_status {
                    let node_listener = if genesis_status {
                        node_listener.with_genesis_owner_status(Arc::clone(&pin), proof.clone())
                    } else {
                        node_listener
                    };
                    if managed_status {
                        node_listener.with_managed_owner_status(pin, proof)
                    } else {
                        node_listener
                    }
                } else {
                    node_listener
                        .with_owner_observe_proof(proof, selected_ingress)
                        .with_direct_owner_status(pin)
                };
                #[cfg(not(all(target_os = "linux", feature = "onion")))]
                let node_listener = node_listener
                    .with_owner_observe_proof(proof, selected_ingress)
                    .with_direct_owner_status(pin);
                node_listener
            } else {
                // Stale fenced status must not fall through to direct V1.
                node_listener
            }
        } else {
            node_listener.with_direct_owner_status(pin)
        };
        #[cfg(not(all(unix, feature = "direct-owner-placement")))]
        let node_listener = node_listener.with_direct_owner_status(pin);
        node_listener
    } else {
        node_listener
    };
    let node_listener = match &config.provider_link_device {
        Some(owner) => node_listener.with_provider_link(Arc::new(AccountLink {
            owner: owner.clone(),
            home: config.home.clone(),
        })),
        None => node_listener,
    };
    let activation = match &listener {
        Some(listener) => node_listener.activate_tcp(listener),
        None => node_listener.activate_accepted(),
    }
    .map_err(|error| format!("remote session listener activation: {error}"))?;
    // Finish validating and activating the shared host first. Once the
    // workspace publisher starts, the ingress takes ownership of its join.
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    let agent_publication = match agent_owner {
        Some((agent, local)) => Some(
            agent
                .publish(Arc::clone(&host), &local, &pins, &devices)
                .await?,
        ),
        None => None,
    };
    let intake = node_listener.intake();
    let revoker = node_listener.revoker().with_registry(&remote_dir);
    let (shutdown, mut rx) = watch::channel(false);
    let watcher = tokio::spawn(watch_revocations(
        revoker,
        remote_dir.clone(),
        config.revocation_poll,
        shutdown.subscribe(),
        pins,
    ));
    let task = tokio::spawn(async move {
        let stop = async move {
            let _ = rx.wait_for(|stop| *stop).await;
        };
        if let Err(error) = node_listener
            .serve_activated(listener, activation, stop)
            .await
        {
            tracing::warn!(%error, "remote session ingress ended with an error");
        }
    });
    let mut guards: Vec<Box<dyn std::any::Any + Send + Sync>> = Vec::new();
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        if let Some(service) = personal_uia_local.and_then(|mount| {
            mount.start(
                Arc::clone(&host),
                shutdown.subscribe(),
                task.abort_handle(),
                &local_lease,
            )
        }) {
            guards.push(Box::new(service));
        }
        // After the service, so the lease outlives its socket.
        if let Some(lease) = local_lease {
            guards.push(Box::new(lease));
        }
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let profile_watch = personal_uia_follow
        .map(|follow| follow.start(Arc::clone(&host), shutdown.subscribe(), task.abort_handle()));
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let wake_driver =
        wake.map(|mount| mount.start(Arc::clone(&host), shutdown.subscribe(), task.abort_handle()));
    // Every service has reserved its nodes and keys by now.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let device_worker = device_requests.map(|worker| worker.spawn(shutdown.subscribe()));
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let personal_events = personal_uia_events
        .map(|mount| mount.start(Arc::clone(&host), shutdown.subscribe(), task.abort_handle()));
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    if let Some(publication) = agent_publication {
        guards.push(Box::new(publication));
    }
    #[cfg(all(target_os = "linux", feature = "direct-owner-placement"))]
    if let Some(lane) = readiness {
        guards.push(Box::new(
            lane.start(task.abort_handle(), shutdown.subscribe()),
        ));
    }
    Ok(RemoteIngress {
        host: host.as_ref().clone(),
        #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
        child_info_core: None,
        shutdown,
        task,
        watcher,
        addr,
        intake,
        guards,
        #[cfg(feature = "onion")]
        onion: Vec::new(),
        #[cfg(all(target_os = "linux", feature = "onion"))]
        rollover: None,
        #[cfg(all(target_os = "linux", feature = "onion"))]
        profile_watch,
        #[cfg(all(target_os = "linux", feature = "onion"))]
        personal_events,
        #[cfg(all(target_os = "linux", feature = "onion"))]
        wake_driver,
        #[cfg(all(target_os = "linux", feature = "onion"))]
        device_worker,
        #[cfg(all(target_os = "linux", feature = "onion"))]
        paired_worker,
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        fleet: None,
        #[cfg(all(unix, feature = "direct-owner-placement"))]
        pending_owner_reporter,
        #[cfg(all(unix, feature = "direct-owner-placement"))]
        owner_reporter: None,
    })
}

/// Revalidate owner policy on a bounded poll. Policy edits cut old connection
/// authority, including detached creators; fresh authentication uses the new
/// registry. Explicit revocation remains permanent. A pin that this gateway adds
/// itself changes nothing here. Any other pin change latches closed until
/// restart, including for future mappings.
async fn watch_revocations(
    revoker: HostRevoker,
    registry_dir: PathBuf,
    every: Duration,
    mut stop: watch::Receiver<bool>,
    pins: Arc<PeerPolicyGate>,
) {
    let registry = DeviceRegistry::new(&registry_dir);
    let mut applied: HashSet<DeviceId> = HashSet::new();
    let mut ticker = tokio::time::interval(every.max(Duration::from_millis(10)));
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = stop.wait_for(|stop| *stop) => return,
        }
        let identities = revoker.authenticated_identities();
        let scan = registry.scan_bounded(POLICY_MAX_BYTES);
        // Extract explicit revocations even if another row is malformed.
        if let Ok(scan) = &scan {
            for record in scan.records.iter().filter(|record| record.revoked) {
                if applied.insert(record.device.clone())
                    && let Err(error) = revoker.revoke_device(&record.device)
                {
                    tracing::warn!(%error, "device revocation incomplete");
                }
            }
        }
        let records = match scan {
            Ok(scan) if scan.rejected.is_empty() && pins.current() => scan.records,
            _ => {
                for identity in &identities {
                    if let Some(device) = &identity.device {
                        revoker.invalidate_device_policy(device);
                    }
                }
                tracing::warn!(
                    "remote policy unavailable or changed pins; cached authority invalidated"
                );
                continue;
            }
        };
        let invalid = invalidated_devices(&records, &identities);
        for device in invalid {
            revoker.invalidate_device_policy(&device);
        }
    }
}

fn invalidated_devices(
    records: &[DeviceRecord],
    identities: &[harw_session_host::ClientIdentity],
) -> HashSet<DeviceId> {
    let mut invalid = HashSet::new();
    for identity in identities {
        let Some(device) = &identity.device else {
            continue;
        };
        // The local origin is never enrolled. Its own permission is checked at
        // every read, send and reply.
        if identity.zone == harw_types::TrustZone::Local
            && identity.strength == harw_types::AuthStrength::PeerCredential
            && device
                .as_str()
                .starts_with(harw_session_host::LOCAL_OWNER_DEVICE_PREFIX)
        {
            continue;
        }
        let mut matching = records.iter().filter(|record| &record.device == device);
        let valid = matching.next().is_some_and(|record| {
            record.authorizes_identity(identity)
                && records
                    .iter()
                    .filter(|other| other.node_id == record.node_id)
                    .count()
                    == 1
        }) && matching.next().is_none();
        if !valid {
            invalid.insert(device.clone());
        }
    }
    invalid
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn mount_mobile_dod(
    config: &RemoteServeConfig,
    host: &Arc<SessionHost>,
    assigned: Option<personal_uia::AssignedRead>,
    node: &harw_types::NodeId,
    public_key: &[u8],
) -> Result<(), String> {
    use harw_session_host::dod_read::{DodAnswerProvider, DodReadGrant, DodReceiptProvider};
    let raw = match std::env::var("HARW_DOD_MOBILE_READ_GRANT") {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(()),
        Err(_) => return Err("invalid DoD read grant encoding".into()),
    };
    let grant = DodReadGrant::parse(&raw).ok_or("invalid HARW_DOD_MOBILE_READ_GRANT")?;
    let owner = config.dod_watch.clone();
    let inbox_mounted = owner.is_some();
    let (answer, receipt) = match (
        owner.as_ref(),
        std::env::var("HARW_DOD_MOBILE_ANSWER_GRANT"),
    ) {
        (Some(owner), Ok(raw)) => {
            let grant = DodReadGrant::parse(&raw).ok_or("invalid HARW_DOD_MOBILE_ANSWER_GRANT")?;
            let lookup = owner.clone();
            let owner = owner.clone();
            let answer: DodAnswerProvider = Arc::new(move |actor, request, current| {
                owner.answer(
                    actor,
                    request,
                    || current(),
                    |decision| current.decide(decision),
                )
            });
            let receipt: DodReceiptProvider = Arc::new(move |actor, request, current| {
                lookup.answer_receipt(actor, request, || current())
            });
            (Some((grant, answer)), Some(receipt))
        }
        (_, Err(std::env::VarError::NotPresent)) => (None, None),
        (_, Err(_)) => return Err("invalid DoD answer grant encoding".into()),
        (None, Ok(_)) => {
            tracing::warn!("DoD routing answers unavailable without a mounted gateway owner");
            (None, None)
        }
    };
    let home = config.home.clone();
    let weak = Arc::downgrade(host);
    let assigned = assigned.map(Arc::new);
    let assignments = assigned.clone();
    host.install_dod_owner_with_receipts(
        grant,
        Arc::new(move |mut request, options| {
            // Built here. An owner service of another version would refuse the field.
            let answers = std::mem::take(&mut request.include_assigned_details)
                .then_some(options.actor.is_some());
            let viewer = assigned
                .as_ref()
                .zip(options.assignment_reader.clone())
                .zip(weak.upgrade());
            if request.assignments_only
                && !viewer.as_ref().is_some_and(|((projection, reader), host)| {
                    projection.admitted(host, reader).unwrap_or(false)
                })
            {
                return Ok(harw_protocol::dod::Snapshot::no_assignments());
            }
            let mut snapshot =
                crate::dod_session_view::snapshot(&home, request, options, owner.as_ref())?;
            if let Some(((projection, reader), host)) = viewer {
                projection.append(&host, &reader, &mut snapshot, answers);
            }
            Ok(snapshot)
        }),
        inbox_mounted,
        answer,
        receipt,
    )
    .map_err(|error| format!("DoD read service: {error}"))?;
    let peers = match std::env::var("HARW_DOD_MOBILE_OVERVIEW_PEERS") {
        Ok(raw) => Some(raw),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            tracing::warn!("DoD overview disabled by invalid peer binding configuration");
            return Ok(());
        }
    };
    let weak = Arc::downgrade(host);
    if let Some(pin) = harw_node_transport::node_key_fingerprint(public_key)
        && host
            .install_dod_overview(node.clone(), pin, peers.as_deref(), move |member, rows| {
                let host = weak.upgrade()?;
                assignments
                    .as_ref()?
                    .overview_proof(&host, member, rows)
                    .ok()
            })
            .is_err()
    {
        tracing::warn!(
            "DoD overview unavailable without current membership and valid source bindings"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    mod approval_route;
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    mod four_reports;
    mod gateway_shutdown;
    #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
    mod managed_status_live;
    #[cfg(all(target_os = "linux", feature = "onion"))]
    mod recall_tests;

    use super::*;
    use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_node_listener::{DeviceRecord, DeviceRegistry};
    use harw_node_transport::{
        ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, PinnedPeers, SignFuture,
        TranscriptWrappedSigner, TranscriptWrappedVerifier,
    };
    use harw_protocol::SessionPort;
    use harw_session_host::driver::{
        CancelSignal, DriverFuture, EventSink, Setting, TurnInput, TurnOutcome,
    };
    use harw_session_remote::{ConnectOptions, NodeEndpoint, RemotePort, connect_node};
    use harw_types::{NodeId, SessionId, TenantId};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn injected_config(path: &Path) -> RemoteServeConfig {
        let mut config = RemoteServeConfig::new(path, path, path);
        config.injected_peer_trust = true;
        config
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn sealed_files_need_a_store_inside_the_harwness_home() {
        let home = Path::new("/home/user/.harw");
        let hidden = |state: &str| {
            let config = RemoteServeConfig::new(Path::new(state), home, home);
            cloud_files_hide_home(&config)
        };
        assert!(hidden("/home/user/.harw/profiles/p/session-host"));
        assert!(!hidden("/home/user/.harw/profiles/p/other"));
        assert!(!hidden("/home/user/.harw/profiles/session-host"));
        assert!(!hidden("/home/user/elsewhere/profiles/p/session-host"));
    }

    #[test]
    fn only_the_local_origin_is_exempt_from_the_enrollment_check() -> TestResult {
        let name = format!("{}1000", harw_session_host::LOCAL_OWNER_DEVICE_PREFIX);
        let device = DeviceId::try_from_str(name)?;
        let mut identity = harw_session_host::ClientIdentity {
            principal: harw_types::Principal::trusted_ingress(
                harw_types::PrincipalKind::Human,
                "uid:1000".to_owned(),
                harw_types::IngressSurface::Tui,
                harw_types::PermissionTier::Operator,
            ),
            tenant: None,
            caps: harw_protocol::ClientCaps::OBSERVE,
            device: Some(device.clone()),
            authenticated_node: None,
            authenticated_key_fingerprint: None,
            actor: harw_types::ApprovalActor::Operator {
                id: "uid:1000".into(),
            },
            label: "local-1000".into(),
            zone: harw_types::TrustZone::Local,
            strength: harw_types::AuthStrength::PeerCredential,
            connection: harw_session_host::ConnectionId::next(),
            agent: None,
        };
        assert!(invalidated_devices(&[], std::slice::from_ref(&identity)).is_empty());
        // The same name from a remote client is an unknown device.
        identity.zone = harw_types::TrustZone::Remote;
        identity.strength = harw_types::AuthStrength::MutualTls;
        assert!(invalidated_devices(&[], &[identity]).contains(&device));
        Ok(())
    }

    pub(super) struct SeedSigner(pub(super) PqdsaKeyPair);

    impl NodeSigner for SeedSigner {
        fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
            let mut signature = vec![0u8; ML_DSA_65_SIGNATURE_LEN];
            let result = self
                .0
                .sign(transcript, &mut signature)
                .map(|n| {
                    signature.truncate(n);
                    signature
                })
                .map_err(|_| harw_node_transport::SignerError::new("test signer failed"));
            Box::pin(std::future::ready(result))
        }
    }

    struct TestNode {
        id: NodeId,
        identity: NodeIdentity,
        local: LocalNode,
    }

    fn node(name: &str, seed: u8) -> TestResult<TestNode> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).map_err(|_| "seed")?;
        let id = NodeId::try_from_str(name)?;
        let identity = NodeIdentity {
            node_id: id.clone(),
            public_key: key.public_key().as_ref().to_vec(),
            key_ref: format!("test-only/{name}"),
        };
        let local = LocalNode::new(identity.clone(), Arc::new(SeedSigner(key)));
        Ok(TestNode {
            id,
            identity,
            local,
        })
    }

    pub(super) struct NoopDriver;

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

    pub(super) fn pinned(identity: &NodeIdentity) -> TestResult<PinnedPeers> {
        let mut peers = PinnedPeers::new();
        peers.pin_identity(identity)?;
        Ok(peers)
    }

    async fn dial(
        addr: SocketAddr,
        gateway: &TestNode,
        phone: &TestNode,
    ) -> Result<RemotePort, harw_session_remote::RemoteError> {
        let verifier = pinned(&gateway.identity)
            .map_err(|error| harw_session_remote::RemoteError::Connect(error.to_string()))?;
        let connection = connect_node(
            NodeEndpoint {
                addr,
                expected_node: gateway.id.clone(),
            },
            &phone.local,
            &verifier,
            ConnectOptions::new("phone"),
        )
        .await?;
        Ok(RemotePort::new(connection))
    }

    #[test]
    fn defaults_are_conservative_and_the_actor_is_a_placeholder_without_an_approver() -> TestResult
    {
        let config = RemoteServeConfig::new(Path::new("/s"), Path::new("/h"), Path::new("/w"));
        assert_eq!(config.tier, PermissionTier::Observer);
        assert_eq!(
            config.actor(),
            ApprovalActor::Operator {
                id: NO_APPROVER.to_owned()
            }
        );
        let mut with = config.clone();
        with.approval_device = Some(DeviceId::try_from_str("dev-1")?);
        assert_eq!(
            with.actor(),
            ApprovalActor::Operator {
                id: "device:dev-1".to_owned()
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn fixture_key(path: &Path, data: &[u8]) -> TestResult {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(data)?;
        Ok(())
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    #[test]
    fn stale_owner_hub_keeps_chat_without_granting_status_or_hub_access() -> TestResult {
        run_owner_hub_test(
            "stale_owner_hub_keeps_chat_without_granting_status_or_hub_access",
            OwnerHubCase::Stale,
        )
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    #[test]
    fn four_owner_reports_enable_exact_status_and_leave_chat_independent() -> TestResult {
        run_owner_hub_test(
            "four_owner_reports_enable_exact_status_and_leave_chat_independent",
            OwnerHubCase::FourReports,
        )
    }

    #[cfg(all(unix, feature = "owner-placement-hub-onion"))]
    #[test]
    #[ignore = "needs the live Tor network"]
    fn live_onion_owner_hub_returns_authorized_status() -> TestResult {
        run_owner_hub_test(
            "live_onion_owner_hub_returns_authorized_status",
            OwnerHubCase::Onion,
        )
    }

    #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
    #[test]
    #[ignore = "needs independent live Tor publishers"]
    fn live_managed_owner_status_checks_signed_floors_without_reconnecting_chat() -> TestResult {
        run_owner_hub_test(
            "live_managed_owner_status_checks_signed_floors_without_reconnecting_chat",
            OwnerHubCase::Managed,
        )
    }

    #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
    #[test]
    #[ignore = "requires live Tor, three disposable publishers and HARW_TEST_LIVE_MANAGED_HUB=1"]
    fn live_managed_hub_process_replacement_at_signed_client_cutover() -> TestResult {
        if std::env::var_os("HARW_TEST_STALE_OWNER_HUB_ROOT").is_none()
            && std::env::var("HARW_TEST_LIVE_MANAGED_HUB").as_deref() != Ok("1")
        {
            return Err("set HARW_TEST_LIVE_MANAGED_HUB=1 for the disposable Tor fixture".into());
        }
        run_owner_hub_test(
            "live_managed_hub_process_replacement_at_signed_client_cutover",
            OwnerHubCase::ManagedProcess,
        )
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    enum OwnerHubCase {
        Stale,
        FourReports,
        #[cfg(feature = "owner-placement-hub-onion")]
        Onion,
        #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
        Managed,
        #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
        ManagedProcess,
    }

    // Keep the large live-network state machines out of the libtest
    // thread's nested runtime and timeout frames in unoptimized builds.
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn owner_hub_fixture(
        root: &Path,
        case: OwnerHubCase,
    ) -> (
        u64,
        std::pin::Pin<Box<dyn std::future::Future<Output = TestResult> + '_>>,
    ) {
        match case {
            OwnerHubCase::Stale => (30, Box::pin(run_stale_owner_hub_fixture(root, false))),
            OwnerHubCase::FourReports => (45, Box::pin(four_reports::exercise(root))),
            #[cfg(feature = "owner-placement-hub-onion")]
            OwnerHubCase::Onion => (420, Box::pin(run_stale_owner_hub_fixture(root, true))),
            #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
            OwnerHubCase::Managed => (900, Box::pin(managed_status_live::exercise(root))),
            #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
            OwnerHubCase::ManagedProcess => {
                (2400, Box::pin(managed_status_live::exercise_process(root)))
            }
        }
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn run_owner_hub_test(test_name: &str, case: OwnerHubCase) -> TestResult {
        use std::{os::unix::fs::PermissionsExt as _, process::Command};

        const CHILD_ROOT: &str = "HARW_TEST_STALE_OWNER_HUB_ROOT";
        const PREFIX: &str = "harw-owner-hub-fixture-";
        let test_name = format!("session_serve_remote::tests::{test_name}");
        const DONE: &str = "stale Owner Hub fixture completed";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = Path::new(&root);
            let credentials = std::env::var_os("CREDENTIALS_DIRECTORY")
                .ok_or("missing private Owner Hub fixture credentials")?;
            validate_owner_hub_fixture_root(root, Path::new(&credentials), PREFIX)?;
            let (wall_seconds, fixture) = owner_hub_fixture(root, case);
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(wall_seconds), fixture).await?
                })?;
            println!("{DONE}");
            return Ok(());
        }

        let temp = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix(PREFIX)
            .tempdir()?;
        let root = temp.path().canonicalize()?;
        let credentials = root.join("credentials");
        private_dir(&credentials)?;
        let seed_file = credentials.join("harw-owner-observe-ml-dsa-65");
        fixture_key(&seed_file, &[31; 32])?;
        std::fs::set_permissions(&seed_file, std::fs::Permissions::from_mode(0o400))?;
        // The real credential loader reads the child environment. Parallel
        // tests in this process never see a credential or environment change.
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                test_name.as_str(),
                "--include-ignored",
                "--nocapture",
            ])
            .env_clear()
            .current_dir(&root)
            .env(CHILD_ROOT, &root)
            .env("CREDENTIALS_DIRECTORY", credentials)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !stdout.contains(DONE) {
            return Err(format!(
                "Owner Hub fixture exited {}: {stdout}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            )
            .into());
        }
        Ok(())
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn validate_owner_hub_fixture_root(
        root: &Path,
        credentials: &Path,
        prefix: &str,
    ) -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        if !root.is_absolute()
            || root != std::env::current_dir()?.as_path()
            || root != root.canonicalize()?.as_path()
            || !root
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with(prefix))
            || credentials != root.join("credentials")
        {
            return Err("Owner Hub fixture root must be selected by its test parent".into());
        }
        for directory in [root, credentials] {
            let descriptor = harw_fsutil::open_dir_nofollow(directory)?;
            let descriptor = std::fs::File::from(descriptor);
            harw_fsutil::ensure_owned_directory(&descriptor)?;
            if descriptor.metadata()?.permissions().mode() & 0o777 != 0o700 {
                return Err("Owner Hub fixture directories must be private".into());
            }
        }
        let mut entries = std::fs::read_dir(root)?;
        if !matches!(entries.next().transpose()?, Some(entry) if entry.file_name() == "credentials")
            || entries.next().is_some()
        {
            return Err("Owner Hub fixture refuses an existing test profile".into());
        }
        let mut entries = std::fs::read_dir(credentials)?;
        let Some(entry) = entries.next().transpose()? else {
            return Err("Owner Hub fixture credential is missing".into());
        };
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if entry.file_name() != "harw-owner-observe-ml-dsa-65"
            || entries.next().is_some()
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o777 != 0o400
            || metadata.len() != 32
            || std::fs::read(entry.path())?.as_slice() != [31; 32]
        {
            return Err("Owner Hub fixture requires the synthetic process credential".into());
        }
        Ok(())
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn hex_key(identity: &NodeIdentity) -> String {
        data_encoding::HEXLOWER.encode(&identity.public_key)
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    fn enroll_hub_phone(
        config: &mut RemoteServeConfig,
        phone: &TestNode,
        hub: &TestNode,
        tenant: &TenantId,
    ) -> TestResult<[u8; 32]> {
        let remote = config.remote_dir();
        private_dir(&remote)?;
        enroll(config, phone, tenant)?;
        let phone_key = harw_node_transport::node_key_fingerprint(&phone.identity.public_key)
            .ok_or("fixture phone key")?;
        fixture_key(&remote.join("user-device-membership-v1.lock"), b"")?;
        fixture_key(
            &remote.join("user-device-membership-v1.json"),
            &serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "revision": 1,
                "bindings": [{
                    "user": "u_10000000000000000000000000000000",
                    "device": {"device": "dev-test-1", "node": phone.id, "tenant": tenant, "fingerprint": phone_key},
                    "issued_revision": 1,
                    "revoked_revision": null
                }]
            }))?,
        )?;

        let pins = format!(
            "{}|{}\n{}|{}\n",
            phone.id,
            hex_key(&phone.identity),
            hub.id,
            hex_key(&hub.identity)
        );
        fixture_key(
            &remote.join(crate::session_listener::PEERS_FILE),
            pins.as_bytes(),
        )?;
        config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
        Ok(phone_key)
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    async fn run_stale_owner_hub_fixture(root: &Path, live: bool) -> TestResult {
        use harw_node_transport::{NodeTransportClient, UpgradeError, empty_body};
        use harw_protocol::session_wire::{
            AttachParams, CreateParams, SubmitParams, SubmitResult, features,
        };

        let mut config = RemoteServeConfig::new(root, root, root);
        config.direct_owner_placement = true;
        config.direct_owner_status_instance =
            Some(DirectOwnerStatusInstance("fixture-owner".into()));
        let gateway = wrapped_node("gateway", 1)?;
        let phone = wrapped_node("phone", 2)?;
        let hub = wrapped_node("hub", 3)?;
        let process = node("proof-process", 31)?;
        let tenant = TenantId::try_from_str("fixture-tenant")?;
        let remote = config.remote_dir();
        let phone_key = enroll_hub_phone(&mut config, &phone, &hub, &tenant)?;
        let hub_listener = TcpListener::bind("127.0.0.1:0").await?;
        let hub_addr = hub_listener.local_addr()?;
        #[cfg(feature = "owner-placement-hub-onion")]
        let onion = live.then(|| FixtureOnion::provision(root)).transpose()?;
        config.owner_onion_ingress = live;
        let route = format!("loopback_address = \"{hub_addr}\"\n");
        #[cfg(feature = "owner-placement-hub-onion")]
        let route = onion.as_ref().map_or(route, |onion| {
            format!("onion_locator = \"{}\"\n", onion.hub_locator)
        });
        let pin = format!(
            "{route}node_id = \"{}\"\npublic_key_hex = \"{}\"\n\
             owner_epoch = 1\nprocess_public_key_hex = \"{}\"\n\
             [[report_assignments]]\ntenant = \"{}\"\nsession = \"fixture-session\"\ngeneration = 1\n",
            hub.id,
            hex_key(&hub.identity),
            hex_key(&process.identity),
            tenant,
        );
        fixture_key(&remote.join("owner-placement-hub.toml"), pin.as_bytes())?;

        let mut peers = pinned(&phone.identity)?;
        peers.pin_identity(&hub.identity)?;
        let server_verifier = Arc::new(TranscriptWrappedVerifier::new(peers));
        let client_verifier = TranscriptWrappedVerifier::new(pinned(&gateway.identity)?);
        let start = || async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                start_remote_composed(
                    &config,
                    None,
                    Arc::new(NoopDriver),
                    None,
                    gateway.local.clone(),
                    server_verifier.clone(),
                    Some(listener),
                )
                .await?,
            )
        };
        let connect_phone = |addr| {
            let endpoint = NodeEndpoint {
                addr,
                expected_node: gateway.id.clone(),
            };
            let mut options = ConnectOptions::new("phone");
            options.features = vec![
                features::DIRECT_OWNER_STATUS_V1.into(),
                features::DIRECT_OWNER_STATUS_FENCED_V1.into(),
            ];
            connect_node(endpoint, &phone.local, &client_verifier, options)
        };

        // Prove the same fixture really mounts fenced status with matching
        // trust. The second startup makes that unchanged pin stale.
        let current = start().await?;
        let current_addr = current.addr().ok_or("fixture TCP listener missing")?;
        let phone_connection = connect_phone(current_addr).await?;
        assert_eq!(phone_connection.hello_ack().host_epoch, 1);
        assert_eq!(
            phone_connection
                .hello_ack()
                .features
                .iter()
                .any(|name| name == features::DIRECT_OWNER_STATUS_FENCED_V1),
            !live,
        );
        assert!(current.pending_owner_reporter.is_some());
        // The authorized live fixture takes the production managed inlet on
        // Linux. Its configured genesis is the current durable route.
        #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
        let managed = if let Some(onion) = onion.as_ref() {
            use harw_node_listener::rollover::{CommittedRoutes, RolloverAdmissionOwner};
            use harw_protocol::channel::CLIENT_ONION_SERVICE;
            use harw_protocol::onion_rollover::{RolloverPlane, RouteScope, RouteVersion};

            let scope = RouteScope {
                deployment: "fixture-deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: gateway.id.as_str().into(),
                transport_fingerprint: harw_node_transport::node_key_fingerprint(
                    &gateway.identity.public_key,
                )
                .ok_or("fixture gateway key")?,
                tenant: tenant.as_str().into(),
                recipient_node: phone.id.as_str().into(),
                recipient_fingerprint: phone_key,
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "fixture-authority".into(),
                authority_version: 1,
            };
            let routes = CommittedRoutes {
                active: RouteVersion {
                    generation: 1,
                    locator: onion.owner_locator.to_string(),
                },
                admit_mutations: true,
                candidate: None,
                draining: None,
                handover: None,
                completed: Arc::from([]),
            };
            Some(RolloverAdmissionOwner::from_durable_routes(
                scope,
                onion.owner_locator.clone(),
                routes,
            )?)
        } else {
            None
        };
        #[cfg(feature = "owner-placement-hub-onion")]
        let publication = if let Some(onion) = onion.as_ref() {
            let intake = current.intake();
            #[cfg(target_os = "linux")]
            let managed_route = managed.as_ref().map(|(_, route, _)| route.clone());
            Some(
                harw_onion::OnionServer::launch_verified(
                    onion.owner_config.clone(),
                    |_| {},
                    move |stream| {
                        let intake = intake.clone();
                        #[cfg(target_os = "linux")]
                        let route = managed_route.clone();
                        async move {
                            #[cfg(target_os = "linux")]
                            if let Some(route) = route {
                                let _ = intake
                                    .serve_managed_rollover(
                                        stream,
                                        route,
                                        None,
                                        Duration::from_secs(30),
                                    )
                                    .await;
                                return;
                            }
                            let _ = intake.serve_onion(stream, Duration::from_secs(30)).await;
                        }
                    },
                )
                .await?,
            )
        } else {
            None
        };
        let status_session = RemotePort::new(phone_connection)
            .create(CreateParams::default())
            .await?
            .session_id;
        read_fixture_owner_status(
            root,
            hub_listener,
            current_addr,
            &gateway,
            &hub,
            &phone,
            &process,
            &tenant,
            &status_session,
            phone_key,
            current
                .pending_owner_reporter
                .as_ref()
                .ok_or("fixture owner reporter")?,
            #[cfg(feature = "owner-placement-hub-onion")]
            onion.as_ref(),
        )
        .await?;
        #[cfg(all(target_os = "linux", feature = "owner-placement-hub-onion"))]
        if let (Some((owner, _, _)), Some(onion)) = (&managed, &onion) {
            owner.hold_current_mutations();
            let io = wait_for_fixture_onion(onion.local_proof()?, &onion.owner_locator).await?;
            let mut connection = NodeTransportClient::connect_over(
                io,
                &hub.local,
                &gateway.id,
                &client_verifier,
                &Default::default(),
            )
            .await?;
            let request = http::Request::post(harw_protocol::owner_placement::OWNER_PROOF_PATH)
                .header(http::header::HOST, "localhost")
                .body(empty_body())?;
            assert_eq!(
                connection.send_request(request).await?.status(),
                http::StatusCode::SERVICE_UNAVAILABLE,
            );
        }
        #[cfg(feature = "owner-placement-hub-onion")]
        if let Some(publication) = publication {
            publication.stop_and_join().await;
        }
        current.shutdown().await;
        if live {
            return Ok(());
        }

        let stale = start().await?;
        let stale_addr = stale.addr().ok_or("fixture TCP listener missing")?;
        let phone_connection = connect_phone(stale_addr).await?;
        assert_eq!(phone_connection.hello_ack().host_epoch, 2);
        assert!(!phone_connection.hello_ack().features.iter().any(|name| {
            name == features::DIRECT_OWNER_STATUS_V1
                || name == features::DIRECT_OWNER_STATUS_FENCED_V1
        }));
        assert!(stale.pending_owner_reporter.is_none());
        let phone_port = RemotePort::new(phone_connection);
        let chat = phone_port
            .create(CreateParams {
                title: None,
                workspace: None,
                fork_from: None,
            })
            .await?;
        let (ack, frames) = phone_port
            .attach(AttachParams {
                session_id: chat.session_id.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 1,
            })
            .await?;
        assert!(matches!(
            phone_port
                .submit(SubmitParams {
                    session_id: chat.session_id,
                    text: "hello".into(),
                    expect_head: ack.head,
                    client_msg_id: "stale-owner-test".into(),
                    force: false,
                    images: Vec::new(),
                    files: Vec::new(),
                    rewind_before: None,
                })
                .await?,
            SubmitResult::Accepted { .. }
        ));

        // Enroll this pinned, authenticated node after startup to ensure the
        // immutable proof-only exclusion is the reason its upgrade is denied.
        DeviceRegistry::new(&remote).enroll(&DeviceRecord {
            node_id: hub.id.clone(),
            device: DeviceId::try_from_str("hub-test-device")?,
            tenant,
            tier: PermissionTier::Operator,
            revoked: false,
            label: "Hub".into(),
            approve_optin: false,
        })?;
        let hub_transport =
            NodeTransportClient::connect(stale_addr, &hub.local, &gateway.id, &client_verifier)
                .await?;
        let (request, _) = harw_session_ws::upgrade::client_request("localhost")?;
        assert!(matches!(
            hub_transport.upgrade(request.map(|_| empty_body())).await,
            Err(UpgradeError::NotSwitched(403))
        ));
        drop(frames);
        drop(phone_port);
        stale.shutdown().await;
        Ok(())
    }

    #[cfg(all(unix, feature = "owner-placement-hub-onion"))]
    struct FixtureOnion {
        owner_config: harw_onion::OnionServerConfig,
        owner_locator: harw_onion::OnionLocator,
        hub_config: harw_onion::OnionServerConfig,
        hub_locator: harw_onion::OnionLocator,
        phone: Arc<harw_onion::OnionClient>,
        proof: Option<Arc<harw_onion::OnionClient>>,
    }

    #[cfg(all(unix, feature = "owner-placement-hub-onion"))]
    impl FixtureOnion {
        fn local_proof(&self) -> TestResult<&Arc<harw_onion::OnionClient>> {
            self.proof
                .as_ref()
                .ok_or_else(|| "proof client belongs to the Hub child".into())
        }

        fn provision(root: &Path) -> TestResult<Self> {
            Self::with_external_hub(root, false)
        }

        fn with_external_hub(root: &Path, external: bool) -> TestResult<Self> {
            use harw_onion::{OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
            let new_server = |role: &str| -> TestResult<_> {
                let root = root.join(role);
                let mut config = OnionServerConfig::new(root.join("state"), root.join("cache"));
                let locator = OnionServer::provision_identity(&config)?;
                config.expected_locator = Some(locator.clone());
                Ok((config, locator))
            };
            let new_client = |role: &str| -> TestResult<_> {
                let root = root.join(role);
                Ok(Arc::new(OnionClient::launch(&OnionClientConfig::new(
                    root.join("state"),
                    root.join("cache"),
                ))?))
            };
            let (owner_config, owner_locator) = new_server("fixture-owner-tor")?;
            let (hub_config, hub_locator) = new_server("fixture-hub-tor")?;
            let phone = new_client("fixture-phone-tor")?;
            // Only the separate Hub process may open its proof client state.
            let proof = (!external)
                .then(|| new_client("fixture-proof-tor"))
                .transpose()?;
            Ok(Self {
                owner_config,
                owner_locator,
                hub_config,
                hub_locator,
                phone,
                proof,
            })
        }
    }

    #[cfg(any(
        all(unix, feature = "owner-placement-hub-onion"),
        all(target_os = "linux", feature = "onion-agent-tools"),
    ))]
    pub(super) async fn wait_for_fixture_onion(
        client: &harw_onion::OnionClient,
        locator: &harw_onion::OnionLocator,
    ) -> TestResult<harw_onion::OnionStream> {
        tokio::time::timeout(Duration::from_secs(170), async {
            loop {
                match client
                    .dial_with_retry(locator, Duration::from_secs(25))
                    .await
                {
                    Ok(stream) => return stream,
                    Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
                }
            }
        })
        .await
        .map_err(Into::into)
    }

    #[cfg(all(unix, feature = "direct-owner-placement"))]
    async fn read_fixture_owner_status(
        root: &Path,
        listener: TcpListener,
        owner_addr: SocketAddr,
        owner: &TestNode,
        hub: &TestNode,
        phone: &TestNode,
        process: &TestNode,
        tenant: &TenantId,
        session: &SessionId,
        phone_key: [u8; 32],
        reporter: &owner_placement::ConfiguredOwnerReporter,
        #[cfg(feature = "owner-placement-hub-onion")] onion: Option<&FixtureOnion>,
    ) -> TestResult {
        use harw_cloud_gateway::owner_direct_link::{ConfiguredOwnerDirectLink, OwnerDirectLinks};
        use harw_cloud_gateway::owner_directory::{InitialOwner, OwnerDirectory};
        use harw_cloud_gateway::owner_ingress::{
            GrantFuture, HubSessionGrants, HubTransportIngress,
        };
        use harw_cloud_gateway::owner_liveness::HubOwnerRoutes;
        use harw_cloud_gateway::owner_placement_listener::serve_owner_placement_listener;
        use harw_cloud_gateway::owner_process_proof::{
            DestinationProcessKeyPin, OwnerProcessTrustSet,
        };
        use harw_cloud_gateway::owner_proof_exchange::PinnedOwnerPlacementProofExchange;
        use harw_cloud_gateway::route_admission::{AttachKind, CallerGrant};
        use harw_node_transport::{
            AuthenticatedPeer, ClientOptions, NodeTransportServer, ServerOptions,
        };
        use harw_session_remote::OwnerStatusDevice;
        use std::num::NonZeroU64;

        struct ExactGrant {
            grant: CallerGrant,
            key: [u8; 32],
        }
        impl HubSessionGrants for ExactGrant {
            fn resolve<'a>(
                &'a self,
                _: &'a AuthenticatedPeer,
                _: &'a str,
                _: AttachKind,
            ) -> GrantFuture<'a> {
                Box::pin(async { None })
            }
            fn resolve_direct_observe<'a>(
                &'a self,
                peer: &'a AuthenticatedPeer,
                key: [u8; 32],
                session: &'a str,
            ) -> GrantFuture<'a> {
                Box::pin(async move {
                    (peer.node_id.as_str() == self.grant.authenticated_node
                        && key == self.key
                        && session == self.grant.session_id)
                        .then(|| self.grant.clone())
                })
            }
        }

        let directory = OwnerDirectory::provision(&root.join("fixture-owners"))?;
        let epoch = NonZeroU64::MIN;
        let owner_instance = "fixture-owner";
        let placement = directory.assign_initial(InitialOwner {
            tenant: tenant.as_str(),
            session_id: session.as_str(),
            node_id: owner.id.as_str(),
            host_instance: owner_instance,
            owner_epoch: epoch.get(),
        })?;
        let enrolled_owner = owner.id.clone();
        let routes = HubOwnerRoutes::new(directory, move |node: &str| {
            (node == enrolled_owner.as_str()).then_some(epoch)
        });
        let grant = ExactGrant {
            grant: CallerGrant {
                tenant: tenant.as_str().into(),
                device_id: "dev-test-1".into(),
                authenticated_node: phone.id.as_str().into(),
                policy_revision: 1,
                session_id: session.as_str().into(),
                may_observe: true,
                may_control: false,
            },
            key: phone_key,
        };
        let trust = OwnerProcessTrustSet::new(vec![DestinationProcessKeyPin::new(
            owner.id.as_str(),
            owner_instance,
            epoch,
            &process.identity.public_key,
            &owner.identity.public_key,
        )?])?;
        let owner_route = ConfiguredOwnerDirectLink::new(owner_addr, owner.identity.clone())?;
        #[cfg(feature = "owner-placement-hub-onion")]
        let owner_route = if let Some(onion) = onion {
            ConfiguredOwnerDirectLink::new_onion(
                onion.owner_locator.clone(),
                owner.identity.clone(),
            )?
        } else {
            owner_route
        };
        let links = OwnerDirectLinks::new(vec![owner_route])?;
        let ingress = Arc::new(
            HubTransportIngress::new(routes, grant)
                .with_owner_process_trust(trust)
                .with_owner_direct_links(links),
        );
        let mut peers = pinned(&phone.identity)?;
        peers.pin_identity(&owner.identity)?;
        let transport = NodeTransportServer::new(
            hub.local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(peers)),
            ServerOptions::default(),
        )?;
        let hub_addr = listener.local_addr()?;
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let task = {
            #[cfg(feature = "owner-placement-hub-onion")]
            let onion_service = onion
                .map(|onion| -> TestResult<_> {
                    Ok((
                        onion.hub_config.clone(),
                        onion.hub_locator.clone(),
                        Arc::clone(onion.local_proof()?),
                    ))
                })
                .transpose()?;
            let hub = hub.local.clone();
            tokio::spawn(async move {
                let shutdown = async {
                    let _ = shutdown.await;
                };
                #[cfg(feature = "owner-placement-hub-onion")]
                if let Some((config, locator, client)) = onion_service {
                    use harw_cloud_gateway::owner_placement_listener::serve_owner_placement_onion;
                    drop(listener);
                    return serve_owner_placement_onion(
                        transport,
                        config,
                        &locator,
                        ingress,
                        Arc::new(PinnedOwnerPlacementProofExchange::new_onion(hub, client)),
                        shutdown,
                    )
                    .await
                    .map_err(|error| error.to_string());
                }
                serve_owner_placement_listener(
                    &transport,
                    listener,
                    ingress,
                    Some(Arc::new(PinnedOwnerPlacementProofExchange::new(hub))),
                    shutdown,
                )
                .await
                .map_err(|error| error.to_string())
            })
        };

        let device = OwnerStatusDevice::from_enrolled_node(&phone.local)?;
        let owner_verifier = TranscriptWrappedVerifier::new(pinned(&owner.identity)?);
        let hub_verifier = TranscriptWrappedVerifier::new(pinned(&hub.identity)?);
        let mut options = ConnectOptions::new("fixture status");
        options.limits.hello_timeout = Duration::from_secs(30);
        let transport_options = ClientOptions::default();
        let loopback = || async {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                device
                    .connect_owner(
                        NodeEndpoint {
                            addr: owner_addr,
                            expected_node: owner.id.clone(),
                        },
                        &owner_verifier,
                        options.clone(),
                    )
                    .await
                    .map_err(|error| format!("fixture owner connection: {error}"))?,
                device
                    .connect_hub(
                        NodeEndpoint {
                            addr: hub_addr,
                            expected_node: hub.id.clone(),
                        },
                        &hub_verifier,
                        &transport_options,
                    )
                    .await?,
            ))
        };
        #[cfg(feature = "owner-placement-hub-onion")]
        if let Some(onion) = onion {
            let warm = tokio::try_join!(
                wait_for_fixture_onion(&onion.phone, &onion.hub_locator),
                wait_for_fixture_onion(&onion.phone, &onion.owner_locator),
            )?;
            drop(warm);
        }
        let publish = || {
            reporter
                .fixture_client()
                .publish_owner_report_once(&placement, || async { true })
        };
        #[cfg(feature = "owner-placement-hub-onion")]
        if onion.is_some() {
            let mut last_error = None;
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    match publish().await {
                        Ok(()) => break,
                        Err(error) => last_error = Some(error),
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            })
            .await
            .map_err(|error| format!("fixture report did not become available: {error}; last report result: {last_error:?}"))?;
        }
        #[cfg(feature = "owner-placement-hub-onion")]
        let (mut owner_link, mut hub_link) = if let Some(onion) = onion {
            tokio::try_join!(
                async {
                    let io = wait_for_fixture_onion(&onion.phone, &onion.owner_locator).await?;
                    device
                        .connect_owner_over(
                            io,
                            &owner.id,
                            &owner_verifier,
                            options,
                            &transport_options,
                        )
                        .await
                        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                            format!("fixture Onion owner connection: {error}").into()
                        })
                },
                async {
                    let io = wait_for_fixture_onion(&onion.phone, &onion.hub_locator).await?;
                    device
                        .connect_hub_over(io, &hub.id, &hub_verifier, &transport_options)
                        .await
                        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                            format!("fixture Onion Hub connection: {error}").into()
                        })
                },
            )?
        } else {
            loopback().await?
        };
        #[cfg(not(feature = "owner-placement-hub-onion"))]
        let (mut owner_link, mut hub_link) = loopback().await?;
        publish()
            .await
            .map_err(|error| format!("fixture owner report: {error}"))?;
        let reservation = owner_link
            .reserve(session.clone())
            .await
            .map_err(|error| format!("fixture reservation: {error}"))?;
        let status = reservation
            .read(&mut hub_link)
            .await
            .map_err(|error| format!("fixture status read: {error}"))?;
        assert_eq!(
            status,
            harw_protocol::session_wire::OwnerObservationStatus::Idle
        );
        let _ = stop.send(());
        task.await??;
        Ok(())
    }

    #[cfg(unix)]
    fn provision_cloud_fixture(
        home: &Path,
        phone: &TestNode,
        tenant: &TenantId,
        library_bytes: &[u8],
    ) -> TestResult<RemoteServeConfig> {
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
        let mut config = RemoteServeConfig::new(
            &profile.join(crate::session_serve::STATE_DIR_NAME),
            home,
            home,
        );
        config.cloud_keys = CloudServiceKeys {
            library: Some(home.join("library-fixture.key")),
            assistant: Some(home.join("assistant-fixture.key")),
        };
        fixture_key(&home.join("library-fixture.key"), library_bytes)?;
        fixture_key(&home.join("assistant-fixture.key"), &[29; 32])?;
        private_dir(&config.remote_dir())?;
        enroll(&config, phone, tenant)?;
        let key: String = phone
            .identity
            .public_key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let pins = format!("{}|{key}\n", phone.id.as_str());
        std::fs::write(
            config
                .remote_dir()
                .join(crate::session_listener::PEERS_FILE),
            &pins,
        )?;
        config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
        Ok(config)
    }

    #[cfg(unix)]
    fn cloud_fixture_options() -> ConnectOptions {
        use harw_protocol::session_wire::features;
        let mut options = ConnectOptions::new("cloud-service-fixture");
        options.features = vec![
            features::CLOUD_LIBRARY_V1.into(),
            features::CLOUD_ASSISTANT_V1.into(),
        ];
        options
    }

    #[cfg(unix)]
    async fn dial_cloud_fixture(
        addr: SocketAddr,
        gateway: &TestNode,
        phone: &TestNode,
    ) -> TestResult<RemotePort> {
        let connection = connect_node(
            NodeEndpoint {
                addr,
                expected_node: gateway.id.clone(),
            },
            &phone.local,
            &pinned(&gateway.identity)?,
            cloud_fixture_options(),
        )
        .await?;
        Ok(RemotePort::new(connection))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cloud_services_mount_on_enrolled_node_only_and_reopen_committed_data() -> TestResult {
        use crate::session_serve::{SessionServeConfig, start_shared};
        use harw_protocol::cloud_library::{CloudLibraryCommandV1, CloudLibraryReplyV1};
        use harw_protocol::session_wire::{CloudAssistantStatus, CloudAssistantSubmit, features};
        let home = tempfile::tempdir()?;
        let gateway = node("cloud-fixture-gateway", 1)?;
        let phone = node("cloud-fixture-client", 2)?;
        let tenant = TenantId::try_from_str("cloud-fixture")?;
        let config = provision_cloud_fixture(home.path(), &phone, &tenant, &[17; 32])?;
        let model = harw_core::RecordingModelProvider::with_response("fixture answer");
        let start = || async {
            start_remote_composed(
                &config,
                None,
                Arc::new(NoopDriver),
                Some(Arc::new(model.clone())),
                gateway.local.clone(),
                Arc::new(pinned(&phone.identity)?),
                Some(TcpListener::bind("127.0.0.1:0").await?),
            )
            .await
            .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
        };
        let ingress = start().await?;
        let peer = dial_cloud_fixture(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let flags = &peer.connection().hello_ack().features;
        assert!(flags.iter().any(|flag| flag == features::CLOUD_LIBRARY_V1));
        assert!(
            flags
                .iter()
                .any(|flag| flag == features::CLOUD_ASSISTANT_V1)
        );

        let unix = start_shared(
            &SessionServeConfig::for_profile(home.path(), home.path(), home.path(), None, None),
            ingress.host.clone(),
            tenant.clone(),
        )
        .await?;
        let desktop = RemotePort::new(
            harw_session_remote::connect_unix(unix.socket().to_owned(), cloud_fixture_options())
                .await?,
        );
        assert!(desktop.connection().hello_ack().features.is_empty());
        assert!(desktop.cloud_assistant_status().await.is_err());
        assert!(
            desktop
                .cloud_library(CloudLibraryCommandV1::List)
                .await
                .is_err()
        );
        drop(desktop);

        let count = peer.cloud_library(CloudLibraryCommandV1::List).await?;
        assert!(
            matches!(count, CloudLibraryReplyV1::Snapshot { revision: 0, assets } if assets.is_empty())
        );
        let imported = peer.cloud_library(CloudLibraryCommandV1::Import {
            expected_revision: 0, name: "fixture inset".into(),
            data_b64: "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wAARCAABAAEDASIAAhEBAxEB/8QAFAABAAAAAAAAAAAAAAAAAAAAAP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/xAAUAQEAAAAAAAAAAAAAAAAAAAAA/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAwDAQACEQMRAD8AAA//2Q==".into(),
        }).await?;
        assert!(matches!(
            imported,
            CloudLibraryReplyV1::Updated { revision: 1 }
        ));
        assert_eq!(
            peer.cloud_assistant_status().await?.status,
            CloudAssistantStatus::Unprovisioned
        );
        assert_eq!(
            peer.cloud_assistant_provision().await?.status,
            CloudAssistantStatus::Ready
        );
        let submit = || CloudAssistantSubmit {
            client_message_id: "fixture-message".into(),
            text: "fixture question".into(),
        };
        assert_eq!(
            peer.cloud_assistant_submit(submit()).await?.turns[0].answer,
            "fixture answer"
        );
        assert_eq!(model.recorded().len(), 1);
        let request = model.last().ok_or("missing provider request")?;
        assert!(
            request.tools.is_empty() && request.context.is_empty() && request.identity.is_none()
        );
        drop(peer);
        unix.shutdown().await;
        ingress.shutdown().await;

        let ingress = start().await?;
        let peer = dial_cloud_fixture(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let count = peer.cloud_library(CloudLibraryCommandV1::List).await?;
        assert!(
            matches!(count, CloudLibraryReplyV1::Snapshot { revision: 1, assets } if assets.len() == 1 && assets[0].name == "fixture inset")
        );
        assert_eq!(
            peer.cloud_assistant_submit(submit()).await?.turns[0].answer,
            "fixture answer"
        );
        assert_eq!(
            model.recorded().len(),
            1,
            "retry must use the committed reply"
        );
        drop(peer);
        ingress.shutdown().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_library_key_leaves_other_gateway_capabilities_available() -> TestResult {
        use harw_protocol::session_wire::features;
        let home = tempfile::tempdir()?;
        let gateway = node("cloud-bad-key-gateway", 3)?;
        let phone = node("cloud-bad-key-client", 4)?;
        let tenant = TenantId::try_from_str("cloud-fixture")?;
        let config = provision_cloud_fixture(home.path(), &phone, &tenant, &[19; 31])?;
        let ingress = start_remote_composed(
            &config,
            None,
            Arc::new(NoopDriver),
            Some(Arc::new(harw_core::RecordingModelProvider::new())),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            Some(TcpListener::bind("127.0.0.1:0").await?),
        )
        .await?;
        let peer = dial_cloud_fixture(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let flags = &peer.connection().hello_ack().features;
        assert!(
            flags
                .iter()
                .any(|flag| flag == features::CLOUD_ASSISTANT_V1)
        );
        assert!(!flags.iter().any(|flag| flag == features::CLOUD_LIBRARY_V1));
        assert!(peer.list().await?.is_empty());
        drop(peer);
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn remote_start_repairs_torn_transcript_for_its_host_record() -> TestResult {
        use harw_session_host::record::{HostedSessionRecord, RecordStore};
        use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore};
        use harw_types::ThreadRef;
        use std::io::Write as _;

        let temp = tempfile::tempdir()?;
        let config = injected_config(temp.path());
        let remote_dir = config.remote_dir();
        let id = SessionId::try_from_str("repair-remote")?;
        let now = jiff::Timestamp::now();
        RecordStore::new(&remote_dir.join("host")).save(&HostedSessionRecord {
            session_id: id.clone(),
            tenant: None,
            owner_principal: "operator".to_owned(),
            fresh_human_origin: false,
            creator_execution: None,
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: None,
            title: None,
            created_at: now,
            updated_at: now,
            state: harw_protocol::HostedState::Idle,
            host_epoch: 0,
            generation: 0,
            owner_agent: None,
            tool_agents: Vec::new(),
            agent: None,
        })?;
        let sessions = remote_dir.join("sessions");
        std::fs::create_dir_all(&sessions)?;
        let store = TranscriptStore::new(&sessions);
        store.append(&TranscriptRecord::new(
            id.clone(),
            ThreadRef::from_str("root"),
            0,
            now,
            RecordKind::Item,
            serde_json::json!({"type":"user_message","id":"i","content":[]}),
        ))?;
        let path = store.transcript_path(&id)?;
        let valid = std::fs::read(&path)?;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"{\"torn\"")?;
        drop(file);
        let gateway = node("gateway-repair", 1)?;
        let phone = node("phone-repair", 2)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local,
            Arc::new(pinned(&phone.identity)?),
            listener,
        )
        .await?;
        assert_eq!(std::fs::read(&path)?, valid);
        assert!(
            std::fs::read_dir(&sessions)?.any(|entry| entry.ok().is_some_and(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("repair-remote.jsonl.corrupt-")))
        );
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn phone_and_unix_client_share_sessions_in_the_selected_tenant() -> TestResult {
        use crate::session_serve::{SessionServeConfig, start_shared};
        use harw_protocol::session_wire::CreateParams;
        use harw_session_remote::connect_unix;
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let config = injected_config(dir);
        let gateway = node("gateway", 1)?;
        let phone = node("phone", 2)?;
        let tenant = TenantId::try_from_str("shared")?;
        std::fs::create_dir_all(config.remote_dir())?;
        DeviceRegistry::new(&config.remote_dir()).enroll(&DeviceRecord {
            node_id: phone.id.clone(),
            device: DeviceId::try_from_str("phone")?,
            tenant: tenant.clone(),
            tier: PermissionTier::Operator,
            revoked: false,
            label: "phone".into(),
            approve_optin: false,
        })?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let local_config = SessionServeConfig::for_profile(dir, dir, dir, None, None);
        let unix = start_shared(&local_config, ingress.host.clone(), tenant.clone()).await?;
        let desktop = RemotePort::new(
            connect_unix(unix.socket().to_owned(), ConnectOptions::new("desktop")).await?,
        );
        let mobile = dial(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let session = desktop
            .create(CreateParams {
                title: Some("desktop".into()),
                workspace: None,
                fork_from: None,
            })
            .await?;
        assert_eq!(session.tenant.as_ref(), Some(&tenant));
        assert!(
            mobile
                .list()
                .await?
                .iter()
                .any(|s| s.session_id == session.session_id)
        );
        let second = mobile
            .create(CreateParams {
                title: Some("phone".into()),
                workspace: None,
                fork_from: None,
            })
            .await?;
        assert!(
            desktop
                .list()
                .await?
                .iter()
                .any(|s| s.session_id == second.session_id)
        );
        assert_eq!(ingress.host.listener_enabled("local"), Some(true));
        assert_eq!(ingress.host.listener_enabled("node"), Some(true));
        // Disabling node ingress stops new handshakes. The local recovery path remains available.
        ingress
            .host
            .register_listener(harw_protocol::session_wire::GatewayListenerInfo {
                name: "node".into(),
                kind: harw_protocol::session_wire::ListenerKind::Node,
                address: ingress
                    .addr()
                    .ok_or("test ingress has no TCP address")?
                    .to_string(),
                enabled: false,
            });
        assert!(
            dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone
            )
            .await
            .is_err()
        );
        let local_reconnect =
            connect_unix(unix.socket().to_owned(), ConnectOptions::new("desktop")).await?;
        drop(local_reconnect);
        drop((desktop, mobile));
        unix.shutdown().await;
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn only_designated_enrolled_device_can_link_the_account() -> TestResult {
        use harw_node_transport::{NodeTransportClient, full_body};
        let temp = tempfile::tempdir()?;
        let mut config = injected_config(temp.path());
        let gateway = node("gateway", 1)?;
        let owner = node("owner-phone", 2)?;
        let guest = node("other-phone", 3)?;
        let mut peers = pinned(&owner.identity)?;
        peers.pin_identity(&guest.identity)?;
        config.provider_link_device = Some(DeviceId::try_from_str("owner-phone")?);
        let remote_dir = config.remote_dir();
        std::fs::create_dir_all(&remote_dir)?;
        for phone in [&owner, &guest] {
            DeviceRegistry::new(&remote_dir).enroll(&DeviceRecord {
                node_id: phone.id.clone(),
                device: DeviceId::try_from_str(phone.id.as_str())?,
                tenant: TenantId::try_from_str("tenant")?,
                tier: PermissionTier::Operator,
                revoked: false,
                label: "phone".into(),
                approve_optin: false,
            })?;
        }
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(peers),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        for (phone, expected) in [
            (&guest, http::StatusCode::FORBIDDEN),
            (&owner, http::StatusCode::BAD_REQUEST),
        ] {
            let mut client = NodeTransportClient::connect(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &phone.local,
                &gateway.id,
                &pinned(&gateway.identity)?,
            )
            .await?;
            let request = http::Request::post("/v1/provider-link/chatgpt")
                .header("host", "gateway")
                .body(full_body("invalid"))?;
            assert_eq!(client.send_request(request).await?.status(), expected);
        }
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_enrolled_device_lists_sessions_over_the_node_transport_and_revocation_cuts_it()
    -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut config = injected_config(temp.path());
        config.revocation_poll = Duration::from_millis(50);
        let gateway = node("gateway", 1)?;
        let phone = node("phone", 2)?;
        let device = DeviceId::try_from_str("dev-1")?;
        // The registry lives in the remote directory; enrol the phone.
        let remote_dir = config.remote_dir();
        std::fs::create_dir_all(&remote_dir)?;
        DeviceRegistry::new(&remote_dir).enroll(&DeviceRecord {
            node_id: phone.id.clone(),
            device: device.clone(),
            tenant: TenantId::try_from_str("tenant-a")?,
            tier: PermissionTier::Operator,
            revoked: false,
            label: "phone".to_owned(),
            approve_optin: false,
        })?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            listener,
        )
        .await?;

        let port = dial(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        assert!(port.list().await?.is_empty());

        // Live revocation by the operator's file edit: the open connection is
        // cut and the next handshake is refused.
        DeviceRegistry::new(&remote_dir).mark_revoked(&device)?;
        let mut cut = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if port.list().await.is_err() {
                cut = true;
                break;
            }
        }
        assert!(cut, "the open connection of a revoked device is closed");
        drop(port);
        assert!(
            dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone
            )
            .await
            .is_err(),
            "a revoked device must not connect again"
        );
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn live_policy_edits_cut_old_authority_and_valid_registry_recovery_reconnects()
    -> TestResult {
        for change in [
            "tier",
            "tenant",
            "approval",
            "removed",
            "ambiguous-device",
            "ambiguous-node",
            "unreadable",
            "malformed",
            "node",
        ] {
            let temp = tempfile::tempdir()?;
            let mut config = injected_config(temp.path());
            config.revocation_poll = Duration::from_millis(10);
            let gateway = node("gateway-policy", 1)?;
            let phone = node("phone-policy", 2)?;
            let remote_dir = config.remote_dir();
            std::fs::create_dir_all(&remote_dir)?;
            let registry = DeviceRegistry::new(&remote_dir);
            let original = DeviceRecord {
                node_id: phone.id.clone(),
                device: DeviceId::try_from_str("dev-policy")?,
                tenant: TenantId::try_from_str("tenant-a")?,
                tier: PermissionTier::Owner,
                revoked: false,
                label: "phone".into(),
                approve_optin: true,
            };
            registry.enroll(&original)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let ingress = start_remote_with_driver(
                &config,
                Arc::new(NoopDriver),
                gateway.local.clone(),
                Arc::new(pinned(&phone.identity)?),
                listener,
            )
            .await?;
            let port = dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone,
            )
            .await?;
            assert!(port.list().await?.is_empty());
            let path = remote_dir.join("node-devices.conf");
            let mut changed = original.clone();
            match change {
                "tier" => changed.tier = PermissionTier::Observer,
                "tenant" => changed.tenant = TenantId::try_from_str("tenant-b")?,
                "approval" => changed.approve_optin = false,
                "node" => changed.node_id = NodeId::try_from_str("replacement-node")?,
                _ => {}
            }
            match change {
                "removed" => std::fs::remove_file(&path)?,
                "ambiguous-device" => {
                    changed.node_id = NodeId::try_from_str("another-node")?;
                    registry.enroll(&changed)?;
                }
                "ambiguous-node" => {
                    changed.device = DeviceId::try_from_str("another-device")?;
                    registry.enroll(&changed)?;
                }
                "unreadable" => {
                    std::fs::remove_file(&path)?;
                    std::fs::create_dir(&path)?;
                }
                "malformed" => {
                    std::fs::write(&path, format!("{}\nmalformed-row\n", original.render()))?
                }
                _ => std::fs::write(&path, format!("{}\n", changed.render()))?,
            }
            let cut = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if port.list().await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(cut.is_ok(), "stale authority survived {change}");
            drop(port);
            // Errors/removal are temporary policy invalidation, never a device ban.
            if path.is_dir() {
                std::fs::remove_dir(&path)?;
            }
            let mut recovered = original.clone();
            recovered.tier = PermissionTier::Observer;
            recovered.approve_optin = false;
            std::fs::write(&path, format!("{}\n", recovered.render()))?;
            let fresh = dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone,
            )
            .await?;
            assert!(
                fresh.list().await?.is_empty(),
                "fresh recovery failed after {change}"
            );
            ingress.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn pin_removal_cuts_live_authority_and_rejects_reconnect_until_restart() -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut config = RemoteServeConfig::new(temp.path(), temp.path(), temp.path());
        config.revocation_poll = Duration::from_millis(10);
        let remote_dir = config.remote_dir();
        std::fs::create_dir_all(&remote_dir)?;
        let gateway = node("gateway-pins", 1)?;
        let phone = node("phone-pins", 2)?;
        DeviceRegistry::new(&remote_dir).enroll(&DeviceRecord {
            node_id: phone.id.clone(),
            device: DeviceId::try_from_str("dev-pins")?,
            tenant: TenantId::try_from_str("tenant-a")?,
            tier: PermissionTier::Observer,
            revoked: false,
            label: "phone".into(),
            approve_optin: false,
        })?;
        let key: String = phone
            .identity
            .public_key
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let text = format!("{}|{key}\n", phone.id.as_str());
        let path = remote_dir.join(crate::session_listener::PEERS_FILE);
        std::fs::write(&path, &text)?;
        config.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            listener,
        )
        .await?;
        let port = dial(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        assert!(port.list().await?.is_empty());
        std::fs::remove_file(&path)?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if port.list().await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        std::fs::write(&path, &text)?;
        assert!(
            dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone
            )
            .await
            .is_err()
        );
        ingress.shutdown().await;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let restarted = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            listener,
        )
        .await?;
        assert!(
            dial(
                restarted.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &phone
            )
            .await?
            .list()
            .await?
            .is_empty()
        );
        restarted.shutdown().await;
        Ok(())
    }

    #[test]
    fn owner_pin_gate_requires_exact_bounded_unambiguous_file_and_latches_until_restart()
    -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut config = RemoteServeConfig::new(temp.path(), temp.path(), temp.path());
        std::fs::create_dir_all(config.remote_dir())?;
        let path = config
            .remote_dir()
            .join(crate::session_listener::PEERS_FILE);
        assert!(
            PeerPolicyGate::open(&config).is_err(),
            "missing pins must fail closed"
        );
        let phone = node("phone-pin", 2)?;
        let key: String = phone
            .identity
            .public_key
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let text = format!("{}|{key}\n", phone.id.as_str());
        std::fs::write(&path, &text)?;
        assert!(
            PeerPolicyGate::open(&config).is_err(),
            "unbound verifier must fail closed"
        );
        config.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
        let gate = PeerPolicyGate::open(&config)?;
        assert!(gate.current());
        let concurrent = PeerPolicyGate::open(&config)?;
        assert!(!concurrent.current_with(|| {
            // Another lookup detects a change while this lookup is reading.
            concurrent.stale.store(true, Ordering::Release);
            Ok(text.clone())
        }));
        std::fs::write(&path, format!("{text}{text}"))?;
        assert!(
            read_peer_pins(&path).is_err(),
            "duplicate node pins are ambiguous"
        );
        assert!(!gate.current());
        std::fs::write(&path, &text)?;
        assert!(!gate.current(), "restoring static trust requires a restart");
        let restarted = PeerPolicyGate::open(&config)?;
        assert!(restarted.current());
        let replacement = node("phone-pin", 3)?;
        let key: String = replacement
            .identity
            .public_key
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(&path, format!("{}|{key}\n", phone.id.as_str()))?;
        assert!(
            !restarted.current(),
            "changed key cannot keep static verifier authority"
        );
        std::fs::write(&path, vec![b'x'; POLICY_MAX_BYTES + 1])?;
        assert!(read_peer_pins(&path).is_err());
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        assert!(read_peer_pins(&path).is_err());
        Ok(())
    }

    #[test]
    fn creator_key_fingerprint_survives_unrelated_pin_addition_but_changes_on_rotation()
    -> TestResult {
        let phone = node("phone-history", 2)?;
        let other = node("other-history", 3)?;
        let replacement = node("phone-history", 4)?;
        let row = |identity: &NodeIdentity| {
            let key: String = identity
                .public_key
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{}|{key}\n", identity.node_id.as_str())
        };
        let original = crate::session_listener::peer_key_fingerprints(&row(&phone.identity));
        let unrelated = crate::session_listener::peer_key_fingerprints(&format!(
            "{}{}",
            row(&phone.identity),
            row(&other.identity)
        ));
        let rotated = crate::session_listener::peer_key_fingerprints(&row(&replacement.identity));
        assert_eq!(
            original.get(phone.id.as_str()),
            unrelated.get(phone.id.as_str())
        );
        assert_ne!(
            original.get(phone.id.as_str()),
            rotated.get(phone.id.as_str())
        );
        assert_eq!(
            original.get(phone.id.as_str()),
            Some(blake3::hash(&phone.identity.public_key).as_bytes())
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn owner_pins_refuse_symlinks() -> TestResult {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        std::fs::write(&target, "")?;
        let link = temp.path().join("pins");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(read_peer_pins(&link).is_err());
        Ok(())
    }

    /// A node whose key signs wrapped transcripts (what `AuthHubNodeSigner`
    /// produces in production).
    fn wrapped_node(name: &str, seed: u8) -> TestResult<TestNode> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).map_err(|_| "seed")?;
        let id = NodeId::try_from_str(name)?;
        let identity = NodeIdentity {
            node_id: id.clone(),
            public_key: key.public_key().as_ref().to_vec(),
            key_ref: format!("test-only/{name}"),
        };
        let local = LocalNode::new(
            identity.clone(),
            Arc::new(TranscriptWrappedSigner::new(SeedSigner(key))),
        );
        Ok(TestNode {
            id,
            identity,
            local,
        })
    }

    #[cfg(feature = "owner-placement-hub-onion")]
    #[ignore = "needs the live Tor network"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_chat_and_status_hub_use_independent_onion_routes() -> TestResult {
        use harw_cloud_gateway::owner_directory::OwnerDirectory;
        use harw_cloud_gateway::owner_ingress::{
            GrantFuture, HubSessionGrants, HubTransportIngress,
        };
        use harw_cloud_gateway::owner_liveness::HubOwnerRoutes;
        use harw_cloud_gateway::owner_placement_listener::serve_owner_placement_onion;
        use harw_cloud_gateway::owner_proof_exchange::PinnedOwnerPlacementProofExchange;
        use harw_cloud_gateway::route_admission::AttachKind;
        use harw_node_transport::{
            AuthenticatedPeer, ClientOptions, NodeTransportClient, NodeTransportServer,
            ServerOptions, UpgradeError, empty_body,
        };
        use harw_onion::{OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
        use harw_protocol::session_wire::CreateParams;

        struct NoStatusGrants;
        impl HubSessionGrants for NoStatusGrants {
            fn resolve<'a>(
                &'a self,
                _: &'a AuthenticatedPeer,
                _: &'a str,
                _: AttachKind,
            ) -> GrantFuture<'a> {
                Box::pin(async { None })
            }
        }

        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let chat = wrapped_node("live-fixture-chat", 11)?;
        let hub = wrapped_node("live-fixture-hub", 12)?;
        let phone = wrapped_node("live-fixture-phone", 13)?;
        let config = injected_config(root);
        std::fs::create_dir_all(config.remote_dir())?;
        enroll(&config, &phone, &TenantId::try_from_str("live-fixture")?)?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            chat.local,
            Arc::new(TranscriptWrappedVerifier::new(pinned(&phone.identity)?)),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let intake = ingress.intake();
        let chat_publication = OnionServer::launch_verified(
            OnionServerConfig::new(root.join("chat/state"), root.join("chat/cache")),
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, Duration::from_secs(30)).await;
                }
            },
        )
        .await?;
        let mut hub_config = OnionServerConfig::new(root.join("hub/state"), root.join("hub/cache"));
        let hub_locator = OnionServer::provision_identity(&hub_config)?;
        assert_ne!(chat_publication.locator().host(), hub_locator.host());
        hub_config.expected_locator = Some(hub_locator.clone());
        let hub_transport = NodeTransportServer::new(
            hub.local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(pinned(&phone.identity)?)),
            ServerOptions::default(),
        )?;
        let routes = HubOwnerRoutes::new(
            OwnerDirectory::provision(&root.join("owners"))?,
            |_: &str| None,
        );
        let hub_ingress = Arc::new(HubTransportIngress::new(routes, NoStatusGrants));
        let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
            root.join("phone/state"),
            root.join("phone/cache"),
        ))?);
        let proof_client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
            root.join("hub/outbound-state"),
            root.join("hub/outbound-cache"),
        ))?);
        let exchange = Arc::new(PinnedOwnerPlacementProofExchange::new_onion(
            hub.local,
            proof_client,
        ));
        let start_hub = || {
            let (stop, shutdown) = tokio::sync::oneshot::channel();
            let selected_hub = hub_locator.clone();
            let transport = hub_transport.clone();
            let config = hub_config.clone();
            let ingress = Arc::clone(&hub_ingress);
            let exchange = Arc::clone(&exchange);
            let task = tokio::spawn(async move {
                serve_owner_placement_onion(
                    transport,
                    config,
                    &selected_hub,
                    ingress,
                    exchange,
                    async {
                        let _ = shutdown.await;
                    },
                )
                .await
            });
            (stop, task)
        };
        let (stop, hub_task) = start_hub();
        let (chat_io, hub_io) = tokio::try_join!(
            async {
                wait_for_fixture_onion(&client, chat_publication.locator())
                    .await
                    .map_err(|error| format!("initial Chat Onion dial: {error}"))
            },
            async {
                wait_for_fixture_onion(&client, &hub_locator)
                    .await
                    .map_err(|error| format!("initial Status Hub Onion dial: {error}"))
            },
        )?;
        let mut options = ConnectOptions::new("isolated live Onion fixture");
        options.limits.hello_timeout = Duration::from_secs(45);
        let transport = ClientOptions::default();
        let chat_verifier = TranscriptWrappedVerifier::new(pinned(&chat.identity)?);
        let hub_verifier = TranscriptWrappedVerifier::new(pinned(&hub.identity)?);
        let (chat_connection, hub_connection) = tokio::try_join!(
            async {
                harw_session_remote::conn::connect_node_over(
                    chat_io,
                    &chat.id,
                    &phone.local,
                    &chat_verifier,
                    options,
                    &transport,
                )
                .await
                .map_err(|error| error.to_string())
            },
            async {
                NodeTransportClient::connect_over(
                    hub_io,
                    &phone.local,
                    &hub.id,
                    &hub_verifier,
                    &transport,
                )
                .await
                .map_err(|error| error.to_string())
            },
        )?;
        let port = RemotePort::new(chat_connection);
        let first = port.create(CreateParams::default()).await?;
        let (request, _) = harw_session_ws::upgrade::client_request("localhost")?;
        assert!(matches!(
            hub_connection.upgrade(request.map(|_| empty_body())).await,
            Err(UpgradeError::NotSwitched(403))
        ));

        let _ = stop.send(());
        hub_task.await??;
        let second = port.create(CreateParams::default()).await?;
        assert_ne!(first.session_id, second.session_id);

        // The previous publisher must have released its runtime and store.
        // Restart the exact pin while the original Chat connection stays open.
        let (stop, hub_task) = start_hub();
        let hub_io = wait_for_fixture_onion(&client, &hub_locator)
            .await
            .map_err(|error| format!("Status Hub Onion redial after restart: {error}"))?;
        let hub_connection = NodeTransportClient::connect_over(
            hub_io,
            &phone.local,
            &hub.id,
            &hub_verifier,
            &transport,
        )
        .await?;
        let (request, _) = harw_session_ws::upgrade::client_request("localhost")?;
        assert!(matches!(
            hub_connection.upgrade(request.map(|_| empty_body())).await,
            Err(UpgradeError::NotSwitched(403))
        ));
        let third = port.create(CreateParams::default()).await?;
        assert_ne!(second.session_id, third.session_id);
        let _ = stop.send(());
        hub_task.await??;
        drop(port);
        chat_publication.stop_and_join().await;
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_wrapped_fleet_connects_and_a_plain_peer_is_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = injected_config(temp.path());
        let gateway = wrapped_node("gateway", 1)?;
        let phone = wrapped_node("phone", 2)?;
        let plain = node("plain", 3)?;
        let remote_dir = config.remote_dir();
        std::fs::create_dir_all(&remote_dir)?;
        let registry = DeviceRegistry::new(&remote_dir);
        for (peer, device) in [(&phone, "dev-1"), (&plain, "dev-2")] {
            registry.enroll(&DeviceRecord {
                node_id: peer.id.clone(),
                device: DeviceId::try_from_str(device)?,
                tenant: TenantId::try_from_str("tenant-a")?,
                tier: PermissionTier::Operator,
                revoked: false,
                label: device.to_owned(),
                approve_optin: false,
            })?;
        }
        // The server pins both and verifies wrapped transcripts (fleet-wide).
        let mut peers = PinnedPeers::new();
        peers.pin_identity(&phone.identity)?;
        peers.pin_identity(&plain.identity)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(peers)),
            listener,
        )
        .await?;
        let client_verifier = TranscriptWrappedVerifier::new(pinned(&gateway.identity)?);
        let addr = ingress.addr().ok_or("test ingress has no TCP address")?;
        let connect = |peer: &TestNode| {
            let endpoint = NodeEndpoint {
                addr,
                expected_node: gateway.id.clone(),
            };
            let local = peer.local.clone();
            let verifier = client_verifier.clone();
            async move {
                connect_node(endpoint, &local, &verifier, ConnectOptions::new("t"))
                    .await
                    .map(RemotePort::new)
            }
        };
        assert!(connect(&phone).await?.list().await?.is_empty());
        // Exercise the attach connector with the pinned identity and a wrong alias pin.
        let endpoint = ingress
            .addr()
            .ok_or("test ingress has no TCP address")?
            .to_string();
        let attached = crate::attach_cmd::connect_authenticated_node(
            "lab",
            &endpoint,
            gateway.id.as_str(),
            &phone.local,
            &client_verifier,
            ConnectOptions::new("attach test"),
        )
        .await?;
        assert!(RemotePort::new(attached).list().await?.is_empty());
        assert!(
            crate::attach_cmd::connect_authenticated_node(
                "lab",
                &endpoint,
                "different-gateway",
                &phone.local,
                &client_verifier,
                ConnectOptions::new("wrong identity"),
            )
            .await
            .is_err()
        );
        // A key that signs the raw (unwrapped) transcript is refused in a
        // wrapped fleet, although it is pinned and enrolled.
        assert!(connect(&plain).await.is_err());
        ingress.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_unenrolled_node_is_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = injected_config(temp.path());
        let gateway = node("gateway", 1)?;
        let stranger = node("stranger", 3)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&stranger.identity)?),
            listener,
        )
        .await?;
        // Pinned by the transport but not enrolled in the device registry.
        assert!(
            dial(
                ingress.addr().ok_or("test ingress has no TCP address")?,
                &gateway,
                &stranger
            )
            .await
            .is_err()
        );
        ingress.shutdown().await;
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Sharing the profile's sessions (plan Welle 1, acceptance S4)
    // ---------------------------------------------------------------------

    /// The Tui entry requires an active UIA: the same fixture the runtime
    /// tests use (`<home>/profiles/default`).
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
            // The recording provider is injected; the catalog entry supplies
            // a context window large enough for the full gateway tool set.
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n\
             default_model = \"claude-haiku-4-5-20251001\"\n",
        )?;
        Ok(())
    }

    /// Shared-profile mode `continue` over `dir` (home = state = cwd).
    fn share_config(dir: &Path, tenant: &TenantId) -> RemoteServeConfig {
        let mut config = injected_config(dir);
        config.tier = PermissionTier::Operator;
        config.share = SharePlan {
            mode: ShareMode::Continue,
            tenant: Some(tenant.clone()),
            ..SharePlan::off()
        };
        config
    }

    fn enroll(config: &RemoteServeConfig, phone: &TestNode, tenant: &TenantId) -> TestResult {
        std::fs::create_dir_all(config.remote_dir())?;
        DeviceRegistry::new(&config.remote_dir()).enroll(&DeviceRecord {
            node_id: phone.id.clone(),
            device: DeviceId::try_from_str("dev-test-1")?,
            tenant: tenant.clone(),
            tier: PermissionTier::Operator,
            revoked: false,
            label: "phone".into(),
            approve_optin: false,
        })?;
        Ok(())
    }

    /// Like [`dial`], asking for the `projects` feature (a minor-3 app).
    async fn dial_projects(
        addr: SocketAddr,
        gateway: &TestNode,
        phone: &TestNode,
    ) -> Result<RemotePort, harw_session_remote::RemoteError> {
        let verifier = pinned(&gateway.identity)
            .map_err(|error| harw_session_remote::RemoteError::Connect(error.to_string()))?;
        let mut options = ConnectOptions::new("phone");
        options.features = vec![harw_protocol::session_wire::features::PROJECTS.to_owned()];
        let connection = connect_node(
            NodeEndpoint {
                addr,
                expected_node: gateway.id.clone(),
            },
            &phone.local,
            &verifier,
            options,
        )
        .await?;
        Ok(RemotePort::new(connection))
    }

    /// A canonical, existing project folder below `dir`.
    fn project_dir(dir: &Path, name: &str) -> TestResult<PathBuf> {
        let project = dir.join(name);
        std::fs::create_dir_all(&project)?;
        Ok(std::fs::canonicalize(project)?)
    }

    fn text_item(user: bool, text: &str) -> harw_protocol::TurnItem {
        use harw_protocol::{AssistantMessageItem, ContentPart, TurnItem, UserMessageItem};
        let content = vec![ContentPart::Text {
            text: text.to_owned(),
        }];
        if user {
            TurnItem::UserMessage(UserMessageItem {
                files: Vec::new(),
                file_context: String::new(),
                id: harw_types::ItemId::new(),
                content,
            })
        } else {
            TurnItem::AssistantMessage(AssistantMessageItem {
                id: harw_types::ItemId::new(),
                content,
                phase: None,
            })
        }
    }

    /// A TUI session in the profile store, written as `harw` writes it
    /// (`cli-session:` thread), with its meta bound to `project`. Returns
    /// the project key.
    async fn seed_tui_session(
        root: &Path,
        id: &SessionId,
        project: &Path,
        text: &str,
    ) -> TestResult<String> {
        use harw_core::{StateStore as _, TranscriptStateStore};
        let store = TranscriptStateStore::new(
            harw_session_store::TranscriptStore::new(root),
            crate::session_serve::cli_session_thread,
        );
        store.save_turn(id, &text_item(true, text)).await?;
        store
            .save_turn(id, &text_item(false, "earlier answer"))
            .await?;
        let key = harw_home::project::project_key(project);
        let bound = key.clone();
        harw_session_store::meta::update(root, id, |meta| {
            meta.turns = meta.turns.max(1);
            if meta.first_user_message.is_none() {
                meta.first_user_message = Some(text.to_owned());
            }
            meta.cwd = Some(project.to_path_buf());
            meta.project_root = Some(project.to_path_buf());
            meta.project_key = Some(bound);
        })?;
        Ok(key)
    }

    /// Fake driver that, like the core, writes the first transcript record
    /// of a new session into the profile store (`cli-session:` thread).
    struct ProfileWritingDriver {
        root: PathBuf,
    }

    impl TurnDriver for ProfileWritingDriver {
        fn prepare_execution(
            &self,
            _: &SessionId,
            _: harw_session_host::driver::ExecutionAdmission,
        ) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, id: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            let id = id.clone();
            Box::pin(async move {
                use harw_core::{StateStore as _, TranscriptStateStore};
                TranscriptStateStore::new(
                    harw_session_store::TranscriptStore::new(&self.root),
                    crate::session_serve::cli_session_thread,
                )
                .save_turn(&id, &text_item(true, "first words from the phone"))
                .await
                .map_err(|error| harw_session_host::HostError::Storage(error.to_string()))
            })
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

    /// Acceptance S4: a TUI session continued over the remote host hydrates
    /// from the profile store with the TUI's thread, so the model sees the
    /// earlier entries; nothing lands in the private remote store.
    #[tokio::test]
    async fn tui_session_continued_over_remote_host_sees_earlier_entries() -> TestResult {
        use harw_protocol::session_wire::{AttachParams, SubmitParams, SubmitResult};
        use harw_protocol::{SessionEvent, SessionFrame, TurnEvent};
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        write_fixture_uia(dir)?;
        let tenant = TenantId::try_from_str("tenant-test")?;
        let config = share_config(dir, &tenant);
        let gateway = node("gateway-share", 1)?;
        let phone = node("phone-share", 2)?;
        enroll(&config, &phone, &tenant)?;
        let root = crate::runtime_entry::profile_sessions_root(dir)?;
        let project = project_dir(dir, "proj")?;
        let id = SessionId::try_from_str("sess-a1")?;
        seed_tui_session(&root, &id, &project, "earlier-entry-marker").await?;

        let model = harw_core::RecordingModelProvider::new();
        let ingress = start_remote(
            &config,
            Arc::new(model.clone()),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let mobile = dial_projects(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let (ack, mut frames) = mobile
            .attach(AttachParams {
                session_id: id.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 50,
            })
            .await?;
        assert!(ack.head.durable > 0, "the TUI transcript is readable");
        let submitted = mobile
            .submit(SubmitParams {
                files: Vec::new(),
                session_id: id.clone(),
                text: "continue-from-phone".to_owned(),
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
        let request = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                // Context preparation and later rounds can bookend the actual
                // turn. Look through all recorded requests for the exact input.
                if let Some(request) = model.recorded().into_iter().find(|request| {
                    request.history.items().iter().any(|item| matches!(
                        item,
                        harw_protocol::TurnItem::UserMessage(message) if message.content.iter().any(|part| matches!(
                            part, harw_protocol::ContentPart::Text { text } if text == "continue-from-phone",
                        )),
                    ))
                }) {
                    return Ok(request);
                }
                match tokio::time::timeout(Duration::from_millis(100), frames.next()).await {
                    Ok(Ok(Some(frame))) => match frame.frame {
                        SessionFrame::Session(SessionEvent::SessionError { message, .. })
                        | SessionFrame::Session(SessionEvent::SessionFailed { reason: message, .. })
                        | SessionFrame::Turn(TurnEvent::TurnFailed { reason: message, .. }) => {
                            return Err(message);
                        }
                        _ => {}
                    },
                    Ok(Ok(None)) => return Err("the attachment ended before the model call".into()),
                    Ok(Err(error)) => return Err(error.to_string()),
                    Err(_) => {}
                }
            }
        })
        .await
        .map_err(|_| "the model never received the submitted turn")??;
        let history = format!("{:?}", request.history.items());
        assert!(
            history.contains("earlier-entry-marker"),
            "the model must see the TUI's earlier entries"
        );
        assert!(history.contains("continue-from-phone"));
        assert!(
            !config
                .remote_dir()
                .join(SESSIONS_DIR_NAME)
                .join("sess-a1.jsonl")
                .exists(),
            "a shared session never moves into the private remote store"
        );
        drop((mobile, frames));
        ingress.shutdown().await;
        Ok(())
    }

    /// Acceptance S4: a session the phone creates in a project is a normal
    /// profile session: `harw -r` discovers it, with its project.
    #[tokio::test]
    async fn phone_session_is_discoverable_with_project() -> TestResult {
        use harw_protocol::session_wire::CreateInParams;
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let tenant = TenantId::try_from_str("tenant-test")?;
        let config = share_config(dir, &tenant);
        let gateway = node("gateway-create", 1)?;
        let phone = node("phone-create", 2)?;
        enroll(&config, &phone, &tenant)?;
        let root = crate::runtime_entry::profile_sessions_root(dir)?;
        let project = project_dir(dir, "proj")?;
        // A known project: one TUI session already ran there.
        let key = seed_tui_session(
            &root,
            &SessionId::try_from_str("sess-a1")?,
            &project,
            "tui work",
        )
        .await?;

        let ingress = start_remote_with_driver(
            &config,
            Arc::new(ProfileWritingDriver { root: root.clone() }),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let mobile = dial_projects(
            ingress.addr().ok_or("test ingress has no TCP address")?,
            &gateway,
            &phone,
        )
        .await?;
        let created = mobile
            .create_in(CreateInParams {
                project_key: key.clone(),
                title: Some("from the phone".to_owned()),
            })
            .await?;
        assert_eq!(created.tenant.as_ref(), Some(&tenant));

        let discovered = crate::resume::discover_sessions(&root)?;
        let found = discovered
            .iter()
            .find(|session| session.id == created.session_id)
            .ok_or("the phone session is not discoverable from the TUI")?;
        let meta = found.meta.as_ref().ok_or("the phone session has no meta")?;
        assert_eq!(meta.project_key.as_deref(), Some(key.as_str()));
        assert_eq!(meta.project_root.as_deref(), Some(project.as_path()));
        drop(mobile);
        ingress.shutdown().await;
        Ok(())
    }

    /// Acceptance S4: the factory's per-session working directory is the
    /// session's checked project root; unknown sessions fall back (`None`).
    #[tokio::test]
    async fn session_runs_in_project_dir() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("sessions");
        std::fs::create_dir_all(&root)?;
        let project = project_dir(temp.path(), "proj")?;
        let id = SessionId::try_from_str("sess-a1")?;
        seed_tui_session(&root, &id, &project, "work here").await?;
        let index = Arc::new(FsProfileIndex::open(root, IndexOptions::default()));
        let resolve = workdir_resolver(index);
        assert_eq!(resolve(&id), Some(project));
        assert_eq!(resolve(&SessionId::try_from_str("sess-unknown")?), None);
        Ok(())
    }

    /// Regression guard: with sharing off the remote host keeps its private
    /// store and never touches the profile's sessions directory.
    #[tokio::test]
    async fn share_off_keeps_remote_store() -> TestResult {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let config = injected_config(dir);
        assert!(matches!(config.share.mode, ShareMode::Off));
        assert!(open_share(&config)?.is_none());
        assert_eq!(
            transcript_root(&config, None)?,
            config.remote_dir().join(SESSIONS_DIR_NAME)
        );
        let gateway = node("gateway-off", 1)?;
        let phone = node("phone-off", 2)?;
        let ingress = start_remote_with_driver(
            &config,
            Arc::new(NoopDriver),
            gateway.local.clone(),
            Arc::new(pinned(&phone.identity)?),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        assert!(config.remote_dir().join(SESSIONS_DIR_NAME).is_dir());
        assert!(
            !dir.join("profiles")
                .join("default")
                .join("sessions")
                .exists(),
            "share off must not create or use the profile store"
        );
        ingress.shutdown().await;
        Ok(())
    }

    /// Projects with their own memory exist only in the shared profile store.
    #[test]
    fn shared_profile_offers_project_memory() -> TestResult {
        let temp = tempfile::tempdir()?;
        let tenant = TenantId::try_from_str("tenant-test")?;
        let config = share_config(temp.path(), &tenant);
        let shared = open_share(&config)?.ok_or("sharing is on")?;
        assert!(ProfileIndex::project_memory(&*shared.index).is_some());
        Ok(())
    }

    /// Sharing without a tenant is a startup error, never a panic.
    #[test]
    fn share_without_tenant_is_an_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut config = injected_config(temp.path());
        config.share = SharePlan {
            mode: ShareMode::Read,
            tenant: None,
            ..SharePlan::off()
        };
        assert!(open_share(&config).is_err());
        Ok(())
    }

    /// New devices of a running gateway.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    mod live_additions {
        use super::*;
        use crate::device_access::{IDENTITY_TAKEN, LocalOwner, RESTART_REQUIRED};
        use harw_node_transport::LivePinnedPeers;
        use harw_protocol::{
            SessionFrame, TurnEvent,
            device_access::{Approval, Choice, DecidedBy, Enrollment, Reply, Term},
            session_wire::{AttachParams, CreateParams, SubmitParams, SubmitResult},
        };
        use harw_session_host::{HostError, driver::DriverEvent};
        use harw_types::{ThreadId, TurnId};
        use tokio::sync::Notify;

        fn row(node: &TestNode) -> String {
            format!(
                "{}|{}",
                node.id.as_str(),
                data_encoding::HEXLOWER.encode(&node.identity.public_key)
            )
        }

        /// A configuration bound to `text`, as after a start with this file.
        fn bind(config: &mut RemoteServeConfig, text: &str) -> LivePinnedPeers {
            let live = LivePinnedPeers::new(crate::session_listener::parse_peers(text).0);
            config.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
            config.live_peers = Some(LivePeers(live.clone()));
            live
        }

        /// A gate over one pinned phone. The file has no final line break.
        struct Fixture {
            _temp: tempfile::TempDir,
            config: RemoteServeConfig,
            path: PathBuf,
            text: String,
            live: LivePinnedPeers,
        }

        impl Fixture {
            fn new() -> TestResult<Self> {
                let temp = tempfile::tempdir()?;
                let mut config = RemoteServeConfig::new(temp.path(), temp.path(), temp.path());
                private_dir(&config.remote_dir())?;
                let path = config
                    .remote_dir()
                    .join(crate::session_listener::PEERS_FILE);
                let text = format!("# owner pins\n{}", row(&node("phone", 2)?));
                fixture_key(&path, text.as_bytes())?;
                let live = bind(&mut config, &text);
                Ok(Self {
                    _temp: temp,
                    config,
                    path,
                    text,
                    live,
                })
            }

            fn read(&self) -> TestResult<String> {
                Ok(std::fs::read_to_string(&self.path)?)
            }
        }

        fn add(gate: &PeerPolicyGate, new: &TestNode) -> Result<(), String> {
            gate.commit_addition(&new.id, &new.identity.public_key)
        }

        #[test]
        fn additions_extend_file_gate_and_verifier_together() -> TestResult {
            let mut f = Fixture::new()?;
            let gate = PeerPolicyGate::open(&f.config)?;
            let (tablet, laptop) = (node("tablet", 3)?, node("laptop", 4)?);
            gate.check_addition(&tablet.id, &tablet.identity.public_key)?;
            assert_eq!(f.read()?, f.text, "a check writes nothing");
            assert!(!f.live.is_known(&tablet.id));

            add(&gate, &tablet)?;
            assert!(gate.current());
            add(&gate, &laptop)?;
            // A repeated call finds everything done.
            add(&gate, &tablet)?;
            assert!(gate.current());
            let text = format!("{}\n{}\n{}\n", f.text, row(&tablet), row(&laptop));
            assert_eq!(f.read()?, text);
            for new in [&tablet, &laptop] {
                assert!(f.live.is_known(&new.id));
                assert_eq!(
                    gate.fingerprint(new.id.as_str()),
                    node_key_fingerprint(&new.identity.public_key)
                );
            }
            // The next start accepts the same file.
            bind(&mut f.config, &text);
            assert!(PeerPolicyGate::open(&f.config)?.current());
            Ok(())
        }

        #[test]
        fn a_taken_node_or_key_is_refused_without_a_write() -> TestResult {
            let f = Fixture::new()?;
            let gate = PeerPolicyGate::open(&f.config)?;
            let (gateway, hub) = (node("gateway", 1)?, node("hub", 5)?);
            gate.reserve(
                &gateway.id,
                node_key_fingerprint(&gateway.identity.public_key),
            );
            gate.reserve(&hub.id, None);
            for taken in [
                node("phone", 3)?,
                node("another-phone", 2)?,
                node("gateway", 6)?,
                node("another-gateway", 1)?,
                node("hub", 7)?,
            ] {
                assert_eq!(
                    gate.check_addition(&taken.id, &taken.identity.public_key),
                    Err(IDENTITY_TAKEN.to_owned())
                );
                assert_eq!(add(&gate, &taken), Err(IDENTITY_TAKEN.to_owned()));
            }
            let short = NodeId::try_from_str("short-key")?;
            assert!(gate.commit_addition(&short, &[1; 32]).is_err());
            assert_eq!(f.read()?, f.text);
            assert!(gate.current());
            Ok(())
        }

        #[test]
        fn a_foreign_edit_blocks_until_a_restart_also_after_an_own_addition() -> TestResult {
            for own_first in [false, true] {
                let mut f = Fixture::new()?;
                let gate = PeerPolicyGate::open(&f.config)?;
                if own_first {
                    add(&gate, &node("tablet", 3)?)?;
                    assert!(gate.current());
                }
                let before = f.read()?;
                let edited = format!("{}\n# edited\n", before.trim_end());
                std::fs::write(&f.path, &edited)?;
                // The addition itself notices the edit and keeps it.
                assert_eq!(
                    add(&gate, &node("laptop", 4)?),
                    Err(RESTART_REQUIRED.to_owned())
                );
                assert_eq!(f.read()?, edited);
                assert!(!gate.current());
                std::fs::write(&f.path, &before)?;
                assert!(!gate.current());
                assert!(add(&gate, &node("laptop", 4)?).is_err());
                assert_eq!(f.read()?, before);
                bind(&mut f.config, &before);
                let restarted = PeerPolicyGate::open(&f.config)?;
                add(&restarted, &node("laptop", 4)?)?;
                assert!(restarted.current());
            }
            Ok(())
        }

        #[test]
        fn without_live_pins_an_addition_waits_for_a_restart() -> TestResult {
            let mut f = Fixture::new()?;
            // As for an embedded gateway or one with mounted agent tools.
            f.config.live_peers = None;
            let gate = PeerPolicyGate::open(&f.config)?;
            let tablet = node("tablet", 3)?;
            assert_eq!(
                gate.check_addition(&tablet.id, &tablet.identity.public_key),
                Err(RESTART_REQUIRED.to_owned())
            );
            assert_eq!(add(&gate, &tablet), Err(RESTART_REQUIRED.to_owned()));
            assert_eq!(f.read()?, f.text);
            assert!(gate.current());
            Ok(())
        }

        #[test]
        fn no_concurrent_reader_sees_a_half_finished_addition() -> TestResult {
            let f = Fixture::new()?;
            let gate = PeerPolicyGate::open(&f.config)?;
            let devices = (10..20)
                .map(|seed| node(&format!("device-{seed}"), seed))
                .collect::<TestResult<Vec<_>>>()?;
            let done = AtomicBool::new(false);
            let (added, steady) = std::thread::scope(|scope| {
                let readers: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut steady = true;
                            while !done.load(Ordering::Acquire) {
                                steady &= gate.current();
                            }
                            steady && gate.current()
                        })
                    })
                    .collect();
                let added: Result<(), String> = devices.iter().try_for_each(|new| add(&gate, new));
                done.store(true, Ordering::Release);
                let steady = readers
                    .into_iter()
                    .all(|reader| reader.join().unwrap_or(false));
                (added, steady)
            });
            added?;
            assert!(steady, "a reader lost the pins during an addition");
            assert_eq!(gate.fingerprints().len(), 1 + devices.len());
            Ok(())
        }

        /// Runs one turn until the test ends it.
        #[derive(Default)]
        struct HeldDriver {
            started: Notify,
            finish: Notify,
        }

        impl TurnDriver for HeldDriver {
            // This test double performs no privileged runtime/tool effects.
            fn prepare_execution(
                &self,
                _: &SessionId,
                _: harw_session_host::driver::ExecutionAdmission,
            ) -> DriverFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn run_turn(
                &self,
                input: TurnInput,
                mut cancel: CancelSignal,
                sink: Arc<dyn EventSink>,
            ) -> DriverFuture<'_, TurnOutcome> {
                Box::pin(async move {
                    sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                        turn_id: TurnId::new(),
                        thread_id: ThreadId::from_str(input.session_id.as_str()),
                    }));
                    self.started.notify_one();
                    tokio::select! {
                        _ = cancel.wait_for(|cancel| *cancel) => Ok(TurnOutcome::Interrupted),
                        () = self.finish.notified() => Ok(TurnOutcome::Completed),
                    }
                })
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

        /// Repeat a call of the local owner while a short lock is busy.
        fn settled<T>(call: impl Fn() -> Result<T, HostError>) -> Result<T, HostError> {
            for _ in 0..100 {
                match call() {
                    Err(HostError::Busy(_)) => std::thread::sleep(Duration::from_millis(50)),
                    other => return other,
                }
            }
            call()
        }

        /// What the owner does on the machine of the running gateway.
        fn approve(home: &Path, new: &Enrollment) -> Result<(), String> {
            let text = |error: HostError| error.to_string();
            let owner = LocalOwner::open(home, DecidedBy::Local).map_err(text)?;
            let choice = Choice::Approve(Approval {
                term: Term::Seconds(86_400),
                role: Some(PermissionTier::Operator),
                approvals: false,
                assistant: None,
            });
            let Reply::Row { row, .. } = settled(|| owner.propose(new.clone())).map_err(text)?
            else {
                return Err("the request was not recorded".into());
            };
            let Reply::Reviewed { review, .. } =
                settled(|| owner.review(row.id.clone(), row.revision, choice.clone()))
                    .map_err(text)?
            else {
                return Err("the request was not reviewed".into());
            };
            settled(|| owner.decide(row.id.clone(), row.revision, choice.clone(), review))
                .map_err(text)
                .map(drop)
        }

        /// A connection that the gateway really serves.
        async fn connected(addr: SocketAddr, gateway: &TestNode, new: &TestNode) -> bool {
            match dial(addr, gateway, new).await {
                Ok(port) => port.list().await.is_ok(),
                Err(_) => false,
            }
        }

        #[tokio::test]
        async fn an_approved_device_connects_while_another_answer_keeps_running() -> TestResult {
            let limit = Duration::from_secs(30);
            let pause = Duration::from_millis(50);
            let temp = tempfile::tempdir()?;
            let home = temp.path().canonicalize()?.join("home");
            let remote = remote_state_dir(&home)?;
            private_dir(&remote)?;
            fixture_key(
                &home.join("config.toml"),
                b"[session_listener]\nnode_id = \"gateway-live\"\n[admin]\ntenant = \"tenant-live\"\n",
            )?;
            let gateway = node("gateway-live", 1)?;
            let phone = node("phone-live", 2)?;
            // The node ID of a new device follows from its key.
            let key = node("tablet", 3)?.identity.public_key;
            let id = blake3::hash(&key).to_hex();
            let tablet = node(
                &format!("phone-{}", id.as_str().get(..32).ok_or("node ID")?),
                3,
            )?;
            let mut config =
                RemoteServeConfig::new(remote.parent().ok_or("state")?, &home, temp.path());
            config.revocation_poll = Duration::from_millis(10);
            let pins = row(&phone) + "\n";
            fixture_key(
                &remote.join(crate::session_listener::PEERS_FILE),
                pins.as_bytes(),
            )?;
            let live = bind(&mut config, &pins);
            let registry = DeviceRegistry::new(&remote);
            fixture_key(
                registry.path(),
                b"phone-live|dev-live|tenant-live|operator|active|Phone\n",
            )?;
            let driver = Arc::new(HeldDriver::default());
            let ingress = start_remote_with_driver(
                &config,
                driver.clone(),
                gateway.local.clone(),
                Arc::new(live),
                TcpListener::bind("127.0.0.1:0").await?,
            )
            .await?;
            let addr = ingress.addr().ok_or("test ingress has no TCP address")?;

            // The phone waits for an answer.
            let port = dial(addr, &gateway, &phone).await?;
            let session_id = port.create(CreateParams::default()).await?.session_id;
            let (ack, mut frames) = port
                .attach(AttachParams {
                    session_id: session_id.clone(),
                    from: None,
                    profile: Default::default(),
                    tail_items: 1,
                })
                .await?;
            let submitted = port
                .submit(SubmitParams {
                    session_id,
                    text: "hello".into(),
                    expect_head: ack.head,
                    client_msg_id: "held-turn".into(),
                    force: false,
                    images: Vec::new(),
                    files: Vec::new(),
                    rewind_before: None,
                })
                .await?;
            assert!(matches!(submitted, SubmitResult::Accepted { .. }));
            tokio::time::timeout(limit, driver.started.notified()).await?;
            assert!(!connected(addr, &gateway, &tablet).await);

            let new = Enrollment {
                label: "tablet".into(),
                node: tablet.id.clone(),
                public_key_hex: data_encoding::HEXLOWER.encode(&key),
            };
            let owner_home = home.clone();
            tokio::task::spawn_blocking(move || approve(&owner_home, &new)).await??;
            tokio::time::timeout(limit, async {
                while !connected(addr, &gateway, &tablet).await {
                    tokio::time::sleep(pause).await;
                }
            })
            .await?;

            // An ended role closes only its own connections, and a renewal
            // needs no restart.
            let device = DeviceId::try_from_str(tablet.id.as_str())?;
            let open = dial(addr, &gateway, &tablet).await?;
            assert!(open.list().await.is_ok());
            registry.set_role_end(&device, Some(1))?;
            tokio::time::timeout(limit, async {
                while open.list().await.is_ok() {
                    tokio::time::sleep(pause).await;
                }
            })
            .await?;
            assert!(!connected(addr, &gateway, &tablet).await);
            registry.set_role(&device, PermissionTier::Observer, Some(4_000_000_000))?;
            tokio::time::timeout(limit, async {
                while !connected(addr, &gateway, &tablet).await {
                    tokio::time::sleep(pause).await;
                }
            })
            .await?;

            // The first connection and its answer never noticed any of it.
            assert!(port.list().await.is_ok());
            driver.finish.notify_one();
            tokio::time::timeout(limit, async {
                loop {
                    match frames.next().await {
                        Ok(Some(frame)) => match frame.frame {
                            SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => return Ok(()),
                            SessionFrame::Turn(
                                TurnEvent::TurnFailed { .. } | TurnEvent::TurnAborted { .. },
                            ) => return Err("the answer was cut off"),
                            _ => {}
                        },
                        _ => return Err("the attachment was cut off"),
                    }
                }
            })
            .await??;
            drop((port, open, frames));
            ingress.shutdown().await;
            Ok(())
        }
    }
}
