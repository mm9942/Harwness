//! Explicit Linux startup for the fixed read-only placement Hub.
//!
//! The ordinary gateway, Pingora proxy, and session listener are unaffected.
//! One startup mode selects loopback or Onion, never both. No forwarded
//! traffic, owner assignment, discovery or fallback is provided.
//! Independent deployment authority must provision state and trust pins.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use harw_cloud_gateway::owner_direct_link::{ConfiguredOwnerDirectLink, OwnerDirectLinks};
use harw_cloud_gateway::owner_directory::OwnerDirectory;
use harw_cloud_gateway::owner_ingress::HubTransportIngress;
use harw_cloud_gateway::owner_netsec::NetsecOwnerLifecycle;
use harw_cloud_gateway::owner_placement_listener::serve_owner_placement_listener;
use harw_cloud_gateway::owner_process_proof::{DestinationProcessKeyPin, OwnerProcessTrustSet};
use harw_cloud_gateway::owner_proof_exchange::PinnedOwnerPlacementProofExchange;
use harw_cloud_gateway::owner_session_grants::ExplicitDirectObserveGrants;
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_infra_client::{AuthHubClient, BearerToken, ClientOptions, KeyRef, OwnerEpochClient};
use harw_node_transport::{
    AuthHubNodeSigner, LocalNode, NodeIdentity, NodeTransportServer, PinnedPeers, ServerOptions,
    TranscriptWrappedVerifier, node_key_fingerprint,
};
#[cfg(feature = "owner-placement-hub-onion")]
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator, OnionServer, OnionServerConfig};
use harw_session_host::record::RecordStore;
use harw_types::{DeviceId, NodeId, SessionId};
use serde::Deserialize;

use crate::session_listener::{HubSign, NODE_IDENTITY_NAMESPACE, PEERS_FILE, decode_hex};

#[cfg(feature = "owner-placement-hub-onion")]
mod genesis;
#[cfg(feature = "owner-placement-hub-onion")]
mod managed_observer;
#[cfg(all(test, feature = "owner-placement-hub-onion"))]
pub(crate) mod managed_status_fixture;
#[cfg(feature = "owner-placement-hub-onion")]
pub(crate) mod observer_floor;
mod preparation;
#[cfg(feature = "owner-placement-hub-onion")]
mod renewal;
#[cfg(test)]
mod replay;

const CONFIG_MAX: u64 = 512 * 1024;
const PEERS_MAX: u64 = 1024 * 1024;
const MAX_OWNERS: usize = 64;
#[cfg(feature = "owner-placement-hub-onion")]
const HUB_ONION_NICKNAME: &str = "harw-owner-placement-hub";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u8,
    listen: Option<SocketAddr>,
    onion: Option<ConfiguredOnion>,
    profile: String,
    transport_peers_file: Option<PathBuf>,
    node_id: String,
    hub_key_blake3: String,
    auth_socket: PathBuf,
    auth_peer_uid: u32,
    auth_token_file: Option<PathBuf>,
    netsec_socket: PathBuf,
    netsec_peer_uid: u32,
    owner_directory: PathBuf,
    observe_policy_directory: PathBuf,
    observe_policy_revision: NonZeroU64,
    observe_policy_sha256: String,
    owners: Vec<Owner>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionSelection {
    version: u8,
    profile: String,
    device: DeviceId,
    session: SessionId,
    owner_node: NodeId,
    owner_instance: String,
    owner_directory: PathBuf,
    netsec_socket: PathBuf,
    netsec_peer_uid: u32,
    refresh: Option<preparation::PreviousAssignment>,
    recovery: Option<preparation::Recovery>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    node_id: String,
    instance: String,
    epoch: NonZeroU64,
    proof_addr: Option<SocketAddr>,
    proof_onion: Option<String>,
    process_public_key_hex: String,
    #[cfg(feature = "owner-placement-hub-onion")]
    managed_observer: Option<managed_observer::ConfiguredObserver>,
    #[cfg(not(feature = "owner-placement-hub-onion"))]
    managed_observer: Option<serde::de::IgnoredAny>,
}

