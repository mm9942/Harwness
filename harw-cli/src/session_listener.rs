//! `harw gateway` wiring of the own-cloud (remote) session ingress.
//!
//! # Description
//! Builds everything [`crate::session_serve_remote::start_remote`] needs from
//! `[session_listener]` (global-only, default off) and `[infrastructure]`:
//!
//! - **Node identity:** the long-term ML-DSA-65 key lives in the AuthHub as
//!   `harw.node-identity/<node_id>`; this process never sees the private half.
//!   [`HubSign`] adapts `AuthHubClient::sign` to the transport's
//!   `AuthHubSign` seam, `AuthHubNodeSigner` wraps the handshake transcript
//!   and verifies every hub signature against the published public key
//!   (self-check) before it is used.
//! - **Trust store:** pinned peer keys from `node-peers.conf`; peers are
//!   verified through `TranscriptWrappedVerifier` (the wrapped form is a
//!   fleet-wide setting, see `harw-node-transport`).
//! - **Authorisation:** enrolled devices come from `node-devices.conf`
//!   (`harw-node-listener`); a valid key alone never admits anyone.
//! - **Bind:** loopback unless `allow_non_loopback = true`.
//!
//! # Files (operator-written, `<profile>/session-host/remote/`)
//! ```text
//! node-peers.conf     node_id|public_key_hex      # pinned node keys (1952-byte ML-DSA-65, hex)
//! node-devices.conf   node_id|device|tenant|tier|status|label[|approve]
//! ```
//! Malformed lines are ignored and logged, never repaired into a grant.
//! Marking a device `revoked` in `node-devices.conf` revokes it live (the
//! gateway scans the file; see `session_serve_remote`).
//!
//! # Onion ingress (`onion = true`, needs the `onion` cargo feature)
//! After the TCP ingress is up, `harw-onion` publishes a Tor v3 onion service
//! whose accepted streams feed the SAME node listener (`StreamIntake`): TLS 1.3
//! plus the node handshake and the device registry still authenticate every
//! peer. Tor is a transport only and provides no identity.
//! ```text
//! <onion_dir>/state    # arti state incl. keystore (stable .onion), 0700
//! <onion_dir>/cache    # arti cache, 0700
//! <onion_dir>/locator  # canonical `<host>.onion:<port>` + newline, 0600
//! ```
//! `onion_dir` defaults to `<profile>/session-host/onion`. The full address is
//! only written to the locator file; it is never printed or logged.
//!
//! # Required transport class (`required_transport`)
//! The operator can demand a minimum class for accepted connections. It
//! travels on the [`LocalNode`] shared by the TCP and the Client Onion
//! ingress, and `harw-node-transport` checks it on each authenticated
//! connection before the first application byte. A class above remote TLS is
//! one this listener can never reach and fails [`plan`]. Unset, nothing changes.
//!
//! Failure to start is a hard error of `harw gateway` (the option is explicit
//! and global-only), never a silent fallback.
//!
//! # Connection status
//! On Unix the running listener serves one [`ConnectionSnapshot`] per
//! connection on `<profile>/session-host/remote/status/connections.sock`
//! (directory 0700, socket 0600, kernel check of the peer uid). It reads no
//! input and grants nothing. `harw node connections` prints it. A published
//! descriptor is Arti's local view and never counts as reachable: only a
//! request that arrived through the Onion service proves that. A gateway with
//! only the internal Onion service has no such socket, and a socket that
//! cannot be opened costs one warning, never the gateway.

#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[path = "session_listener_internal_probe.rs"]
mod internal_probe;
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
pub(crate) use internal_probe::{ManagedProbePair, managed_backup_probe, recipient_journal};
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
pub(crate) use internal_probe::{
    MemoryPins, MemoryRoute, memory_source_pins, open_memory_route, open_peer_route, peer_accept,
};
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[path = "session_listener_internal_probe/attempt_journal.rs"]
pub(crate) mod attempt_journal;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "onion")]
use std::time::Duration;

use harw_config::{RequiredTransportToml, SessionListenerSection};
use harw_core::ModelProvider;
use harw_infra_client::{AuthHubClient, KeyRef};
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LivePinnedPeers, LocalNode, NodeIdentity, PinnedPeers,
    SignFuture, SignerError, TranscriptWrappedVerifier, TransportClass,
};
use harw_session_host::index::ShareMode;
use harw_types::{DeviceId, NodeId, PermissionTier};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::session_serve_remote::{
    CloudServiceKeys, DirectOwnerStatusInstance, RemoteIngress, RemoteServeConfig,
    direct_owner_placement_requested, private_remote_writer_requested,
    private_writer_creation_receipts_requested, private_writer_readiness_requested,
    start_remote_ingress,
};

/// File name of the pinned peer keys inside the remote state directory.
pub const PEERS_FILE: &str = "node-peers.conf";
/// AuthHub namespace of node identity keys.
pub(crate) const NODE_IDENTITY_NAMESPACE: &str = "harw.node-identity";
/// Directory name of the onion state below the session-host state directory.
pub const ONION_DIR: &str = "onion";
/// File name of the canonical locator inside the onion directory.
pub const ONION_LOCATOR_FILE: &str = "locator";
/// Virtual `config.get` key that carries the gateway's onion locator (empty without onion).
pub const ONION_LOCATOR_KEY: &str = "gateway.onion_locator";

static ONION_LOCATOR: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// The canonical locator of this process's onion service, once it is published.
#[must_use]
pub fn onion_locator() -> Option<String> {
    ONION_LOCATOR.read().ok()?.clone()
}

#[cfg(feature = "onion")]
pub(crate) fn project_onion_locator(locator: Option<&harw_onion::OnionLocator>) {
    if let Ok(mut current) = ONION_LOCATOR.write() {
        *current = locator.map(ToString::to_string);
    }
}

/// How long to wait for the onion service to become reachable.
/// Node-handshake bound for connections arriving over Tor.
#[cfg(feature = "onion")]
const ONION_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// [`AuthHubSign`] over the AuthHub client (the orphan rule forbids a direct
/// impl in this crate on the client type).
pub struct HubSign(pub AuthHubClient);

impl AuthHubSign for HubSign {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        key_id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            let key = KeyRef::latest(namespace, key_id)
                .map_err(|_| SignerError::new("invalid AuthHub key reference"))?;
            // No hub detail, no payload: only a fixed message.
            self.0
                .sign(&key, &message)
                .await
                .map_err(|_| SignerError::new("AuthHub sign request failed"))
        })
    }
}

/// Decodes lowercase/uppercase hex; `None` for odd length or a bad digit.
pub(crate) fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// Parses `node-peers.conf` into the trust store. A line is
/// `node_id|public_key_hex`; `#` starts a comment. Lines that do not parse or
/// whose key is not a valid pin are skipped (and counted by the caller via
/// the returned `skipped`), never partially applied.
#[must_use]
pub fn parse_peers(text: &str) -> (PinnedPeers, usize) {
    let mut peers = PinnedPeers::new();
    let mut skipped = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parsed = line.split_once('|').and_then(|(node, key)| {
            Some((
                NodeId::try_from_str(node.trim()).ok()?,
                decode_hex(key.trim())?,
            ))
        });
        let pinned = parsed.is_some_and(|(node, key)| peers.pin(node, key).is_ok());
        if !pinned {
            skipped += 1;
        }
    }
    (peers, skipped)
}

/// Full BLAKE3 fingerprints of owner-pinned public keys, for persisted creator
/// binding. The source must be the exact validated verifier startup snapshot.
pub(crate) fn peer_key_fingerprints(text: &str) -> std::collections::BTreeMap<String, [u8; 32]> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((node, key)) = line.split_once('|') else {
            continue;
        };
        let (Ok(id), Some(bytes)) = (NodeId::try_from_str(node.trim()), decode_hex(key.trim()))
        else {
            continue;
        };
        if PinnedPeers::new().pin(id, bytes.clone()).is_err() {
            continue;
        }
        out.insert(node.trim().to_owned(), *blake3::hash(&bytes).as_bytes());
    }
    out
}

/// Resolves the listen address; a non-loopback bind needs the explicit
/// opt-in.
///
/// # Errors
/// An unparsable address or a non-loopback address without opt-in.
pub fn resolve_listen(section: &SessionListenerSection) -> Result<SocketAddr, String> {
    let addr: SocketAddr = section
        .listen
        .parse()
        .map_err(|error| format!("[session_listener] listen `{}`: {error}", section.listen))?;
    if !addr.ip().is_loopback() && !section.allow_non_loopback {
        return Err(format!(
            "[session_listener] listen `{addr}` is not loopback; set allow_non_loopback = true to allow it"
        ));
    }
    Ok(addr)
}

pub(crate) fn parse_tier(raw: &str) -> Result<PermissionTier, String> {
    match raw {
        "observer" => Ok(PermissionTier::Observer),
        "operator" => Ok(PermissionTier::Operator),
        "maintainer" => Ok(PermissionTier::Maintainer),
        "owner" => Ok(PermissionTier::Owner),
        other => Err(format!(
            "[session_listener] tier `{other}` must be observer|operator|maintainer|owner"
        )),
    }
}

/// Upper bound of `share_legacy_rows`.
const MAX_SHARE_LEGACY_ROWS: u32 = 1000;

/// Validated sharing settings of TUI sessions (pure; no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharePlan {
    /// `off` (default), `read` or `continue`.
    pub mode: ShareMode,
    /// `Some` exactly when `mode != Off`.
    pub tenant: Option<harw_types::TenantId>,
    /// Legacy rows for clients without the `projects` feature.
    pub legacy_rows: usize,
    /// `share_since` at 00:00 UTC.
    pub since: Option<jiff::Timestamp>,
    /// Syntactically checked (absolute, no `.`/`..`); canonicalised later.
    pub roots: Vec<PathBuf>,
    /// `share_new_project_root` (absolute, no `.`/`..`); only set in mode `continue`.
    pub new_project_root: Option<PathBuf>,
}

impl SharePlan {
    /// Sharing disabled.
    #[must_use]
    pub fn off() -> Self {
        Self {
            mode: ShareMode::Off,
            tenant: None,
            legacy_rows: 100,
            since: None,
            roots: Vec::new(),
            new_project_root: None,
        }
    }
}

