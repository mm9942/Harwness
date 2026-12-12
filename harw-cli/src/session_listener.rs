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
//! Failure to start is a hard error of `harw gateway` (the option is explicit
//! and global-only), never a silent fallback.

#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[path = "session_listener_internal_probe.rs"]
mod internal_probe;
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
pub(crate) use internal_probe::ManagedProbePair;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "onion")]
use std::time::Duration;

use harw_config::SessionListenerSection;
use harw_core::ModelProvider;
use harw_infra_client::{AuthHubClient, KeyRef};
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LocalNode, NodeIdentity, PinnedPeers, SignFuture, SignerError,
    TranscriptWrappedVerifier,
};
use harw_session_host::index::ShareMode;
use harw_types::{DeviceId, NodeId, PermissionTier};
use tokio::net::TcpListener;

use crate::session_serve_remote::{
    CloudServiceKeys, DirectOwnerStatusInstance, RemoteIngress, RemoteServeConfig,
    direct_owner_placement_requested, private_remote_writer_requested,
    private_writer_creation_receipts_requested, private_writer_readiness_requested, start_remote,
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
    pub addr: SocketAddr,
    /// This gateway's node id.
    pub node: NodeId,
    /// Sandbox tier of remote sessions.
    pub tier: PermissionTier,
    /// The approving device, if any.
    pub approval_device: Option<DeviceId>,
    /// Device permitted to link the gateway provider account.
    pub provider_link_device: Option<DeviceId>,
    /// Whether to publish an onion service for the same listener.
    pub onion: bool,
    /// Absolute onion directory override (`None`: `<state>/onion`).
    pub onion_dir: Option<PathBuf>,
    /// Sharing of TUI sessions (default off).
    pub share: SharePlan,
}