impl Owner {
    fn provision_observer(&self) -> bool {
        #[cfg(feature = "owner-placement-hub-onion")]
        {
            self.managed_observer
                .as_ref()
                .is_some_and(|observer| observer.provision_once)
        }
        #[cfg(not(feature = "owner-placement-hub-onion"))]
        false
    }
}

/// Failed admission step. `class` names the step for the log and never
/// contains inputs, routes or identities. `message` is for the operator.
struct Refusal {
    class: &'static str,
    message: String,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            class: "hub_configuration",
            message,
        }
    }
}

impl From<&'static str> for Refusal {
    fn from(message: &'static str) -> Self {
        message.to_owned().into()
    }
}

/// Operator selections fixed for this process. Changed trust pins need a new
/// process. Everything behind them is read again for each activation.
struct Startup {
    config: Config,
    remote: PathBuf,
    transport_peers: PathBuf,
    hub_node: NodeId,
    hub_pin: [u8; 32],
    policy_pin: [u8; 32],
    provision_observer: bool,
    #[cfg(feature = "owner-placement-hub-onion")]
    home: PathBuf,
    #[cfg(feature = "owner-placement-hub-onion")]
    config_path: PathBuf,
    #[cfg(feature = "owner-placement-hub-onion")]
    source: String,
}

/// Local inputs of one activation, read before any network use.
struct Prepared {
    peers: PinnedPeers,
    owners: Vec<PreparedOwner>,
    #[cfg(feature = "owner-placement-hub-onion")]
    destinations: BTreeSet<String>,
    directory: OwnerDirectory,
    netsec: OwnerEpochClient,
    grants: ExplicitDirectObserveGrants,
}

/// One admitted state. Its links, tickets and floors end with it.
struct Activation {
    server: NodeTransportServer,
    ingress: Arc<HubTransportIngress<NetsecOwnerLifecycle, ExplicitDirectObserveGrants>>,
    #[cfg(feature = "owner-placement-hub-onion")]
    watched: Vec<Arc<managed_observer::WatchInput>>,
    /// Each resolves once the matching retained floor is unlocked again.
    #[cfg(feature = "owner-placement-hub-onion")]
    leases: Vec<tokio::sync::oneshot::Receiver<()>>,
}

struct PreparedOwner {
    pin: DestinationProcessKeyPin,
    link: Option<ConfiguredOwnerDirectLink>,
    #[cfg(feature = "owner-placement-hub-onion")]
    identity: NodeIdentity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredOnion {
    locator: String,
    service_state: PathBuf,
    service_cache: PathBuf,
    outbound_state: PathBuf,
    outbound_cache: PathBuf,
}

enum HubRoute {
    Loopback(SocketAddr),
    #[cfg(feature = "owner-placement-hub-onion")]
    Onion {
        locator: OnionLocator,
        server: OnionServerConfig,
        client: OnionClientConfig,
    },
}

impl HubRoute {
    fn select(config: &Config) -> Result<Self, String> {
        match (config.listen, config.onion.as_ref()) {
            (Some(address), None) if loopback_binding(address) => Ok(Self::Loopback(address)),
            (None, Some(onion)) => Self::select_onion(onion),
            _ => Err("Owner Hub: choose exactly one loopback listen or Onion mode".into()),
        }
    }

    #[cfg(not(feature = "owner-placement-hub-onion"))]
    fn select_onion(onion: &ConfiguredOnion) -> Result<Self, String> {
        // Serde still recognizes the explicit stanza on non-Onion builds;
        // consume its fields so the config failure stays precise and inert.
        let ConfiguredOnion {
            locator,
            service_state,
            service_cache,
            outbound_state,
            outbound_cache,
        } = onion;
        let _ = (
            locator,
            service_state,
            service_cache,
            outbound_state,
            outbound_cache,
        );
        Err("Owner Hub: the Onion mode needs a build with owner-placement-hub-onion".into())
    }

