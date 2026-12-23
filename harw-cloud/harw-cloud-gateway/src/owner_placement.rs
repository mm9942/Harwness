//! Fixed owner-to-Hub read-only placement lookup. The selector is sensitive
//! correlation data, not bearer authority: the Hub still requires the exact
//! independently enrolled owner and the currently authorized direct plan.
//! No listener, provisioning, automatic dial, redirect, or retry.

use std::net::SocketAddr;
use std::num::NonZeroU64;
#[cfg(feature = "hub-owner-onion")]
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_node_transport::{
    LocalNode, NodeIdentity, NodeTransportClient, PinnedPeers, TranscriptWrappedVerifier,
    full_body, node_key_fingerprint,
};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{Method, Request, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

pub use harw_protocol::owner_placement::{
    OwnerPlacementLookupId, OwnerPlacementLookupPair, OwnerPlacementLookupPhase,
};

use crate::owner_directory::valid_id;
use crate::owner_ingress::HubIngressError;
use crate::owner_report::{OWNER_REPORT_PATH, encode, json_len, read_json};
use crate::route_admission::OwnerFence;

/// Reserved fixed route on an authenticated node-control listener only.
pub const OWNER_PLACEMENT_PATH: &str = "/v1/hub/owner-placement";
pub(crate) const REQUEST_LIMIT: usize = 256;
#[cfg(feature = "hub-owner-onion")]
pub const MANAGED_OWNER_PLACEMENT_PATH: &str = "/v1/hub/managed-owner-placement";
#[cfg(feature = "hub-owner-onion")]
pub(crate) const MANAGED_LOOKUP_LIMIT: usize = 4096;
#[cfg(feature = "hub-owner-onion")]
pub const GENESIS_OWNER_PLACEMENT_PATH: &str = "/v1/hub/genesis-owner-placement";
#[cfg(feature = "hub-owner-onion")]
pub(crate) const GENESIS_LOOKUP_LIMIT: usize = 4096;
pub(crate) const RESPONSE_LIMIT: usize = 2 * 1024;
const REQUEST_SCHEMA: &str = "harw.owner-placement-lookup";
const RESPONSE_SCHEMA: &str = "harw.owner-placement-current";
pub(crate) const BODY_DEADLINE: Duration = Duration::from_secs(2);
const CLIENT_DEADLINE: Duration = Duration::from_secs(3);
const REPORT_DEADLINE: Duration = Duration::from_secs(8);
#[cfg(feature = "hub-owner-onion")]
const REUSABLE_TRANSPORT_AGE: Duration = Duration::from_secs(20);
static CLIENT_SLOTS: Semaphore = Semaphore::const_new(16);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupRequest {
    schema: String,
    version: u8,
    id: [u8; 32],
}

pub(crate) fn decode_request(bytes: &[u8]) -> Result<OwnerPlacementLookupId, HubIngressError> {
    let request: LookupRequest =
        serde_json::from_slice(bytes).map_err(|_| HubIngressError::InvalidReport)?;
    if request.schema != REQUEST_SCHEMA || request.version != 1 {
        return Err(HubIngressError::WrongProtocol);
    }
    OwnerPlacementLookupId::from_bytes(request.id).ok_or(HubIngressError::Forbidden)
}

/// Exact read-only owner placement. Never conveys authorization or renews
/// the original device's independently authenticated status read.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerPlacementLookup {
    schema: String,
    version: u8,
    pub tenant: String,
    pub session: String,
    pub node: String,
    pub instance: String,
    pub generation: NonZeroU64,
    pub owner_epoch: NonZeroU64,
    pub activation_epoch: NonZeroU64,
    pub phase: OwnerPlacementLookupPhase,
    pub read_correlation: [u8; 32],
    pub reservation_id: [u8; 32],
    pub caller_node: String,
    pub caller_device: String,
    pub caller_key_fingerprint: [u8; 32],
}

#[cfg(feature = "hub-owner-onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedOwnerPlacementLookup {
    pub lookup: OwnerPlacementLookup,
    pub stamp: harw_protocol::onion_rollover::hub_observer::managed_status::ManagedStatusStamp,
}

/// Own field name, so neither lane decodes the reply of the other.
#[cfg(feature = "hub-owner-onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisOwnerPlacementLookup {
    pub lookup: OwnerPlacementLookup,
    pub genesis_stamp:
        harw_protocol::onion_rollover::hub_observer::genesis_status::GenesisStatusStamp,
}

