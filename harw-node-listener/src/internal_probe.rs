//! Authenticated readiness, explicitly granted ChildInfo and opt-in peer
//! review. There is no generic job, session, tool or upgrade endpoint.
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};
use std::time::Duration;

use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LivePinnedPeers, LocalNode, NodeBody, NodeIdentity,
    NodeTransportServer, OwnerProcessChannelBinding, PinnedPeers, ServerOptions,
    TranscriptWrappedVerifier, node_key_fingerprint, owner_process_channel_binding_of, peer_of,
};
use harw_onion::rotation::LocatorVersion;
use harw_onion::{AcceptedOnionStream, OnionPlane, OnionPublication, OnionServiceId};
use harw_protocol::internal_probe::{InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE};
use harw_types::{ContentDigest, NodeId};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::{Body as _, Incoming};
use tokio::sync::watch;

use crate::{ListenerError, box_response, status};

mod attempt_child_info;
mod child_info;
mod intake_limits;
mod memory;
pub use memory::InternalMemoryHandler;
mod peer_work;
pub use peer_work::InternalPeerWorkAdmission as InternalMemoryAdmission;
pub use peer_work::{InternalPeerWorkAdmission, InternalPeerWorkHandler};
#[cfg(feature = "onion-child-info-broker")]
pub mod child_info_broker;
#[cfg(feature = "onion-child-info-broker")]
mod grant_deadline;
mod rollover;
use attempt_child_info::Attempts;
pub use attempt_child_info::ChildInfoAttemptRegistration;
pub use child_info::{
    InternalPeerAdmission, InternalSealedChildInfoHandler, SealedChildInfoIntakeOutcome,
    SealedChildInfoReceiptOutcome,
};
use intake_limits::IntakeLimits;
pub use intake_limits::SealedIntakeRefusals;
pub use rollover::{
    InternalCandidateOwner, InternalCandidateRoute, InternalCommitRequest,
    InternalStageObservation, InternalStageRequest,
};

/// The authenticated readiness path.
pub use harw_protocol::internal_probe::INTERNAL_PROBE_PATH;
const MAX_PEERS: usize = 64;
const MAX_CONNECTION_TIME: Duration = Duration::from_secs(30);
const PIN_RECHECK: Duration = Duration::from_secs(1);

type PinCurrent = dyn Fn(&NodeId, [u8; 32]) -> bool + Send + Sync;

struct PeerPolicy {
    pinned: HashMap<NodeId, [u8; 32]>,
    current: Arc<PinCurrent>,
}

impl PeerPolicy {
    fn admits(&self, node: &NodeId, key: [u8; 32]) -> bool {
        self.pinned.get(node) == Some(&key) && (self.current)(node, key)
    }
}

/// Accepts only actual streams from the specified internal Arti publication.
/// AuthHub signs a service-purpose transport transcript with a separate key.
#[derive(Clone)]
pub struct InternalProbeIntake {
    service: OnionServiceId,
    expected: LocatorVersion,
    peers: Arc<PeerPolicy>,
    transport: NodeTransportServer,
    attempts: Arc<Attempts>,
    intake_limits: Arc<IntakeLimits>,
    peer_work: Option<Arc<dyn InternalPeerWorkHandler>>,
    memory: Option<Arc<dyn InternalMemoryHandler>>,
    #[cfg(feature = "onion-child-info-broker")]
    child_info_broker: Arc<child_info_broker::Routes>,
    client_node: NodeId,
    local_key: [u8; 32],
    draining: watch::Sender<bool>,
}