    #[cfg(feature = "owner-placement-hub-onion")]
    fn select_onion(onion: &ConfiguredOnion) -> Result<Self, String> {
        let locator = onion
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| "Owner Hub: invalid expected v3 Onion locator")?;
        validate_onion_directories(&[
            &onion.service_state,
            &onion.service_cache,
            &onion.outbound_state,
            &onion.outbound_cache,
        ])?;
        let mut server = onion_service(&onion.service_state, &onion.service_cache, locator.port());
        server.expected_locator = Some(locator.clone());
        let client = OnionClientConfig::new(&onion.outbound_state, &onion.outbound_cache);
        Ok(Self::Onion {
            locator,
            server,
            client,
        })
    }

    fn accepts_managed_owner(&self) -> bool {
        #[cfg(feature = "owner-placement-hub-onion")]
        {
            matches!(self, Self::Onion { .. })
        }
        #[cfg(not(feature = "owner-placement-hub-onion"))]
        false
    }

    fn owner_link(
        &self,
        owner: &Owner,
        identity: NodeIdentity,
        destinations: &mut BTreeSet<String>,
    ) -> Result<ConfiguredOwnerDirectLink, String> {
        let invalid = "Owner Hub: invalid, repeated or mixed-mode owner proof endpoint";
        match (self, owner.proof_addr, owner.proof_onion.as_deref()) {
            (Self::Loopback(local), Some(address), None)
                if loopback_binding(address)
                    && address != *local
                    && destinations.insert(address.to_string()) =>
            {
                ConfiguredOwnerDirectLink::new(address, identity).map_err(|_| invalid.into())
            }
            #[cfg(feature = "owner-placement-hub-onion")]
            (Self::Onion { locator, .. }, None, Some(remote)) => {
                let remote = remote.parse::<OnionLocator>().map_err(|_| invalid)?;
                if remote.host() == locator.host() || !destinations.insert(remote.to_string()) {
                    return Err(invalid.into());
                }
                ConfiguredOwnerDirectLink::new_onion(remote, identity).map_err(|_| invalid.into())
            }
            _ => Err(invalid.into()),
        }
    }
}

#[cfg(feature = "owner-placement-hub-onion")]
fn validate_onion_directories(paths: &[&Path]) -> Result<(), String> {
    let error = "Owner Hub: Onion state/cache directories must be distinct, existing and private";
    let mut inodes = BTreeSet::new();
    for (index, &path) in paths.iter().enumerate() {
        if paths[..index]
            .iter()
            .any(|&other| path.starts_with(other) || other.starts_with(path))
        {
            return Err(error.into());
        }
        let directory = private_directory(path).ok_or(error)?;
        let metadata = directory.metadata().map_err(|_| error)?;
        if !inodes.insert((metadata.dev(), metadata.ino())) {
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(feature = "owner-placement-hub-onion")]
fn onion_service(state: &Path, cache: &Path, port: u16) -> OnionServerConfig {
    let mut server = OnionServerConfig::new(state, cache);
    server.nickname = HUB_ONION_NICKNAME.to_owned();
    server.virtual_port = port;
    server
}

#[cfg(feature = "owner-placement-hub-onion")]
pub(crate) fn print_onion_identity(state: &Path, cache: &Path, port: u16) -> Result<(), String> {
    validate_onion_directories(&[state, cache])?;
    let state_dir =
        private_directory(state).ok_or("Owner Hub: Onion state directory is unavailable")?;
    // Serialize the read and provision steps against other invocations.
    rustix::fs::flock(
        &state_dir,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|error| format!("Owner Hub: could not lock the Onion state directory: {error}"))?;
    let server = onion_service(state, cache, port);
    let locator = match OnionServer::stored_identity(&server).map_err(|error| error.to_string())? {
        Some(locator) => locator,
        None => OnionServer::provision_identity(&server).map_err(|error| error.to_string())?,
    };
    println!("{locator}");
    Ok(())
}

pub(crate) fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .skip(1)
            .all(|part| matches!(part, Component::Normal(_)))
}

fn loopback_binding(addr: SocketAddr) -> bool {
    addr.ip().is_loopback()
        && addr.port() != 0
        && match addr {
            SocketAddr::V4(_) => true,
            SocketAddr::V6(v6) => v6.scope_id() == 0 && v6.flowinfo() == 0,
        }
}

pub(crate) fn fixed_pin(raw: &str) -> Option<[u8; 32]> {
    let pin: [u8; 32] = decode_hex(raw)?.try_into().ok()?;
    (pin != [0; 32]).then_some(pin)
}

/// Anchor at the root and reject symlinks in every component. The
/// operator still needs to control the directory ancestry.
pub(crate) fn private_directory(path: &Path) -> Option<File> {
    if !plain_absolute(path) {
        return None;
    }
    let root = open_dir_nofollow(Path::new("/")).ok()?;
    let relative = path.strip_prefix("/").ok()?;
    let directory = File::from(
        open_beneath(
            root.as_fd(),
            if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            },
            OpenMode::read_only(),
        )
        .ok()?,
    );
    ensure_owned_directory(&directory).ok()?;
    (directory.metadata().ok()?.mode() & 0o077 == 0).then_some(directory)
}