/// Validates the five `share_*` keys.
fn plan_share(section: &SessionListenerSection) -> Result<SharePlan, String> {
    let raw_mode = section.share_profile_sessions.as_str();
    let mode = ShareMode::parse(raw_mode).ok_or_else(|| {
        format!("[session_listener] share_profile_sessions `{raw_mode}` must be off|read|continue")
    })?;
    let tenant = match (mode, section.share_tenant.as_deref()) {
        (ShareMode::Off, _) => None,
        (_, None) => {
            return Err(
                "[session_listener] share_tenant is required when share_profile_sessions is not off"
                    .to_owned(),
            );
        }
        (_, Some(raw)) => Some(
            harw_types::TenantId::try_from_str(raw)
                .map_err(|error| format!("[session_listener] share_tenant: {error}"))?,
        ),
    };
    if section.share_legacy_rows > MAX_SHARE_LEGACY_ROWS {
        return Err("[session_listener] share_legacy_rows must be at most 1000".to_owned());
    }
    let since = section
        .share_since
        .as_deref()
        .map(|raw| {
            let bad = || "[session_listener] share_since must be a date YYYY-MM-DD".to_owned();
            if raw.len() != 10 {
                return Err(bad());
            }
            let date: jiff::civil::Date = raw.parse().map_err(|_| bad())?;
            date.to_zoned(jiff::tz::TimeZone::UTC)
                .map(|zoned| zoned.timestamp())
                .map_err(|_| bad())
        })
        .transpose()?;
    let mut roots = Vec::with_capacity(section.share_roots.len());
    for raw in &section.share_roots {
        let path = PathBuf::from(raw);
        if !path.is_absolute() || raw.split('/').any(|part| part == "." || part == "..") {
            return Err(
                "[session_listener] share_roots entries must be absolute paths without `.` or `..`"
                    .to_owned(),
            );
        }
        roots.push(path);
    }
    let new_project_root = match section.share_new_project_root.as_deref() {
        None => None,
        Some(raw) => {
            let path = PathBuf::from(raw);
            if !path.is_absolute() || raw.split('/').any(|part| part == "." || part == "..") {
                return Err(
                    "[session_listener] share_new_project_root must be an absolute path without `.` or `..`"
                        .to_owned(),
                );
            }
            matches!(mode, ShareMode::Continue).then_some(path)
        }
    };
    Ok(SharePlan {
        mode,
        tenant,
        legacy_rows: section.share_legacy_rows as usize,
        since,
        roots,
        new_project_root,
    })
}

/// Validated settings derived from the section (pure; no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerPlan {
    /// Address to bind.
    pub addr: Option<SocketAddr>,
    /// This gateway's node id.
    pub node: NodeId,
    /// Sandbox tier of remote sessions.
    pub tier: PermissionTier,
    /// Device actor to bind to newly issued requests, if configured.
    pub approval_device: Option<DeviceId>,
    /// Device permitted to link the gateway provider account.
    pub provider_link_device: Option<DeviceId>,
    /// Whether to publish an onion service for the same listener.
    pub onion: bool,
    /// Absolute onion directory override (`None`: `<state>/onion`).
    pub onion_dir: Option<PathBuf>,
    /// Sharing of TUI sessions (default off).
    pub share: SharePlan,
    /// Minimum transport class of accepted connections, if required.
    pub required_transport: Option<TransportClass>,
}

impl ListenerPlan {
    /// Apply the static listener policy once, before building the session factory.
    pub(crate) fn apply_device_policy(&self, config: &mut RemoteServeConfig) {
        config.tier = self.tier;
        config.approval_device = self.approval_device.clone();
        config.provider_link_device = self.provider_link_device.clone();
    }
}

/// The transport class named by the operator configuration.
pub(crate) fn transport_class(required: RequiredTransportToml) -> TransportClass {
    match required {
        RequiredTransportToml::InProcess => TransportClass::InProcess,
        RequiredTransportToml::KernelIpc => TransportClass::KernelIpc,
        RequiredTransportToml::EncryptedIpc => TransportClass::EncryptedIpc,
        RequiredTransportToml::RemoteTls => TransportClass::RemoteTls,
        RequiredTransportToml::RecipientE2ee => TransportClass::RecipientE2ee,
    }
}

/// Validates `[session_listener]`.
///
/// # Errors
/// The first invalid or missing value.
pub fn plan(section: &SessionListenerSection) -> Result<ListenerPlan, String> {
    if section.onion_only && !section.onion {
        return Err("[session_listener] onion_only requires onion = true".to_owned());
    }
    let addr = (!section.onion_only)
        .then(|| resolve_listen(section))
        .transpose()?;
    let node = section
        .node_id
        .as_deref()
        .ok_or_else(|| "[session_listener] node_id is required".to_owned())
        .and_then(|raw| {
            NodeId::try_from_str(raw)
                .map_err(|error| format!("[session_listener] node_id: {error}"))
        })?;
    let approval_device = section
        .approval_device
        .as_deref()
        .map(|raw| {
            DeviceId::try_from_str(raw)
                .map_err(|error| format!("[session_listener] approval_device: {error}"))
        })
        .transpose()?;
    let onion_dir = match section.onion_dir.as_deref() {
        None => None,
        Some(_) if !section.onion => {
            return Err("[session_listener] onion_dir requires onion = true".to_owned());
        }
        Some(raw) => {
            let dir = PathBuf::from(raw);
            if !dir.is_absolute() {
                return Err("[session_listener] onion_dir must be an absolute path".to_owned());
            }
            // Checked on the raw text: `Path::components` drops interior `.`
            // segments, so `/var/./onion` would slip through a component check.
            if raw.split('/').any(|part| part == "." || part == "..") {
                return Err(
                    "[session_listener] onion_dir must not contain `.` or `..` components"
                        .to_owned(),
                );
            }
            Some(dir)
        }
    };
    if section.onion && !cfg!(all(unix, feature = "onion")) {
        return Err(
            "[session_listener] onion = true needs a harw build with the `onion` cargo feature"
                .to_owned(),
        );
    }
    let required_transport = section.required_transport.map(transport_class);
    if let Some(required) = required_transport
        && required > TransportClass::RemoteTls
    {
        return Err(format!(
            "[session_listener] required_transport `{required}` cannot be met: the listener \
             authenticates peers over remote TLS, which is not recipient end-to-end encryption"
        ));
    }
    Ok(ListenerPlan {
        addr,
        node,
        tier: parse_tier(&section.tier)?,
        approval_device,
        provider_link_device: section
            .provider_link_device
            .as_deref()
            .map(DeviceId::try_from_str)
            .transpose()
            .map_err(|error| format!("[session_listener] provider_link_device: {error}"))?,
        onion: section.onion,
        onion_dir,
        share: plan_share(section)?,
        required_transport,
    })
}

// A hosted Fleet Worker and a read-only workspace each reserve a full
// Internal share. A custom-sized probe can coexist with either. Its two
// dimensions and the candidate slot are checked once its pins are loaded.
fn check_additional_publishers(workspace: bool, fleet: bool, internal: bool) -> Result<(), String> {
    if u8::from(workspace) + u8::from(fleet) + u8::from(internal) > 1 {
        return Err(
            "workspace, Fleet and fixed Internal publishers require independent Onion capacity"
                .into(),
        );
    }
    Ok(())
}

