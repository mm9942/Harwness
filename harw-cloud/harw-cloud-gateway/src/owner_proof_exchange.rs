//! Explicit fixed process-proof channels. No endpoint or pin is derived from
//! a message, and no process key is loaded or deployed by this module.

use harw_node_transport::{
    LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeBody, NodeTransportClient, OwnerProcessChannelBinding,
    full_body, node_key_fingerprint,
};
use http::{Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
#[cfg(feature = "hub-owner-onion")]
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use std::{future::Future, pin::Pin};

#[cfg(feature = "hub-owner-onion")]
use crate::owner_direct_link::ConfiguredOwnerDirectLink;
use crate::owner_direct_link::{DirectOwnerStatusPlan, OwnerProofEndpoint};
use crate::owner_ingress::HubIngressError;
use crate::owner_placement_listener::{
    OwnerPlacementProofExchange, OwnerPlacementProofLink, refusal,
};
use crate::owner_report::{json_len, read_json, request_len};

#[cfg(feature = "hub-owner-onion")]
pub use harw_protocol::onion_rollover::hub_observer::genesis_status::GENESIS_OWNER_PROOF_PATH;
#[cfg(feature = "hub-owner-onion")]
pub use harw_protocol::onion_rollover::hub_observer::managed_status::MANAGED_OWNER_PROOF_PATH;
pub use harw_protocol::owner_placement::OWNER_PROOF_PATH;
#[cfg(feature = "hub-owner-onion")]
pub const MANAGED_OWNER_PRESIGN_PATH: &str = "/v1/hub/managed-owner-placement-presign";
#[cfg(feature = "hub-owner-onion")]
pub const GENESIS_OWNER_PRESIGN_PATH: &str = "/v1/hub/genesis-owner-placement-presign";

pub const OWNER_PRESIGN_PATH: &str = "/v1/hub/owner-placement-presign";
#[cfg(feature = "hub-owner-onion")]
pub(crate) const MANAGED_PROOF_LIMIT: usize =
    crate::owner_process_proof::managed_status::MAX_MANAGED_STATUS_TRANSCRIPT_BYTES * 4 + 512;
#[cfg(feature = "hub-owner-onion")]
pub(crate) const GENESIS_PROOF_LIMIT: usize =
    crate::owner_process_proof::genesis_status::MAX_GENESIS_STATUS_TRANSCRIPT_BYTES * 4 + 512;
pub(crate) const PROOF_LIMIT: usize = 8192;
pub(crate) const PRESIGN_LIMIT: usize = 256;
pub(crate) const POLICY_LIMIT: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProofRequest {
    pub version: u8,
    pub reservation: [u8; 32],
    pub presign: [u8; 32],
    pub transcript: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PresignRequest {
    pub version: u8,
    pub presign: [u8; 32],
}

/// Pinned policy snapshot from the actual Hub pre-sign endpoint, not the
/// outer proof request. It is not an owner-side authorization.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerPresignPolicy {
    pub version: u8,
    pub node: String,
    pub instance: String,
    pub tenant: String,
    pub session: String,
    pub generation: std::num::NonZeroU64,
    pub epoch: std::num::NonZeroU64,
    pub activation: std::num::NonZeroU64,
    pub caller_node: String,
    pub caller_device: String,
    pub caller_key: [u8; 32],
    pub policy_revision: u64,
    pub reservation: [u8; 32],
    pub transcript_digest: [u8; 32],
}

#[cfg(feature = "hub-owner-onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPresignReply {
    pub policy: OwnerPresignPolicy,
    pub stamp: harw_protocol::onion_rollover::hub_observer::managed_status::ManagedStatusStamp,
}

/// Own field name, so neither lane decodes the reply of the other.
#[cfg(feature = "hub-owner-onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisPresignReply {
    pub policy: OwnerPresignPolicy,
    pub genesis_stamp:
        harw_protocol::onion_rollover::hub_observer::genesis_status::GenesisStatusStamp,
}

