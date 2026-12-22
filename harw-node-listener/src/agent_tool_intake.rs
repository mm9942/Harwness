//! Dedicated pinned node transport for the read-only workspace tool host.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use harw_node_transport::{
    LocalNode, NodeBody, NodeIdentity, NodeTransportServer, PinnedPeers, ServerOptions,
    TranscriptWrappedVerifier, node_key_fingerprint, owner_process_channel_binding_of,
};
use harw_protocol::ClientCaps;
use harw_session_host::{
    AgentCredential, ClientIdentity, ConnectionId, HostConnection, HostError, ResolvedAgent,
    SessionHost,
};
use harw_session_ws::{WsLimits, conn::serve_tool_connection, upgrade};
use harw_types::{
    ApprovalActor, AuthStrength, IngressSurface, NodeId, PermissionTier, Principal, PrincipalKind,
    TrustZone,
};
use http::{Request, Response, StatusCode};
use http_body_util::{Empty, Full};
use hyper::body::Incoming;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::{ListenerError, box_response, status};

/// Optional intake for a separately published agent transport. Trusted
/// composition supplies its independent node keys and passes its streams here.
/// The ordinary device listener does not use this intake or its credential.
pub struct AgentToolIntake {
    server: NodeTransportServer,
    service: AgentToolService,
    retired: watch::Sender<bool>,
}

impl AgentToolIntake {
    /// Require the agent pin and credential that the operator previously
    /// bound to the exact read-only workspace host. A credential is a registry
    /// lookup known to the listener, never a request parameter.
    pub fn new(
        local: LocalNode,
        agent: NodeIdentity,
        credential: AgentCredential,
        host: Arc<SessionHost>,
        limits: WsLimits,
    ) -> Result<Self, ListenerError> {
        Self::with_peer_signature(local, agent, credential, host, limits, false)
    }

    /// Dedicated intake for an agent using the AuthHub transcript format.
    /// The listener selects the verifier once and never retries a signature
    /// with the other format.
    pub fn with_authhub_peer(
        local: LocalNode,
        agent: NodeIdentity,
        credential: AgentCredential,
        host: Arc<SessionHost>,
        limits: WsLimits,
    ) -> Result<Self, ListenerError> {
        Self::with_peer_signature(local, agent, credential, host, limits, true)
    }

    fn with_peer_signature(
        local: LocalNode,
        agent: NodeIdentity,
        credential: AgentCredential,
        host: Arc<SessionHost>,
        limits: WsLimits,
        authhub_peer: bool,
    ) -> Result<Self, ListenerError> {
        let scope = host
            .tool_host()
            .read_only_workspace_scope()
            .ok_or_else(|| ListenerError::Host("workspace tool host is disabled".into()))?;
        let fingerprint =
            node_key_fingerprint(&agent.public_key).ok_or(ListenerError::UnknownPeer)?;
        let local_fingerprint = node_key_fingerprint(&local.identity.public_key)
            .ok_or_else(|| ListenerError::Host("invalid agent listener key".into()))?;
        if agent.node_id != scope.node
            || fingerprint != scope.key_fingerprint
            || &agent.node_id == local.node_id()
            || local_fingerprint == fingerprint
        {
            return Err(ListenerError::UnknownPeer);
        }
        let mapper = AgentToolIdentityMapper {
            host,
            credential,
            node: agent.node_id.clone(),
            fingerprint,
        };
        mapper.resolve().ok_or(ListenerError::UnknownPeer)?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&agent)
            .map_err(|_| ListenerError::UnknownPeer)?;
        let verifier: Arc<dyn harw_node_transport::NodeVerifier> = if authhub_peer {
            Arc::new(TranscriptWrappedVerifier::new(pins))
        } else {
            Arc::new(pins)
        };
        let server = NodeTransportServer::new(local, verifier, ServerOptions::default())
            .map_err(|error| ListenerError::Io(error.to_string()))?;
        let (retired, retirement) = watch::channel(false);
        Ok(Self {
            server,
            service: AgentToolService {
                mapper: Arc::new(mapper),
                limits,
                retirement,
            },
            retired,
        })
    }

    /// Permanently withdraw the publication and retire its existing sockets.
    /// Dropping the intake has the same effect.
    pub fn retire(&self) {
        self.retired.send_replace(true);
    }

    /// Accept a stream from the dedicated publication. The transport performs
    /// mutual authentication and keeps its connection slot through the upgrade.
    pub async fn serve<I>(&self, io: I, timeout: Duration) -> Result<(), ListenerError>
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut retirement = self.retired.subscribe();
        tokio::select! {
            biased;
            _ = retirement.wait_for(|retired| *retired) => Ok(()),
            result = self.server.serve_upgradable_io(io, self.service.clone(), timeout) => {
                result.map_err(|error| ListenerError::Io(error.to_string()))
            }
        }
    }
}