/// Starts the remote ingress from configuration.
///
/// # Errors
/// An invalid section, a missing AuthHub, a key that does not verify, an
/// unreadable peers file or a bind failure.
pub async fn start_from_config(
    section: &SessionListenerSection,
    infrastructure: Option<&harw_config::infrastructure_toml::InfrastructureSection>,
    state_dir: &Path,
    home: &Path,
    cwd: &Path,
    model: Arc<dyn ModelProvider>,
    #[cfg(target_os = "linux")] dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
) -> Result<RemoteIngress, String> {
    let plan = plan(section)?;
    let internal_probe_config = std::env::var_os("HARW_INTERNAL_PROBE_CONFIG");
    let child_info_config = std::env::var_os("HARW_SEALED_CHILD_INFO_CONFIG");
    let active_attempts = std::env::var_os("HARW_INTERNAL_ATTEMPT_DIRECTORY");
    let child_info_broker_config = std::env::var_os("HARW_AGENT_INTERNAL_BROKER_CONFIG");
    if child_info_broker_config.is_some()
        && (!plan.onion
            || internal_probe_config.is_none()
            || !cfg!(all(
                target_os = "linux",
                feature = "onion-child-info-broker"
            )))
    {
        return Err(
            "sealed ChildInfo broker requires the independent Internal Onion configuration".into(),
        );
    }
    if (child_info_config.is_some() || active_attempts.is_some())
        && (!plan.onion
            || internal_probe_config.is_none()
            || !cfg!(all(target_os = "linux", feature = "onion-internal-probe")))
    {
        return Err(
            "sealed ChildInfo requires the independent Internal Onion probe configuration".into(),
        );
    }
    let configured_rollover = std::env::var_os("HARW_ONION_ROLLOVER_CONFIG").is_some();
    if configured_rollover && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion"))) {
        return Err("managed Client Onion rollover requires Linux with Onion enabled".into());
    }
    if internal_probe_config.is_some()
        && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-internal-probe")))
    {
        return Err(
            "HARW_INTERNAL_PROBE_CONFIG requires Linux, onion-internal-probe and onion = true"
                .into(),
        );
    }
    if std::env::var_os("HARW_AGENT_INTERNAL_ROLLOVER_CONFIG").is_some()
        && internal_probe_config.is_none()
    {
        return Err(
            "managed Internal Onion rollover requires its independent probe settings".into(),
        );
    }
    let direct_owner_status_instance = DirectOwnerStatusInstance::from_gateway_environment()?;
    let direct_owner_placement = direct_owner_placement_requested()?;
    let private_remote_writer = private_remote_writer_requested()?;
    let private_writer_creation_receipts = private_writer_creation_receipts_requested()?;
    let private_writer_readiness = private_writer_readiness_requested()?;
    let fleet_worker_config = std::env::var_os("HARW_FLEET_WORKER_CONFIG");
    if fleet_worker_config.is_some()
        && (!plan.onion
            || private_remote_writer
            || !cfg!(all(target_os = "linux", feature = "onion-fleet")))
    {
        return Err(
            "a fleet worker needs the ordinary Linux SessionHost gateway and client Onion listener"
                .into(),
        );
    }
    if private_writer_readiness && (!private_writer_creation_receipts || !private_remote_writer) {
        return Err(
            "HARW_PRIVATE_WRITER_READINESS requires the isolated writer and creation receipts"
                .into(),
        );
    }
    if private_writer_creation_receipts && !private_remote_writer {
        return Err(
            "HARW_PRIVATE_WRITER_CREATE_RECEIPTS requires HARW_PRIVATE_REMOTE_WRITER=1".into(),
        );
    }
    if direct_owner_placement && direct_owner_status_instance.is_none() {
        return Err(
            "HARW_DIRECT_OWNER_PLACEMENT requires HARW_DIRECT_OWNER_STATUS_INSTANCE".into(),
        );
    }
    let infrastructure = infrastructure
        .ok_or_else(|| "[session_listener] needs [infrastructure] (AuthHub)".to_owned())?;
    let client = crate::secret_store::authhub_client(infrastructure)?;
    let agent_tools_requested = match std::env::var("HARW_R18_AGENT_TOOLS") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) if value == "0" => false,
        Ok(value) if value == "1" && cfg!(all(unix, feature = "onion-agent-tools")) => true,
        Ok(value) if value == "1" => {
            return Err("agent tools need the onion-agent-tools build feature".into());
        }
        _ => return Err("HARW_R18_AGENT_TOOLS must be 0 or 1".into()),
    };
    check_additional_publishers(
        agent_tools_requested,
        fleet_worker_config.is_some(),
        std::env::var_os("HARW_AGENT_INTERNAL_CONFIG").is_some(),
    )?;
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    if !configured_rollover && let Some(path) = fleet_worker_config.as_deref() {
        crate::fleet_cmd::require_independent_control(Path::new(path))?;
    }
    // Hold all selected Onion handlers until the last publisher and its
    // policy have been mounted. A failed startup drops the closed gate.
    #[cfg(all(unix, feature = "onion"))]
    let (release, startup) =
        if plan.onion && (agent_tools_requested || fleet_worker_config.is_some()) {
            let (release, gate) = InitialOnionDispatch::closed();
            (Some(release), gate)
        } else {
            (None, InitialOnionDispatch::default())
        };
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    let agent_tools = if agent_tools_requested {
        let human_onion = plan.onion.then(|| {
            plan.onion_dir
                .clone()
                .unwrap_or_else(|| state_dir.join(ONION_DIR))
        });
        Some(
            crate::session_serve_remote::agent_tools::ConfiguredAgentTools::load(
                &state_dir.join("remote"),
                human_onion,
                client.clone(),
                startup.clone(),
            )
            .await?,
        )
    } else {
        None
    };

    let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, plan.node.as_str())
        .map_err(|error| format!("node identity key reference: {error}"))?;
    let public_key = client
        .public_key(&key)
        .await
        .map_err(|_| "could not read the node identity public key from the AuthHub".to_owned())?
        .into_vec();
    let signer = AuthHubNodeSigner::new(Arc::new(HubSign(client)), &plan.node)
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|error| format!("node signer: {error}"))?;
    let local = LocalNode::new(
        NodeIdentity {
            node_id: plan.node.clone(),
            public_key,
            key_ref: format!("{NODE_IDENTITY_NAMESPACE}/{}", plan.node.as_str()),
        },
        Arc::new(signer),
    )
    .with_required_transport(plan.required_transport);

    let terminal_config = std::env::var_os("HARW_ONION_TERMINAL_CONFIG");
    if terminal_config.is_some()
        && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-terminal")))
    {
        return Err(
            "HARW_ONION_TERMINAL_CONFIG requires the Linux onion-terminal build and Onion listener"
                .into(),
        );
    }
    let operator_command_config = std::env::var_os("HARW_ONION_OPERATOR_COMMAND_CONFIG");
    if operator_command_config.is_some()
        && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-operator-command")))
    {
        return Err("HARW_ONION_OPERATOR_COMMAND_CONFIG requires Linux, the onion-operator-command build, and the client Onion listener".into());
    }
    if std::env::var_os("HARW_ONION_ROLLOVER_CONFIG").is_some()
        && (!plan.onion
            || !cfg!(all(target_os = "linux", feature = "onion"))
            || private_remote_writer
            || plan.provider_link_device.is_some())
    {
        return Err("managed Onion rollover requires the Linux client session listener with generation-fenced routes".into());
    }
    let mut config = RemoteServeConfig::new(state_dir, home, cwd);
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    {
        config.agent_tools = agent_tools;
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        config.dod_watch = dod_watch;
    }
    #[cfg(all(target_os = "linux", not(feature = "onion")))]
    let _ = dod_watch;
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    {
        config.terminal_config = terminal_config.map(PathBuf::from);
    }
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    {
        config.operator_command_config = operator_command_config.map(PathBuf::from);
    }
    plan.apply_device_policy(&mut config);
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if plan.onion {
        // This is a separate operator choice. Approval or provider linking
        // alone never enables remote profile writes.
        if let Some(raw) = std::env::var_os("HARW_UIA_MODEL_OWNER_DEVICE") {
            config.uia_model_owner = Some(
                raw.to_str()
                    .and_then(|value| DeviceId::try_from_str(value).ok())
                    .ok_or("invalid UIA model Owner device")?,
            );
        }
    }
    config.share = plan.share.clone();
    config.cloud_keys = CloudServiceKeys::from_gateway_environment();
    config.direct_owner_status_instance = direct_owner_status_instance;
    config.direct_owner_placement = direct_owner_placement;
    config.private_remote_writer = private_remote_writer;
    config.private_writer_creation_receipts = private_writer_creation_receipts;
    config.private_writer_readiness = private_writer_readiness;
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    {
        config.owner_onion_ingress = plan.onion;
    }
    let remote_dir = state_dir.join("remote");
    // Approved roles and new devices that the last process could not complete.
    // Before the pins are read, so that this start already includes them.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        let (home, remote) = (home.to_owned(), remote_dir.clone());
        let own_key = harw_node_transport::node_key_fingerprint(&local.identity.public_key);
        let applied = tokio::task::spawn_blocking(move || {
            crate::session_serve_remote::device_join::apply_waiting_at_start(
                &home, &remote, own_key,
            )
        })
        .await;
        if !matches!(applied, Ok(Ok(()))) {
            tracing::warn!("approved device changes could not be completed at start");
        }
    }
    let peers_text = crate::session_serve_remote::read_peer_pins(&remote_dir.join(PEERS_FILE))?;
    config.peer_pins_digest = Some(*blake3::hash(peers_text.as_bytes()).as_bytes());
    let (peers, skipped) = parse_peers(&peers_text);
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "session_listener: ignored malformed lines in {PEERS_FILE}"
        );
    }
    // The gateway may add a new device to these pins while it runs.
    let live_peers = LivePinnedPeers::new(peers);
    let verifier = Arc::new(TranscriptWrappedVerifier::new(live_peers.clone()));
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let rollover =
        crate::onion_rollover::ConfiguredRollover::load(&local.identity, verifier.as_ref())?;
    #[cfg(all(
        target_os = "linux",
        feature = "onion",
        feature = "direct-owner-placement"
    ))]
    {
        config.owner_observer_client_authority = rollover
            .as_ref()
            .map(crate::onion_rollover::ConfiguredRollover::client_observer_authority_fingerprint);
    }
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let mut internal_probe = match internal_probe_config.as_ref() {
        Some(path) => {
            Some(internal_probe::prepare(Path::new(&path), infrastructure, &local.identity).await?)
        }
        None => None,
    };
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(probe) = &internal_probe {
        if crate::embedded_uia::gateway_selected() && probe.has_trial() {
            return Err("embedded gateway requires a fixed Internal enrollment".into());
        }
        let client_candidate = match &rollover {
            Some(client) => client.has_candidate_proposal()?,
            None => false,
        };
        probe.check_inventory(client_candidate, release.is_some())?;
    }
    #[cfg(unix)]
    let status_broker = child_info_broker_config.clone().map(PathBuf::from);
    #[cfg(all(target_os = "linux", feature = "onion-child-info-broker"))]
    if let Some(path) = child_info_broker_config {
        let prepared = internal_probe
            .take()
            .ok_or("ChildInfo broker requires the configured Internal Onion owner")?;
        internal_probe = Some(prepared.mount_broker(PathBuf::from(path)).await?);
    }
    #[cfg(target_os = "linux")]
    let legacy_fence = if plan.onion && !configured_rollover {
        Some(crate::onion_identity::publication_fence::ClientPublicationFence::legacy(&remote_dir)?)
    } else {
        None
    };
    #[cfg(all(unix, feature = "onion"))]
    let internal = if let Some(settings) = crate::onion_internal::Settings::load()? {
        if internal_probe_config.is_some() {
            return Err("Select one independent Internal Onion configuration".into());
        }
        Some(
            crate::onion_internal::PreparedService::prepare(
                home,
                settings,
                Some(infrastructure),
                Some(&local.identity),
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if crate::agent_tool_policy::mounted::enable_requested()? {
        if private_remote_writer || agent_tools_requested {
            return Err("Internal readonly agent tools require the ordinary hosted session owner and an independent route".into());
        }
        let prepared = internal
            .as_ref()
            .ok_or("agent tools need the independently pinned internal Onion publisher")?;
        let key = blake3::Hash::from_bytes(prepared.local_key_fingerprint()).to_hex();
        let key = key
            .as_str()
            .parse::<harw_types::ContentDigest>()
            .map_err(|_| "invalid internal processor key fingerprint")?;
        config.mounted_agent_tools = crate::agent_tool_policy::mounted::MountedLeases::load(
            &remote_dir,
            prepared.local_node_id().clone(),
            key,
            &local.identity,
            |node, fingerprint| prepared.admits_peer_pin(node, fingerprint),
        )?;
    }
    // An embedded gateway is bound to its exact pin file, and mounted agent
    // tools end for good when it changes. There a new device needs a restart.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if !crate::embedded_uia::gateway_selected() && config.mounted_agent_tools.is_none() {
        config.live_peers = Some(crate::session_serve_remote::LivePeers(live_peers));
    }
    let listener = if let Some(addr) = plan.addr {
        Some(
            TcpListener::bind(addr)
                .await
                .map_err(|error| format!("session listener bind {addr}: {error}"))?,
        )
    } else {
        None
    };
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    let fleet_identity = local.identity.clone();
    #[cfg(all(unix, feature = "onion"))]
    let fixed_client = if plan.onion && !configured_rollover {
        use crate::onion_identity::{
            client::{Operation, Service, prepare},
            sealed::Authority,
        };
        let path = plan
            .onion_dir
            .clone()
            .unwrap_or_else(|| state_dir.join(ONION_DIR));
        let authority = Authority::client(&local.identity)?;
        // Probe mode may only reuse a pre-existing, independently pinned client.
        let operation =
            if internal_probe_config.is_some() || crate::embedded_uia::gateway_selected() {
                Operation::Existing
            } else {
                Operation::Startup
            };
        let root = home.to_owned();
        Some(
            tokio::task::spawn_blocking(move || {
                prepare(&root, &path, &authority, Service::Client, operation)
            })
            .await
            .map_err(|_| "Client Onion identity check interrupted")??,
        )
    } else {
        None
    };
    #[cfg(all(
        target_os = "linux",
        any(feature = "eop-client-gateway", feature = "eop-dual-plane")
    ))]
    crate::embedded_uia::profiled::gateway_pins(
        &local.identity,
        &peers_text,
        fixed_client.as_ref(),
    )?;
    let mut ingress = start_remote_ingress(&config, model, local, verifier, listener).await?;
    // Before the publishers, so a slow first Tor start can be watched.
    #[cfg(unix)]
    let board = start_connection_status(
        &mut ingress,
        &remote_dir,
        status_broker,
        [
            (CLIENT_SERVICE, plan.onion),
            (
                INTERNAL_SERVICE,
                internal_probe_config.is_some()
                    || std::env::var_os("HARW_AGENT_INTERNAL_CONFIG").is_some(),
            ),
            (FLEET_SERVICE, fleet_worker_config.is_some()),
            (WORKSPACE_SERVICE, agent_tools_requested),
        ],
    );
    #[cfg(all(unix, not(feature = "onion")))]
    drop(board);
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(probe) = &mut internal_probe
        && let Err(error) = probe.mount_owner_services(
            home,
            &remote_dir,
            ingress.host.clone(),
            private_remote_writer,
        )
    {
        ingress.shutdown().await;
        return Err(error);
    }
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(directory) = active_attempts {
        let result = match (internal_probe.as_ref(), ingress.child_info_core.clone()) {
            (Some(probe), Some(core)) => {
                probe.register_live_attempts(PathBuf::from(directory), ingress.host.clone(), core)
            }
            _ => Err("dynamic Internal operations require the running owner".into()),
        };
        match result {
            Ok(registration) => ingress.attach(registration),
            Err(error) => {
                ingress.shutdown().await;
                return Err(error);
            }
        }
    }
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(path) = child_info_config {
        let result = match (internal_probe.as_ref(), ingress.child_info_core.clone()) {
            (Some(probe), Some(core)) => {
                probe
                    .register_child_info(PathBuf::from(path), ingress.host.clone(), core)
                    .await
            }
            _ => Err("sealed ChildInfo requires its configured Internal Onion owner".into()),
        };
        match result {
            Ok(registration) => ingress.attach(Box::new(registration)),
            Err(error) => {
                ingress.shutdown().await;
                return Err(error);
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    let internal =
        if let (true, Some(leases)) = (internal.is_some(), config.mounted_agent_tools.as_ref()) {
            let directory = match leases.bind(Arc::new(ingress.host.clone())) {
                Ok(directory) => directory,
                Err(error) => {
                    ingress.shutdown().await;
                    return Err(error);
                }
            };
            let handler = Arc::new(harw_node_listener::agent_tools::RemoteToolsHandler::new(
                directory,
            ));
            internal.map(|prepared| prepared.with_remote_tools(handler))
        } else {
            internal
        };

    #[cfg(all(unix, feature = "onion"))]
    let separate_internal = internal.is_some();
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let rollover = if let Some(internal) = internal {
        if let Err(error) = publish_configured_services(
            &mut ingress,
            fixed_client.as_ref(),
            internal,
            rollover,
            &remote_dir,
            &board,
        )
        .await
        {
            ingress.shutdown().await;
            return Err(error);
        }
        None
    } else {
        rollover
    };
    #[cfg(all(unix, not(target_os = "linux"), feature = "onion"))]
    if let Some(internal) = internal {
        if let Err(error) =
            publish_configured_services(&mut ingress, fixed_client.as_ref(), internal, &board).await
        {
            ingress.shutdown().await;
            return Err(error);
        }
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if let Some(rollover) = rollover {
        let intake = ingress.intake();
        let outcome: Result<(), String> = async {
            #[cfg(feature = "onion-internal-probe")]
            if let Some(probe) = internal_probe.take() {
                let pair = internal_probe::launch_managed_pair(
                    rollover,
                    intake,
                    probe,
                    &remote_dir,
                    startup.clone(),
                )
                .await?;
                board.watch_pair(pair.initial_statuses(), true);
                ingress.attach(Box::new(pair));
                return Ok(());
            }
            let active = rollover.active_spec()?;
            let manager = harw_onion::OnionServiceManager::new(
                if release.is_some() {
                    crate::onion_internal::DUAL_LIMITS
                } else {
                    harw_onion::OnionAggregateLimits {
                        circuits: 40,
                        streams: 40,
                    }
                },
                [active.clone()],
            )
            .map_err(|_| "Client Onion publication inventory is invalid")?;
            let controller = rollover
                .launch(manager, intake, active, &remote_dir, startup.clone())
                .await?;
            board.watch(CLIENT_SERVICE, controller.initial_status(), true);
            ingress.attach_rollover(controller);
            Ok(())
        }
        .await;
        if let Err(error) = outcome {
            ingress.shutdown().await;
            return Err(error);
        }
    }
    #[cfg(all(unix, feature = "onion"))]
    if plan.onion && !configured_rollover && !separate_internal {
        let intake = ingress.intake();
        let result: Result<(), String> = async {
            let pin = fixed_client
                .as_ref()
                .ok_or("missing verified Client Onion identity")?;
            #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
            if let Some(probe) = internal_probe {
                if probe.has_trial() || release.is_some() {
                    let pair = internal_probe::launch_managed_internal_pair(
                        pin,
                        intake,
                        probe,
                        startup.clone(),
                    )
                    .await?;
                    board.watch_pair(pair.initial_statuses(), true);
                    ingress.attach(Box::new(pair));
                } else {
                    let pair = internal_probe::launch_pair(pin, intake, probe).await?;
                    board.watch_pair(pair.initial_statuses(), false);
                    ingress.attach(Box::new(pair));
                }
                return Ok(());
            }
            let mut spec = prepared_managed_client(pin)?;
            if release.is_none() {
                spec.config = pin.config.clone();
            }
            let id = spec.id.clone();
            let manager =
                harw_onion::OnionServiceManager::new(crate::onion_internal::DUAL_LIMITS, [spec])
                    .map_err(|error| error.to_string())?;
            let publisher =
                start_onion(pin, intake, &manager, &id, startup.clone(), Some(&board)).await?;
            ingress.attach_onion(publisher);
            Ok(())
        }
        .await;
        if let Err(error) = result {
            ingress.shutdown().await;
            return Err(error);
        }
    }
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    if let Some(path) = fleet_worker_config.map(PathBuf::from)
        && let Err(error) = ingress
            .attach_fleet_worker(home, &remote_dir, &path, &fleet_identity, startup)
            .await
    {
        ingress.shutdown().await;
        return Err(error);
    }
    #[cfg(all(unix, feature = "onion"))]
    if let Some(release) = release
        && let Err(error) = ingress.release_additional_publishers(release)
    {
        ingress.shutdown().await;
        return Err(error);
    }
    #[cfg(all(unix, feature = "onion"))]
    if let Some(pin) = fixed_client {
        ingress.attach(Box::new(pin));
    }
    #[cfg(target_os = "linux")]
    if let Some(fence) = legacy_fence {
        ingress.attach(Box::new(fence));
    }
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    ingress.start_owner_reporter();
    Ok(ingress)
}

#[cfg(all(unix, feature = "onion"))]
pub(crate) type OnionPublicationStatus =
    tokio::sync::watch::Receiver<harw_onion::OnionPublisherStatus>;

#[cfg(all(unix, feature = "onion"))]
pub(crate) const ONION_STARTUP_TIMEOUT: Duration = Duration::from_secs(600);

/// The caller keeps each publisher's status read-locked for this short
/// commit. Retirement of any one of the launches must also fence the commit.
#[cfg(all(unix, feature = "onion"))]
pub(crate) fn release_onion_group(
    release: &tokio::sync::watch::Sender<bool>,
    client: &harw_onion::OnionPublisherStatus,
    peer: &harw_onion::OnionPublisherStatus,
    probe: Option<&harw_onion::OnionPublisherStatus>,
) -> Result<(), String> {
    use harw_onion::{OnionPlane, OnionPublisherStatus::Published};

    let error = "an Onion publisher changed before initial dispatch";
    let (Published(client), Published(peer)) = (client, peer) else {
        return Err(error.into());
    };
    if client.plane() != OnionPlane::Client || peer.plane() != OnionPlane::Internal {
        return Err(error.into());
    }
    let publish = || {
        if release.is_closed() {
            return None;
        }
        release.send_modify(|open| {
            project_onion_locator(Some(client.locator()));
            *open = true;
        });
        Some(())
    };
    let ready = || match probe {
        None => publish(),
        Some(Published(probe))
            if probe.plane() == OnionPlane::Internal && !probe.same_launch(peer) =>
        {
            probe.with_live(publish)?
        }
        _ => None,
    };
    client
        .with_live(|| peer.with_live(ready).flatten())
        .flatten()
        .ok_or_else(|| error.into())
}

/// A one-time gate for initial Onion publication.
#[cfg(all(unix, feature = "onion"))]
#[derive(Clone, Default, Debug)]
pub(crate) struct InitialOnionDispatch(Option<tokio::sync::watch::Receiver<bool>>);

#[cfg(all(unix, feature = "onion"))]
impl InitialOnionDispatch {
    pub(crate) fn closed() -> (tokio::sync::watch::Sender<bool>, Self) {
        let (release, ready) = tokio::sync::watch::channel(false);
        (release, Self(Some(ready)))
    }

    // With a third publisher, a probe pair must wait for both
    // publications without admitting either of them on its own.
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    fn for_probe_pair(self) -> (Option<tokio::sync::watch::Sender<bool>>, Self) {
        if self.0.is_some() {
            (None, self)
        } else {
            let (release, gate) = Self::closed();
            (Some(release), gate)
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.0.as_ref().is_none_or(|ready| *ready.borrow())
    }

    pub(crate) async fn wait(&self) -> bool {
        let Some(mut ready) = self.0.clone() else {
            return true;
        };
        let opened = ready.wait_for(|ready| *ready).await.is_ok();
        opened
    }
}

#[cfg(all(unix, feature = "onion"))]
fn publication_failed(status: &harw_onion::OnionPublisherStatus) -> bool {
    use harw_onion::OnionPublisherStatus::{Failed, Stopped};
    matches!(status, Failed(_) | Stopped)
}

#[cfg(all(unix, feature = "onion"))]
pub(crate) async fn release_initial_internal_onion(
    release: tokio::sync::watch::Sender<bool>,
    mut status: OnionPublicationStatus,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    use harw_onion::OnionPublisherStatus::Published;

    let current = tokio::time::timeout_at(
        deadline,
        status.wait_for(|state| {
            publication_failed(state)
                || matches!(state, Published(publication) if publication.is_live())
        }),
    )
    .await
    .map_err(|_| "internal Onion publisher did not become ready".to_owned())?
    .map_err(|_| "internal Onion publisher stopped during startup".to_owned())?;
    if let Published(publication) = &*current
        && publication.with_live(|| release.send(true).is_ok()) == Some(true)
    {
        return Ok(());
    }
    Err("internal Onion publisher stopped during startup".to_owned())
}

#[cfg(all(unix, feature = "onion"))]
pub(crate) async fn start_client_with_initial_peer<T, E: Into<String>>(
    launch: impl std::future::Future<Output = Result<T, E>>,
    internal: Option<&OnionPublicationStatus>,
    deadline: tokio::time::Instant,
) -> Result<T, String> {
    let Some(mut internal) = internal.cloned() else {
        return launch.await.map_err(Into::into);
    };
    tokio::select! {
        biased;
        _ = internal.wait_for(publication_failed) => Err("internal Onion publisher stopped during dual startup".into()),
        () = tokio::time::sleep_until(deadline) => Err("dual Onion publishers did not become ready".into()),
        result = launch => result.map_err(Into::into),
    }
}

#[cfg(all(unix, feature = "onion"))]
pub(crate) async fn wait_for_initial_onion_pair(
    release: Option<tokio::sync::watch::Sender<bool>>,
    mut client: OnionPublicationStatus,
    mut internal: OnionPublicationStatus,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    use harw_onion::OnionPublisherStatus::Published;

    tokio::time::timeout_at(deadline, async {
        loop {
            {
                let client = client.borrow_and_update();
                let internal = internal.borrow_and_update();
                if publication_failed(&client) || publication_failed(&internal) {
                    return Err("an Onion publisher stopped during dual startup".to_owned());
                }
                if matches!(&*client, Published(publication) if publication.is_live())
                    && matches!(&*internal, Published(publication) if publication.is_live())
                {
                    if let Some(release) = &release {
                        release_onion_group(release, &client, &internal, None)?;
                    }
                    return Ok(());
                }
            }
            tokio::select! {
                result = client.changed() => result.map_err(|_| "client Onion publisher stopped during dual startup".to_owned())?,
                result = internal.changed() => result.map_err(|_| "internal Onion publisher stopped during dual startup".to_owned())?,
            }
        }
    })
    .await
    .map_err(|_| "dual Onion publishers did not become ready".to_owned())?
}

#[cfg(all(unix, feature = "onion"))]
async fn publish_configured_services(
    ingress: &mut RemoteIngress,
    fixed_client: Option<&crate::onion_identity::client::Prepared>,
    internal: crate::onion_internal::PreparedService,
    #[cfg(target_os = "linux")] rollover: Option<crate::onion_rollover::ConfiguredRollover>,
    #[cfg(target_os = "linux")] remote_dir: &Path,
    board: &ConnectionBoard,
) -> Result<(), String> {
    use harw_onion::OnionServiceManager;

    let deadline = tokio::time::Instant::now() + ONION_STARTUP_TIMEOUT;
    let (release, startup) = InitialOnionDispatch::closed();
    #[cfg(target_os = "linux")]
    if let Some(rollover) = rollover {
        let active = rollover.active_spec()?;
        let manager = OnionServiceManager::new(
            crate::onion_internal::DUAL_LIMITS,
            [active.clone(), internal.spec.clone()],
        )
        .map_err(|error| error.to_string())?;
        let gate = startup.clone();
        let publisher = internal.start_with_gate(&manager, move || gate.is_open())?;
        let internal_status = publisher.status();
        board.watch(INTERNAL_SERVICE, internal_status.clone(), false);
        ingress.attach_onion(publisher);
        let controller = start_client_with_initial_peer(
            rollover.launch(manager, ingress.intake(), active, remote_dir, startup),
            Some(&internal_status),
            deadline,
        )
        .await?;
        let client_status = controller.initial_status();
        board.watch(CLIENT_SERVICE, client_status.clone(), true);
        ingress.attach_rollover(controller);
        return wait_for_initial_onion_pair(
            Some(release),
            client_status,
            internal_status,
            deadline,
        )
        .await;
    }
    let mut specs = vec![internal.spec.clone()];
    let client = if let Some(pin) = fixed_client {
        let spec = prepared_managed_client(pin)?;
        let id = spec.id.clone();
        specs.push(spec);
        Some((pin, id))
    } else {
        None
    };
    let manager = OnionServiceManager::new(crate::onion_internal::DUAL_LIMITS, specs)
        .map_err(|error| error.to_string())?;
    let gate = startup.clone();
    let internal_supervisor = internal.start_with_gate(&manager, move || gate.is_open())?;
    let internal_status = internal_supervisor.status();
    board.watch(INTERNAL_SERVICE, internal_status.clone(), false);
    ingress.attach_onion(internal_supervisor);
    if let Some((pin, id)) = client {
        let publisher = start_client_with_initial_peer(
            start_onion(pin, ingress.intake(), &manager, &id, startup, Some(board)),
            Some(&internal_status),
            deadline,
        )
        .await?;
        let client_status = publisher.status();
        ingress.attach_onion(publisher);
        wait_for_initial_onion_pair(Some(release), client_status, internal_status, deadline).await
    } else {
        release_initial_internal_onion(release, internal_status, deadline).await
    }
}

#[cfg(all(test, target_os = "linux", feature = "onion-agent-tools"))]
pub(crate) async fn start_static_chat_for_workspace_test(
    dir: &Path,
    intake: harw_node_listener::StreamIntake,
    startup: InitialOnionDispatch,
) -> Result<harw_onion::OnionSupervisor, String> {
    let pin = test_client_identity(dir)?;
    let spec = prepared_managed_client(&pin)?;
    let id = spec.id.clone();
    let manager = harw_onion::OnionServiceManager::new(crate::onion_internal::DUAL_LIMITS, [spec])
        .map_err(|error| error.to_string())?;
    start_onion(&pin, intake, &manager, &id, startup, None).await
}

#[cfg(all(test, unix, feature = "onion"))]
fn test_client_identity(dir: &Path) -> Result<crate::onion_identity::client::Prepared, String> {
    use crate::onion_identity::{
        client::{Operation, Service, prepare},
        sealed::Authority,
    };
    let home = dir.parent().ok_or("no test custody root")?;
    prepare(
        home,
        dir,
        &Authority::fixture(8),
        Service::Client,
        Operation::Startup,
    )
}

/// The static publisher keeps the exact verified pin and generation for all
/// supervisor restarts, including pairing with another service.
#[cfg(all(unix, feature = "onion"))]
fn prepared_managed_client(
    pin: &crate::onion_identity::client::Prepared,
) -> Result<harw_onion::OnionServiceSpec, String> {
    use crate::onion_internal::MANAGED_CLIENT_LIMIT;
    use harw_onion::{OnionPlane, OnionServiceId, OnionServiceSpec};
    let mut config = pin.config.clone();
    config.limits.max_circuits = MANAGED_CLIENT_LIMIT;
    config.limits.max_streams = MANAGED_CLIENT_LIMIT;
    Ok(OnionServiceSpec {
        id: OnionServiceId::new(harw_protocol::channel::CLIENT_ONION_SERVICE)
            .map_err(|error| error.to_string())?,
        plane: OnionPlane::Client,
        locator_generation: pin.generation,
        config,
    })
}

/// Launches the onion service and feeds its streams into `intake`.
#[cfg(all(unix, feature = "onion"))]
async fn start_onion(
    pin: &crate::onion_identity::client::Prepared,
    intake: harw_node_listener::StreamIntake,
    manager: &harw_onion::OnionServiceManager,
    id: &harw_onion::OnionServiceId,
    startup: InitialOnionDispatch,
    board: Option<&ConnectionBoard>,
) -> Result<harw_onion::OnionSupervisor, String> {
    use harw_onion::BootstrapProgress;

    eprintln!("  session onion  : starting Tor (the first start can take several minutes)");
    let mut last_bucket: Option<u8> = None;
    let mut last_blocked: Option<String> = None;
    let on_progress = move |progress: &BootstrapProgress| {
        let bucket = progress.percent / 10;
        if last_bucket != Some(bucket) {
            last_bucket = Some(bucket);
            eprintln!("  session onion  : tor bootstrap {}%", progress.percent);
        }
        if progress.blocked != last_blocked {
            last_blocked.clone_from(&progress.blocked);
            if let Some(blocked) = &progress.blocked {
                eprintln!("  session onion  : tor blocked: {blocked}");
            }
        }
    };
    let gate = startup.clone();
    let handler = move |stream: harw_onion::AcceptedOnionStream| {
        let intake = intake.clone();
        let accepting = gate.is_open();
        async move {
            if !accepting {
                return;
            }
            if let Err(error) = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await {
                tracing::debug!(%error, "onion session connection ended");
            }
        }
    };
    let supervisor = manager
        .start(id, on_progress, handler)
        .map_err(|error| error.to_string())?;
    if let Some(board) = board {
        board.watch(CLIENT_SERVICE, supervisor.status(), false);
    }
    let Some(publication) = supervisor.wait_published(ONION_STARTUP_TIMEOUT).await else {
        supervisor.stop_and_join().await;
        return Err("client Onion service could not publish".into());
    };
    let locator = publication.locator().clone();
    if let Err(error) = pin.require_locator(&locator) {
        supervisor.stop_and_join().await;
        return Err(error);
    }
    if startup.is_open() {
        project_onion_locator(Some(&locator));
    }
    tracing::info!(onion = %locator.redacted(), "embedded onion service started");
    Ok(supervisor)
}

/// Writes `<locator>\n` atomically (tmp file, mode 0600, rename).
#[cfg(all(feature = "onion", any(test, feature = "onion-agent-tools")))]
pub(crate) fn write_locator(path: &Path, locator: &harw_onion::OnionLocator) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("tmp");
    let fail = |error: std::io::Error| format!("[session_listener] onion locator file: {error}");
    // A stale tmp (maybe with loose permissions) is removed; `create_new`
    // (O_EXCL) never follows a symlink and guarantees the 0600 mode applies.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(fail(error)),
    }
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(fail)?;
    file.write_all(format!("{locator}\n").as_bytes())
        .map_err(fail)?;
    file.sync_all().map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

/// State of one independent check. `Unknown` means not observed, never fine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckState {
    #[default]
    Unknown,
    Pending,
    Ok,
    Failed,
}

/// One check and the time of its last observation. An unknown check keeps the
/// time of the evidence that no longer counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Check {
    pub(crate) state: CheckState,
    pub(crate) observed_at_ms: Option<u64>,
}

/// The five separate checks of one Onion service, named by its fixed role.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ServiceStatus {
    pub(crate) service: String,
    pub(crate) bootstrap: Check,
    /// Arti's local view of the descriptor. It proves no reachability.
    pub(crate) descriptor: Check,
    pub(crate) reachability: Check,
    pub(crate) admission: Check,
    pub(crate) application: Check,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RefusalCounts {
    pub(crate) admission: u64,
    pub(crate) capacity: u64,
    pub(crate) unavailable: u64,
    pub(crate) unsupported: u64,
    pub(crate) invalid: u64,
}

/// Channels of one family. `None` is unknown, never zero. The gateway leaves
/// `pending_bytes` and `retries` unknown: its WebSocket layer does not measure
/// buffered bytes, and retries happen on the calling device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct FamilyStatus {
    pub(crate) family: String,
    pub(crate) open: Option<u64>,
    pub(crate) pending: Option<u64>,
    pub(crate) pending_bytes: Option<u64>,
    pub(crate) retries: Option<u64>,
    pub(crate) refusals: Option<RefusalCounts>,
}