pub(crate) fn transcript_digest(bytes: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut fixed = [0; 32];
    fixed.copy_from_slice(digest.as_ref());
    fixed
}

/// Concrete outbound exchange from one provisioned Hub identity, only to
/// the operator-configured node/address and sealed key in each exact plan.
pub struct PinnedOwnerPlacementProofExchange {
    local: LocalNode,
    route: ProofRoute,
    #[cfg(feature = "hub-owner-onion")]
    prepared: Arc<Mutex<BTreeMap<String, PreparedProofTransport>>>,
}

#[cfg(feature = "hub-owner-onion")]
struct PreparedProofTransport {
    link: Arc<ConfiguredOwnerDirectLink>,
    started: Instant,
    generation: Arc<()>,
    transport: tokio::sync::oneshot::Receiver<NodeTransportClient>,
    listener_live: Arc<AtomicBool>,
    ready: tokio::sync::watch::Receiver<Option<OwnerProcessChannelBinding>>,
}

#[cfg(feature = "hub-owner-onion")]
const PREPARATION_DIAL: Duration = Duration::from_secs(8);
#[cfg(feature = "hub-owner-onion")]
const PREPARATION_LIFETIME: Duration = Duration::from_secs(18);

// An Owner renews every ten seconds. Do not trade a ready, one-use
// connection for a cold dial just as a phone finishes connecting. Holding
// the slot never renews its age, and open() still checks the exact plan,
// process channel and key before it can use the transport.
#[cfg(feature = "hub-owner-onion")]
fn keep_preparation<T>(
    age: Duration,
    same_link: bool,
    current: bool,
    transport: &tokio::sync::oneshot::Receiver<T>,
) -> bool {
    current
        && (age < PREPARATION_DIAL
            || (same_link && age < PREPARATION_LIFETIME && !transport.is_empty()))
}

enum ProofRoute {
    Tcp,
    #[cfg(feature = "hub-owner-onion")]
    Onion(std::sync::Arc<harw_onion::OnionClient>),
}

impl PinnedOwnerPlacementProofExchange {
    pub fn new(local: LocalNode) -> Self {
        Self {
            local,
            route: ProofRoute::Tcp,
            #[cfg(feature = "hub-owner-onion")]
            prepared: Arc::default(),
        }
    }

    /// Own the startup-selected Tor client. This instance cannot use TCP,
    /// even when given a mismatched plan or when Tor is unavailable.
    #[cfg(feature = "hub-owner-onion")]
    pub fn new_onion(local: LocalNode, client: std::sync::Arc<harw_onion::OnionClient>) -> Self {
        Self {
            local,
            route: ProofRoute::Onion(client),
            prepared: Arc::default(),
        }
    }

    /// Wait for the current reporter dial without consuming the one-use client.
    /// This local readiness hint neither requests a proof nor authorizes a
    /// status read. The exact plan and channel are checked again by open().
    #[cfg(feature = "hub-owner-onion")]
    pub async fn wait_prepared(
        &self,
        node: &str,
        deadline: Instant,
    ) -> Result<(), HubIngressError> {
        use HubIngressError::{Expired, Unavailable};

        if Instant::now() >= deadline {
            return Err(Expired);
        }
        let (generation, mut signal, until) = {
            let slots = self.prepared.lock().map_err(|_| Unavailable)?;
            let slot = slots.get(node).ok_or(Unavailable)?;
            (
                Arc::clone(&slot.generation),
                slot.ready.clone(),
                deadline.min(slot.started + PREPARATION_LIFETIME),
            )
        };
        let channel = tokio::time::timeout_at(until.into(), signal.wait_for(Option::is_some))
            .await
            .map_err(|_| Expired)?
            .map_err(|_| Unavailable)?
            .as_ref()
            .cloned()
            .ok_or(Unavailable)?;
        let slots = self.prepared.lock().map_err(|_| Unavailable)?;
        let slot = slots.get(node).ok_or(Unavailable)?;
        if Instant::now() >= until {
            return Err(Expired);
        }
        if !Arc::ptr_eq(&slot.generation, &generation)
            || !slot.listener_live.load(Ordering::Acquire)
            || slot.transport.is_empty()
            || !channel.is_live()
        {
            return Err(Unavailable);
        }
        Ok(())
    }
}