impl OwnerPlacementLookup {
    pub(crate) fn from_fence(
        fence: &OwnerFence,
        activation_epoch: NonZeroU64,
        phase: OwnerPlacementLookupPhase,
        read_correlation: [u8; 32],
        reservation_id: Option<[u8; 32]>,
        caller_node: &str,
        caller_device: &str,
        caller_key_fingerprint: [u8; 32],
    ) -> Result<Self, HubIngressError> {
        Ok(Self {
            schema: RESPONSE_SCHEMA.to_owned(),
            version: if reservation_id.is_some() { 2 } else { 1 },
            tenant: fence.tenant.clone(),
            session: fence.session_id.clone(),
            node: fence.node_id.clone(),
            instance: fence.host_instance.clone(),
            generation: fence.generation,
            owner_epoch: NonZeroU64::new(fence.owner_epoch).ok_or(HubIngressError::Forbidden)?,
            activation_epoch,
            phase,
            read_correlation,
            reservation_id: reservation_id.unwrap_or([0; 32]),
            caller_node: caller_node.to_owned(),
            caller_device: caller_device.to_owned(),
            caller_key_fingerprint,
        })
    }

    fn valid_for(&self, local: &LocalNode) -> bool {
        self.schema == RESPONSE_SCHEMA
            && self.version == 2
            && self.reservation_id != [0; 32]
            && self.node == local.node_id().as_str()
            && self.read_correlation != [0; 32]
            && self.caller_key_fingerprint != [0; 32]
            && [
                &self.tenant,
                &self.session,
                &self.instance,
                &self.node,
                &self.caller_node,
                &self.caller_device,
            ]
            .into_iter()
            .all(|field| valid_id(field))
    }
}

/// Handoff errors deliberately omit received response bodies and lookup IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerPlacementLookupError {
    Configuration,
    Unavailable,
    Denied,
    Deadline,
    WrongProtocol,
}

impl std::fmt::Display for OwnerPlacementLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Configuration => "invalid pinned Hub placement configuration",
            Self::Unavailable => "Hub placement authority is unavailable",
            Self::Denied => "Hub placement lookup was denied",
            Self::Deadline => "Hub placement lookup deadline expired",
            Self::WrongProtocol => "invalid Hub placement response",
        })
    }
}

impl std::error::Error for OwnerPlacementLookupError {}

enum HubRequest {
    OneUse,
    Report,
}

#[cfg(feature = "hub-owner-onion")]
impl HubRequest {
    fn onion_dial_budget(self, ready: bool) -> Result<Duration, OwnerPlacementLookupError> {
        match self {
            // A scheduled report can re-enter bootstrap after the launch
            // attempt failed. Its outer deadline still bounds the entire
            // attempt, including authentication, reauthorization and POST.
            Self::Report => Ok(REPORT_DEADLINE),
            // Never spend a one-use proof or selector waiting for bootstrap.
            Self::OneUse if ready => Ok(CLIENT_DEADLINE),
            Self::OneUse => Err(OwnerPlacementLookupError::Unavailable),
        }
    }
}

// Only retain transports returned by successful requests. With two such
// connections, a report can use the older one while a one-use request
// takes the fresher one. Never dial to fill the spare slot.
#[cfg(feature = "hub-owner-onion")]
#[derive(Default)]
struct IdleOnion {
    channels: std::collections::VecDeque<(Instant, NodeTransportClient)>,
}

#[cfg(feature = "hub-owner-onion")]
impl IdleOnion {
    fn retain_live(&mut self, hub_key: [u8; 32]) {
        self.channels.retain(|(started, transport)| {
            started.elapsed() < REUSABLE_TRANSPORT_AGE
                && transport
                    .owner_process_channel_binding()
                    .is_some_and(|binding| {
                        binding.is_dialer()
                            && binding.verified_peer_key_fingerprint() == Some(hub_key)
                    })
        });
    }

    fn take(
        &mut self,
        request: &HubRequest,
        hub_key: [u8; 32],
    ) -> Option<(Instant, NodeTransportClient)> {
        self.retain_live(hub_key);
        match request {
            HubRequest::OneUse => self.channels.pop_front(),
            HubRequest::Report => self.channels.pop_back(),
        }
    }

    fn recycle(&mut self, started: Instant, client: NodeTransportClient, hub_key: [u8; 32]) {
        // Completion order can differ from dial order. Reuse never resets age.
        let index = self.channels.partition_point(|(other, _)| *other > started);
        self.channels.insert(index, (started, client));
        self.retain_live(hub_key);
        self.channels.truncate(2);
    }
}

/// One startup-selected Hub transport. These routes are mutually exclusive:
/// errors never attempt the other route, DNS or a different destination.
enum HubPlacementTransport {
    LoopbackLab(SocketAddr),
    #[cfg(feature = "hub-owner-onion")]
    Onion {
        client: Arc<harw_onion::OnionClient>,
        locator: harw_onion::OnionLocator,
    },
}