/// This mapper deliberately cannot implement the ordinary device mapper:
/// the public peer label alone has no proof of the key on this request.
struct AgentToolIdentityMapper {
    host: Arc<SessionHost>,
    credential: AgentCredential,
    node: NodeId,
    fingerprint: [u8; 32],
}

impl AgentToolIdentityMapper {
    fn resolve(&self) -> Option<ResolvedAgent> {
        let scope = self.host.tool_host().read_only_workspace_scope()?;
        let resolved = self.host.agents().resolve(&self.credential)?;
        (resolved.principal.id == scope.agent_id && resolved.tenant.as_ref() == Some(&scope.tenant))
            .then_some(resolved)
    }

    fn map(&self, request: &Request<Incoming>) -> Option<ClientIdentity> {
        let binding = owner_process_channel_binding_of(request)?;
        if binding.is_dialer()
            || binding.peer().node_id != self.node
            || binding.verified_peer_key_fingerprint() != Some(self.fingerprint)
        {
            return None;
        }
        let resolved = self.resolve()?;
        let id = resolved.principal.id.clone();
        Some(ClientIdentity {
            principal: Principal::trusted_ingress(
                PrincipalKind::Model,
                id.clone(),
                IngressSurface::Gateway,
                PermissionTier::Observer,
            ),
            tenant: resolved.tenant,
            caps: ClientCaps::TOOL_CALL,
            device: None,
            authenticated_node: Some(self.node.clone()),
            authenticated_key_fingerprint: Some(self.fingerprint),
            actor: ApprovalActor::Operator { id: id.clone() },
            label: id,
            zone: TrustZone::Remote,
            strength: AuthStrength::MutualTls,
            connection: ConnectionId::next(),
            agent: Some(resolved.principal),
        })
    }
}

#[derive(Clone)]
struct AgentToolService {
    mapper: Arc<AgentToolIdentityMapper>,
    limits: WsLimits,
    retirement: watch::Receiver<bool>,
}

impl AgentToolService {
    fn handle(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        if !listener_current(&self.retirement) {
            return status(StatusCode::SERVICE_UNAVAILABLE, "agent listener retired");
        }
        if let Err(rejection) = upgrade::validate_upgrade(&request) {
            return upgrade::rejection_response(&rejection);
        }
        let Some(identity) = self.mapper.map(&request) else {
            return status(StatusCode::FORBIDDEN, "agent connection refused");
        };
        let port = match self.mapper.host.connect(identity) {
            Ok(port) => Arc::new(port),
            Err(HostError::Denied(_) | HostError::Revoked) => {
                return status(StatusCode::FORBIDDEN, "agent connection refused");
            }
            Err(error) => {
                tracing::warn!(%error, "workspace tool host refused agent connection");
                return status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "workspace tool host unavailable",
                );
            }
        };
        let limits = self.limits;
        let retirement = self.retirement.clone();
        let guard = RetireConnection(Arc::clone(&port));
        match upgrade::upgrade_server(request, limits.tungstenite_config(), move |ws| async move {
            let _guard = guard;
            let mut socket_retirement = retirement.clone();
            let authority_retirement = retirement.clone();
            let authority_port = Arc::clone(&port);
            let current = move || {
                listener_current(&authority_retirement) && authority_port.identity_is_current()
            };
            let revoked = async {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                while port.identity_is_current() {
                    tick.tick().await;
                }
            };
            // Drop the socket and its host guard even if writing to the peer
            // is blocked. The request and reply checks still run inline.
            let end = tokio::select! {
                biased;
                _ = socket_retirement.wait_for(|signal| *signal) => return,
                _ = revoked => return,
                end = serve_tool_connection(ws, port.clone(), limits, retirement.clone(), current) => end,
            };
            tracing::debug!(?end, "workspace tool connection ended");
        }) {
            Ok(response) => response.map(|_: Empty<Bytes>| Full::new(Bytes::new())),
            Err(rejection) => upgrade::rejection_response(&rejection),
        }
    }
}

impl tower_service::Service<Request<Incoming>> for AgentToolService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        Box::pin(std::future::ready(Ok(box_response(self.handle(request)))))
    }
}

fn listener_current(retirement: &watch::Receiver<bool>) -> bool {
    retirement.has_changed().is_ok() && !*retirement.borrow()
}

struct RetireConnection(Arc<HostConnection>);

impl Drop for RetireConnection {
    fn drop(&mut self) {
        self.0.retire_workspace_tool_transport();
    }
}
