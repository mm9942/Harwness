//! Independent operator opt-in for receiving and for each outbound peer.
//! Analysis and review for another gateway need an own `accept` entry for the
//! assistant and the purpose. Without one they are declined.
//! Keep raw locators and public keys in the pinned Internal configuration.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_infra_client::KeyRef;
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{
    OnionClientConfig, OnionLocator, OnionServiceId,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_session_remote::internal_probe::InternalProbeTarget;
use harw_types::{ContentDigest, DeviceId, NodeId};
use serde::Deserialize;

use super::{ConfigPin, HubSign, MAX_PEERS, private_publisher_paths, read_settings};
use crate::personal_uia_team::peer::Accept;
use harw_protocol::internal_probe::{
    InternalDestination as Destination, InternalEndpoint as Endpoint,
};

const UNAVAILABLE: &str = "The selected Internal peer route is unavailable.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    device: DeviceId,
    #[serde(default)]
    receive: bool,
    #[serde(default)]
    destinations: Vec<Outbound>,
    /// Never replaces an approved grant. It only limits what is accepted.
    #[serde(default)]
    accept: Vec<Accept>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outbound {
    node: NodeId,
    service: String,
    locator: String,
    locator_generation: u64,
    outbound_directory: PathBuf,
}

pub(super) fn recipient(settings: &super::Settings) -> Result<Option<DeviceId>, String> {
    validate(settings, settings.peer_work.as_ref())
}

pub(super) fn memory_recipient(settings: &super::Settings) -> Result<Option<DeviceId>, String> {
    if settings
        .memory
        .as_ref()
        .is_some_and(|policy| !policy.accept.is_empty())
    {
        return Err(UNAVAILABLE.into());
    }
    validate(settings, settings.memory.as_ref())
}

/// The present limits for outside work, read again for each request so that a
/// change applies at once.
pub(crate) async fn peer_accept(device: &DeviceId) -> Result<Vec<Accept>, String> {
    let path = std::env::var_os("HARW_INTERNAL_PROBE_CONFIG").ok_or(UNAVAILABLE)?;
    let (pin, settings) = read_settings(PathBuf::from(path)).await?;
    if recipient(&settings)?.as_ref() != Some(device) || !pin.current() {
        return Err(UNAVAILABLE.into());
    }
    Ok(settings
        .peer_work
        .map(|policy| policy.accept)
        .unwrap_or_default())
}

fn validate(
    settings: &super::Settings,
    policy: Option<&Settings>,
) -> Result<Option<DeviceId>, String> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    let mut nodes = HashSet::new();
    if policy.destinations.len() > MAX_PEERS || (!policy.receive && policy.destinations.is_empty())
    {
        return Err(UNAVAILABLE.into());
    }
    if policy.accept.len() > MAX_PEERS
        || (!policy.receive && !policy.accept.is_empty())
        || policy.accept.iter().enumerate().any(|(index, entry)| {
            !entry.valid()
                || policy.accept[..index].iter().any(|other| {
                    other.assistant == entry.assistant && other.purpose == entry.purpose
                })
        })
    {
        return Err(UNAVAILABLE.into());
    }
    for destination in &policy.destinations {
        if destination.node == settings.node
            || !nodes.insert(&destination.node)
            || settings
                .peers
                .iter()
                .filter(|pin| pin.node == destination.node)
                .count()
                != 1
            || !destination.outbound_directory.is_absolute()
            || destination.outbound_directory == settings.directory
            || OnionServiceId::new(destination.service.clone()).is_err()
            || destination.locator.parse::<OnionLocator>().is_err()
            || LocatorGeneration::new(destination.locator_generation).is_err()
        {
            return Err(UNAVAILABLE.into());
        }
    }
    Ok(policy.receive.then(|| policy.device.clone()))
}

/// Independent, locally pinned endpoints for one direction. No API accepts
/// an outbound directory, locator or key from a reader or ticket.
pub(crate) struct Pins {
    pin: ConfigPin,
    home: PathBuf,
    profile: String,
    pub(crate) origin: Endpoint,
    pub(crate) destination: Destination,
}

impl Pins {
    pub(crate) fn current(&self) -> bool {
        self.pin.current() && harw_home::active_profile_name(&self.home) == self.profile
    }
}

pub(crate) struct Route {
    pub(crate) pins: Pins,
    pub(crate) local: LocalNode,
    pub(crate) target: InternalProbeTarget,
    pub(crate) client: OnionClientConfig,
}

impl Route {
    pub(crate) fn current(&self) -> bool {
        self.pins.current()
    }
}

