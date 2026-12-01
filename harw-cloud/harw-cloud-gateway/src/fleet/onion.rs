//! Fleet control is available only through sealed client-plane Onion ingress.
//! It uses pinned node transport and an independent current authorization
//! provider. Neither a request body nor a profile import supplies authority.

use std::convert::Infallible;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use harw_node_transport::{
    ClientOptions, LocalNode, NodeBody, NodeIdentity, NodeTransportClient, NodeTransportServer,
    NodeVerifier, OwnerProcessChannelBinding, PinnedPeers, ServerOptions,
    TranscriptWrappedVerifier, empty_body, full_body, node_key_fingerprint,
    owner_process_channel_binding_of,
};
use harw_onion::{
    AcceptedOnionIngress, AcceptedOnionStream, OnionClient, OnionError, OnionLocator, OnionServer,
    OnionServerConfig, OnionSupervisor,
};
#[cfg(feature = "hub-fleet-protected-service")]
use harw_onion::{
    OnionServiceId, ProtectedOnionNetwork, ProtectedOnionPublisher, rotation::LocatorGeneration,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tower_service::Service;

use super::runtime::FleetRuntime;
use super::{FleetError, Member, PeerBinding, Result, Role, store::MAX_BYTES};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(50);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// The selected profile's current enrolled membership and pinned service
/// policy. Implementations must consult the existing registries and NetSec
/// rather than infer a role from a peer's name or from its TLS key alone.
pub trait FleetTrust: Send + Sync + 'static {
    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member>;
    fn owner_is_current(&self, member: &Member) -> bool;
    /// Origin was independently authenticated on the actual C1 channel.
    fn command_owner(&self, _origin: &harw_protocol::fleet_process::C1Origin) -> Option<Member> {
        None
    }
    fn member_is_current(&self, member: &Member) -> bool;
    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding>;
    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity>;
    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64>;
    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<super::SurrenderVerifier>;
}

#[derive(Clone)]
pub struct FleetDialer {
    pub(super) local: LocalNode,
    tor: Arc<OnionClient>,
}

impl FleetDialer {
    pub fn new(local: LocalNode, tor: Arc<OnionClient>) -> Self {
        Self { local, tor }
    }

    /// Calls one fixed Fleet route over the independently selected and pinned
    /// Onion service. A transport failure leaves mutation outcome uncertain.
    pub async fn call<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        binding: &PeerBinding,
        remote: &NodeIdentity,
        path: &'static str,
        input: &I,
    ) -> Result<O> {
        if remote.node_id.as_str() != binding.node
            || node_key_fingerprint(&remote.public_key) != Some(binding.fingerprint)
        {
            return Err(FleetError::Denied);
        }
        let locator = canonical_locator(binding)?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(full_body(encode(input)?))
            .map_err(|_| FleetError::Invalid)?;
        let mut peers = PinnedPeers::new();
        peers.pin_identity(remote).map_err(|_| FleetError::Denied)?;
        let verifier = TranscriptWrappedVerifier::new(peers);
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            // This client owns its Arti runtime and dials only the canonical
            // destination. `dial` never falls back to TCP or a profile alias.
            let io = self
                .tor
                .dial(&locator, DIAL_TIMEOUT)
                .await
                .map_err(|_| FleetError::Unavailable)?;
            let mut connection = NodeTransportClient::connect_over(
                io,
                &self.local,
                &remote.node_id,
                &verifier,
                &ClientOptions::default(),
            )
            .await
            .map_err(|_| FleetError::Unavailable)?;
            let witness = connection
                .owner_process_channel_binding()
                .ok_or(FleetError::Denied)?;
            let check = || {
                witness.is_dialer()
                    && witness.peer().node_id == remote.node_id
                    && witness.verified_peer_key_fingerprint() == Some(binding.fingerprint)
            };
            if !check() {
                return Err(FleetError::Denied);
            }
            let response = connection
                .send_request(request)
                .await
                .map_err(|_| FleetError::Unavailable)?;
            if response.status() == StatusCode::FORBIDDEN {
                return Err(FleetError::Denied);
            }
            if response.status() != StatusCode::OK {
                return Err(FleetError::Unavailable);
            }
            let result: Result<O> = decode(response.into_body(), MAX_BYTES).await?;
            if !check() {
                return Err(FleetError::Unavailable);
            }
            result
        })
        .await
        .map_err(|_| FleetError::Unavailable)?
    }
}

/// Runs the explicitly provisioned service. The transport is built from the
/// same local role signer that selects the pinned journal and publication.
pub async fn serve_fleet_onion<F: Future<Output = ()>>(
    runtime: Arc<FleetRuntime>,
    mut config: OnionServerConfig,
    verifier: Arc<dyn NodeVerifier>,
    shutdown: F,
) -> std::result::Result<(), OnionError> {
    let ingress = FleetOnionTransport::new(runtime, &mut config, verifier)?;
    let handle = move |stream| ingress.clone().accept(stream);
    let mut shutdown = std::pin::pin!(shutdown);
    let server = tokio::select! {
        biased;
        () = shutdown.as_mut() => return Ok(()),
        server = OnionServer::launch_verified(config.clone(), |_| {}, handle.clone()) => server?,
    };
    let supervisor = OnionSupervisor::start_verified(server, config, |_| {}, handle);
    shutdown.as_mut().await;
    supervisor.stop_and_join().await;
    Ok(())
}