struct FixedProofLink {
    client: NodeTransportClient,
    channel: OwnerProcessChannelBinding,
}

impl OwnerPlacementProofExchange for PinnedOwnerPlacementProofExchange {
    #[cfg(feature = "hub-owner-onion")]
    fn prepare_reporter(
        &self,
        link: Arc<ConfiguredOwnerDirectLink>,
        listener_live: Arc<AtomicBool>,
    ) {
        let ProofRoute::Onion(tor) = &self.route else {
            return;
        };
        let Some((_, identity, _)) = link.onion_target() else {
            return;
        };
        if identity.node_id == *self.local.node_id() {
            return;
        }
        let node = identity.node_id.as_str().to_owned();
        let (send, receive) = tokio::sync::oneshot::channel();
        let (ready_tx, ready) = tokio::sync::watch::channel(None);
        let started = Instant::now();
        let generation = Arc::new(());
        {
            let Ok(mut prepared) = self.prepared.lock() else {
                return;
            };
            if prepared.get(&node).is_some_and(|slot| {
                keep_preparation(
                    slot.started.elapsed(),
                    Arc::ptr_eq(&slot.link, &link),
                    slot.listener_live.load(Ordering::Acquire)
                        && slot
                            .ready
                            .borrow()
                            .as_ref()
                            .is_none_or(OwnerProcessChannelBinding::is_live),
                    &slot.transport,
                )
            }) {
                return;
            }
            prepared.insert(
                node.clone(),
                PreparedProofTransport {
                    link: Arc::clone(&link),
                    started,
                    generation: Arc::clone(&generation),
                    transport: receive,
                    listener_live: Arc::clone(&listener_live),
                    ready,
                },
            );
        }
        let prepared = Arc::downgrade(&self.prepared);
        let tor = Arc::clone(tor);
        let local = self.local.clone();
        let _task = tokio::spawn(async move {
            if let Some((locator, identity, verifier)) = link.onion_target() {
                let dial = async {
                    let stream = tor.dial(locator, PREPARATION_DIAL).await.ok()?;
                    NodeTransportClient::connect_over(
                        stream,
                        &local,
                        &identity.node_id,
                        verifier,
                        &harw_node_transport::ClientOptions::default(),
                    )
                    .await
                    .ok()
                };
                if let Ok(Some(client)) = tokio::time::timeout(PREPARATION_DIAL, dial).await
                    && let Some(key) = node_key_fingerprint(&identity.public_key)
                    && let Some(binding) = client.owner_process_channel_binding()
                    && binding.is_dialer()
                    && binding.peer().node_id == identity.node_id
                    && binding.verified_peer_key_fingerprint() == Some(key)
                    && binding.is_live()
                    && listener_live.load(Ordering::Acquire)
                    && send.send(client).is_ok()
                {
                    // A weak witness cannot keep a retired connection alive.
                    ready_tx.send_replace(Some(binding));
                    tokio::time::sleep_until(tokio::time::Instant::from_std(
                        started + PREPARATION_LIFETIME,
                    ))
                    .await;
                }
            }
            if let Some(prepared) = prepared.upgrade()
                && let Ok(mut slots) = prepared.lock()
                && slots
                    .get(&node)
                    .is_some_and(|slot| Arc::ptr_eq(&slot.generation, &generation))
            {
                slots.remove(&node);
            }
        });
    }