/// A one-route client with an independently provisioned exact Hub key.
pub struct OwnerPlacementLookupClient {
    transport: HubPlacementTransport,
    local: LocalNode,
    hub: NodeIdentity,
    hub_key: [u8; 32],
    verifier: TranscriptWrappedVerifier<PinnedPeers>,
    #[cfg(feature = "hub-owner-onion")]
    idle_onion: std::sync::Mutex<IdleOnion>,
}

impl OwnerPlacementLookupClient {
    /// Explicit loopback laboratory placement. Never permits a remote IP.
    pub fn new_loopback(
        address: SocketAddr,
        local: LocalNode,
        hub: NodeIdentity,
    ) -> Result<Self, OwnerPlacementLookupError> {
        if address.port() == 0 || !address.ip().is_loopback() {
            return Err(OwnerPlacementLookupError::Configuration);
        }
        Self::with_transport(HubPlacementTransport::LoopbackLab(address), local, hub)
    }

    /// Pin the exact independently selected Hub key over one Arti onion
    /// service. This constructor neither opens a stream nor uses a ticket.
    #[cfg(feature = "hub-owner-onion")]
    pub fn new_onion(
        client: Arc<harw_onion::OnionClient>,
        locator: harw_onion::OnionLocator,
        local: LocalNode,
        hub: NodeIdentity,
    ) -> Result<Self, OwnerPlacementLookupError> {
        Self::with_transport(HubPlacementTransport::Onion { client, locator }, local, hub)
    }

    fn with_transport(
        transport: HubPlacementTransport,
        local: LocalNode,
        hub: NodeIdentity,
    ) -> Result<Self, OwnerPlacementLookupError> {
        let hub_key = node_key_fingerprint(&hub.public_key)
            .ok_or(OwnerPlacementLookupError::Configuration)?;
        if !valid_id(hub.node_id.as_str())
            || !valid_id(local.node_id().as_str())
            || local.node_id() == &hub.node_id
            || node_key_fingerprint(&local.identity.public_key).is_none_or(|key| key == hub_key)
        {
            return Err(OwnerPlacementLookupError::Configuration);
        }
        let mut selected = PinnedPeers::new();
        selected
            .pin_identity(&hub)
            .map_err(|_| OwnerPlacementLookupError::Configuration)?;
        Ok(Self {
            transport,
            local,
            hub,
            hub_key,
            verifier: TranscriptWrappedVerifier::new(selected),
            #[cfg(feature = "hub-owner-onion")]
            idle_onion: std::sync::Mutex::new(IdleOnion::default()),
        })
    }

    async fn connect_once(
        &self,
        request: HubRequest,
    ) -> Result<(Instant, NodeTransportClient), OwnerPlacementLookupError> {
        #[cfg(not(feature = "hub-owner-onion"))]
        let _ = request;
        let started = Instant::now();
        let connection = match &self.transport {
            HubPlacementTransport::LoopbackLab(address) => NodeTransportClient::connect(
                *address,
                &self.local,
                &self.hub.node_id,
                &self.verifier,
            )
            .await
            .map_err(|_| OwnerPlacementLookupError::Unavailable),
            #[cfg(feature = "hub-owner-onion")]
            HubPlacementTransport::Onion { client, locator } => {
                let cached = self
                    .idle_onion
                    .lock()
                    .ok()
                    .and_then(|mut idle| idle.take(&request, self.hub_key));
                if let Some(transport) = cached {
                    return Ok(transport);
                }
                let budget = request.onion_dial_budget(client.progress().ready)?;
                let stream = client
                    .dial(locator, budget)
                    .await
                    .map_err(|_| OwnerPlacementLookupError::Unavailable)?;
                NodeTransportClient::connect_over(
                    stream,
                    &self.local,
                    &self.hub.node_id,
                    &self.verifier,
                    &harw_node_transport::ClientOptions::default(),
                )
                .await
                .map_err(|_| OwnerPlacementLookupError::Unavailable)
            }
        }?;
        Ok((started, connection))
    }

    // Reuse only a confirmed authenticated HTTP transport. Every request
    // still redeems its own selector and revalidates authority at the Hub.
    fn recycle(&self, started: Instant, client: NodeTransportClient) {
        #[cfg(feature = "hub-owner-onion")]
        if matches!(self.transport, HubPlacementTransport::Onion { .. })
            && let Ok(mut idle) = self.idle_onion.lock()
        {
            idle.recycle(started, client, self.hub_key);
            return;
        }
        drop((started, client));
    }