/// Open the selected file below the checked and pinned parent FD.
pub(crate) fn read_private(path: &Path, limit: u64) -> Option<String> {
    if !plain_absolute(path) {
        return None;
    }
    let parent = private_directory(path.parent()?)?;
    let file = open_beneath(
        parent.as_fd(),
        Path::new(path.file_name()?),
        OpenMode::read_only(),
    )
    .ok()?;
    ensure_private_regular(&file).ok()?;
    let metadata = file.metadata().ok()?;
    if metadata.nlink() != 1 || metadata.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub(crate) fn read_exact_peers(
    path: &Path,
    local: &NodeId,
    hub_pin: [u8; 32],
) -> Result<(PinnedPeers, BTreeMap<String, Vec<u8>>), String> {
    let input = read_private(path, PEERS_MAX).ok_or("Owner Hub peer pins are unavailable")?;
    let mut peers = PinnedPeers::new();
    let mut by_node = BTreeMap::new();
    let mut seen_keys = BTreeSet::new();
    let invalid = "Owner Hub peer pins are invalid or ambiguous";
    for line in input.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (node, public_key) = line.split_once('|').ok_or(invalid)?;
        let id = NodeId::try_from_str(node.trim()).map_err(|_| invalid)?;
        let key = decode_hex(public_key.trim()).ok_or(invalid)?;
        let key_pin = node_key_fingerprint(&key).ok_or(invalid)?;
        if &id == local
            || key_pin == hub_pin
            || !seen_keys.insert(key_pin)
            || by_node
                .insert(id.as_str().to_owned(), key.clone())
                .is_some()
        {
            return Err(invalid.into());
        }
        peers.pin(id, key).map_err(|_| invalid)?;
    }
    if peers.is_empty() {
        return Err(invalid.into());
    }
    Ok((peers, by_node))
}

pub(crate) fn prepare_session(home_override: Option<PathBuf>, path: &Path) -> Result<(), String> {
    prepare_session_to(home_override, path, std::io::stdout())
}