/// Everything the running listener can say about its connections. It holds no
/// address, configured service id, node, device, path or key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ConnectionSnapshot {
    pub(crate) observed_at_ms: Option<u64>,
    /// Start of the family counters.
    pub(crate) counted_since_ms: Option<u64>,
    pub(crate) services: Vec<ServiceStatus>,
    pub(crate) families: Vec<FamilyStatus>,
    /// Queue numbers of the sealed mailboxes, `None` without a readable broker.
    pub(crate) sealed_broker: Option<serde_json::Value>,
}

/// Directory of the status socket below the remote state directory.
#[cfg(unix)]
pub(crate) const STATUS_DIR: &str = "status";
#[cfg(unix)]
pub(crate) const STATUS_SOCKET: &str = "connections.sock";
#[cfg(unix)]
pub(crate) const MAX_STATUS_BYTES: u64 = 256 * 1024;

// Fixed role names. A configured service id never enters the status.
#[cfg(unix)]
const CLIENT_SERVICE: &str = "client";
#[cfg(unix)]
const INTERNAL_SERVICE: &str = "internal";
#[cfg(unix)]
const FLEET_SERVICE: &str = "fleet";
#[cfg(unix)]
const WORKSPACE_SERVICE: &str = "workspace";

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct ServiceRow {
    role: &'static str,
    bootstrap: Check,
    descriptor: Check,
}