impl InternalProbeIntake {
    /// Compose this inlet from trusted local settings, not from claims in
    /// HTTP. The peer callback may revoke, but cannot enroll any new peer.
    pub fn new(
        service: OnionServiceId,
        expected: LocatorVersion,
        identity: NodeIdentity,
        hub: Arc<dyn AuthHubSign>,
        client: &NodeIdentity,
        pins: impl IntoIterator<Item = (NodeId, Vec<u8>)>,
        current: impl Fn(&NodeId, [u8; 32]) -> bool + Send + Sync + 'static,
    ) -> Result<Self, ListenerError> {
        let local = node_key_fingerprint(&identity.public_key)
            .ok_or_else(|| ListenerError::Host("invalid internal service identity".into()))?;
        let client_key = node_key_fingerprint(&client.public_key)
            .ok_or_else(|| ListenerError::Host("invalid client service identity".into()))?;
        if client.node_id == identity.node_id || client_key == local {
            return Err(ListenerError::Host(
                "client and internal identities overlap".into(),
            ));
        }
        let mut pinned = HashMap::new();
        let mut keys = HashSet::new();
        let mut peers = PinnedPeers::new();
        for (node, key) in pins {
            let hash = node_key_fingerprint(&key)
                .ok_or_else(|| ListenerError::Host("invalid internal peer key".into()))?;
            if pinned.len() >= MAX_PEERS
                || node == identity.node_id
                || node == client.node_id
                || hash == local
                || hash == client_key
                || !keys.insert(hash)
                || pinned.insert(node.clone(), hash).is_some()
            {
                return Err(ListenerError::Host(
                    "internal peer configuration refused".into(),
                ));
            }
            peers
                .pin(node, key)
                .map_err(|_| ListenerError::Host("invalid internal peer pin".into()))?;
        }
        if pinned.is_empty() {
            return Err(ListenerError::Host("no internal peers enrolled".into()));
        }
        let signer = AuthHubNodeSigner::for_service(hub, &identity.node_id)
            .and_then(|signer| signer.with_self_check(identity.public_key.clone()))
            .map_err(|_| ListenerError::Host("internal service signer unavailable".into()))?;
        let transport_pins = LivePinnedPeers::new(peers);
        let attempts = Arc::new(Attempts::new(
            transport_pins.clone(),
            Some(client_key),
            pinned.len(),
        ));
        let transport = NodeTransportServer::new(
            LocalNode::new(identity, Arc::new(signer)),
            Arc::new(TranscriptWrappedVerifier::for_service(transport_pins)),
            ServerOptions {
                max_connections: 8,
                ..ServerOptions::default()
            },
        )
        .map_err(|_| ListenerError::Host("internal transport initialization refused".into()))?;
        Ok(Self {
            service,
            expected,
            peers: Arc::new(PeerPolicy {
                pinned,
                current: Arc::new(current),
            }),
            transport,
            attempts,
            intake_limits: Arc::default(),
            peer_work: None,
            memory: None,
            #[cfg(feature = "onion-child-info-broker")]
            child_info_broker: Arc::default(),
            client_node: client.node_id.clone(),
            local_key: local,
            draining: watch::channel(false).0,
        })
    }

    pub fn local_node_id(&self) -> &NodeId {
        self.transport.node_id()
    }

    pub fn local_key_fingerprint(&self) -> [u8; 32] {
        self.local_key
    }

    pub fn admits_peer_pin(&self, node: &NodeId, key: [u8; 32]) -> bool {
        self.peers.admits(node, key)
    }

    /// Install only for an explicitly enabled, owner-operated read service.
    pub fn with_memory(mut self, handler: Arc<dyn InternalMemoryHandler>) -> Self {
        self.memory = Some(handler);
        self
    }

    /// Application opt-in only. Readiness, ChildInfo attempts and rollover
    /// candidates never acquire this permission as a side effect.
    pub fn with_peer_work(mut self, handler: Arc<dyn InternalPeerWorkHandler>) -> Self {
        self.peer_work = Some(handler);
        self
    }