fn prepare_session_to(
    home_override: Option<PathBuf>,
    path: &Path,
    mut output: impl std::io::Write,
) -> Result<(), String> {
    let source = read_private(path, CONFIG_MAX)
        .ok_or("Owner Hub: select an operator-private absolute session configuration file")?;
    let selected = SessionSelection::parse(&source)?;
    let home = crate::home::resolve_home(home_override)?;
    if !plain_absolute(&home) {
        return Err("Owner Hub: the selected Harwness home must be absolute".into());
    }
    let profile = harw_home::profile_dir(&home, &selected.profile)
        .map_err(|_| "Owner Hub: invalid profile")?;
    let resolved = harw_config::discover_config(std::slice::from_ref(&home))
        .map_err(|_| "Owner Hub: cannot read the configured Owner listener")?;
    let listener = &resolved.harness.session_listener;
    if !listener.enabled || listener.node_id.as_deref() != Some(selected.owner_node.as_str()) {
        return Err(
            "Owner Hub: selected owner does not match the configured Owner listener".into(),
        );
    }
    if selected.recovery.is_some() && !listener.onion {
        return Err("Owner Hub: recovery requires the static Onion listener".into());
    }
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    let records = RecordStore::new(&remote.join("host"));
    let registry = crate::admin::membership::Registry::open(remote.clone())?;
    let member = registry.owner_provisioning_membership(&selected.device)?;
    let read_previous_epoch = || {
        records.owner_provisioning_epoch(
            &selected.session, &member.tenant, &member.device, &member.node, member.key_fingerprint,
        ).map_err(|_| "Owner Hub: session does not match the current stored epoch and original device")
    };
    let previous_epoch = read_previous_epoch()?;
    let next_epoch = previous_epoch
        .get()
        .checked_add(1)
        .and_then(NonZeroU64::new)
        .ok_or("Owner Hub: owner epoch exhausted")?;
    let netsec = OwnerEpochClient::new(selected.netsec_socket.as_path(), selected.netsec_peer_uid)
        .map_err(|_| "Owner Hub: invalid NetSec socket configuration")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Owner Hub: runtime unavailable")?;
    let active_epoch = runtime
        .block_on(netsec.active_epoch(selected.owner_node.as_str()))
        .map_err(|_| "Owner Hub: could not read the pinned NetSec activation epoch")?;
    if active_epoch != Some(next_epoch) || read_previous_epoch()? != previous_epoch {
        return Err(
            "Owner Hub: live NetSec epoch, stopped owner state or membership changed".into(),
        );
    }

    let tenant = member.tenant.as_str();
    let session = selected.session.as_str();
    let fence = records
        .with_owner_provisioning_epoch(previous_epoch, || {
            registry.with_owner_provisioning(&member, || {
                if selected.recovery.is_some()
                    && crate::session_serve_remote::remote_state_dir(&home)? != remote
                {
                    return Err("Owner Hub: recovery requires the active Owner profile".into());
                }
                selected.prepare_assignment(tenant, next_epoch, &remote)
            })
        })
        .map_err(|error| {
            format!("Owner Hub: cannot lock the selected stopped owner epoch: {error}")
        })??;
    let report = serde_json::json!({
        "tenant": tenant, "session": session, "generation": fence.generation,
    });
    let mut emit = |result: serde_json::Value| {
        writeln!(output, "{result}")
            .and_then(|()| output.flush())
            .map_err(|_| {
                "Owner Hub: output failed after preparation. Verify the assignment before retrying."
                    .to_owned()
            })
    };
    if selected.refresh.is_some() {
        // An existing assignment is not evidence that Observe is still granted.
        return emit(serde_json::json!({
            "owner_epoch": next_epoch,
            "report_assignment": report,
        }));
    }
    emit(serde_json::json!({
        "owner_epoch": next_epoch,
        "report_assignment": report,
        "observe_grant": {
            "tenant": tenant, "session": session, "device": member.device.as_str(),
            "node": member.node.as_str(), "key_fingerprint": member.key_fingerprint,
            "membership_revision": member.issued_revision,
        },
    }))
}