/// Validates `[session_listener]`.
///
/// # Errors
/// The first invalid or missing value.
pub fn plan(section: &SessionListenerSection) -> Result<ListenerPlan, String> {
    let addr = resolve_listen(section)?;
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
    if section.onion && !cfg!(feature = "onion") {
        return Err(
            "[session_listener] onion = true needs a harw build with the `onion` cargo feature"
                .to_owned(),
        );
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
    })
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
) -> Result<RemoteIngress, String> {
    let plan = plan(section)?;
    let internal_probe_config = std::env::var_os("HARW_INTERNAL_PROBE_CONFIG");
    let child_info_config = std::env::var_os("HARW_SEALED_CHILD_INFO_CONFIG");
    let child_info_broker_config = std::env::var_os("HARW_AGENT_INTERNAL_BROKER_CONFIG");
    if child_info_broker_config.is_some()
        && (!plan.onion || internal_probe_config.is_none()
            || !cfg!(all(target_os = "linux", feature = "onion-child-info-broker")))
    {
        return Err("sealed ChildInfo broker requires the independent Internal Onion configuration".into());
    }
    if child_info_config.is_some()
        && (!plan.onion || internal_probe_config.is_none()
            || !cfg!(all(target_os = "linux", feature = "onion-internal-probe")))
    {
        return Err("sealed ChildInfo requires the independent Internal Onion probe configuration".into());
    }
    let configured_rollover = std::env::var_os("HARW_ONION_ROLLOVER_CONFIG").is_some();
    if configured_rollover && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion"))) {
        return Err("managed Client Onion rollover requires Linux with Onion enabled".into());
    }
    if internal_probe_config.is_some()
        && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-internal-probe")))
    {
        return Err("HARW_INTERNAL_PROBE_CONFIG requires Linux, onion-internal-probe and onion = true".into());
    }
    if std::env::var_os("HARW_AGENT_INTERNAL_ROLLOVER_CONFIG").is_some()
        && internal_probe_config.is_none()
    {
        return Err("managed Internal Onion rollover requires its independent probe settings".into());
    }
    let direct_owner_status_instance = DirectOwnerStatusInstance::from_gateway_environment()?;
    let direct_owner_placement = direct_owner_placement_requested()?;
    let private_remote_writer = private_remote_writer_requested()?;
    let private_writer_creation_receipts = private_writer_creation_receipts_requested()?;
    let private_writer_readiness = private_writer_readiness_requested()?;
    if private_writer_readiness && (!private_writer_creation_receipts || !private_remote_writer) {
        return Err("HARW_PRIVATE_WRITER_READINESS requires the isolated writer and creation receipts".into());
    }
    if private_writer_creation_receipts && !private_remote_writer {
        return Err("HARW_PRIVATE_WRITER_CREATE_RECEIPTS requires HARW_PRIVATE_REMOTE_WRITER=1".into());
    }
    if direct_owner_placement && direct_owner_status_instance.is_none() {
        return Err("HARW_DIRECT_OWNER_PLACEMENT requires HARW_DIRECT_OWNER_STATUS_INSTANCE".into());
    }
    let infrastructure = infrastructure
        .ok_or_else(|| "[session_listener] needs [infrastructure] (AuthHub)".to_owned())?;
    let client = crate::secret_store::authhub_client(infrastructure)?;
    let agent_tools_requested = match std::env::var("HARW_R18_AGENT_TOOLS") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) if value == "0" => false,
        Ok(value) if value == "1" && cfg!(all(unix, feature = "onion-agent-tools")) => true,
        Ok(value) if value == "1" => return Err("agent tools need the onion-agent-tools build feature".into()),
        _ => return Err("HARW_R18_AGENT_TOOLS must be 0 or 1".into()),
    };
    #[cfg(not(all(unix, feature = "onion-agent-tools")))]
    let _ = agent_tools_requested;
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    let agent_tools = if agent_tools_requested {
        let human_onion = plan.onion.then(|| {
            plan.onion_dir.clone().unwrap_or_else(|| state_dir.join(ONION_DIR))
        });
        Some(crate::session_serve_remote::agent_tools::ConfiguredAgentTools::load(
            &state_dir.join("remote"), human_onion, client.clone(),
        ).await?)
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
    );

    let terminal_config = std::env::var_os("HARW_ONION_TERMINAL_CONFIG");
    if terminal_config.is_some() && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-terminal"))) {
        return Err("HARW_ONION_TERMINAL_CONFIG requires the Linux onion-terminal build and Onion listener".into());
    }
    let operator_command_config = std::env::var_os("HARW_ONION_OPERATOR_COMMAND_CONFIG");
    if operator_command_config.is_some()
        && (!plan.onion || !cfg!(all(target_os = "linux", feature = "onion-operator-command")))
    {
        return Err(
            "HARW_ONION_OPERATOR_COMMAND_CONFIG requires the Linux onion-operator-command build and Onion listener".into()
        );
    }
    let mut config = RemoteServeConfig::new(state_dir, home, cwd);
    #[cfg(all(unix, feature = "onion-agent-tools"))]
    {
        config.agent_tools = agent_tools;
    }
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    {
        config.terminal_config = terminal_config.map(PathBuf::from);
    }
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    {
        config.operator_command_config = operator_command_config.map(PathBuf::from);
    }
    config.tier = plan.tier;
    config.approval_device = plan.approval_device;
    config.provider_link_device = plan.provider_link_device;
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
    let peers_text = crate::session_serve_remote::read_peer_pins(&remote_dir.join(PEERS_FILE))?;
    config.peer_pins_digest = Some(*blake3::hash(peers_text.as_bytes()).as_bytes());
    let (peers, skipped) = parse_peers(&peers_text);
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "session_listener: ignored malformed lines in {PEERS_FILE}"
        );
    }
    let verifier = Arc::new(TranscriptWrappedVerifier::new(peers));
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let rollover = crate::onion_rollover::ConfiguredRollover::load(&local.identity, verifier.as_ref())?;
    #[cfg(all(target_os = "linux", feature = "onion", feature = "direct-owner-placement"))]
    {
        config.owner_observer_client_authority = rollover
            .as_ref()
            .map(crate::onion_rollover::ConfiguredRollover::client_observer_authority_fingerprint);
    }
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let mut internal_probe = match internal_probe_config {
        Some(path) => {
            Some(internal_probe::prepare(Path::new(&path), infrastructure, &local.identity).await?)
        }
        None => None,
    };
    #[cfg(all(target_os = "linux", feature = "onion-child-info-broker"))]
    if let Some(path) = child_info_broker_config {
        let prepared = internal_probe.take()
            .ok_or("ChildInfo broker requires the configured Internal Onion owner")?;
        internal_probe = Some(prepared.mount_broker(PathBuf::from(path)).await?);
    }
    #[cfg(target_os = "linux")]
    let legacy_fence = if plan.onion && !configured_rollover {
        Some(crate::onion_identity::publication_fence::ClientPublicationFence::legacy(&remote_dir)?)
    } else {
        None
    };
    let listener = TcpListener::bind(plan.addr)
        .await
        .map_err(|error| format!("session listener bind {}: {error}", plan.addr))?;
    let mut ingress = start_remote(&config, model, local, verifier, listener).await?;
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(path) = child_info_config {
        let result = match (internal_probe.as_ref(), ingress.child_info_core.clone()) {
            (Some(probe), Some(core)) => {
                probe.register_child_info(PathBuf::from(path), ingress.host.clone(), core).await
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
    if let Some(rollover) = rollover {
        let intake = ingress.intake();
        let outcome: Result<Box<dyn std::any::Any + Send + Sync>, String> = async {
            #[cfg(feature = "onion-internal-probe")]
            if let Some(probe) = internal_probe.take() {
                let pair = internal_probe::launch_managed_pair(rollover, intake, probe, &remote_dir).await?;
                return Ok(Box::new(pair) as _);
            }
            let active = rollover.active_spec()?;
            let manager = harw_onion::OnionServiceManager::new(
                harw_onion::OnionAggregateLimits { circuits: 40, streams: 40 },
                [active.clone()],
            ).map_err(|_| "Client Onion publication inventory is invalid")?;
            let controller = rollover.launch(manager, intake, active, &remote_dir, InitialOnionDispatch::default()).await?;
            Ok(Box::new(controller) as _)
        }.await;
        match outcome {
            Ok(controller) => ingress.attach(controller),
            Err(error) => {
                ingress.shutdown().await;
                return Err(error.into());
            }
        }
    }
    if plan.onion && !configured_rollover {
        let dir = plan
            .onion_dir
            .clone()
            .unwrap_or_else(|| state_dir.join(ONION_DIR));
        let intake = ingress.intake();
        #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
        let result: Result<Box<dyn std::any::Any + Send + Sync>, String> = match internal_probe {
            Some(probe) if probe.has_trial() => internal_probe::launch_managed_internal_pair(&dir, intake, probe)
                .await
                .map(|pair| Box::new(pair) as _),
            Some(probe) => internal_probe::launch_pair(&dir, intake, probe)
                .await
                .map(|pair| Box::new(pair) as _),
            None => start_onion(&dir, intake).await.map(|server| Box::new(server) as _),
        };
        #[cfg(not(all(target_os = "linux", feature = "onion-internal-probe")))]
        let result: Result<Box<dyn std::any::Any + Send + Sync>, String> =
            start_onion(&dir, intake).await.map(|server| Box::new(server) as _);
        match result {
            Ok(guard) => ingress.attach(guard),
            Err(error) => {
                ingress.shutdown().await;
                return Err(error);
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(fence) = legacy_fence {
        ingress.attach(Box::new(fence));
    }
    #[cfg(all(unix, feature = "direct-owner-placement"))]
    ingress.start_owner_reporter();
    Ok(ingress)
}

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) type OnionPublicationStatus = tokio::sync::watch::Receiver<harw_onion::OnionPublisherStatus>;

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) const ONION_STARTUP_TIMEOUT: Duration = Duration::from_secs(600);

/// A one-time gate for initial Onion publication.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Clone, Default)]
pub(crate) struct InitialOnionDispatch(Option<tokio::sync::watch::Receiver<bool>>);

#[cfg(all(target_os = "linux", feature = "onion"))]
impl InitialOnionDispatch {
    pub(crate) fn closed() -> (tokio::sync::watch::Sender<bool>, Self) {
        let (release, ready) = tokio::sync::watch::channel(false);
        (release, Self(Some(ready)))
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

#[cfg(all(target_os = "linux", feature = "onion"))]
fn publication_failed(status: &harw_onion::OnionPublisherStatus) -> bool {
    use harw_onion::OnionPublisherStatus::{Failed, Stopped};
    matches!(status, Failed(_) | Stopped)
}

#[cfg(all(target_os = "linux", feature = "onion"))]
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
    if matches!(&*current, Published(publication) if publication.is_live()) {
        release.send_replace(true);
        Ok(())
    } else {
        Err("internal Onion publisher stopped during startup".to_owned())
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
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

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) async fn release_initial_onion_pair(
    release: tokio::sync::watch::Sender<bool>,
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
                if let Published(client) = &*client
                    && client.is_live()
                    && matches!(&*internal, Published(publication) if publication.is_live())
                {
                    project_onion_locator(Some(client.locator()));
                    release.send_replace(true);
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

/// Unreachable in builds without the `onion` feature: `plan` rejects onion.
#[cfg(not(feature = "onion"))]
async fn start_onion(
    _dir: &Path,
    _intake: harw_node_listener::StreamIntake,
) -> Result<std::convert::Infallible, String> {
    Err(
        "[session_listener] onion = true needs a harw build with the `onion` cargo feature"
            .to_owned(),
    )
}

/// Launches the onion service and feeds its streams into `intake`.
#[cfg(feature = "onion")]
async fn start_onion(
    dir: &Path,
    intake: harw_node_listener::StreamIntake,
) -> Result<harw_onion::OnionSupervisor, String> {
    use harw_onion::{BootstrapProgress, OnionServer, OnionServerConfig, OnionSupervisor};

    crate::session_serve::private_dir(dir)?;
    let state = dir.join("state");
    let cache = dir.join("cache");
    crate::session_serve::private_dir(&state)?;
    crate::session_serve::private_dir(&cache)?;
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
    let handler = move |stream: harw_onion::AcceptedOnionStream| {
        let intake = intake.clone();
        async move {
            if let Err(error) = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await {
                tracing::debug!(%error, "onion session connection ended");
            }
        }
    };
    // Identität zurückspielen, falls der Zustandsordner fehlt; nach dem Start automatisch sichern.
    if crate::onion_identity::restore_if_missing(dir)
        .map_err(|error| format!("[session_listener] onion identity recovery: {error}"))?
    {
        eprintln!("  session onion  : Identität aus der Sicherung wiederhergestellt");
    }
    let mut config = OnionServerConfig::new(state, cache);
    config.expected_locator = crate::onion_identity::expected_locator(dir)?;
    let server = OnionServer::launch_verified(config.clone(), on_progress.clone(), handler.clone())
        .await
        .map_err(|error| format!("[session_listener] onion: {error}"))?;
    write_locator(&dir.join(ONION_LOCATOR_FILE), server.locator())?;
    match crate::onion_identity::backup_now(dir) {
        Ok(true) => eprintln!("  session onion  : Identität gesichert ({})", crate::onion_identity::backup_dir(dir).display()),
        Ok(false) => {}
        Err(error) => eprintln!("  session onion  : Sicherung fehlgeschlagen: {error}"),
    }
    project_onion_locator(Some(server.locator()));
    tracing::info!(onion = %server.locator().redacted(), "embedded onion service started");
    Ok(OnionSupervisor::start_verified(server, config, on_progress, handler))
}

/// Writes `<locator>\n` atomically (tmp file, mode 0600, rename).
#[cfg(feature = "onion")]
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
    fn defaults_are_loopback_observer_without_an_approver() -> Result<(), String> {
        let plan = plan(&section())?;
        assert!(plan.addr.ip().is_loopback());
        assert_eq!(plan.tier, PermissionTier::Observer);
        assert_eq!(plan.approval_device, None);
        Ok(())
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
        )
        .await;
        assert!(result.is_err());
    }
}