    /// Register a single ChildInfo operation context after the owner has
    /// verified the runtime credential and durably admitted its attempt.
    /// Dropping the registration revokes this route.
    pub fn register_child_info_attempt(
        &self,
        node: NodeId,
        public_key: Vec<u8>,
        context: ContentDigest,
        handler: Arc<dyn InternalSealedChildInfoHandler>,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<ChildInfoAttemptRegistration, ListenerError> {
        if node == self.client_node
            || &node == self.local_node_id()
            || node_key_fingerprint(&public_key) == Some(self.local_key)
        {
            return Err(ListenerError::UnknownPeer);
        }
        self.attempts
            .register(node, public_key, context, handler, current)
    }

    /// Explicitly mount opaque mailboxes on this internal publication.
    /// Both route participants must already have independently enrolled fixed
    /// service pins. Their mailbox grants cannot authorize direct ChildInfo.
    #[cfg(feature = "onion-child-info-broker")]
    pub fn with_child_info_broker(
        mut self,
        routes: impl IntoIterator<Item = child_info_broker::ChildInfoBrokerRoute>,
    ) -> Result<Self, ListenerError> {
        if !self.child_info_broker.is_empty() {
            return Err(ListenerError::UnknownPeer);
        }
        self.child_info_broker = Arc::new(child_info_broker::routes(&self, routes)?);
        Ok(self)
    }

    /// Drive revocation and expiry of the already mounted mailboxes.
    /// Call once after mounting from the publication's Tokio runtime.
    #[cfg(feature = "onion-child-info-broker")]
    pub fn start_child_info_broker_retention(&self) {
        self.child_info_broker.start_retention();
    }

    pub fn retire_publication(&self) {
        self.draining.send_replace(true);
    }

    /// The publication is checked before TLS, then the pinned peer is checked
    /// for each request. Retirement cancels the HTTP connection.
    pub async fn serve_onion(
        &self,
        stream: AcceptedOnionStream,
        handshake_timeout: Duration,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        self.serve_application(io, ingress.publication(), handshake_timeout, None)
            .await
    }

    async fn serve_application(
        &self,
        io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        publication: &OnionPublication,
        handshake_timeout: Duration,
        route: Option<InternalCandidateRoute>,
    ) -> Result<(), ListenerError> {
        if *self.draining.borrow()
            || !publication.is_live()
            || publication.plane() != OnionPlane::Internal
            || publication.service_id() != &self.service
            || publication.locator() != self.expected.locator()
            || publication.locator_generation() != self.expected.generation()
        {
            return Err(ListenerError::UnknownPeer);
        }
        let mut draining = self.draining.subscribe();
        let service = Probe {
            publication: publication.clone(),
            peers: self.peers.clone(),
            draining: draining.clone(),
            memory: self
                .memory
                .as_ref()
                .filter(|_| route.is_none())
                .map(|handler| {
                    memory::Connection::new(
                        handler.clone(),
                        self.local_node_id().clone(),
                        self.local_key,
                    )
                }),
            peer_work: self
                .peer_work
                .as_ref()
                .filter(|_| route.is_none())
                .map(|handler| {
                    peer_work::Connection::new(
                        handler.clone(),
                        self.local_node_id().clone(),
                        self.local_key,
                    )
                }),
            // Only a verified signed Commit opens the attempts here. They are the
            // ones already registered by node, key and lease, never new ones.
            child_info: route
                .as_ref()
                .is_none_or(|route| route.active(publication))
                .then(|| {
                    child_info::Service::new(
                        self.attempts.clone(),
                        self.intake_limits.clone(),
                        publication.clone(),
                        draining.clone(),
                        self.local_node_id().clone(),
                        self.local_key,
                    )
                }),
            #[cfg(feature = "onion-child-info-broker")]
            child_info_broker: (route.is_none() && !self.child_info_broker.is_empty())
                .then(|| child_info_broker::Connection::new(self.child_info_broker.clone())),
            #[cfg(feature = "onion-child-info-broker")]
            intake_limits: self.intake_limits.clone(),
            rollover: route
                .map(|route| rollover::CandidateService::new(route, publication.clone())),
        };
        tokio::select! {
            biased;
            _ = draining.wait_for(|draining| *draining) => Ok(()),
            () = publication.retired() => Ok(()),
            result = tokio::time::timeout(
                MAX_CONNECTION_TIME,
                self.transport.serve_io(io, service, handshake_timeout),
            ) => {
                result
                    .map_err(|_| ListenerError::Io("internal probe deadline".into()))?
                    .map_err(|_| ListenerError::Io("internal probe transport ended".into()))
            }
        }
    }
}

#[derive(Clone)]
struct Probe {
    publication: OnionPublication,
    peers: Arc<PeerPolicy>,
    draining: watch::Receiver<bool>,
    child_info: Option<child_info::Service>,
    peer_work: Option<peer_work::Connection>,
    memory: Option<memory::Connection>,
    #[cfg(feature = "onion-child-info-broker")]
    child_info_broker: Option<child_info_broker::Connection>,
    #[cfg(feature = "onion-child-info-broker")]
    intake_limits: Arc<IntakeLimits>,
    rollover: Option<rollover::CandidateService>,
}

impl Probe {
    fn admitted(&self, request: &Request<Incoming>) -> bool {
        let Ok(peer) = peer_of(request) else {
            return false;
        };
        let Some(channel) = owner_process_channel_binding_of(request) else {
            return false;
        };
        !*self.draining.borrow()
            && self.publication.is_live()
            && channel.is_live()
            && !channel.is_dialer()
            && channel.peer() == &peer
            && channel
                .verified_peer_key_fingerprint()
                .is_some_and(|key| self.peers.admits(&peer.node_id, key))
    }