impl Startup {
    /// Read the peer pins, owner pins, directory and policy as they are now.
    fn prepare(&self, route: &HubRoute) -> Result<Prepared, Refusal> {
        let config = &self.config;
        let hub_pin = self.hub_pin;
        let (peers, peer_keys) = read_exact_peers(&self.transport_peers, &self.hub_node, hub_pin)?;

        if self.provision_observer && config.owners.len() != 1 {
            return Err(
                "Owner Hub: provision exactly one independently selected observer at a time".into(),
            );
        }
        let mut owners = Vec::with_capacity(config.owners.len());
        let mut destinations = BTreeSet::new();
        let mut seen_nodes = HashSet::new();
        let mut seen_process_keys = BTreeSet::new();
        let enrolled_keys: BTreeSet<_> = peer_keys.values().map(Vec::as_slice).collect();
        for owner in &config.owners {
            let error = "Owner Hub: invalid, unknown or reused owner proof pin";
            let id = NodeId::try_from_str(&owner.node_id).map_err(|_| error)?;
            let key = peer_keys.get(id.as_str()).ok_or(error)?;
            let process_key = decode_hex(&owner.process_public_key_hex).ok_or(error)?;
            let process_pin = node_key_fingerprint(&process_key).ok_or(error)?;
            if process_pin == hub_pin
                || enrolled_keys.contains(process_key.as_slice())
                || !seen_nodes.insert(id.clone())
                || !seen_process_keys.insert(process_pin)
            {
                return Err(error.into());
            }
            let pin = DestinationProcessKeyPin::new(
                id.as_str(),
                &owner.instance,
                owner.epoch,
                &process_key,
                key,
            )
            .map_err(|_| error)?;
            let identity = NodeIdentity {
                node_id: id,
                public_key: key.clone(),
                key_ref: String::new(), // public-only remote pin; never used for signing
            };
            let link = if owner.managed_observer.is_some() {
                if !route.accepts_managed_owner()
                    || owner.proof_addr.is_some()
                    || owner.proof_onion.is_some()
                {
                    return Err(
                        "Owner Hub: a managed observer needs Onion mode and an exclusive proof route"
                            .into(),
                    );
                }
                None
            } else {
                Some(route.owner_link(owner, identity.clone(), &mut destinations)?)
            };
            owners.push(PreparedOwner {
                pin,
                link,
                #[cfg(feature = "owner-placement-hub-onion")]
                identity,
            });
        }

        // No auto-bootstrap and no synthetic Active owner state. Every grant
        // is checked against both the pinned policy and live profile membership.
        let directory = OwnerDirectory::open(&config.owner_directory)
            .map_err(|_| "Owner Hub: provision the exact owner directory before starting")?;
        let netsec = OwnerEpochClient::new(config.netsec_socket.as_path(), config.netsec_peer_uid)
            .map_err(|_| "Owner Hub: invalid NetSec socket configuration")?;
        let membership = Arc::new(crate::admin::membership::Registry::open(
            self.remote.clone(),
        )?);
        let grants = ExplicitDirectObserveGrants::open(
            &config.observe_policy_directory, config.observe_policy_revision, self.policy_pin, membership,
        ).map_err(|_| "Owner Hub: explicit Observe policy is missing, unsafe or does not match the selected revision and hash")?;
        Ok(Prepared {
            peers,
            owners,
            #[cfg(feature = "owner-placement-hub-onion")]
            destinations,
            directory,
            netsec,
            grants,
        })
    }