    #[cfg(all(
        feature = "hub-owner-placement-listener",
        feature = "hub-owner-process-custody"
    ))]
    pub(crate) fn accepts_hub_channel(
        &self,
        channel: &harw_node_transport::OwnerProcessChannelBinding,
    ) -> bool {
        !channel.is_dialer()
            && channel.peer().node_id == self.hub.node_id
            && channel.verified_peer_key_fingerprint() == Some(self.hub_key)
    }

    #[cfg(all(
        feature = "hub-owner-placement-listener",
        feature = "hub-owner-process-custody"
    ))]
    pub(crate) async fn fetch_presign_once(
        &self,
        selector: [u8; 32],
    ) -> Result<crate::owner_proof_exchange::OwnerPresignPolicy, HubIngressError> {
        self.fetch_presign_at(
            selector,
            crate::owner_proof_exchange::OWNER_PRESIGN_PATH,
            |bytes| {
                let policy =
                    serde_json::from_slice(bytes).map_err(|_| HubIngressError::InvalidReport)?;
                Ok((policy, ()))
            },
        )
        .await
        .map(|(policy, ())| policy)
    }

    #[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
    pub(crate) async fn fetch_managed_presign_once(
        &self,
        selector: [u8; 32],
    ) -> Result<crate::owner_proof_exchange::ManagedPresignReply, HubIngressError> {
        use crate::owner_proof_exchange::{MANAGED_OWNER_PRESIGN_PATH, ManagedPresignReply};
        if !matches!(self.transport, HubPlacementTransport::Onion { .. }) {
            return Err(HubIngressError::Forbidden);
        }
        let (policy, stamp) = self
            .fetch_presign_at(selector, MANAGED_OWNER_PRESIGN_PATH, |bytes| {
                let ManagedPresignReply { policy, stamp } =
                    serde_json::from_slice(bytes).map_err(|_| HubIngressError::InvalidReport)?;
                stamp
                    .canonical_bytes()
                    .map_err(|_| HubIngressError::InvalidReport)?;
                Ok((policy, stamp))
            })
            .await?;
        Ok(ManagedPresignReply { policy, stamp })
    }

    #[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
    pub(crate) async fn fetch_genesis_presign_once(
        &self,
        selector: [u8; 32],
    ) -> Result<crate::owner_proof_exchange::GenesisPresignReply, HubIngressError> {
        use crate::owner_proof_exchange::{GENESIS_OWNER_PRESIGN_PATH, GenesisPresignReply};
        if !matches!(self.transport, HubPlacementTransport::Onion { .. }) {
            return Err(HubIngressError::Forbidden);
        }
        let (policy, genesis_stamp) = self
            .fetch_presign_at(selector, GENESIS_OWNER_PRESIGN_PATH, |bytes| {
                let GenesisPresignReply {
                    policy,
                    genesis_stamp,
                } = serde_json::from_slice(bytes).map_err(|_| HubIngressError::InvalidReport)?;
                genesis_stamp
                    .canonical_bytes()
                    .map_err(|_| HubIngressError::InvalidReport)?;
                Ok((policy, genesis_stamp))
            })
            .await?;
        Ok(GenesisPresignReply {
            policy,
            genesis_stamp,
        })
    }

    #[cfg(all(
        feature = "hub-owner-placement-listener",
        feature = "hub-owner-process-custody"
    ))]
    async fn fetch_presign_at<T>(
        &self,
        selector: [u8; 32],
        path: &'static str,
        decode: impl FnOnce(
            &[u8],
        ) -> Result<
            (crate::owner_proof_exchange::OwnerPresignPolicy, T),
            HubIngressError,
        >,
    ) -> Result<(crate::owner_proof_exchange::OwnerPresignPolicy, T), HubIngressError> {
        use crate::owner_proof_exchange::{
            POLICY_LIMIT, PRESIGN_LIMIT, PresignRequest, json_request,
        };
        let _permit = CLIENT_SLOTS
            .try_acquire()
            .map_err(|_| HubIngressError::Busy)?;
        let attempt = async {
            if selector == [0; 32] {
                return Err(HubIngressError::Forbidden);
            }
            let (started, mut client) = self
                .connect_once(HubRequest::OneUse)
                .await
                .map_err(|_| HubIngressError::Unavailable)?;
            let binding = client
                .owner_process_channel_binding()
                .filter(|binding| {
                    binding.is_dialer()
                        && binding.verified_peer_key_fingerprint() == Some(self.hub_key)
                })
                .ok_or(HubIngressError::Unauthenticated)?;
            let request = json_request(
                path,
                &PresignRequest {
                    version: 1,
                    presign: selector,
                },
                PRESIGN_LIMIT,
            )?;
            let mut response = client
                .send_request(request)
                .await
                .map_err(|_| HubIngressError::Unavailable)?;
            if response.status() != StatusCode::OK {
                return Err(HubIngressError::Forbidden);
            }
            let len = json_len(response.headers(), POLICY_LIMIT)?;
            let bytes = read_json(response.body_mut(), len, POLICY_LIMIT).await?;
            let (policy, value) = decode(&bytes)?;
            if policy.version != 1
                || policy.node != self.local.node_id().as_str()
                || policy.caller_key == [0; 32]
                || policy.reservation == [0; 32]
                || ![
                    &policy.node,
                    &policy.instance,
                    &policy.tenant,
                    &policy.session,
                    &policy.caller_node,
                    &policy.caller_device,
                ]
                .into_iter()
                .all(|value| valid_id(value))
                || binding.verified_peer_key_fingerprint() != Some(self.hub_key)
            {
                return Err(HubIngressError::Forbidden);
            }
            self.recycle(started, client);
            Ok((policy, value))
        };
        tokio::time::timeout(CLIENT_DEADLINE, attempt)
            .await
            .map_err(|_| HubIngressError::Expired)?
    }

    /// Offer one exact locally confirmed hosted assignment to the pinned
    /// Hub. The Hub independently compares it with the authoritative
    /// directory, owner transport key and current NetSec activation. This
    /// publishes no ownership, transcript, listener route or device grant.
    /// Revalidate local placement after connection and before sending.
    ///
    /// # Errors
    /// An invalid, withdrawn, busy, unavailable, refused or timed-out
    /// report never retries or selects a second transport.
    pub async fn publish_owner_report_once<V>(
        &self,
        fence: &OwnerFence,
        authorize: impl FnOnce() -> V,
    ) -> Result<(), OwnerPlacementLookupError>
    where
        V: std::future::Future<Output = bool>,
    {
        static REPORT_SLOTS: Semaphore = Semaphore::const_new(4);
        let _permit = REPORT_SLOTS
            .try_acquire()
            .map_err(|_| OwnerPlacementLookupError::Unavailable)?;
        if fence.owner_epoch == 0 || fence.node_id != self.local.node_id().as_str() {
            return Err(OwnerPlacementLookupError::Denied);
        }
        let payload = encode(fence).map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
        tokio::time::timeout(REPORT_DEADLINE, async {
            let (started, mut client) = self.connect_once(HubRequest::Report).await?;
            let binding = client
                .owner_process_channel_binding()
                .filter(|binding| {
                    binding.is_dialer()
                        && binding.verified_peer_key_fingerprint() == Some(self.hub_key)
                })
                .ok_or(OwnerPlacementLookupError::Denied)?;
            if !authorize().await || binding.verified_peer_key_fingerprint() != Some(self.hub_key) {
                return Err(OwnerPlacementLookupError::Denied);
            }
            let request = Request::builder()
                .method(Method::POST)
                .uri(OWNER_REPORT_PATH)
                .header(HOST, "localhost")
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, payload.len().to_string())
                .body(full_body(payload))
                .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            let response = client
                .send_request(request)
                .await
                .map_err(|_| OwnerPlacementLookupError::Unavailable)?;
            if response.status() != StatusCode::NO_CONTENT
                || binding.verified_peer_key_fingerprint() != Some(self.hub_key)
            {
                return Err(OwnerPlacementLookupError::Denied);
            }
            drop(response);
            self.recycle(started, client);
            Ok(())
        })
        .await
        .map_err(|_| OwnerPlacementLookupError::Deadline)?
    }

    /// One bounded attempt using one fixed path to one authenticated Hub.
    /// A failure or ambiguous result spends this local ticket; no retries,
    /// cached placement, alternate peer, or response-directed actions.
    pub async fn lookup_once(
        &self,
        ticket: OwnerPlacementLookupId,
    ) -> Result<OwnerPlacementLookup, OwnerPlacementLookupError> {
        self.lookup_at(&ticket, OWNER_PLACEMENT_PATH, RESPONSE_LIMIT, |bytes| {
            let lookup = serde_json::from_slice(bytes)
                .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            Ok((lookup, ()))
        })
        .await
        .map(|(lookup, ())| lookup)
    }

    #[cfg(feature = "hub-owner-onion")]
    pub async fn lookup_managed_once(
        &self,
        ticket: &OwnerPlacementLookupId,
    ) -> Result<ManagedOwnerPlacementLookup, OwnerPlacementLookupError> {
        if !matches!(self.transport, HubPlacementTransport::Onion { .. }) {
            return Err(OwnerPlacementLookupError::Configuration);
        }
        let (lookup, stamp) = self
            .lookup_at(
                ticket,
                MANAGED_OWNER_PLACEMENT_PATH,
                MANAGED_LOOKUP_LIMIT,
                |bytes| {
                    let ManagedOwnerPlacementLookup { lookup, stamp } =
                        serde_json::from_slice(bytes)
                            .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
                    stamp
                        .canonical_bytes()
                        .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
                    Ok((lookup, stamp))
                },
            )
            .await?;
        Ok(ManagedOwnerPlacementLookup { lookup, stamp })
    }

    #[cfg(feature = "hub-owner-onion")]
    pub async fn lookup_genesis_once(
        &self,
        ticket: &OwnerPlacementLookupId,
    ) -> Result<GenesisOwnerPlacementLookup, OwnerPlacementLookupError> {
        if !matches!(self.transport, HubPlacementTransport::Onion { .. }) {
            return Err(OwnerPlacementLookupError::Configuration);
        }
        let (lookup, genesis_stamp) = self
            .lookup_at(
                ticket,
                GENESIS_OWNER_PLACEMENT_PATH,
                GENESIS_LOOKUP_LIMIT,
                |bytes| {
                    let GenesisOwnerPlacementLookup {
                        lookup,
                        genesis_stamp,
                    } = serde_json::from_slice(bytes)
                        .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
                    genesis_stamp
                        .canonical_bytes()
                        .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
                    Ok((lookup, genesis_stamp))
                },
            )
            .await?;
        Ok(GenesisOwnerPlacementLookup {
            lookup,
            genesis_stamp,
        })
    }

    async fn lookup_at<T>(
        &self,
        ticket: &OwnerPlacementLookupId,
        path: &'static str,
        limit: usize,
        decode: impl FnOnce(&[u8]) -> Result<(OwnerPlacementLookup, T), OwnerPlacementLookupError>,
    ) -> Result<(OwnerPlacementLookup, T), OwnerPlacementLookupError> {
        let _permit = CLIENT_SLOTS
            .try_acquire()
            .map_err(|_| OwnerPlacementLookupError::Unavailable)?;
        tokio::time::timeout(CLIENT_DEADLINE, async {
            let (started, mut client) = self.connect_once(HubRequest::OneUse).await?;
            let binding = client
                .owner_process_channel_binding()
                .filter(|binding| {
                    binding.is_dialer()
                        && binding.verified_peer_key_fingerprint() == Some(self.hub_key)
                })
                .ok_or(OwnerPlacementLookupError::Denied)?;
            let payload = serde_json::to_vec(&LookupRequest {
                schema: REQUEST_SCHEMA.to_owned(),
                version: 1,
                id: *ticket.as_bytes(),
            })
            .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            if payload.len() > REQUEST_LIMIT {
                return Err(OwnerPlacementLookupError::WrongProtocol);
            }
            let request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(HOST, "localhost")
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, payload.len().to_string())
                .body(full_body(payload))
                .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            let mut response = client
                .send_request(request)
                .await
                .map_err(|_| OwnerPlacementLookupError::Unavailable)?;
            if response.status() != StatusCode::OK {
                return Err(OwnerPlacementLookupError::Denied);
            }
            let length = json_len(response.headers(), limit)
                .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            let bytes = read_json(response.body_mut(), length, limit)
                .await
                .map_err(|_| OwnerPlacementLookupError::WrongProtocol)?;
            let (result, value) = decode(&bytes)?;
            if !result.valid_for(&self.local)
                || binding.verified_peer_key_fingerprint() != Some(self.hub_key)
            {
                return Err(OwnerPlacementLookupError::Denied);
            }
            self.recycle(started, client);
            Ok((result, value))
        })
        .await
        .map_err(|_| OwnerPlacementLookupError::Deadline)?
    }
}