/// Last publisher states of the configured Onion services.
#[cfg(unix)]
#[derive(Clone, Default)]
pub(crate) struct ConnectionBoard(Arc<std::sync::Mutex<Vec<ServiceRow>>>);

#[cfg(unix)]
impl ConnectionBoard {
    fn rows(&self) -> std::sync::MutexGuard<'_, Vec<ServiceRow>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Show `role` as configured. Nothing about it is known yet.
    fn expect(&self, role: &'static str) {
        let mut rows = self.rows();
        if rows.iter().all(|row| row.role != role) {
            rows.push(ServiceRow {
                role,
                bootstrap: Check::default(),
                descriptor: Check::default(),
            });
        }
    }
}

#[cfg(all(unix, feature = "onion"))]
impl ConnectionBoard {
    /// Follow one publisher. `managed` marks a status that only covers the
    /// first publisher of a service whose successor may be live.
    fn watch(&self, role: &'static str, mut status: OnionPublicationStatus, managed: bool) {
        self.expect(role);
        let board = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            loop {
                // Retirement needs the watch and its publication, so neither
                // is held longer than this read.
                let (checks, ended) = {
                    let current = status.borrow_and_update();
                    (
                        publisher_checks(&current, managed),
                        publication_failed(&current),
                    )
                };
                let Some(rows) = board.upgrade() else {
                    return;
                };
                Self(rows).record(role, checks);
                if status.changed().await.is_err() {
                    if !ended && let Some(rows) = board.upgrade() {
                        Self(rows).record(role, (CheckState::Unknown, CheckState::Unknown));
                    }
                    return;
                }
            }
        });
    }

    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    fn watch_pair(
        &self,
        (client, internal): (OnionPublicationStatus, OnionPublicationStatus),
        managed: bool,
    ) {
        self.watch(CLIENT_SERVICE, client, managed);
        self.watch(INTERNAL_SERVICE, internal, managed);
    }

    fn record(&self, role: &str, (bootstrap, descriptor): (CheckState, CheckState)) {
        let now = millis(std::time::SystemTime::now());
        if let Some(row) = self.rows().iter_mut().find(|row| row.role == role) {
            for (check, state) in [
                (&mut row.bootstrap, bootstrap),
                (&mut row.descriptor, descriptor),
            ] {
                check.state = state;
                if state != CheckState::Unknown {
                    check.observed_at_ms = now;
                }
            }
        }
    }
}