    fn open<'a>(
        &'a self,
        plan: &'a DirectOwnerStatusPlan,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Box<dyn OwnerPlacementProofLink>, HubIngressError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let expected = plan.node_identity();
            if self.local.node_id() == &expected.node_id {
                return Err(HubIngressError::Forbidden);
            }
            let remaining = plan
                .expires_at()
                .checked_duration_since(std::time::Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or(HubIngressError::Unavailable)?;
            let client = tokio::time::timeout(remaining, async {
                match (&self.route, plan.endpoint()) {
                    (ProofRoute::Tcp, OwnerProofEndpoint::Tcp(address)) => {
                        NodeTransportClient::connect(
                            *address,
                            &self.local,
                            &expected.node_id,
                            plan.verifier(),
                        )
                        .await
                        .map_err(|_| HubIngressError::Unavailable)
                    }
                    #[cfg(feature = "hub-owner-onion")]
                    (ProofRoute::Onion(tor), OwnerProofEndpoint::Onion(locator)) => {
                        let prepared = self.prepared.lock().ok().and_then(|mut slots| {
                            let slot = slots.remove(plan.owner_node())?;
                            (plan.matches_link(&slot.link)
                                && slot.started.elapsed() < PREPARATION_LIFETIME
                                && slot.listener_live.load(Ordering::Acquire))
                            .then_some(slot.transport)
                        });
                        if let Some(prepared) = prepared
                            && let Ok(client) = prepared.await
                            && client
                                .owner_process_channel_binding()
                                .is_some_and(|binding| {
                                    binding.is_live()
                                        && binding.is_dialer()
                                        && binding.peer().node_id == expected.node_id
                                        && node_key_fingerprint(&expected.public_key).is_some_and(
                                            |key| {
                                                binding.verified_peer_key_fingerprint() == Some(key)
                                            },
                                        )
                                })
                        {
                            return Ok(client);
                        }
                        let io = tor
                            .dial(locator, remaining)
                            .await
                            .map_err(|_| HubIngressError::Unavailable)?;
                        NodeTransportClient::connect_over(
                            io,
                            &self.local,
                            &expected.node_id,
                            plan.verifier(),
                            &harw_node_transport::ClientOptions::default(),
                        )
                        .await
                        .map_err(|_| HubIngressError::Unavailable)
                    }
                    #[cfg(feature = "hub-owner-onion")]
                    _ => Err(HubIngressError::Forbidden),
                }
            })
            .await
            .map_err(|_| HubIngressError::Unavailable)??;
            let key =
                node_key_fingerprint(&expected.public_key).ok_or(HubIngressError::Forbidden)?;
            let channel = client
                .owner_process_channel_binding()
                .filter(|binding| {
                    binding.is_dialer() && binding.verified_peer_key_fingerprint() == Some(key)
                })
                .ok_or(HubIngressError::Unauthenticated)?;
            Ok(Box::new(FixedProofLink { client, channel }) as Box<dyn OwnerPlacementProofLink>)
        })
    }
}

impl OwnerPlacementProofLink for FixedProofLink {
    fn channel(&self) -> &OwnerProcessChannelBinding {
        &self.channel
    }

    fn sign_observe<'a>(
        &'a mut self,
        transcript: &'a [u8],
        reservation: [u8; 32],
        presign: [u8; 32],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HubIngressError>> + Send + 'a>> {
        self.sign_at(
            OWNER_PROOF_PATH,
            PROOF_LIMIT,
            transcript,
            reservation,
            presign,
        )
    }

    #[cfg(feature = "hub-owner-onion")]
    fn sign_managed_observe<'a>(
        &'a mut self,
        transcript: &'a [u8],
        reservation: [u8; 32],
        presign: [u8; 32],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HubIngressError>> + Send + 'a>> {
        self.sign_at(
            MANAGED_OWNER_PROOF_PATH,
            MANAGED_PROOF_LIMIT,
            transcript,
            reservation,
            presign,
        )
    }

    #[cfg(feature = "hub-owner-onion")]
    fn sign_genesis_observe<'a>(
        &'a mut self,
        transcript: &'a [u8],
        reservation: [u8; 32],
        presign: [u8; 32],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HubIngressError>> + Send + 'a>> {
        self.sign_at(
            GENESIS_OWNER_PROOF_PATH,
            GENESIS_PROOF_LIMIT,
            transcript,
            reservation,
            presign,
        )
    }
}