#[cfg(feature = "hub-owner-local-host")]
impl harw_session_host::DirectOwnerPlacementAuthority for OwnerPlacementLookupClient {
    fn lookup(
        &self,
        id: OwnerPlacementLookupId,
    ) -> harw_protocol::PortFuture<'_, harw_session_host::CurrentOwnerPlacement> {
        Box::pin(async move {
            host_placement(
                self.lookup_once(id)
                    .await
                    .map_err(|_| unavailable_placement())?,
            )
        })
    }

    #[cfg(feature = "hub-owner-onion")]
    fn supports_managed_status(&self) -> bool {
        matches!(self.transport, HubPlacementTransport::Onion { .. })
    }

    #[cfg(feature = "hub-owner-onion")]
    fn lookup_managed(
        &self,
        id: OwnerPlacementLookupId,
    ) -> harw_protocol::PortFuture<
        '_,
        (
            harw_session_host::CurrentOwnerPlacement,
            harw_protocol::onion_rollover::hub_observer::managed_status::ManagedStatusStamp,
        ),
    > {
        Box::pin(async move {
            let managed = self
                .lookup_managed_once(&id)
                .await
                .map_err(|_| unavailable_placement())?;
            Ok((host_placement(managed.lookup)?, managed.stamp))
        })
    }

    #[cfg(feature = "hub-owner-onion")]
    fn supports_genesis_status(&self) -> bool {
        matches!(self.transport, HubPlacementTransport::Onion { .. })
    }

    #[cfg(feature = "hub-owner-onion")]
    fn lookup_genesis(
        &self,
        id: OwnerPlacementLookupId,
    ) -> harw_protocol::PortFuture<
        '_,
        (
            harw_session_host::CurrentOwnerPlacement,
            harw_protocol::onion_rollover::hub_observer::genesis_status::GenesisStatusStamp,
        ),
    > {
        Box::pin(async move {
            let genesis = self
                .lookup_genesis_once(&id)
                .await
                .map_err(|_| unavailable_placement())?;
            Ok((host_placement(genesis.lookup)?, genesis.genesis_stamp))
        })
    }
}