/// Bootstrap and descriptor state of one publisher.
#[cfg(all(unix, feature = "onion"))]
fn publisher_checks(
    status: &harw_onion::OnionPublisherStatus,
    managed: bool,
) -> (CheckState, CheckState) {
    use CheckState::{Failed, Ok, Pending, Unknown};
    use harw_onion::{OnionPublisherStatus as Status, OnionStage};

    match status {
        // The first publisher ended. A committed successor may be live.
        Status::Failed(_) | Status::Stopped if managed => (Unknown, Unknown),
        Status::Starting => (Pending, Unknown),
        // A launch returns only after the Tor bootstrap.
        Status::Publishing(_) => (Ok, Pending),
        Status::Published(publication) if publication.is_live() => (Ok, Ok),
        Status::Published(_) => (Unknown, Unknown),
        Status::Failed(OnionStage::Bootstrap | OnionStage::Compatibility) => (Failed, Failed),
        Status::Recovering | Status::Failed(_) | Status::Stopped => (Unknown, Failed),
    }
}

#[cfg(unix)]
fn millis(at: std::time::SystemTime) -> Option<u64> {
    let elapsed = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

#[cfg(unix)]
fn observed(succeeded: bool, at: std::time::SystemTime) -> Check {
    let observed_at_ms = millis(at);
    Check {
        state: match (observed_at_ms, succeeded) {
            (None, _) => CheckState::Unknown,
            (Some(_), true) => CheckState::Ok,
            (Some(_), false) => CheckState::Failed,
        },
        observed_at_ms,
    }
}

/// Combine the publisher view with what the listener observed itself. Only
/// the client service ends in this listener, so the other inlets stay
/// unknown. Reachability never follows from the descriptor.
#[cfg(unix)]
fn snapshot(
    board: &ConnectionBoard,
    activity: &harw_node_listener::ListenerActivity,
    counted_since_ms: Option<u64>,
    sealed_broker: Option<serde_json::Value>,
) -> ConnectionSnapshot {
    let services = board
        .rows()
        .iter()
        .map(|row| {
            let mut service = ServiceStatus {
                service: row.role.to_owned(),
                bootstrap: row.bootstrap,
                descriptor: row.descriptor,
                ..ServiceStatus::default()
            };
            if row.role == CLIENT_SERVICE {
                let interrupted = row.descriptor.observed_at_ms.filter(|_| {
                    matches!(
                        row.descriptor.state,
                        CheckState::Pending | CheckState::Failed
                    )
                });
                // Older evidence says nothing about a service that failed since.
                let current = |mut check: Check| {
                    if interrupted > check.observed_at_ms {
                        check.state = CheckState::Unknown;
                    }
                    check
                };
                let outcome = |seen: Option<harw_node_listener::Observation>| {
                    seen.map_or_else(Check::default, |seen| {
                        current(observed(seen.succeeded, seen.at))
                    })
                };
                service.reachability = activity
                    .onion_reached
                    .map_or_else(Check::default, |at| current(observed(true, at)));
                service.admission = outcome(activity.onion_admission);
                service.application = outcome(activity.onion_application);
            }
            service
        })
        .collect();
    let families = activity
        .channels
        .iter()
        .map(|row| FamilyStatus {
            family: family_name(row.channel).to_owned(),
            open: Some(row.open),
            pending: Some(row.pending),
            pending_bytes: None,
            retries: None,
            refusals: Some(RefusalCounts {
                admission: row.refusals.admission,
                capacity: row.refusals.capacity,
                unavailable: row.refusals.unavailable,
                unsupported: row.refusals.unsupported,
                invalid: row.refusals.invalid,
            }),
        })
        .collect();
    ConnectionSnapshot {
        observed_at_ms: millis(std::time::SystemTime::now()),
        counted_since_ms,
        services,
        families,
        sealed_broker,
    }
}

#[cfg(unix)]
fn family_name(channel: harw_protocol::channel::ClientChannel) -> &'static str {
    use harw_protocol::channel::ClientChannel;
    match channel {
        ClientChannel::Control => "control",
        ClientChannel::Session => "session",
        ClientChannel::SessionQuery => "session_query",
        ClientChannel::Files => "files",
        ClientChannel::Attachments => "attachments",
        ClientChannel::Terminal => "terminal",
        ClientChannel::OperatorCommand => "operator_command",
        ClientChannel::JobControl => "job_control",
        ClientChannel::JobEvents => "job_events",
        ClientChannel::Dod => "dod",
        ClientChannel::DodAction => "dod_action",
        ClientChannel::Assistant => "assistant",
        ClientChannel::Endpoint => "endpoint",
        ClientChannel::Library => "library",
    }
}

/// Queue numbers of the sealed mailboxes, read beside their running owner.
#[cfg(all(target_os = "linux", feature = "onion-child-info-broker"))]
fn broker_queues(path: Option<&Path>) -> Option<serde_json::Value> {
    crate::admin::child_info_journal::Operation::Verify
        .inspect_broker(path?)
        .ok()
}

/// This build contains no sealed mailboxes.
#[cfg(all(
    unix,
    not(all(target_os = "linux", feature = "onion-child-info-broker"))
))]
fn broker_queues(_path: Option<&Path>) -> Option<serde_json::Value> {
    None
}

/// Serve the status of `ingress` for as long as it lives. A failure is
/// reported and leaves the gateway running.
#[cfg(unix)]
fn start_connection_status(
    ingress: &mut RemoteIngress,
    remote_dir: &Path,
    broker: Option<PathBuf>,
    services: [(&'static str, bool); 4],
) -> ConnectionBoard {
    let board = ConnectionBoard::default();
    for (role, configured) in services {
        if configured {
            board.expect(role);
        }
    }
    let rows = board.clone();
    let intake = ingress.intake();
    let since = millis(std::time::SystemTime::now());
    let read = move || {
        snapshot(
            &rows,
            &intake.activity(),
            since,
            broker_queues(broker.as_deref()),
        )
    };
    match StatusServer::start(remote_dir, read) {
        Ok(server) => ingress.attach(Box::new(server)),
        Err(reason) => tracing::warn!(reason, "connection status is unavailable"),
    }
    board
}

/// Owner-only socket that answers every connection with one snapshot. It
/// reads nothing from the peer. Dropping it ends the task and the socket.
#[cfg(unix)]
pub(crate) struct StatusServer {
    task: tokio::task::JoinHandle<()>,
    path: PathBuf,
    /// Device and inode of the socket this server created.
    socket: (u64, u64),
    _lock: std::fs::File,
}

#[cfg(unix)]
impl StatusServer {
    /// Bind below `remote_dir`. Must run inside a Tokio runtime.
    ///
    /// # Errors
    /// A fixed reason without a path.
    pub(crate) fn start(
        remote_dir: &Path,
        snapshot: impl Fn() -> ConnectionSnapshot + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        use std::os::unix::fs::{
            FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
        };

        const DIRECTORY: &str = "the status directory is not private";
        const SOCKET: &str = "the status socket cannot be opened";
        let uid = rustix::process::geteuid().as_raw();
        let dir = remote_dir.join(STATUS_DIR);
        crate::session_serve::private_dir(&dir).map_err(|_| DIRECTORY)?;
        // Not `metadata`: a symlinked directory could be swapped under us.
        let meta = std::fs::symlink_metadata(&dir).map_err(|_| DIRECTORY)?;
        if !meta.file_type().is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(DIRECTORY);
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            // Never follow a planted symlink.
            .custom_flags(i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).unwrap_or(0))
            .open(dir.join("lock"))
            .map_err(|_| SOCKET)?;
        lock.try_lock()
            .map_err(|_| "another gateway serves the status here")?;
        let path = dir.join(STATUS_SOCKET);
        // The lock proves that no server owns a socket left here.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => {
                std::fs::remove_file(&path).map_err(|_| SOCKET)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(SOCKET),
        }
        let listener = tokio::net::UnixListener::bind(&path).map_err(|_| SOCKET)?;
        let private = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let meta = private
            .and_then(|()| std::fs::symlink_metadata(&path))
            .map_err(|_| {
                let _ = std::fs::remove_file(&path);
                SOCKET
            })?;
        Ok(Self {
            task: tokio::spawn(serve_status(listener, Arc::new(snapshot))),
            path,
            socket: (meta.dev(), meta.ino()),
            _lock: lock,
        })
    }
}