impl FixedProofLink {
    fn sign_at<'a>(
        &'a mut self,
        path: &'static str,
        limit: usize,
        transcript: &'a [u8],
        reservation: [u8; 32],
        presign: [u8; 32],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HubIngressError>> + Send + 'a>> {
        Box::pin(async move {
            let request = json_request(
                path,
                &ProofRequest {
                    version: 1,
                    reservation,
                    presign,
                    transcript: transcript.to_vec(),
                },
                limit,
            )?;
            let mut response = self
                .client
                .send_request(request)
                .await
                .map_err(|_| HubIngressError::Unavailable)?;
            if response.status() != StatusCode::OK {
                return Err(HubIngressError::Forbidden);
            }
            let len = json_len(response.headers(), ML_DSA_65_SIGNATURE_LEN * 4 + 128)?;
            let body =
                read_json(response.body_mut(), len, ML_DSA_65_SIGNATURE_LEN * 4 + 128).await?;
            let result: ProofResponse =
                serde_json::from_slice(&body).map_err(|_| HubIngressError::InvalidReport)?;
            if result.version != 1
                || result.signature.len() != ML_DSA_65_SIGNATURE_LEN
                || !self.channel.is_live()
            {
                return Err(HubIngressError::Forbidden);
            }
            Ok(result.signature)
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProofResponse {
    pub(crate) version: u8,
    pub(crate) signature: Vec<u8>,
}

pub(crate) fn json_request<T: Serialize>(
    path: &'static str,
    payload: &T,
    cap: usize,
) -> Result<Request<NodeBody>, HubIngressError> {
    let bytes = serde_json::to_vec(payload).map_err(|_| HubIngressError::InvalidReport)?;
    if bytes.len() > cap {
        return Err(HubIngressError::BodyLimit);
    }
    Request::post(path)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(full_body(bytes))
        .map_err(|_| HubIngressError::WrongProtocol)
}

/// An explicitly deployed owner implementation redeems the exact local
/// reservation and acquires policy independently from the pinned Hub.
/// No identity from a request becomes a HostConnection.
pub trait ReservedObserveSigner: Send + Sync {
    fn sign<'a>(
        &'a self,
        channel: &'a OwnerProcessChannelBinding,
        reservation: [u8; 32],
        presign: [u8; 32],
        transcript: &'a [u8],
    ) -> Pin<
        Box<
            dyn Future<Output = Result<[u8; ML_DSA_65_SIGNATURE_LEN], HubIngressError>> + Send + 'a,
        >,
    >;
}

/// Fixed owner-side proof handler. Call only inside the actual pinned Hub
/// NodeTransport service, on its accepted side. It installs no listener.
pub async fn owner_observe_proof_response<B>(
    mut request: Request<B>,
    expected_hub: &str,
    pinned_hub_key: [u8; 32],
    signer: &dyn ReservedObserveSigner,
) -> Response<NodeBody>
where
    B: BodyExt + Unpin + Send,
    B::Data: AsRef<[u8]> + Send,
{
    let work = async {
        let channel = harw_node_transport::owner_process_channel_binding_of(&request)
            .filter(|binding| {
                !binding.is_dialer()
                    && binding.peer().node_id.as_str() == expected_hub
                    && pinned_hub_key != [0; 32]
                    && binding.verified_peer_key_fingerprint() == Some(pinned_hub_key)
            })
            .ok_or(HubIngressError::Unauthenticated)?;
        let len = request_len(&request, OWNER_PROOF_PATH, PROOF_LIMIT)?;
        let _permit = SIGN_HTTP_SLOTS
            .try_acquire()
            .map_err(|_| HubIngressError::Busy)?;
        let body = read_json(request.body_mut(), len, PROOF_LIMIT).await?;
        let proof: ProofRequest =
            serde_json::from_slice(&body).map_err(|_| HubIngressError::InvalidReport)?;
        if proof.version != 1 || proof.reservation == [0; 32] || proof.presign == [0; 32] {
            return Err(HubIngressError::Forbidden);
        }
        let signature = signer
            .sign(
                &channel,
                proof.reservation,
                proof.presign,
                &proof.transcript,
            )
            .await?;
        if channel.verified_peer_key_fingerprint() != Some(pinned_hub_key) {
            return Err(HubIngressError::Unauthenticated);
        }
        serde_json::to_vec(&ProofResponse {
            version: 1,
            signature: signature.to_vec(),
        })
        .map_err(|_| HubIngressError::Unavailable)
    };
    match tokio::time::timeout(std::time::Duration::from_secs(4), work).await {
        Ok(Ok(body)) => crate::owner_ingress::placement_json_response(body),
        _ => refusal(),
    }
}

static SIGN_HTTP_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

#[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
mod genesis_owner;
#[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
pub use genesis_owner::LocalGenesisOwnerStatusPolicy;
#[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
mod managed_owner;
#[cfg(all(feature = "hub-owner-onion", feature = "hub-owner-process-custody"))]
pub use managed_owner::{LocalManagedOwnerStatusPolicy, ManagedOwnerProofFreshness};

/// Actual owner-side bridge to the independently pinned Hub authority and
/// the exact originating local WebSocket. No key provisioning or mount.
#[cfg(feature = "hub-owner-process-custody")]
pub struct PinnedReservedObserveSigner {
    host: harw_session_host::SessionHost,
    custody: crate::owner_process_proof::OwnerProcessCustody,
    hub: std::sync::Arc<crate::owner_placement::OwnerPlacementLookupClient>,
}

#[cfg(feature = "hub-owner-process-custody")]
impl PinnedReservedObserveSigner {
    /// Trusted startup supplies the actual mounted Host and dedicated key.
    pub fn new(
        host: harw_session_host::SessionHost,
        custody: crate::owner_process_proof::OwnerProcessCustody,
        hub: std::sync::Arc<crate::owner_placement::OwnerPlacementLookupClient>,
    ) -> Self {
        Self { host, custody, hub }
    }

    /// Answers a successor challenge with the mounted Owner's process key
    /// on the already pinned Hub channel.
    #[cfg(feature = "hub-owner-onion")]
    pub async fn handle_hub_successor<B>(
        &self,
        request: Request<B>,
        policy: crate::owner_process_proof::hub_observer::LocalHubSuccessorPolicy<'_>,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        if self.host.is_draining()
            || !harw_node_transport::owner_process_channel_binding_of(&request)
                .is_some_and(|channel| self.hub.accepts_hub_channel(&channel))
        {
            return refusal();
        }
        crate::owner_process_proof::hub_observer::owner_hub_successor_response(
            request,
            &self.custody,
            policy,
        )
        .await
    }
}

#[cfg(feature = "hub-owner-process-custody")]
impl ReservedObserveSigner for PinnedReservedObserveSigner {
    fn sign<'a>(
        &'a self,
        channel: &'a OwnerProcessChannelBinding,
        reservation: [u8; 32],
        presign: [u8; 32],
        transcript: &'a [u8],
    ) -> Pin<
        Box<
            dyn Future<Output = Result<[u8; ML_DSA_65_SIGNATURE_LEN], HubIngressError>> + Send + 'a,
        >,
    > {
        Box::pin(async move {
            use crate::owner_process_proof::LocalOwnerObservePolicy;
            use crate::route_admission::{CallerGrant, OwnerFence};
            use harw_protocol::owner_placement::OwnerObservationReservationId;
            use harw_session_host::OwnerObservationScope;

            if !self.hub.accepts_hub_channel(channel) {
                return Err(HubIngressError::Unauthenticated);
            }
            let policy = self.hub.fetch_presign_once(presign).await?;
            if policy.reservation != reservation
                || policy.transcript_digest != transcript_digest(transcript)
            {
                return Err(HubIngressError::Forbidden);
            }
            let reservation_id = OwnerObservationReservationId::from_bytes(reservation)
                .ok_or(HubIngressError::Forbidden)?;
            let expected = OwnerObservationScope {
                owner_node: &policy.node,
                owner_instance: &policy.instance,
                owner_epoch: policy.epoch,
                session: &policy.session,
                tenant: &policy.tenant,
                caller_node: &policy.caller_node,
                caller_device: &policy.caller_device,
                caller_key_fingerprint: policy.caller_key,
            };
            // No caller identity is constructed. The Host checks the scope
            // against the connection that was actually negotiated by the
            // original device and issued this one-use reservation.
            let claim = self
                .host
                .claim_owner_observation_reservation(reservation_id, expected)
                .map_err(|_| HubIngressError::Forbidden)?;
            claim
                .revalidate()
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            let fence = OwnerFence {
                tenant: policy.tenant.clone(),
                session_id: policy.session.clone(),
                node_id: policy.node,
                host_instance: policy.instance,
                generation: policy.generation,
                owner_epoch: policy.epoch.get(),
            };
            let grant = CallerGrant {
                tenant: policy.tenant,
                session_id: policy.session,
                authenticated_node: policy.caller_node,
                device_id: policy.caller_device,
                policy_revision: policy.policy_revision,
                may_observe: true,
                may_control: false,
            };
            let signature = self
                .custody
                .sign_reserved_observe(
                    channel,
                    claim.pin(),
                    claim.connection(),
                    LocalOwnerObservePolicy {
                        fence: &fence,
                        grant: &grant,
                        active_epoch: policy.activation,
                        caller_key_fingerprint: policy.caller_key,
                        expires_at: claim.expires_at(),
                    },
                    transcript,
                    reservation,
                )
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            claim
                .revalidate()
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            if !self.hub.accepts_hub_channel(channel) {
                return Err(HubIngressError::Unauthenticated);
            }
            claim
                .mark_signed()
                .map_err(|_| HubIngressError::Forbidden)?;
            Ok(signature)
        })
    }
}

#[cfg(all(test, feature = "hub-owner-onion"))]
pub(crate) fn test_proof_link(
    client: NodeTransportClient,
) -> Result<Box<dyn OwnerPlacementProofLink>, HubIngressError> {
    let channel = client
        .owner_process_channel_binding()
        .ok_or(HubIngressError::Unauthenticated)?;
    Ok(Box::new(FixedProofLink { client, channel }))
}

#[cfg(all(test, feature = "hub-owner-onion"))]
mod tests {
    use super::*;

    #[test]
    fn report_renewal_retains_only_a_ready_matching_unexpired_proof_transport() {
        let (send, mut receive) = tokio::sync::oneshot::channel();
        let renewal = Duration::from_secs(10);
        assert!(keep_preparation(Duration::ZERO, true, true, &receive));
        assert!(!keep_preparation(PREPARATION_DIAL, true, true, &receive));
        assert!(send.send(7_u8).is_ok());
        assert!(keep_preparation(renewal, true, true, &receive));
        assert!(!keep_preparation(renewal, false, true, &receive));
        assert!(!keep_preparation(
            PREPARATION_LIFETIME,
            true,
            true,
            &receive
        ));
        // A retired witness no longer identifies a usable connection,
        // even before the initial dial window closes.
        assert!(!keep_preparation(Duration::ZERO, true, false, &receive));
        assert!(!keep_preparation(renewal, true, false, &receive));
        assert_eq!(receive.try_recv(), Ok(7));
        assert!(!keep_preparation(renewal, true, true, &receive));
    }
}