#[cfg(feature = "hub-owner-local-host")]
fn unavailable_placement() -> harw_protocol::PortError {
    harw_protocol::PortError::Denied("current owner placement unavailable".into())
}

#[cfg(feature = "hub-owner-local-host")]
fn host_placement(
    current: OwnerPlacementLookup,
) -> Result<harw_session_host::CurrentOwnerPlacement, harw_protocol::PortError> {
    Ok(harw_session_host::CurrentOwnerPlacement {
        tenant: current
            .tenant
            .try_into()
            .map_err(|_| unavailable_placement())?,
        session: current
            .session
            .try_into()
            .map_err(|_| unavailable_placement())?,
        owner_node: current
            .node
            .try_into()
            .map_err(|_| unavailable_placement())?,
        owner_instance: current.instance,
        owner_epoch: current.owner_epoch,
        placement_generation: current.generation,
        activation_epoch: current.activation_epoch,
        caller_node: current
            .caller_node
            .try_into()
            .map_err(|_| unavailable_placement())?,
        caller_device: current
            .caller_device
            .try_into()
            .map_err(|_| unavailable_placement())?,
        caller_key_fingerprint: current.caller_key_fingerprint,
        read_correlation: current.read_correlation,
        reservation_id: current.reservation_id,
        phase: current.phase,
    })
}