    /// Admit every configured Owner and compose one fresh ingress. `None`
    /// reports a completed observer provisioning, which never serves.
    async fn activate(
        &self,
        prepared: Prepared,
        local: &LocalNode,
        #[cfg(feature = "owner-placement-hub-onion")] route: &HubRoute,
        #[cfg(feature = "owner-placement-hub-onion")] tor: Option<&OnionClient>,
    ) -> Result<Option<Activation>, Refusal> {
        #[cfg(feature = "owner-placement-hub-onion")]
        let mut destinations = prepared.destinations;
        #[cfg(feature = "owner-placement-hub-onion")]
        let mut watched = Vec::new();
        #[cfg(feature = "owner-placement-hub-onion")]
        let mut leases = Vec::new();
        // Keep the exclusive independent floor leases for the lifetime of
        // this activation. The next activation builds a fresh proof cache.
        #[cfg(feature = "owner-placement-hub-onion")]
        let mut status_sources = BTreeMap::<
            String,
            Arc<dyn harw_cloud_gateway::owner_ingress::ManagedStatusSource>,
        >::new();
        #[cfg(feature = "owner-placement-hub-onion")]
        let selection_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut links = Vec::with_capacity(prepared.owners.len());
        let mut process_pins = Vec::with_capacity(prepared.owners.len());
        for (_owner, selected) in self.config.owners.iter().zip(prepared.owners) {
            let link = match selected.link {
                Some(link) => link,
                #[cfg(feature = "owner-placement-hub-onion")]
                None => {
                    let HubRoute::Onion { locator, .. } = route else {
                        return Err("Owner Hub: managed observer requires Onion mode".into());
                    };
                    let context = managed_observer::LinkContext {
                        hub_locator: locator,
                        local,
                        tor: tor.ok_or("Owner Hub: expected Onion client")?,
                        home: &self.home,
                        onion: self
                            .config
                            .onion
                            .as_ref()
                            .ok_or("Owner Hub: expected Onion configuration")?,
                        owner_directory: &self.config.owner_directory,
                        observe_directory: &self.config.observe_policy_directory,
                        deadline: selection_deadline,
                    };
                    let owner_node = selected.identity.node_id.as_str().to_owned();
                    let mut observer = _owner
                        .managed_observer
                        .as_ref()
                        .ok_or("Owner Hub: missing independent observer enrollment")?
                        .select(
                            &context,
                            selected.identity,
                            &selected.pin,
                            &mut destinations,
                        )
                        .await?;
                    watched.append(&mut observer.watched);
                    leases.extend(observer.lease);
                    if status_sources.insert(owner_node, observer.status).is_some() {
                        return Err("Owner Hub: duplicate managed status enrollment".into());
                    }
                    observer.link
                }
                #[cfg(not(feature = "owner-placement-hub-onion"))]
                None => return Err("Owner Hub: managed observer requires Onion support".into()),
            };
            links.push(link);
            process_pins.push(selected.pin);
        }
        if self.provision_observer {
            return Ok(None);
        }
        let links = OwnerDirectLinks::new(links).map_err(|error| error.to_string())?;
        let process_pins =
            OwnerProcessTrustSet::new(process_pins).map_err(|error| error.to_string())?;
        let ingress = HubTransportIngress::with_pinned_netsec(
            prepared.directory,
            prepared.netsec,
            prepared.grants,
        )
        .with_owner_process_trust(process_pins)
        .with_owner_direct_links(links);
        #[cfg(feature = "owner-placement-hub-onion")]
        let ingress = ingress.with_managed_status_sources(status_sources);

        let server = NodeTransportServer::new(
            local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(prepared.peers)),
            ServerOptions::default(),
        )
        .map_err(|_| "Owner Hub: could not initialize authenticated node transport")?;
        Ok(Some(Activation {
            server,
            ingress: Arc::new(ingress),
            #[cfg(feature = "owner-placement-hub-onion")]
            watched,
            #[cfg(feature = "owner-placement-hub-onion")]
            leases,
        }))
    }
}

/// A refused first start ends the process with its operator message.
fn startup_refused(refusal: Refusal) -> String {
    tracing::warn!(reason = refusal.class, "Owner Hub admission refused");
    refusal.message
}