    fn respond(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let child_admission = self
            .child_info
            .as_ref()
            .and_then(|route| route.authenticate(&request));
        if child_admission.is_none() && !self.admitted(&request) {
            return box_response(status(StatusCode::FORBIDDEN, ""));
        }
        if request.uri().path() != INTERNAL_PROBE_PATH || request.uri().query().is_some() {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        }
        if request.method() != Method::GET {
            return box_response(status(StatusCode::METHOD_NOT_ALLOWED, ""));
        }
        if !request.body().is_end_stream() || request.headers().contains_key(http::header::UPGRADE)
        {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        }
        let body = InternalProbeReply {
            service: self.publication.service_id().as_str().to_owned(),
            locator_generation: self.publication.locator_generation().get(),
            publication_generation: self.publication.generation(),
        };
        let bytes = match serde_json::to_vec(&body) {
            Ok(bytes)
                if bytes.len() <= MAX_INTERNAL_PROBE_RESPONSE
                    && child_admission.as_ref().map_or_else(
                        || self.admitted(&request),
                        InternalPeerAdmission::is_live,
                    ) =>
            {
                bytes
            }
            _ => return box_response(status(StatusCode::SERVICE_UNAVAILABLE, "")),
        };
        let body = http_body_util::Full::new(bytes::Bytes::from(bytes))
            .map_err(|never| match never {})
            .boxed();
        let mut response = Response::new(body);
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        if request
            .headers()
            .contains_key(harw_protocol::internal_probe::memory::CAPABILITY_HEADER)
        {
            if let Some(route) = &self.memory {
                route.negotiate(self, &request, &mut response);
            }
            return response;
        }
        if let Some(route) = &self.peer_work
            && route.negotiate(self, &request, &mut response)
        {
            return response;
        }
        if request
            .headers()
            .contains_key(harw_protocol::internal_probe::runtime::HEADER)
        {
            if let (Some(route), Some(admission)) = (&self.child_info, child_admission.as_ref()) {
                route.negotiate_runtime(admission, &request, &mut response);
            }
            return response;
        }
        // The sender probes before it marks its frame as possibly sent. A
        // refusal here leaves that frame ready for a later attempt, while any
        // refusal after the POST would leave it uncertain for good.
        let exhausted = match (&self.child_info, child_admission.as_ref()) {
            (Some(route), Some(admission)) => !route.intake_ready(admission),
            _ => false,
        };
        #[cfg(feature = "onion-child-info-broker")]
        let exhausted = exhausted
            || self
                .child_info_broker
                .as_ref()
                .is_some_and(|broker| broker.intake_exhausted(self, &request));
        if exhausted {
            return box_response(status(StatusCode::TOO_MANY_REQUESTS, ""));
        }
        #[cfg(feature = "onion-child-info-broker")]
        if let Some(broker) = &self.child_info_broker {
            broker.record_probe(self, &request);
        }
        if let Some(admission) = child_admission {
            if let Some(route) = &self.child_info {
                route.record_probe(&admission);
            }
        }
        response
    }
}

impl tower_service::Service<Request<Incoming>> for Probe {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move {
            if request.uri().path() == harw_protocol::internal_probe::memory::PATH {
                return Ok(match &service.memory {
                    Some(route) => route.receive(&service, request).await,
                    None => box_response(status(StatusCode::NOT_FOUND, "")),
                });
            }
            if request.uri().path() == harw_protocol::internal_probe::peer_work::PATH {
                return Ok(match &service.peer_work {
                    Some(route) => route.receive(&service, request).await,
                    None => box_response(status(StatusCode::NOT_FOUND, "")),
                });
            }
            #[cfg(feature = "onion-child-info-broker")]
            if let Some(operation) = child_info_broker::Operation::from_path(request.uri().path()) {
                return Ok(match &service.child_info_broker {
                    Some(broker) => operation.serve(broker, &service, request).await,
                    None => box_response(status(StatusCode::NOT_FOUND, "")),
                });
            }
            if child_info::Service::matches(request.uri().path()) {
                return Ok(match service.child_info {
                    Some(route) => route.receive(request).await,
                    None => box_response(status(StatusCode::NOT_FOUND, "")),
                });
            }
            if matches!(
                request.uri().path(),
                harw_protocol::onion_rollover::PROBE_PATH
                    | harw_protocol::onion_rollover::COMMITTED_PATH
                    | harw_protocol::onion_rollover::STATE_PATH
            ) {
                if let Some(rollover) = service.rollover.as_ref() {
                    return Ok(rollover.handle(request).await);
                }
            }
            Ok(service.respond(request))
        })
    }
}
