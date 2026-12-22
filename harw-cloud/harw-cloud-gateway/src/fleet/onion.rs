//! Fleet control requires sealed Onion ingress for its independently pinned service.
//! It uses pinned node transport and an independent current authorization
//! provider. Neither a request body nor a profile import supplies authority.

use std::convert::Infallible;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

#[cfg(feature = "hub-fleet-protected-service")]
use harw_node_transport::LocalNode;
use harw_node_transport::{
    NodeBody, NodeIdentity, NodeTransportServer, NodeVerifier, OwnerProcessChannelBinding,
    ServerOptions, empty_body, full_body, owner_process_channel_binding_of,
};
use harw_onion::{
    AcceptedOnionIngress, AcceptedOnionStream, OnionAggregateLimits, OnionError, OnionLocator,
    OnionPlane, OnionServer, OnionServerConfig, OnionServiceId, OnionServiceManager,
    OnionServiceSpec, OnionSupervisor, rotation::LocatorGeneration,
};
#[cfg(feature = "hub-fleet-protected-service")]
use harw_onion::{ProtectedOnionNetwork, ProtectedOnionPublisher, ProtectedOnionRole};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde::Serialize;
use tower_service::Service;

use super::runtime::FleetRuntime;
use super::transport::{canonical_locator, encode};
#[cfg(feature = "hub-fleet-protected-service")]
use super::{FleetDialer, HubBinding, HubStore, SurrenderSigner};
#[cfg(feature = "hub-fleet-protected-service")]
mod owner_client;
use super::{FleetError, Member, PeerBinding, Result, Role};
#[cfg(feature = "hub-fleet-protected-service")]
pub use owner_client::{ProtectedFleetOwnerClient, ProtectedFleetOwnerConfig};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(50);

/// The selected profile's current enrolled membership and pinned service
/// policy. Implementations must consult the existing registries and NetSec
/// rather than infer a role from a peer's name or from its TLS key alone.
pub trait FleetTrust: Send + Sync + 'static {
    /// A supervised delegated role may lose its local admission before the
    /// current network or individually pinned peer disconnects.
    fn role_is_current(&self) -> bool {
        true
    }
    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member>;
    fn owner_is_current(&self, member: &Member) -> bool;
    /// Origin was independently authenticated on the actual C1 channel.
    fn command_owner(&self, _origin: &harw_protocol::fleet_process::C1Origin) -> Option<Member> {
        None
    }
    fn member_is_current(&self, member: &Member) -> bool;
    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding>;
    /// Dedicated reachability verification can precede a candidate grant.
    fn probe_service(&self, node: &str, fingerprint: [u8; 32]) -> Option<PeerBinding> {
        self.service(node, fingerprint, Role::HubCandidate)
    }
    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity>;
    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64>;
    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<super::SurrenderVerifier>;
}