pub(crate) fn run(home_override: Option<PathBuf>, path: &Path) -> Result<(), String> {
    let source = read_private(path, CONFIG_MAX)
        .ok_or("Owner Hub: select an existing bounded operator-private absolute config file")?;
    let config: Config = toml::from_str(&source).map_err(|_| "Owner Hub: invalid config schema")?;
    if config.version != 1
        || !plain_absolute(&config.auth_socket)
        || !plain_absolute(&config.netsec_socket)
        || config.auth_socket == config.netsec_socket
        || config
            .auth_token_file
            .as_deref()
            .is_some_and(|path| !plain_absolute(path))
        || !plain_absolute(&config.owner_directory)
        || !plain_absolute(&config.observe_policy_directory)
        || config.owners.is_empty()
        || config.owners.len() > MAX_OWNERS
    {
        return Err("Owner Hub: invalid bounds, path or listener selection".into());
    }
    let route = HubRoute::select(&config)?;
    let home = crate::home::resolve_home(home_override)?;
    if !plain_absolute(&home) {
        return Err("Owner Hub: the selected Harwness home must be absolute".into());
    }
    let profile =
        harw_home::profile_dir(&home, &config.profile).map_err(|_| "Owner Hub: invalid profile")?;
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    // Transport pins can exclude the Hub's own key while the selected
    // profile keeps the Hub pin needed by its Owner process.
    let transport_peers = config
        .transport_peers_file
        .clone()
        .unwrap_or_else(|| remote.join(PEERS_FILE));

    // These pins come from the selected profile and the explicit operator
    // configuration, not from a network handshake/report. A colliding or
    // missing pin never substitutes another identity.
    let hub_node =
        NodeId::try_from_str(&config.node_id).map_err(|_| "Owner Hub: invalid node ID")?;
    let hub_pin = fixed_pin(&config.hub_key_blake3).ok_or("Owner Hub: invalid Hub node key pin")?;
    let policy_pin =
        fixed_pin(&config.observe_policy_sha256).ok_or("Owner Hub: invalid policy hash")?;
    let startup = Startup {
        provision_observer: config.owners.iter().any(Owner::provision_observer),
        config,
        remote,
        transport_peers,
        hub_node,
        hub_pin,
        policy_pin,
        #[cfg(feature = "owner-placement-hub-onion")]
        home,
        #[cfg(feature = "owner-placement-hub-onion")]
        config_path: path.to_path_buf(),
        #[cfg(feature = "owner-placement-hub-onion")]
        source,
    };
    let prepared = startup.prepare(&route).map_err(startup_refused)?;

    let token = startup
        .config
        .auth_token_file
        .as_deref()
        .map(BearerToken::read_from_file)
        .transpose()
        .map_err(|_| "Owner Hub: configured AuthHub credential is unavailable")?;
    let auth = AuthHubClient::new_uid_pinned(
        startup.config.auth_socket.clone(),
        startup.config.auth_peer_uid,
        token,
        ClientOptions::default(),
    )
    .map_err(|_| "Owner Hub: invalid AuthHub socket configuration")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "Owner Hub: runtime unavailable")?;
    let result: Result<(), String> = runtime.block_on(async move {
        let hub_node = startup.hub_node.clone();
        let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, hub_node.as_str())
            .map_err(|_| "Owner Hub: invalid AuthHub node identity reference")?;
        let public_key = auth
            .public_key(&key)
            .await
            .map_err(|_| "Owner Hub: could not read the already-provisioned AuthHub node key")?
            .into_vec();
        if node_key_fingerprint(&public_key) != Some(startup.hub_pin) {
            return Err("Owner Hub: AuthHub node key does not match the independent pin".into());
        }
        let signer = AuthHubNodeSigner::new(Arc::new(HubSign(auth)), &hub_node)
            .and_then(|signer| signer.with_self_check(public_key.clone()))
            .map_err(|_| "Owner Hub: invalid AuthHub node signer")?;
        let local = LocalNode::new(
            NodeIdentity {
                key_ref: format!("{NODE_IDENTITY_NAMESPACE}/{}", hub_node.as_str()),
                node_id: hub_node,
                public_key,
            },
            Arc::new(signer),
        );
        #[cfg(feature = "owner-placement-hub-onion")]
        let tor = match &route {
            HubRoute::Loopback(_) => None,
            HubRoute::Onion { client, .. } => Some(Arc::new(
                OnionClient::launch(client)
                    .map_err(|_| "Owner Hub: could not initialize the configured Onion client")?,
            )),
        };
        #[cfg(feature = "owner-placement-hub-onion")]
        let activation = startup
            .activate(prepared, &local, &route, tor.as_deref())
            .await;
        #[cfg(not(feature = "owner-placement-hub-onion"))]
        let activation = startup.activate(prepared, &local).await;
        let Some(activation) = activation.map_err(startup_refused)? else {
            return Ok(());
        };
        match &route {
            HubRoute::Loopback(address) => {
                let Activation {
                    server, ingress, ..
                } = activation;
                let listener = tokio::net::TcpListener::bind(*address)
                    .await
                    .map_err(|_| "Owner Hub: configured loopback listener is unavailable")?;
                serve_owner_placement_listener(
                    &server,
                    listener,
                    ingress,
                    Some(Arc::new(PinnedOwnerPlacementProofExchange::new(local))),
                    crate::gateway::shutdown_signal(),
                )
                .await
                .map_err(|error| format!("Owner Hub listener stopped: {error}"))
            }
            #[cfg(feature = "owner-placement-hub-onion")]
            HubRoute::Onion { .. } => {
                let tor = tor.ok_or("Owner Hub: expected Onion client")?;
                renewal::serve(&startup, &route, activation, local, tor).await
            }
        }
    });
    // Dropping the runtime would wait without limit for its blocking jobs. A
    // stuck publisher or floor reader must not keep a closed Hub alive.
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    result
}