enum Direction<'a> {
    Review(&'a Endpoint, &'a Destination),
    MemoryReader(&'a NodeId),
    MemorySource(&'a NodeId),
}

struct Selected {
    pins: Pins,
    local: LocalNode,
    outbound: Option<(InternalProbeTarget, OnionClientConfig)>,
}

impl Selected {
    fn into_route(self) -> Result<Route, String> {
        let (target, client) = self.outbound.ok_or(UNAVAILABLE)?;
        Ok(Route {
            pins: self.pins,
            local: self.local,
            target,
            client,
        })
    }
}

pub(crate) async fn open_peer_route(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    source: &Endpoint,
    destination: &Destination,
) -> Result<Route, String> {
    select(
        home,
        profile,
        device,
        Direction::Review(source, destination),
    )
    .await?
    .into_route()
}

pub(crate) async fn open_memory_route(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    peer: &NodeId,
) -> Result<Route, String> {
    select(home, profile, device, Direction::MemoryReader(peer))
        .await?
        .into_route()
}

pub(crate) async fn memory_source_pins(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    peer: &NodeId,
) -> Result<Pins, String> {
    Ok(select(home, profile, device, Direction::MemorySource(peer))
        .await?
        .pins)
}

fn endpoint(node: &NodeId, key: &[u8]) -> Result<Endpoint, String> {
    let fingerprint = node_key_fingerprint(key).ok_or(UNAVAILABLE)?;
    Ok(Endpoint {
        node: node.clone(),
        key_fingerprint: data_encoding::HEXLOWER
            .encode(&fingerprint)
            .parse()
            .map_err(|_| UNAVAILABLE)?,
    })
}

async fn select(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    direction: Direction<'_>,
) -> Result<Selected, String> {
    let path = std::env::var_os("HARW_INTERNAL_PROBE_CONFIG").ok_or(UNAVAILABLE)?;
    let (pin, settings) = read_settings(PathBuf::from(path)).await?;
    recipient(&settings)?;
    let receiver = memory_recipient(&settings)?;
    let (policy, node) = match &direction {
        Direction::Review(source, destination) => {
            if source.node != settings.node {
                return Err(UNAVAILABLE.into());
            }
            (&settings.peer_work, &destination.identity.node)
        }
        Direction::MemoryReader(node) => (&settings.memory, *node),
        Direction::MemorySource(node) => {
            if receiver.as_ref() != Some(device) {
                return Err(UNAVAILABLE.into());
            }
            (&settings.memory, *node)
        }
    };
    let policy = policy.as_ref().ok_or(UNAVAILABLE)?;
    if policy.device != *device
        || settings.node == *node
        || settings.peers.len() > MAX_PEERS
        || harw_home::active_profile_name(home) != profile
    {
        return Err(UNAVAILABLE.into());
    }
    let mut peers = settings.peers.iter().filter(|peer| &peer.node == node);
    let peer = peers.next().ok_or(UNAVAILABLE)?;
    if peers.next().is_some() {
        return Err(UNAVAILABLE.into());
    }
    let key = data_encoding::HEXLOWER_PERMISSIVE
        .decode(peer.public_key_hex.as_bytes())
        .map_err(|_| UNAVAILABLE)?;
    let remote = endpoint(node, &key)?;
    let approved = if matches!(direction, Direction::MemorySource(_)) {
        None
    } else {
        Some(
            policy
                .destinations
                .iter()
                .find(|route| &route.node == node)
                .ok_or(UNAVAILABLE)?,
        )
    };
    let (service, locator, generation) = approved.map_or(
        (
            &settings.service_id,
            &settings.locator,
            settings.locator_generation,
        ),
        |d| (&d.service, &d.locator, d.locator_generation),
    );
    let service = OnionServiceId::new(service.clone()).map_err(|_| UNAVAILABLE)?;
    let locator = locator.parse::<OnionLocator>().map_err(|_| UNAVAILABLE)?;
    let generation = LocatorGeneration::new(generation).map_err(|_| UNAVAILABLE)?;
    let config = harw_config::discover_config(&[
        home.to_owned(),
        harw_home::profile_dir(home, profile).map_err(|_| UNAVAILABLE)?,
    ])
    .map_err(|_| UNAVAILABLE)?;
    let hub =
        crate::secret_store::authhub_client(config.infrastructure.as_ref().ok_or(UNAVAILABLE)?)?;
    let namespace = AuthHubNodeSigner::service_key_namespace();
    let reference = KeyRef::latest(namespace, settings.node.as_str()).map_err(|_| UNAVAILABLE)?;
    let public_key = hub
        .public_key(&reference)
        .await
        .map_err(|_| UNAVAILABLE)?
        .into_vec();
    let local = endpoint(&settings.node, &public_key)?;
    if local.key_fingerprint == remote.key_fingerprint || !pin.current() {
        return Err(UNAVAILABLE.into());
    }
    let (origin, destination_identity) = if approved.is_some() {
        (local, remote)
    } else {
        (remote, local)
    };
    let destination = Destination {
        identity: destination_identity,
        service: service.as_str().to_owned(),
        locator_generation: std::num::NonZeroU64::new(generation.get()).ok_or(UNAVAILABLE)?,
        locator_digest: ContentDigest::of(locator.to_string().as_bytes()),
    };
    if let Direction::Review(expected_origin, expected_destination) = &direction
        && (&origin != *expected_origin || &destination != *expected_destination)
    {
        return Err(UNAVAILABLE.into());
    }
    let outbound = if let Some(approved) = approved {
        let target = InternalProbeTarget::new(
            service,
            LocatorVersion::new(generation, locator),
            node.clone(),
            key,
        )
        .map_err(|_| UNAVAILABLE)?;
        let (state, cache) = private_publisher_paths(&approved.outbound_directory)?;
        Some((target, OnionClientConfig::new(state, cache)))
    } else {
        None
    };
    let signer = AuthHubNodeSigner::for_service(Arc::new(HubSign(hub)), &settings.node)
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|_| UNAVAILABLE)?;
    let identity = NodeIdentity {
        key_ref: format!("{namespace}/{}", settings.node.as_str()),
        node_id: settings.node,
        public_key,
    };
    Ok(Selected {
        pins: Pins {
            pin,
            home: home.to_owned(),
            profile: profile.to_owned(),
            origin,
            destination,
        },
        local: LocalNode::new(identity, Arc::new(signer)),
        outbound,
    })
}