/// Runs the explicitly provisioned service. The transport is built from the
/// same local role signer that selects the pinned journal and publication.
pub async fn serve_fleet_onion<F: Future<Output = ()>>(
    runtime: Arc<FleetRuntime>,
    mut config: OnionServerConfig,
    verifier: Arc<dyn NodeVerifier>,
    shutdown: F,
) -> std::result::Result<(), OnionError> {
    let ingress = FleetOnionTransport::new(runtime, &mut config, verifier, OnionPlane::Client)?;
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

/// Start the hosted Worker's independent control publisher under the same
/// process budget as the primary client publisher and its temporary candidate.
pub fn start_hosted_worker_control(
    runtime: Arc<FleetRuntime>,
    config: OnionServerConfig,
    verifier: Arc<dyn NodeVerifier>,
    limits: OnionAggregateLimits,
) -> std::result::Result<OnionSupervisor, OnionError> {
    start_hosted_worker_control_with_gate(runtime, config, verifier, limits, || true)
}

/// Defer dispatch until the gateway has verified both initial publications.
/// Drop streams presented to the handler while the gate is closed.
pub fn start_hosted_worker_control_with_gate(
    runtime: Arc<FleetRuntime>,
    mut config: OnionServerConfig,
    verifier: Arc<dyn NodeVerifier>,
    limits: OnionAggregateLimits,
    ready: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> std::result::Result<OnionSupervisor, OnionError> {
    if !runtime.has_current_worker_authority() {
        return Err(OnionError::Identity(
            "Fleet control publisher requires a Worker role",
        ));
    }
    let id = OnionServiceId::new("harw-fleet-control")?;
    let ingress = FleetOnionTransport::new(runtime, &mut config, verifier, OnionPlane::Internal)?;
    let manager = OnionServiceManager::new(
        limits,
        [OnionServiceSpec {
            id: id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: LocatorGeneration::FIRST,
            config,
        }],
    )?;
    manager.start(
        &id,
        |_| {},
        move |stream| {
            let handler = ready().then(|| ingress.clone());
            async move {
                if let Some(handler) = handler {
                    handler.accept(stream).await;
                }
            }
        },
    )
}

/// Native inputs already selected by the local role owner. The journal and
/// trust source continue to enforce enrollment and every transition.
#[cfg(feature = "hub-fleet-protected-service")]
pub struct ProtectedFleetHub {
    pub store: HubStore,
    pub role: LocalNode,
    pub trust: Arc<dyn FleetTrust>,
    pub predecessor: Option<HubBinding>,
    pub surrender: Arc<dyn SurrenderSigner>,
}

/// A freshly selected sealed node verifier for one protected ingress. Returning
/// no verifier denies the connection before node authentication.
#[cfg(feature = "hub-fleet-protected-service")]
pub type ProtectedFleetIngressPins = Arc<dyn Fn() -> Option<Arc<dyn NodeVerifier>> + Send + Sync>;

/// Compose the existing Fleet machine with one protected role-owned carrier
/// for both the publisher and its authenticated outbound control messages.
#[cfg(feature = "hub-fleet-protected-service")]
pub async fn launch_fleet_onion_protected(
    hub: ProtectedFleetHub,
    config: OnionServerConfig,
    locator_generation: LocatorGeneration,
    verifier: Arc<dyn NodeVerifier>,
    network: ProtectedOnionNetwork,
) -> std::result::Result<ProtectedOnionPublisher, OnionError> {
    let role = ProtectedOnionRole::new(config.clone(), network)?;
    let transport = fixed_transport(hub.role.clone(), verifier)?;
    mount_protected_fleet(hub, config, locator_generation, transport, role).await
}

/// Adds a typed Owner control client to the same protected Arti owner. Its
/// phone signer remains independent of the candidate's inbound/peer signer.
#[cfg(feature = "hub-fleet-protected-service")]
pub async fn launch_fleet_onion_protected_owned(
    hub: ProtectedFleetHub,
    config: OnionServerConfig,
    locator_generation: LocatorGeneration,
    verifier: ProtectedFleetIngressPins,
    network: ProtectedOnionNetwork,
    owner: ProtectedFleetOwnerConfig,
) -> std::result::Result<(ProtectedOnionPublisher, ProtectedFleetOwnerClient), OnionError> {
    let role = ProtectedOnionRole::new(config.clone(), network)?;
    let client = ProtectedFleetOwnerClient::bind(&hub, owner, role.outbound()).map_err(|_| {
        OnionError::Identity("Fleet Owner route and candidate do not match current pins")
    })?;
    let transport = IngressTransport::Fresh(verifier);
    let publisher = mount_protected_fleet(hub, config, locator_generation, transport, role).await?;
    Ok((publisher, client))
}

#[cfg(feature = "hub-fleet-protected-service")]
async fn mount_protected_fleet(
    hub: ProtectedFleetHub,
    mut config: OnionServerConfig,
    locator_generation: LocatorGeneration,
    transport: IngressTransport,
    role: ProtectedOnionRole,
) -> std::result::Result<ProtectedOnionPublisher, OnionError> {
    let dialer = FleetDialer::for_protected_role(hub.role, role.outbound());
    let runtime = Arc::new(
        FleetRuntime::hub(hub.store, dialer, hub.trust, hub.predecessor, hub.surrender).map_err(
            |_| OnionError::Identity("Fleet role and journal do not match current pins"),
        )?,
    );
    let id = OnionServiceId::new(runtime.local().node.clone())?;
    let ingress =
        FleetOnionTransport::with_transport(runtime, &mut config, transport, OnionPlane::Client)?;
    role.launch(
        id,
        locator_generation,
        |_| {},
        move |stream| ingress.clone().accept(stream),
    )
    .await
}

#[derive(Clone)]
struct FleetOnionTransport {
    runtime: Arc<FleetRuntime>,
    transport: IngressTransport,
    target: OnionLocator,
    plane: OnionPlane,
}

#[derive(Clone)]
enum IngressTransport {
    Fixed(NodeTransportServer),
    #[cfg(feature = "hub-fleet-protected-service")]
    Fresh(ProtectedFleetIngressPins),
}

fn fixed_transport(
    local: harw_node_transport::LocalNode,
    verifier: Arc<dyn NodeVerifier>,
) -> std::result::Result<IngressTransport, OnionError> {
    NodeTransportServer::new(local, verifier, ServerOptions::default())
        .map(IngressTransport::Fixed)
        .map_err(|_| OnionError::Service("fleet node transport unavailable".into()))
}

impl FleetOnionTransport {
    fn new(
        runtime: Arc<FleetRuntime>,
        config: &mut OnionServerConfig,
        verifier: Arc<dyn NodeVerifier>,
        plane: OnionPlane,
    ) -> std::result::Result<Self, OnionError> {
        let transport = fixed_transport(runtime.dialer.local.clone(), verifier)?;
        Self::with_transport(runtime, config, transport, plane)
    }

    fn with_transport(
        runtime: Arc<FleetRuntime>,
        config: &mut OnionServerConfig,
        transport: IngressTransport,
        plane: OnionPlane,
    ) -> std::result::Result<Self, OnionError> {
        let target = canonical_locator(runtime.local())
            .map_err(|_| OnionError::Service("invalid Fleet service locator".into()))?;
        if config.virtual_port != target.port() {
            return Err(OnionError::Service(
                "fleet Onion service port mismatch".into(),
            ));
        }
        if config
            .expected_locator
            .as_ref()
            .is_some_and(|expected| expected != &target)
        {
            return Err(OnionError::Identity(
                "fleet Onion locator pin does not match the role",
            ));
        }
        if !matches!(OnionServer::stored_identity(config)?, Some(ref stored) if stored == &target) {
            return Err(OnionError::Service(
                "fleet Onion identity must already be provisioned".into(),
            ));
        }
        config.expected_locator = Some(target.clone());

        Ok(Self {
            runtime,
            transport,
            target,
            plane,
        })
    }

    async fn accept(self, stream: AcceptedOnionStream) {
        let (io, ingress) = stream.into_parts();
        if ingress.publication().plane() != self.plane
            || ingress.publication().locator() != &self.target
            || !ingress.publication().is_live()
        {
            return;
        }
        let transport = match &self.transport {
            IngressTransport::Fixed(transport) => transport.clone(),
            #[cfg(feature = "hub-fleet-protected-service")]
            IngressTransport::Fresh(pins) => {
                let Some(verifier) = pins() else { return };
                let Ok(transport) = NodeTransportServer::new(
                    self.runtime.dialer.local.clone(),
                    verifier,
                    ServerOptions::default(),
                ) else {
                    return;
                };
                transport
            }
        };
        let service = FleetService {
            runtime: self.runtime,
            ingress: Arc::new(ingress),
            target: self.target,
            plane: self.plane,
        };
        let _ = tokio::time::timeout(
            REQUEST_TIMEOUT,
            transport.serve_io(io, service, HANDSHAKE_TIMEOUT),
        )
        .await;
    }
}

#[derive(Clone)]
struct FleetService {
    runtime: Arc<FleetRuntime>,
    ingress: Arc<AcceptedOnionIngress>,
    target: OnionLocator,
    plane: OnionPlane,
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
                || service.ingress.publication().plane() != service.plane
                || !service.ingress.publication().is_live()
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
                .route(request, witness, service.ingress.clone(), service.plane)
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
