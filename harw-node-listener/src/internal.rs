//! The independently pinned, probe-only runtime peer inlet.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::future::{Future, Ready, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use harw_node_transport::{
    LocalNode, NodeBody, NodeTransportServer, OwnerProcessChannelBinding, PinnedPeers,
    ServerOptions, TranscriptWrappedVerifier, node_key_fingerprint,
    owner_process_channel_binding_of, peer_of,
};
use harw_onion::rotation::LocatorVersion;
use harw_onion::{AcceptedOnionStream, OnionPlane, OnionPublication, OnionServiceId};
use harw_protocol::channel::{
    INTERNAL_PROBE_PATH, INTERNAL_REMOTE_TOOLS_PATH, INTERNAL_REMOTE_TOOLS_SUBPROTOCOL,
    InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE,
};
use harw_session_ws::codec::CloseReason;
use harw_session_ws::{WebSocketStream, WsLimits, upgrade};
use harw_types::NodeId;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::{Body as _, Incoming};
use tokio::sync::{Notify, watch};

use crate::{ListenerError, box_response, status};

const MAX_PEERS: usize = 64;
const PRE_AUTH_CONNECTIONS: usize = 8;
const MAX_CONNECTION_TIME: Duration = Duration::from_secs(30);
const PIN_RECHECK: Duration = Duration::from_secs(1);

type PinCurrent = dyn Fn(&NodeId, [u8; 32]) -> bool + Send + Sync;

struct PeerPolicy {
    pins: HashMap<NodeId, PeerPin>,
    current: Arc<PinCurrent>,
}

struct PeerPin {
    fingerprint: [u8; 32],
    withdrawn: AtomicBool,
    changed: Notify,
}

impl PeerPin {
    fn new(fingerprint: [u8; 32]) -> Self {
        Self {
            fingerprint,
            withdrawn: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }
}

impl PeerPolicy {
    fn admits(&self, node: &NodeId, fingerprint: [u8; 32]) -> bool {
        let Some(pin) = self
            .pins
            .get(node)
            .filter(|pin| pin.fingerprint == fingerprint)
        else {
            return false;
        };
        if pin.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        if !(self.current)(node, fingerprint) && !pin.withdrawn.swap(true, Ordering::AcqRel) {
            pin.changed.notify_waiters();
        }
        !pin.withdrawn.load(Ordering::Acquire)
    }

    async fn retired(&self, node: &NodeId, fingerprint: [u8; 32]) {
        let Some(pin) = self
            .pins
            .get(node)
            .filter(|pin| pin.fingerprint == fingerprint)
        else {
            return;
        };
        loop {
            let changed = pin.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.admits(node, fingerprint) {
                return;
            }
            tokio::select! {
                () = changed => {},
                () = tokio::time::sleep(PIN_RECHECK) => {},
            }
        }
    }
}

async fn peer_retired(
    publication: &OnionPublication,
    peers: &PeerPolicy,
    node: &NodeId,
    key: [u8; 32],
) -> CloseReason {
    tokio::select! {
        biased;
        () = peers.retired(node, key) => CloseReason::Revoked,
        () = publication.retired() => CloseReason::Draining,
    }
}

/// The exact accepted service and authenticated peer for this internal HTTP
/// request. Runtime instances and agent grants require independent admission.
pub struct InternalPeerAdmission {
    publication: OnionPublication,
    node: NodeId,
    local: InternalLocalIdentity,
    lifetime: AdmissionLifetime,
    key: [u8; 32],
    peers: Arc<PeerPolicy>,
}

#[derive(Clone)]
struct InternalLocalIdentity {
    node: NodeId,
    key: [u8; 32],
}

enum AdmissionLifetime {
    Http(OwnerProcessChannelBinding),
    Upgraded(watch::Receiver<()>),
}

impl AdmissionLifetime {
    fn is_live(&self) -> bool {
        match self {
            Self::Http(channel) => channel.is_live(),
            Self::Upgraded(task) => task.has_changed().is_ok(),
        }
    }