#[cfg(all(test, feature = "hub-owner-onion"))]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_node_transport::{
        ML_DSA_65_SIGNATURE_LEN, NodeBody, NodeSigner, NodeTransportServer, SignFuture,
        SignerError, TranscriptWrappedSigner, empty_body,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    struct TestSigner(PqdsaKeyPair);

    impl NodeSigner for TestSigner {
        fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
            Box::pin(async move {
                let mut bytes = vec![0; ML_DSA_65_SIGNATURE_LEN];
                let written = self
                    .0
                    .sign(transcript, &mut bytes)
                    .map_err(|_| SignerError::new("test signature failed"))?;
                bytes.truncate(written);
                Ok(bytes)
            })
        }
    }

    pub(crate) fn node(name: &str, seed: u8) -> TestResult<LocalNode> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
            .map_err(|_| "test key failed")?;
        let identity = NodeIdentity {
            node_id: serde_json::from_value(serde_json::json!(name))?,
            public_key: key.public_key().as_ref().to_vec(),
            key_ref: String::new(),
        };
        Ok(LocalNode::new(
            identity,
            Arc::new(TranscriptWrappedSigner::new(TestSigner(key))),
        ))
    }

    #[derive(Clone, Default)]
    pub(crate) struct RequestCounter(Arc<AtomicUsize>);

    impl RequestCounter {
        pub(crate) fn count(&self) -> usize {
            self.0.load(Ordering::Acquire)
        }
    }

    impl<B> tower_service::Service<Request<B>> for RequestCounter {
        type Response = http::Response<NodeBody>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Request<B>) -> Self::Future {
            self.0.fetch_add(1, Ordering::AcqRel);
            std::future::ready(Ok(http::Response::new(empty_body())))
        }
    }

    async fn exchange(client: &mut NodeTransportClient) -> TestResult {
        let request = Request::builder()
            .uri("/")
            .header(HOST, "localhost")
            .body(empty_body())?;
        let response =
            tokio::time::timeout(CLIENT_DEADLINE, client.send_request(request)).await??;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            http_body_util::BodyExt::collect(response.into_body())
                .await?
                .to_bytes()
                .is_empty()
        );
        Ok(())
    }

    pub(crate) async fn test_channel<F>(
        caller: &LocalNode,
        target: &LocalNode,
        serve: impl FnOnce(NodeTransportServer, tokio::io::DuplexStream) -> F,
    ) -> TestResult<NodeTransportClient>
    where
        F: std::future::Future<Output = Result<(), harw_node_transport::TransportError>>
            + Send
            + 'static,
    {
        let mut callers = PinnedPeers::new();
        callers.pin_identity(&caller.identity)?;
        let mut targets = PinnedPeers::new();
        targets.pin_identity(&target.identity)?;
        let server = NodeTransportServer::new(
            target.clone(),
            Arc::new(TranscriptWrappedVerifier::new(callers)),
            Default::default(),
        )?;
        let (dialer, listener) = tokio::io::duplex(64 * 1024);
        let _server = tokio::spawn(serve(server, listener));
        Ok(NodeTransportClient::connect_over(
            dialer,
            caller,
            target.node_id(),
            &TranscriptWrappedVerifier::new(targets),
            &Default::default(),
        )
        .await?)
    }

    // Exercise authenticated HTTP/1 reuse entirely over in-memory streams.
    async fn channel() -> TestResult<(NodeTransportClient, [u8; 32])> {
        let owner = node("owner", 1)?;
        let hub = node("hub", 2)?;
        let mut client = test_channel(&owner, &hub, |server, io| async move {
            server
                .serve_io(io, RequestCounter::default(), CLIENT_DEADLINE)
                .await
        })
        .await?;
        exchange(&mut client).await?;
        Ok((
            client,
            node_key_fingerprint(&hub.identity.public_key).ok_or("missing test pin")?,
        ))
    }

    #[tokio::test]
    async fn report_leaves_a_second_authenticated_channel_for_one_use() -> TestResult {
        let (first, key) = channel().await?;
        let (second, _) = channel().await?;
        let (third, _) = channel().await?;
        let newest = Instant::now();
        let middle = newest
            .checked_sub(Duration::from_secs(1))
            .ok_or("test clock")?;
        let oldest = newest
            .checked_sub(Duration::from_secs(2))
            .ok_or("test clock")?;
        let mut idle = IdleOnion::default();
        idle.recycle(newest, third, key);
        idle.recycle(oldest, first, key);
        idle.recycle(middle, second, key);

        let (report_start, mut report) = idle.take(&HubRequest::Report, key).ok_or("report")?;
        assert_eq!(report_start, middle);
        let (status_start, mut status) = idle.take(&HubRequest::OneUse, key).ok_or("status")?;
        assert_eq!(status_start, newest);
        assert!(idle.take(&HubRequest::Report, key).is_none());
        exchange(&mut status).await?;
        idle.recycle(status_start, status, key);
        let (lookup_start, mut lookup) = idle.take(&HubRequest::OneUse, key).ok_or("lookup")?;
        assert_eq!(lookup_start, newest);
        exchange(&mut lookup).await?;
        exchange(&mut report).await?;
        Ok(())
    }

    #[tokio::test]
    async fn idle_channels_require_current_age_and_exact_pin() -> TestResult {
        let (expired, key) = channel().await?;
        let (live, _) = channel().await?;
        let mut idle = IdleOnion::default();
        let now = Instant::now();
        idle.recycle(now, live, key);
        idle.recycle(
            now.checked_sub(REUSABLE_TRANSPORT_AGE)
                .ok_or("test clock")?,
            expired,
            key,
        );
        let (started, live) = idle
            .take(&HubRequest::Report, key)
            .ok_or("only live channel")?;
        assert_eq!(started, now);
        assert!(idle.take(&HubRequest::OneUse, key).is_none());
        idle.recycle(started, live, key);
        let mut wrong = key;
        wrong[0] ^= 1;
        assert!(idle.take(&HubRequest::OneUse, wrong).is_none());
        assert!(idle.take(&HubRequest::Report, key).is_none());
        Ok(())
    }

    #[test]
    fn only_a_report_can_restart_bootstrap_after_launch_failure() {
        let unavailable = OwnerPlacementLookupError::Unavailable;
        assert_eq!(
            HubRequest::OneUse.onion_dial_budget(false),
            Err(unavailable)
        );
        for ready in [false, true] {
            assert_eq!(
                HubRequest::Report.onion_dial_budget(ready),
                Ok(Duration::from_secs(8))
            );
        }
        assert_eq!(
            HubRequest::OneUse.onion_dial_budget(true),
            Ok(Duration::from_secs(3))
        );
    }
}