#[cfg(unix)]
impl Drop for StatusServer {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        // The task holds the listener and with it the session host.
        self.task.abort();
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.socket)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
async fn serve_status<F>(listener: tokio::net::UnixListener, snapshot: Arc<F>)
where
    F: Fn() -> ConnectionSnapshot + Send + Sync + 'static,
{
    loop {
        match listener.accept().await {
            Ok((stream, _)) => answer_status(stream, Arc::clone(&snapshot)).await,
            Err(_) => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
        }
    }
}

#[cfg(unix)]
async fn answer_status<F>(mut stream: tokio::net::UnixStream, snapshot: Arc<F>)
where
    F: Fn() -> ConnectionSnapshot + Send + Sync + 'static,
{
    use tokio::io::AsyncWriteExt as _;

    let uid = rustix::process::geteuid().as_raw();
    if !stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
        return;
    }
    let read = tokio::task::spawn_blocking(move || serde_json::to_vec(&snapshot()));
    let Ok(Ok(bytes)) = read.await else {
        return;
    };
    if bytes.len() as u64 > MAX_STATUS_BYTES {
        return;
    }
    let answer = async {
        stream.write_all(&bytes).await?;
        stream.shutdown().await
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), answer).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section() -> SessionListenerSection {
        SessionListenerSection {
            enabled: true,
            node_id: Some("gateway-a".to_owned()),
            ..SessionListenerSection::default()
        }
    }

    #[test]
    fn only_one_additional_publisher_can_reserve_a_full_internal_share() {
        for mask in 0u8..8 {
            assert_eq!(
                check_additional_publishers(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0).is_ok(),
                mask.count_ones() <= 1,
            );
        }
    }

    #[cfg(all(unix, feature = "onion"))]
    #[test]
    fn managed_client_reuses_the_same_pin_and_never_adopts_another_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let path = dir.path().join("client");
        let prepared_managed_client = |path: &Path| -> Result<_, String> {
            super::prepared_managed_client(&test_client_identity(path)?)
        };
        let first = prepared_managed_client(&path)?;
        assert_eq!(first.plane, harw_onion::OnionPlane::Client);
        assert_eq!(first.config.limits.max_circuits, 40);
        assert_eq!(first.config.limits.max_streams, 40);
        let pin = first.config.expected_locator.ok_or("missing first pin")?;
        assert_eq!(
            prepared_managed_client(&path)?
                .config
                .expected_locator
                .as_ref(),
            Some(&pin)
        );
        let other = prepared_managed_client(&dir.path().join("other"))?;
        let relative = "state/keystore/hss/harw-session/ks_hs_id.ed25519_expanded_private";
        let live = path.join(relative);
        std::fs::copy(dir.path().join("other").join(relative), &live)?;
        assert_ne!(other.config.expected_locator.as_ref(), Some(&pin));
        assert!(prepared_managed_client(&path).is_err());
        std::fs::remove_file(&live)?;
        assert_eq!(
            prepared_managed_client(&path)?
                .config
                .expected_locator
                .as_ref(),
            Some(&pin)
        );
        std::fs::remove_file(&live)?;
        std::fs::remove_file(
            crate::onion_identity::backup_dir(&path).join(crate::onion_identity::client::SEALED),
        )?;
        assert!(prepared_managed_client(&path).is_err());
        assert!(!live.exists());
        Ok(())
    }

    #[cfg(all(unix, feature = "onion"))]
    #[tokio::test]
    async fn incomplete_publication_never_releases_the_initial_gate() {
        use harw_onion::OnionPublisherStatus::{Starting, Stopped};
        let (release, gate) = InitialOnionDispatch::closed();
        assert!(release_onion_group(&release, &Starting, &Stopped, None).is_err());
        assert!(release_onion_group(&release, &Starting, &Starting, Some(&Stopped)).is_err());
        assert!(!gate.is_open());
        let (_left, client) = tokio::sync::watch::channel(Starting);
        let (_right, peer) = tokio::sync::watch::channel(Stopped);
        assert!(
            wait_for_initial_onion_pair(
                Some(release),
                client,
                peer,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await
            .is_err()
        );
        assert!(!gate.wait().await);
    }

    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    #[tokio::test]
    async fn probe_pair_waits_for_the_third_publisher_before_dispatch() -> Result<(), String> {
        let (release, gate) = InitialOnionDispatch::closed();
        let (own, probe) = gate.clone().for_probe_pair();
        assert!(own.is_none());
        assert!(!probe.is_open());
        release.send(true).map_err(|_| "no receiver")?;
        assert!(probe.wait().await);
        assert!(gate.is_open());
        let (own, standalone) = InitialOnionDispatch::default().for_probe_pair();
        assert!(own.is_some());
        assert!(!standalone.is_open());
        Ok(())
    }

    #[test]
    fn defaults_are_loopback_observer_without_an_approver() -> Result<(), String> {
        let plan = plan(&section())?;
        assert!(plan.addr.is_some_and(|addr| addr.ip().is_loopback()));
        assert_eq!(plan.tier, PermissionTier::Observer);
        assert_eq!(plan.approval_device, None);
        Ok(())
    }

    #[test]
    fn required_transport_is_planned_up_to_remote_tls() -> Result<(), String> {
        assert_eq!(plan(&section())?.required_transport, None);
        for (required, class) in [
            (RequiredTransportToml::InProcess, TransportClass::InProcess),
            (RequiredTransportToml::KernelIpc, TransportClass::KernelIpc),
            (
                RequiredTransportToml::EncryptedIpc,
                TransportClass::EncryptedIpc,
            ),
            (RequiredTransportToml::RemoteTls, TransportClass::RemoteTls),
        ] {
            let plan = plan(&SessionListenerSection {
                required_transport: Some(required),
                ..section()
            })?;
            assert_eq!(plan.required_transport, Some(class));
        }
        Ok(())
    }

    #[test]
    fn recipient_encryption_cannot_be_required_of_the_listener() {
        let error = plan(&SessionListenerSection {
            required_transport: Some(RequiredTransportToml::RecipientE2ee),
            ..section()
        })
        .err();
        assert!(error.is_some_and(
            |error| error.contains("required_transport") && error.contains("recipient_e2ee")
        ));
    }

    #[test]
    fn share_defaults_to_off() -> Result<(), String> {
        let plan = plan(&section())?;
        assert_eq!(plan.share, SharePlan::off());
        assert_eq!(plan.share.mode, ShareMode::Off);
        assert_eq!(plan.share.legacy_rows, 100);
        Ok(())
    }

    #[test]
    fn read_without_tenant_is_rejected() {
        let mut shared = section();
        shared.share_profile_sessions = "read".to_owned();
        assert!(plan(&shared).is_err_and(|e| e.contains("share_tenant is required")));
        shared.share_tenant = Some("tenant-a".to_owned());
        assert!(
            plan(&shared)
                .is_ok_and(|p| p.share.mode == ShareMode::Read && p.share.tenant.is_some())
        );
    }

    #[test]
    fn continue_without_tenant_is_rejected() {
        let mut shared = section();
        shared.share_profile_sessions = "continue".to_owned();
        assert!(plan(&shared).is_err_and(|e| e.contains("share_tenant is required")));
    }

    #[test]
    fn unknown_share_mode_is_rejected() {
        let mut shared = section();
        shared.share_profile_sessions = "write".to_owned();
        assert!(plan(&shared).is_err_and(|e| e.contains("must be off|read|continue")));
    }

    #[test]
    fn share_limits_are_validated() {
        let mut many = section();
        many.share_legacy_rows = 1001;
        assert!(plan(&many).is_err_and(|e| e.contains("at most 1000")));
        many.share_legacy_rows = 1000;
        assert!(plan(&many).is_ok());
    }

    #[test]
    fn share_since_parses_date() -> Result<(), String> {
        let mut dated = section();
        dated.share_since = Some("2026-01-02".to_owned());
        let since = plan(&dated)?.share.since;
        assert_eq!(since.map(|t| t.as_second()), Some(1_767_312_000));
        for bad in ["2026-1-2", "yesterday", "2026-13-01", ""] {
            dated.share_since = Some(bad.to_owned());
            assert!(
                plan(&dated).is_err_and(|e| e.contains("YYYY-MM-DD")),
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn relative_share_root_is_rejected() {
        for raw in ["work/dir", "/a/../b", "/a/./b"] {
            let mut rooted = section();
            rooted.share_roots = vec![raw.to_owned()];
            assert!(
                plan(&rooted).is_err_and(|e| e.contains("share_roots")),
                "{raw}"
            );
        }
        let mut ok = section();
        ok.share_roots = vec!["/srv/work".to_owned()];
        assert_eq!(
            plan(&ok).map(|p| p.share.roots).ok(),
            Some(vec![PathBuf::from("/srv/work")])
        );
    }

    #[test]
    fn a_non_loopback_bind_needs_the_explicit_opt_in() {
        let mut open = section();
        open.listen = "0.0.0.0:7443".to_owned();
        assert!(plan(&open).is_err());
        open.allow_non_loopback = true;
        assert!(plan(&open).is_ok());
        let mut bad = section();
        bad.listen = "not an address".to_owned();
        assert!(plan(&bad).is_err());
    }

    #[test]
    fn node_id_tier_and_device_are_validated() {
        let mut missing = section();
        missing.node_id = None;
        assert!(plan(&missing).is_err(), "node_id is required");
        let mut tier = section();
        tier.tier = "root".to_owned();
        assert!(plan(&tier).is_err());
        let mut device = section();
        device.approval_device = Some("dev-1".to_owned());
        assert_eq!(
            plan(&device)
                .ok()
                .and_then(|p| p.approval_device)
                .map(|d| d.as_str().to_owned()),
            Some("dev-1".to_owned())
        );
    }

    #[test]
    fn onion_dir_requires_onion_and_an_absolute_path() {
        let mut dir_only = section();
        dir_only.onion_dir = Some("/var/onion".to_owned());
        assert!(plan(&dir_only).is_err(), "onion_dir without onion");
        let mut relative = section();
        relative.onion = true;
        relative.onion_dir = Some("onion".to_owned());
        assert!(
            plan(&relative).is_err_and(|e| e.contains("absolute")),
            "relative onion_dir"
        );
        for raw in ["/var/onion/../x", "/var/./onion"] {
            let mut dotted = section();
            dotted.onion = true;
            dotted.onion_dir = Some(raw.to_owned());
            assert!(
                plan(&dotted).is_err_and(|e| e.contains("components")),
                "{raw}"
            );
        }
    }

    #[cfg(not(feature = "onion"))]
    #[test]
    fn onion_without_the_feature_is_a_plan_error() {
        let mut onion = section();
        onion.onion = true;
        assert!(plan(&onion).is_err());
    }

    #[cfg(feature = "onion")]
    #[test]
    fn onion_with_the_feature_plans() -> Result<(), String> {
        let mut onion = section();
        onion.onion = true;
        onion.onion_dir = Some("/var/onion".to_owned());
        let plan = plan(&onion)?;
        assert!(plan.onion);
        assert_eq!(plan.onion_dir, Some(PathBuf::from("/var/onion")));
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn write_locator_is_owner_only_and_canonical() -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let locator: harw_onion::OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443"
                .parse()
                .map_err(|e: harw_onion::OnionError| e.to_string())?;
        let path = temp.path().join(ONION_LOCATOR_FILE);
        write_locator(&path, &locator)?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert_eq!(
            text,
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443\n"
        );
        let mode = std::fs::metadata(&path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn write_locator_replaces_a_loose_stale_tmp() -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let locator: harw_onion::OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443"
                .parse()
                .map_err(|e: harw_onion::OnionError| e.to_string())?;
        let path = temp.path().join(ONION_LOCATOR_FILE);
        let stale = path.with_extension("tmp");
        std::fs::write(&stale, "old").map_err(|e| e.to_string())?;
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        write_locator(&path, &locator)?;
        let mode = std::fs::metadata(&path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn hex_decoding_is_strict() {
        assert_eq!(decode_hex("00ff"), Some(vec![0, 255]));
        assert_eq!(decode_hex("0Ff"), None, "odd length");
        assert_eq!(decode_hex("zz"), None);
    }

    #[test]
    fn peers_file_pins_valid_keys_and_skips_everything_else() {
        let key = "ab".repeat(1952);
        let text = format!(
            "# comment\n\nphone|{key}\nbad line\nshort|abcd\nphone2|{}\n",
            "zz".repeat(1952)
        );
        let (peers, skipped) = parse_peers(&text);
        assert_eq!(peers.len(), 1, "only the well-formed 1952-byte pin");
        assert_eq!(skipped, 3, "malformed, short key, non-hex key");
    }

    #[cfg(unix)]
    fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_socket_answers_one_snapshot_and_has_one_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        use tokio::io::AsyncReadExt as _;

        let dir = private_tempdir()?;
        let expected = ConnectionSnapshot {
            observed_at_ms: Some(2),
            counted_since_ms: Some(1),
            families: vec![FamilyStatus {
                family: "session".to_owned(),
                open: Some(0),
                ..FamilyStatus::default()
            }],
            ..ConnectionSnapshot::default()
        };
        let answer = expected.clone();
        let server = StatusServer::start(dir.path(), move || answer.clone())?;
        let path = dir.path().join(STATUS_DIR).join(STATUS_SOCKET);
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(StatusServer::start(dir.path(), ConnectionSnapshot::default).is_err());
        // The refused second owner left the first one in service.
        for _ in 0..2 {
            let mut bytes = Vec::new();
            tokio::net::UnixStream::connect(&path)
                .await?
                .read_to_end(&mut bytes)
                .await?;
            assert_eq!(bytes, serde_json::to_vec(&expected)?);
        }
        drop(server);
        assert!(!path.exists());
        let next = StatusServer::start(dir.path(), ConnectionSnapshot::default);
        assert!(next.is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_socket_needs_a_private_directory() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = private_tempdir()?;
        let status = dir.path().join(STATUS_DIR);
        std::fs::create_dir(&status)?;
        std::fs::set_permissions(&status, std::fs::Permissions::from_mode(0o755))?;
        assert!(StatusServer::start(dir.path(), ConnectionSnapshot::default).is_err());
        assert!(!status.join(STATUS_SOCKET).exists());

        // Neither a symlink nor a foreign file is replaced.
        std::fs::remove_dir(&status)?;
        std::os::unix::fs::symlink(dir.path(), &status)?;
        assert!(StatusServer::start(dir.path(), ConnectionSnapshot::default).is_err());
        std::fs::remove_file(&status)?;
        std::fs::create_dir(&status)?;
        std::fs::set_permissions(&status, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(status.join(STATUS_SOCKET), "kept")?;
        assert!(StatusServer::start(dir.path(), ConnectionSnapshot::default).is_err());
        assert_eq!(std::fs::read(status.join(STATUS_SOCKET))?, b"kept");
        Ok(())
    }

    #[cfg(unix)]
    fn at(ms: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms)
    }

    #[cfg(unix)]
    fn client_status(
        descriptor: Check,
        activity: &harw_node_listener::ListenerActivity,
    ) -> Option<ServiceStatus> {
        let board = ConnectionBoard::default();
        board.expect(FLEET_SERVICE);
        board.expect(CLIENT_SERVICE);
        board.expect(CLIENT_SERVICE);
        if let Some(row) = board
            .rows()
            .iter_mut()
            .find(|row| row.role == CLIENT_SERVICE)
        {
            row.descriptor = descriptor;
        }
        let mut services = snapshot(&board, activity, None, None).services;
        assert_eq!(services.len(), 2);
        let fleet = ServiceStatus {
            service: FLEET_SERVICE.to_owned(),
            ..ServiceStatus::default()
        };
        assert_eq!(services.first(), Some(&fleet));
        services.pop()
    }

    #[cfg(unix)]
    #[test]
    fn a_published_descriptor_is_never_shown_as_reachable() {
        let published = Check {
            state: CheckState::Ok,
            observed_at_ms: Some(10),
        };
        let quiet = harw_node_listener::ListenerActivity::default();
        let service = client_status(published, &quiet);
        assert_eq!(service.as_ref().map(|row| row.descriptor), Some(published));
        for check in [
            service.as_ref().map(|row| row.reachability),
            service.as_ref().map(|row| row.admission),
            service.as_ref().map(|row| row.application),
        ] {
            assert_eq!(check, Some(Check::default()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn evidence_older_than_a_failed_descriptor_is_unknown() {
        use harw_node_listener::{ListenerActivity, Observation};

        let activity = ListenerActivity {
            onion_reached: Some(at(30)),
            onion_admission: Some(Observation {
                succeeded: false,
                at: at(30),
            }),
            onion_application: Some(Observation {
                succeeded: true,
                at: at(10),
            }),
            channels: Vec::new(),
        };
        let checks = |state| {
            let descriptor = Check {
                state,
                observed_at_ms: Some(20),
            };
            client_status(descriptor, &activity)
                .map(|row| [row.reachability, row.admission, row.application])
        };
        let check = |state, ms| Check {
            state,
            observed_at_ms: Some(ms),
        };
        assert_eq!(
            checks(CheckState::Ok),
            Some([
                check(CheckState::Ok, 30),
                check(CheckState::Failed, 30),
                check(CheckState::Ok, 10),
            ])
        );
        for interrupted in [CheckState::Failed, CheckState::Pending] {
            assert_eq!(
                checks(interrupted),
                Some([
                    check(CheckState::Ok, 30),
                    check(CheckState::Failed, 30),
                    check(CheckState::Unknown, 10),
                ])
            );
        }
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(observed(true, before_epoch), Check::default());
    }

    #[cfg(unix)]
    #[test]
    fn families_keep_unmeasured_numbers_unknown() {
        use harw_node_listener::{ChannelActivity, ChannelRefusals, ListenerActivity};

        let activity = ListenerActivity {
            channels: vec![ChannelActivity {
                channel: harw_protocol::channel::ClientChannel::JobControl,
                open: 0,
                pending: 2,
                refusals: ChannelRefusals {
                    capacity: 1,
                    ..ChannelRefusals::default()
                },
            }],
            ..ListenerActivity::default()
        };
        let families = snapshot(&ConnectionBoard::default(), &activity, None, None).families;
        assert_eq!(
            families,
            [FamilyStatus {
                family: "job_control".to_owned(),
                open: Some(0),
                pending: Some(2),
                pending_bytes: None,
                retries: None,
                refusals: Some(RefusalCounts {
                    capacity: 1,
                    ..RefusalCounts::default()
                }),
            }]
        );
    }

    #[cfg(all(unix, feature = "onion"))]
    #[test]
    fn a_managed_publisher_that_ended_is_unknown_and_a_fixed_one_failed() {
        use harw_onion::{
            OnionPublisherStatus::{Failed, Recovering, Starting, Stopped},
            OnionStage,
        };
        let unknown = (CheckState::Unknown, CheckState::Unknown);
        assert_eq!(publisher_checks(&Stopped, true), unknown);
        assert_eq!(
            publisher_checks(&Failed(OnionStage::Bootstrap), true),
            unknown
        );
        let gone = (CheckState::Unknown, CheckState::Failed);
        assert_eq!(publisher_checks(&Stopped, false), gone);
        assert_eq!(publisher_checks(&Recovering, false), gone);
        assert_eq!(publisher_checks(&Failed(OnionStage::Identity), false), gone);
        assert_eq!(
            publisher_checks(&Failed(OnionStage::Compatibility), false),
            (CheckState::Failed, CheckState::Failed)
        );
        assert_eq!(
            publisher_checks(&Starting, false),
            (CheckState::Pending, CheckState::Unknown)
        );
    }

    #[cfg(all(unix, feature = "onion"))]
    #[tokio::test]
    async fn a_lost_publisher_is_unknown_and_never_keeps_its_last_good_state() {
        use harw_onion::OnionPublisherStatus::{Starting, Stopped};

        let board = ConnectionBoard::default();
        let bootstrap = |board: &ConnectionBoard| board.rows().first().map(|row| row.bootstrap);
        let descriptor = |board: &ConnectionBoard| board.rows().first().map(|row| row.descriptor);
        let (sender, status) = tokio::sync::watch::channel(Starting);
        board.watch(CLIENT_SERVICE, status, false);
        let settle = || async {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        };
        settle().await;
        let started = bootstrap(&board);
        assert_eq!(started.map(|check| check.state), Some(CheckState::Pending));
        drop(sender);
        settle().await;
        let lost = bootstrap(&board);
        assert_eq!(lost.map(|check| check.state), Some(CheckState::Unknown));
        assert_eq!(
            lost.map(|check| check.observed_at_ms),
            started.map(|check| check.observed_at_ms)
        );

        // A publisher that reported its end stays failed.
        let (sender, status) = tokio::sync::watch::channel(Stopped);
        board.watch(CLIENT_SERVICE, status, false);
        drop(sender);
        settle().await;
        assert_eq!(
            descriptor(&board).map(|check| check.state),
            Some(CheckState::Failed)
        );
    }

    #[tokio::test]
    async fn a_missing_authhub_fails_closed() {
        let temp = tempfile::tempdir().ok();
        let Some(temp) = temp else { return };
        let model: Arc<dyn ModelProvider> = Arc::new(harw_core::EchoModelProvider::default());
        let result = start_from_config(
            &section(),
            None,
            temp.path(),
            temp.path(),
            temp.path(),
            model,
            #[cfg(target_os = "linux")]
            None,
        )
        .await;
        assert!(result.is_err());
    }
}