    async fn retired(&self) {
        match self {
            Self::Http(channel) => channel.retired().await,
            Self::Upgraded(task) => {
                let _ = task.clone().changed().await;
            }
        }
    }
}

/// The independently authorized application owns the runtime/attempt grant.
/// Intake supplies only the exact live internal transport admission and I/O.
pub trait InternalRemoteToolsHandler: Send + Sync {
    fn serve(
        &self,
        admission: InternalPeerAdmission,
        socket: WebSocketStream<harw_node_transport::UpgradedIo>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl InternalPeerAdmission {
    #[must_use]
    pub fn publication(&self) -> &OnionPublication {
        &self.publication
    }

    #[must_use]
    pub fn node_id(&self) -> &NodeId {
        &self.node
    }

    #[must_use]
    pub fn key_fingerprint(&self) -> [u8; 32] {
        self.key
    }

    #[must_use]
    pub fn local_node_id(&self) -> &NodeId {
        &self.local.node
    }

    #[must_use]
    pub fn local_key_fingerprint(&self) -> [u8; 32] {
        self.local.key
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        self.lifetime.is_live()
            && self.publication.is_live()
            && self.peers.admits(self.node_id(), self.key)
    }

    /// The exact transport/pin lifetime. Temporary denial observed by this
    /// admission is permanent for the old pin snapshot.
    pub async fn retired(&self) -> CloseReason {
        tokio::select! {
            biased;
            reason = peer_retired(&self.publication, &self.peers, &self.node, self.key) => reason,
            () = self.lifetime.retired() => CloseReason::Draining,
        }
    }
}

/// Consumes only sealed streams from one specified internal Onion publisher.
/// The separate NodeTransport handshake uses ServiceHandshake transcripts.
#[derive(Clone)]
pub struct AgentInternalIntake {
    service: OnionServiceId,
    expected: LocatorVersion,
    peers: Arc<PeerPolicy>,
    transport: NodeTransportServer,
    local: InternalLocalIdentity,
    remote_tools: Option<Arc<dyn InternalRemoteToolsHandler>>,
}

impl AgentInternalIntake {
    /// A trusted composition loads independent service keys and per-peer pins.
    /// `current` checks whether that exact pin continues to be locally allowed.
    pub fn new(
        service: OnionServiceId,
        expected: LocatorVersion,
        identity: LocalNode,
        client_key: Option<[u8; 32]>,
        pins: impl IntoIterator<Item = (NodeId, Vec<u8>)>,
        current: impl Fn(&NodeId, [u8; 32]) -> bool + Send + Sync + 'static,
    ) -> Result<Self, ListenerError> {
        let local = node_key_fingerprint(&identity.identity.public_key)
            .ok_or_else(|| ListenerError::Host("invalid internal service identity".into()))?;
        if client_key == Some(local) {
            return Err(ListenerError::Host(
                "internal and client transport identities overlap".into(),
            ));
        }
        let mut keys = HashSet::new();
        let mut fingerprints = HashMap::new();
        let mut peers = PinnedPeers::new();
        for (node, key) in pins {
            let fingerprint = node_key_fingerprint(&key)
                .ok_or_else(|| ListenerError::Host("invalid internal peer key".into()))?;
            if fingerprints.len() >= MAX_PEERS
                || node == *identity.node_id()
                || local == fingerprint
                || client_key == Some(fingerprint)
                || !keys.insert(fingerprint)
                || fingerprints
                    .insert(node.clone(), PeerPin::new(fingerprint))
                    .is_some()
            {
                return Err(ListenerError::Host(
                    "duplicate, aliased or excessive internal peers".into(),
                ));
            }
            peers
                .pin(node, key)
                .map_err(|_| ListenerError::Host("invalid internal peer pin".into()))?;
        }
        if peers.is_empty() {
            return Err(ListenerError::Host(
                "internal service needs independently enrolled peers".into(),
            ));
        }
        let verifier = Arc::new(TranscriptWrappedVerifier::for_service(peers));
        let options = ServerOptions {
            max_connections: PRE_AUTH_CONNECTIONS,
            ..ServerOptions::default()
        };
        let local = InternalLocalIdentity {
            node: identity.node_id().clone(),
            key: local,
        };
        let transport = NodeTransportServer::new(identity, verifier, options)
            .map_err(|_| ListenerError::Host("internal transport initialization failed".into()))?;
        Ok(Self {
            service,
            expected,
            peers: Arc::new(PeerPolicy {
                pins: fingerprints,
                current: Arc::new(current),
            }),
            transport,
            local,
            remote_tools: None,
        })
    }

    #[must_use]
    pub fn local_node_id(&self) -> &NodeId {
        &self.local.node
    }

    #[must_use]
    pub fn local_key_fingerprint(&self) -> [u8; 32] {
        self.local.key
    }

    /// Recheck that the exact independent transport pin is installed and current.
    #[must_use]
    pub fn admits_peer_pin(&self, node: &NodeId, fingerprint: [u8; 32]) -> bool {
        self.peers.admits(node, fingerprint)
    }

    /// Called only by trusted composition after the independent runtime
    /// admission owner and its fixed authorized adapter have been installed.
    #[must_use]
    pub fn with_remote_tools(mut self, route: Arc<dyn InternalRemoteToolsHandler>) -> Self {
        self.remote_tools = Some(route);
        self
    }

    pub async fn serve_onion(
        &self,
        stream: AcceptedOnionStream,
        handshake_timeout: Duration,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        let publication = ingress.publication();
        if !self.matches(publication) {
            return Err(ListenerError::UnknownPeer);
        }
        let service = ProbeService {
            publication: publication.clone(),
            local: self.local.clone(),
            peers: self.peers.clone(),
            remote_tools: self.remote_tools.clone(),
            probed: Arc::new(AtomicBool::new(false)),
        };
        let connection = async {
            if self.remote_tools.is_some() {
                self.transport
                    .serve_upgradable_io(io, service, handshake_timeout)
                    .await
                    .map_err(|_| ListenerError::Io("internal channel transport ended".into()))
            } else {
                self.transport
                    .serve_io(io, service, handshake_timeout)
                    .await
                    .map_err(|_| ListenerError::Io("internal probe transport ended".into()))
            }
        };
        tokio::select! {
            biased;
            () = publication.retired() => Ok(()),
            result = tokio::time::timeout(MAX_CONNECTION_TIME, connection) => {
                result.map_err(|_| ListenerError::Io("internal HTTP connection timed out".into()))?
            }
        }
    }

    fn matches(&self, publication: &OnionPublication) -> bool {
        publication.is_live()
            && publication.plane() == OnionPlane::Internal
            && publication.service_id() == &self.service
            && publication.locator() == self.expected.locator()
            && publication.locator_generation() == self.expected.generation()
    }
}

#[derive(Clone)]
struct ProbeService {
    publication: OnionPublication,
    local: InternalLocalIdentity,
    peers: Arc<PeerPolicy>,
    remote_tools: Option<Arc<dyn InternalRemoteToolsHandler>>,
    probed: Arc<AtomicBool>,
}

impl ProbeService {
    fn authenticate<B>(&self, request: &Request<B>) -> Option<InternalPeerAdmission> {
        let peer = peer_of(request).ok()?;
        let channel = owner_process_channel_binding_of(request)?;
        let key = channel.verified_peer_key_fingerprint()?;
        if channel.is_dialer() || channel.peer() != &peer {
            return None;
        }
        let admission = InternalPeerAdmission {
            publication: self.publication.clone(),
            node: peer.node_id,
            local: self.local.clone(),
            lifetime: AdmissionLifetime::Http(channel),
            key,
            peers: self.peers.clone(),
        };
        admission.is_live().then_some(admission)
    }

    fn probe(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let Some(admission) = self.authenticate(&request) else {
            return box_response(status(StatusCode::FORBIDDEN, ""));
        };
        if request.uri().query().is_some() {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        }
        if request.uri().path() == INTERNAL_REMOTE_TOOLS_PATH {
            return self.upgrade_tools(request, admission);
        }
        if request.uri().path() != INTERNAL_PROBE_PATH {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        }
        if request.method() != Method::GET {
            return box_response(status(StatusCode::METHOD_NOT_ALLOWED, ""));
        }
        if !request.body().is_end_stream() || request.headers().contains_key(http::header::UPGRADE)
        {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        }
        let publication = admission.publication();
        let reply = InternalProbeReply {
            service: publication.service_id().as_str().to_owned(),
            locator_generation: publication.locator_generation().get(),
            publication_generation: publication.generation(),
        };
        let body = match serde_json::to_vec(&reply) {
            Ok(bytes) if bytes.len() <= MAX_INTERNAL_PROBE_RESPONSE && admission.is_live() => bytes,
            _ => return box_response(status(StatusCode::SERVICE_UNAVAILABLE, "")),
        };
        let body = http_body_util::Full::new(bytes::Bytes::from(body))
            .map_err(|never| match never {})
            .boxed();
        self.probed.store(true, Ordering::Release);
        let mut response = Response::new(body);
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        response
    }

    fn upgrade_tools(
        &self,
        request: Request<Incoming>,
        mut admission: InternalPeerAdmission,
    ) -> Response<NodeBody> {
        let Some(handler) = self.remote_tools.clone() else {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        };
        if !self.probed.load(Ordering::Acquire) || !request.body().is_end_stream() {
            return box_response(status(StatusCode::FORBIDDEN, ""));
        }
        let upgraded = upgrade::upgrade_server_for(
            request,
            WsLimits::default().tungstenite_config(),
            INTERNAL_REMOTE_TOOLS_PATH,
            INTERNAL_REMOTE_TOOLS_SUBPROTOCOL,
            move |socket| async move {
                let (task, lifetime) = watch::channel(());
                admission.lifetime = AdmissionLifetime::Upgraded(lifetime);
                if !admission.is_live() {
                    return;
                }
                let publication = admission.publication.clone();
                let peers = admission.peers.clone();
                let node = admission.node.clone();
                let key = admission.key;
                tokio::select! {
                    biased;
                    _ = peer_retired(&publication, &peers, &node, key) => {}
                    () = handler.serve(admission, socket) => {}
                }
                drop(task);
            },
        );
        match upgraded {
            Ok(response) => response.map(|body| body.map_err(|never| match never {}).boxed()),
            Err(refusal) => box_response(upgrade::rejection_response(&refusal)),
        }
    }
}

impl tower_service::Service<Request<Incoming>> for ProbeService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        ready(Ok(self.probe(request)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn normal_upgraded_task_drop_wakes_all_carrier_waiters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (task, lifetime) = watch::channel(());
        let lifetime = AdmissionLifetime::Upgraded(lifetime);
        assert!(lifetime.is_live());
        let ((), (), ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(lifetime.retired(), lifetime.retired(), async {
                tokio::task::yield_now().await;
                drop(task);
            })
        })
        .await?;
        assert!(!lifetime.is_live());
        tokio::time::timeout(Duration::from_secs(2), lifetime.retired()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn restored_pins_cannot_revive_observed_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("peer")?;
        let allowed = Arc::new(AtomicBool::new(true));
        let current = allowed.clone();
        let policy = PeerPolicy {
            pins: HashMap::from([(node.clone(), PeerPin::new([1; 32]))]),
            current: Arc::new(move |_, _| current.load(Ordering::Acquire)),
        };
        assert!(policy.admits(&node, [1; 32]));
        let retiring = policy.retired(&node, [1; 32]);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(retiring, async {
                tokio::task::yield_now().await;
                allowed.store(false, Ordering::Release);
                assert!(!policy.admits(&node, [1; 32]));
                allowed.store(true, Ordering::Release);
            });
        })
        .await?;
        assert!(!policy.admits(&node, [1; 32]));
        Ok(())
    }
}