/// Start only the transport of an already composed local fleet role.
/// This path cannot select an ordinary publisher or accept a foreign role
/// signer. The same FleetService enforces the current independent grants.
#[cfg(feature = "hub-fleet-protected-service")]
pub async fn launch_fleet_onion_protected(
    runtime: Arc<FleetRuntime>,
    role: &LocalNode,
    mut config: OnionServerConfig,
    locator_generation: LocatorGeneration,
    verifier: Arc<dyn NodeVerifier>,
    network: ProtectedOnionNetwork,
) -> std::result::Result<ProtectedOnionPublisher, OnionError> {
    let runtime_local = &runtime.dialer.local;
    if runtime_local.identity != role.identity || !Arc::ptr_eq(&runtime_local.signer, &role.signer) {
        return Err(OnionError::Identity("Fleet runtime belongs to a different role signer"));
    }
    let id = OnionServiceId::new(runtime.local().node.clone())?;
    let ingress = FleetOnionTransport::new(runtime, &mut config, verifier)?;
    ProtectedOnionPublisher::launch(
        config,
        id,
        locator_generation,
        network,
        |_| {},
        move |stream| ingress.clone().accept(stream),
    )
    .await
}

#[derive(Clone)]
struct FleetOnionTransport {
    runtime: Arc<FleetRuntime>,
    transport: NodeTransportServer,
    target: OnionLocator,
}

impl FleetOnionTransport {
    fn new(
        runtime: Arc<FleetRuntime>,
        config: &mut OnionServerConfig,
        verifier: Arc<dyn NodeVerifier>,
    ) -> std::result::Result<Self, OnionError> {
        let target = canonical_locator(runtime.local())
            .map_err(|_| OnionError::Service("invalid Fleet service locator".into()))?;
        if config.virtual_port != target.port() {
            return Err(OnionError::Service("fleet Onion service port mismatch".into()));
        }
        if config.expected_locator.as_ref().is_some_and(|expected| expected != &target) {
            return Err(OnionError::Identity("fleet Onion locator pin does not match the role"));
        }
        if !matches!(OnionServer::stored_identity(config)?, Some(ref stored) if stored == &target) {
            return Err(OnionError::Service("fleet Onion identity must already be provisioned".into()));
        }
        config.expected_locator = Some(target.clone());
        let transport = NodeTransportServer::new(
            runtime.dialer.local.clone(),
            verifier,
            ServerOptions::default(),
        )
        .map_err(|_| OnionError::Service("fleet node transport unavailable".into()))?;
        Ok(Self { runtime, transport, target })
    }

    async fn accept(self, stream: AcceptedOnionStream) {
        let (io, ingress) = stream.into_parts();
        if !ingress.is_client() || ingress.publication().locator() != &self.target {
            return;
        }
        let service = FleetService {
            runtime: self.runtime,
            ingress: Arc::new(ingress),
            target: self.target,
        };
        let _ = tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.transport.serve_io(io, service, HANDSHAKE_TIMEOUT),
        )
        .await;
    }
}

#[derive(Clone)]
struct FleetService {
    runtime: Arc<FleetRuntime>,
    ingress: Arc<AcceptedOnionIngress>,
    target: OnionLocator,
}

impl<B> Service<Request<B>> for FleetService
where
    B: BodyExt + Send + Unpin + 'static,
    B::Data: AsRef<[u8]> + Send,
{
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move {
            if request.method() != Method::POST
                || request.uri().query().is_some()
                || service.ingress.publication().locator() != &service.target
                || !service.ingress.is_client()
            {
                return Ok(refusal());
            }
            let Some(witness) = owner_process_channel_binding_of(&request) else {
                return Ok(refusal());
            };
            if witness.is_dialer() {
                return Ok(refusal());
            }
            let response = service
                .runtime
                .route(request, witness, service.ingress.clone())
                .await;
            Ok(response)
        })
    }
}

pub(super) fn refusal() -> Response<NodeBody> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

pub(super) fn reply<T: Serialize>(result: Result<T>) -> Response<NodeBody> {
    match encode(&result) {
        Ok(payload) => Response::new(full_body(payload)),
        Err(_) => refusal(),
    }
}

pub(super) fn canonical_locator(binding: &PeerBinding) -> Result<OnionLocator> {
    if !binding.valid() {
        return Err(FleetError::Invalid);
    }
    let locator = binding
        .onion
        .parse::<OnionLocator>()
        .map_err(|_| FleetError::Invalid)?;
    if locator.to_string() != binding.onion {
        return Err(FleetError::Invalid);
    }
    Ok(locator)
}

pub(super) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    let data = serde_json::to_vec(value).map_err(|_| FleetError::Invalid)?;
    if data.len() > MAX_BYTES {
        return Err(FleetError::Capacity);
    }
    Ok(data)
}

pub(super) async fn decode<T, B>(mut body: B, limit: usize) -> Result<T>
where
    T: DeserializeOwned,
    B: BodyExt + Unpin,
    B::Data: AsRef<[u8]>,
{
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let data = frame
            .map_err(|_| FleetError::Invalid)?
            .into_data()
            .map_err(|_| FleetError::Invalid)?;
        let data = data.as_ref();
        if data.len() > limit.saturating_sub(bytes.len()) {
            return Err(FleetError::Capacity);
        }
        bytes.extend_from_slice(data);
    }
    serde_json::from_slice(&bytes).map_err(|_| FleetError::Invalid)
}
