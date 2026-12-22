//! `harw-node-listener`: the own-cloud session listener (W00 §2.4
//! `remote_listener.rs`, §6, §7, S08).
//!
//! Order (W00 D4): node transport authenticates the peer, the listener maps
//! the [`harw_node_transport::AuthenticatedPeer`] to a
//! [`harw_session_host::ClientIdentity`] ([`identity`]), only then answers
//! the HTTP/1 upgrade and hands the socket plus the host port to
//! `harw-session-ws`. No application frame establishes identity. Revocation
//! ([`revoke`]) closes live connections, not just future handshakes.
//!
//! File
//! ownership (see `W00-ws-integration-map.md`): `lib.rs` (the
//! [`NodeListener`] service) is shared with `identity.rs`/`revoke.rs` under
//! S08 alone. [`StreamIntake`] (also in `lib.rs`) feeds already-accepted
//! byte streams (onion) into the same service.

#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod assistant;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod assistant_receipt;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod endpoint;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
pub use endpoint::ServerDiagnostics;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod assistant_submission;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod persistent_uia_send;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
pub use assistant_submission::PersonalUiaSubmitPort;

#[cfg(feature = "read-only-workspace-tools")]
mod agent_tool_intake;
#[cfg(feature = "read-only-workspace-tools")]
pub use agent_tool_intake::AgentToolIntake;
#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
mod hub_successor;
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
pub mod internal_probe;
#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
pub use hub_successor::{HubSuccessorProofHandler, HubSuccessorPublication};
#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
mod managed_status;
#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
pub use managed_status::{ManagedOwnerStatusHandler, ManagedStatusPublication};

#[cfg(feature = "onion-internal")]
pub mod agent_tools;
pub mod identity;
#[cfg(feature = "onion-internal")]
pub mod internal;
#[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
mod operator_command;
#[cfg(all(
    target_os = "linux",
    any(feature = "onion-terminal", feature = "onion-operator-command")
))]
mod owner_execution;
pub mod revoke;
#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
pub mod rollover;
#[cfg(all(target_os = "linux", feature = "onion-terminal"))]
mod terminal;

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use bytes::Bytes;
use harw_node_transport::{
    AuthenticatedPeer, NodeBody, NodeTransportServer, OwnerProcessChannelBinding, UpgradeError,
    owner_process_channel_binding_of, peer_of,
};
use harw_protocol::channel::{ClientChannel, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES};
#[cfg(all(target_os = "linux", feature = "onion-files"))]
use harw_protocol::channel::{
    ONION_LOCATOR_GENERATION_HEADER, ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
};
use harw_protocol::onion_rollover::hub_observer::HUB_SUCCESSOR_PROOF_PATH;
use harw_protocol::owner_placement::OWNER_PROOF_PATH;
use harw_protocol::session_wire::{GatewayListenerInfo, ListenerKind};
use harw_session_host::listeners::{ListenerAdmission, ListenerLease};
use harw_session_host::{ConnectionId, HostConnection, HostError, OwnerProcessPin, SessionHost};
use harw_session_ws::codec::CloseReason;
use harw_session_ws::conn::{
    ConnectionAdmission, serve_admitted_scoped_connection_until, serve_scoped_connection_until,
};
use harw_session_ws::dispatch::Ports;
use harw_session_ws::{WsLimits, upgrade};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full, Limited};
use hyper::body::Incoming;
use tokio::{net::TcpListener, sync::watch};

pub use identity::{
    DeviceRecord, DeviceRegistry, IdentityMapper, MapFuture, RegistryIdentityMapper, RegistryScan,
    RejectedLine, TierChange, TierChangeError,
};
pub use revoke::{HostRevoker, LiveConnections, RevocationReport, RevocationSink};

#[cfg(any(
    feature = "onion-files",
    feature = "onion-terminal",
    feature = "onion-operator-command"
))]
type OnionIngress = harw_onion::AcceptedOnionIngress;
#[cfg(not(any(
    feature = "onion-files",
    feature = "onion-terminal",
    feature = "onion-operator-command"
)))]
enum OnionIngress {}

const NODE_LISTENER: &str = "node";
#[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
fn node_ingress_enabled(host: &SessionHost) -> bool {
    host.listener_enabled(NODE_LISTENER) == Some(true)
}

/// Failures of the listener.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ListenerError {
    /// Skeleton stub: the named entry point is not implemented yet.
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
    /// The peer is not an enrolled, unrevoked device (fail closed).
    #[error("peer is not an authorised device")]
    UnknownPeer,
    /// The host refused the connection (revoked, draining, invalid identity).
    #[error("host refused: {0}")]
    Host(String),
    /// Listener I/O failed.
    #[error("io: {0}")]
    Io(String),
}

/// Per-request upgrade logic: identity first, then the HTTP/1 upgrade, then
/// the session protocol (W00 D4). Independent of the transport so it can be
/// driven with any already-authenticated peer.
pub struct UpgradeHandler {
    host: Arc<SessionHost>,
    mapper: Arc<dyn IdentityMapper>,
    limits: WsLimits,
    live: LiveConnections,
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    personal_uia_submit: OnceLock<Arc<dyn PersonalUiaSubmitPort>>,
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    endpoints: Arc<endpoint::Relay>,
}

/// Removes a connection from the live table when dropped: after the session
/// ends, or when the upgrade never completes.
struct LiveGuard {
    live: LiveConnections,
    connection: ConnectionId,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.live.unregister(self.connection);
    }
}

async fn connection_retired(
    mut revoked: watch::Receiver<bool>,
    admission: Option<ListenerAdmission>,
) -> CloseReason {
    let retired = async {
        if let Some(admission) = admission {
            admission.retired().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => CloseReason::Revoked,
        () = retired => CloseReason::Draining,
    }
}

struct ClientStreamScope {
    admission: ListenerAdmission,
    onion: Option<Arc<OnionIngress>>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    rollover: Option<rollover::ScopedPublication>,
}

impl ClientStreamScope {
    /// Order acceptance of a Terminal upgrade against retirement of the exact
    /// managed publication and listener registration.
    #[cfg(all(
        target_os = "linux",
        any(feature = "onion-terminal", feature = "onion-operator-command")
    ))]
    fn with_terminal_upgrade<T>(&self, upgrade: impl FnOnce() -> T) -> Option<T> {
        if !self
            .onion
            .as_ref()
            .is_some_and(|ingress| ingress.is_client())
        {
            return None;
        }
        self.with_live_mutation(upgrade)
    }

    /// Stop new work as soon as the current route stops admitting it.
    async fn current_retired(&self) {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if let Some(rollover) = &self.rollover {
            tokio::select! {
                () = self.admission.retired() => {},
                () = rollover.mutations_retired() => {},
            }
            return;
        }
        self.retired().await;
    }

    fn is_managed(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        {
            self.rollover.is_some()
        }
        #[cfg(not(all(target_os = "linux", feature = "onion-rollover")))]
        {
            false
        }
    }

    #[cfg(all(
        target_os = "linux",
        feature = "onion-rollover",
        any(feature = "onion-terminal", feature = "onion-operator-command")
    ))]
    fn publication_headers<B>(&self, response: Response<B>) -> Response<B> {
        if self.rollover.is_some()
            && let Some(ingress) = self.onion.as_ref()
        {
            return channel_publication_headers(response, ingress.publication());
        }
        response
    }

    fn current(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if self
            .rollover
            .as_ref()
            .is_some_and(|route| !route.mutating())
        {
            return false;
        }
        self.live()
    }

    fn replying(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if self
            .rollover
            .as_ref()
            .is_some_and(|route| !route.replying())
        {
            return false;
        }
        self.live()
    }

    fn live(&self) -> bool {
        self.client_publication_live() && self.admission.enabled()
    }

    fn client_publication_live(&self) -> bool {
        #[cfg(any(
            feature = "onion-files",
            feature = "onion-terminal",
            feature = "onion-operator-command"
        ))]
        if self
            .onion
            .as_ref()
            .is_some_and(|ingress| !ingress.is_client())
        {
            return false;
        }
        #[cfg(not(any(
            feature = "onion-files",
            feature = "onion-terminal",
            feature = "onion-operator-command"
        )))]
        let _ = &self.onion;
        true
    }

    /// Final gate for an immediate mutation on this accepted stream. Acquire
    /// managed rollover authority before the exact listener registration.
    /// The effect must not call scope/current admission checks recursively.
    #[cfg(all(
        target_os = "linux",
        any(
            feature = "onion-files",
            feature = "onion-terminal",
            feature = "onion-operator-command"
        )
    ))]
    fn with_live_mutation<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.client_publication_live() {
            return None;
        }
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if let Some(rollover) = &self.rollover {
            return rollover
                .with_mutation(|| self.admission.with_live_registration(effect))
                .flatten();
        }
        self.admission.with_live_registration(effect)
    }

    async fn retired(&self) {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if let Some(rollover) = &self.rollover {
            tokio::select! {
                () = self.admission.retired() => {},
                () = rollover.retired() => {},
            }
            return;
        }
        #[cfg(any(
            feature = "onion-files",
            feature = "onion-terminal",
            feature = "onion-operator-command"
        ))]
        if let Some(onion) = self.onion.as_ref() {
            tokio::select! {
                () = self.admission.retired() => {},
                () = onion.publication().retired() => {},
            }
            return;
        }
        self.admission.retired().await;
    }
}

struct ClientConnectionAdmission {
    channel: ClientChannel,
    exact_dod_upgrade: bool,
    scope: Arc<ClientStreamScope>,
    revoked: watch::Receiver<bool>,
    port: Arc<HostConnection>,
}

impl ConnectionAdmission for ClientConnectionAdmission {
    fn authenticated_dod(&self) -> bool {
        // Only issued after the accepted stream's same-device witness and
        // bind_dod_read checked the current, independently granted Owner.
        self.exact_dod_upgrade && self.channel == ClientChannel::Dod && self.scope.onion.is_some()
    }

    fn isolated_domain(&self) -> Option<ClientChannel> {
        self.channel.domain_route().map(|_| self.channel)
    }

    fn admit_request(&self) -> Result<(), CloseReason> {
        if *self.revoked.borrow() || !self.port.identity_is_current() {
            return Err(CloseReason::Revoked);
        }
        if !self.scope.current() {
            return Err(CloseReason::Draining);
        }
        if !self.port.client_domain_current() || !self.port.dod_wake_current() {
            return Err(CloseReason::Revoked);
        }
        Ok(())
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        if *self.revoked.borrow() || !self.port.identity_is_current() {
            return Err(CloseReason::Revoked);
        }
        let current = if matches!(
            self.channel,
            ClientChannel::Assistant | ClientChannel::Endpoint
        ) || self.channel.domain_route().is_some()
            || self.port.dod_wake_armed()
        {
            self.scope.current()
        } else {
            self.scope.replying()
        };
        if !current {
            return Err(CloseReason::Draining);
        }
        // This covers the hello acknowledgement and refusals as well as
        // the successful RPCs whose write polls hold the full host guard.
        if !self.port.client_domain_current() || !self.port.dod_wake_current() {
            return Err(CloseReason::Revoked);
        }
        Ok(())
    }

    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        let mut revoked = self.revoked.clone();
        Box::pin(async move {
            let retired = async {
                if matches!(
                    self.channel,
                    ClientChannel::Assistant | ClientChannel::Endpoint
                ) || self.channel.domain_route().is_some()
                {
                    self.scope.current_retired().await;
                } else if self.channel == ClientChannel::Dod {
                    // Negotiation happens after this future starts. Revisit
                    // the method at cutover so a wake mutation never inherits
                    // the reply drain granted to older snapshot readers.
                    self.scope.current_retired().await;
                    if !self.port.dod_wake_armed() {
                        self.scope.retired().await;
                    }
                } else {
                    self.scope.retired().await;
                }
            };
            tokio::select! {
                biased;
                _ = revoked.wait_for(|requested| *requested) => CloseReason::Revoked,
                () = retired => CloseReason::Draining,
                () = async {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        let wake = self.port.dod_wake_armed();
                        if !wake && !self.port.dod_overview_armed() { continue; }
                        let visit = Arc::clone(&self.port);
                        if !tokio::task::spawn_blocking(move || {
                            if wake { visit.dod_wake_current() } else { visit.dod_overview_current() }
                        }).await.unwrap_or(false) { break; }
                    }
                }, if self.channel == ClientChannel::Dod => CloseReason::Revoked,
            }
        })
    }
}

// A domain has one versioned path and exactly one compatible protocol.
// Terminal version selection continues to use its own multi-offer handshake.
fn exact_client_upgrade<B>(request: &Request<B>, subprotocol: &str) -> bool {
    let offers = request
        .headers()
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL);
    let mut values = offers.iter();
    request.version() == http::Version::HTTP_11
        && request.uri().query().is_none()
        && values.next().and_then(|value| value.to_str().ok()) == Some(subprotocol)
        && values.next().is_none()
}

#[cfg(test)]
mod client_upgrade_tests;

fn status(code: StatusCode, reason: &'static str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(reason.as_bytes())));
    *response.status_mut() = code;
    response
}

const PROVIDER_LINK_HEADER: &str = "x-harw-provider-link";
const PROVIDER_LINK_UNAVAILABLE: &str = "unavailable";

/// 404 with an empty body and a marker header: this listener has no provider link configured.
fn provider_link_unavailable() -> Response<Full<Bytes>> {
    let mut response = status(StatusCode::NOT_FOUND, "");
    response.headers_mut().insert(
        http::HeaderName::from_static(PROVIDER_LINK_HEADER),
        http::HeaderValue::from_static(PROVIDER_LINK_UNAVAILABLE),
    );
    response
}

impl UpgradeHandler {
    /// Handler admitting through `host` with identities from `mapper`.
    #[must_use]
    pub fn new(host: Arc<SessionHost>, mapper: Arc<dyn IdentityMapper>, limits: WsLimits) -> Self {
        Self {
            host,
            mapper,
            limits,
            live: LiveConnections::new(),
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            personal_uia_submit: OnceLock::new(),
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            endpoints: Arc::default(),
        }
    }

    /// The live-connection table (share it with a [`HostRevoker`]).
    #[must_use]
    pub fn live(&self) -> &LiveConnections {
        &self.live
    }

    /// Answer one upgrade request of `peer` (the transport-authenticated
    /// peer; `Err` when the transport attached none, which fails closed).
    ///
    /// Refusals never reveal why: `401` no peer, `403` unknown/revoked
    /// device or host refusal, the upgrade module's own status for a bad
    /// handshake shape, `503` for host failures.
    pub async fn handle<B>(
        &self,
        request: Request<B>,
        peer: Result<AuthenticatedPeer, UpgradeError>,
    ) -> Response<Full<Bytes>>
    where
        B: Send + 'static,
    {
        self.handle_with_owner_status(request, peer, None, None, None, ClientChannel::Session)
            .await
    }

    async fn handle_with_owner_status<B>(
        &self,
        request: Request<B>,
        peer: Result<AuthenticatedPeer, UpgradeError>,
        direct: Option<(Arc<OwnerProcessPin>, OwnerProcessChannelBinding)>,
        onion: Option<(Arc<OnionIngress>, OwnerProcessChannelBinding)>,
        scope: Option<Arc<ClientStreamScope>>,
        channel: ClientChannel,
    ) -> Response<Full<Bytes>>
    where
        B: Send + 'static,
    {
        let Ok(peer) = peer else {
            return status(StatusCode::UNAUTHORIZED, "unauthenticated");
        };
        let managed = scope.as_ref().is_some_and(|scope| scope.is_managed());
        let admission = scope.as_ref().map(|scope| scope.admission.clone());
        let connection = ConnectionId::next();
        let identity = match self.mapper.map(&peer, connection).await {
            Ok(identity) => identity,
            Err(ListenerError::UnknownPeer) => {
                return status(StatusCode::FORBIDDEN, "not an authorised device");
            }
            Err(error) => {
                tracing::warn!(%error, "identity mapping failed");
                return status(StatusCode::SERVICE_UNAVAILABLE, "identity unavailable");
            }
        };
        // The mapper must only hand out its own connection id and a device.
        let Some(device) = identity.device.clone() else {
            return status(StatusCode::FORBIDDEN, "not an authorised device");
        };
        if identity.connection != connection {
            return status(StatusCode::FORBIDDEN, "not an authorised device");
        }
        if admission.as_ref().is_some_and(|scope| !scope.enabled()) {
            return status(StatusCode::SERVICE_UNAVAILABLE, "listener disabled");
        }
        if scope.as_ref().is_some_and(|scope| !scope.current()) {
            return status(StatusCode::SERVICE_UNAVAILABLE, "publication draining");
        }
        let Some((path, subprotocol)) = channel.session_wire_route() else {
            return status(StatusCode::NOT_FOUND, "");
        };
        if let Err(rejection) = upgrade::validate_upgrade_for(&request, path, subprotocol) {
            return upgrade::rejection_response(&rejection);
        }
        let exact_dod_upgrade = channel == ClientChannel::Dod
            && cfg!(all(target_os = "linux", feature = "onion-files"))
            && exact_client_upgrade(&request, subprotocol);
        // The private transport witness is present only on this exact
        // accepted request; a public AuthenticatedPeer extension alone does
        // not enable the status port. Approval, grants and owner identity
        // still come from the enrolled connection and pinned SessionHost.
        let same_device = |channel: &OwnerProcessChannelBinding| {
            channel.is_live()
                && !channel.is_dialer()
                && channel.peer() == &peer
                && identity.authenticated_node.as_ref() == Some(&peer.node_id)
                && channel.verified_peer_key_fingerprint().is_some_and(|key| {
                    key != [0; 32] && identity.authenticated_key_fingerprint == Some(key)
                })
        };
        let owner_pin = direct.and_then(|(pin, witness)| {
            (channel == ClientChannel::Session && same_device(&witness)).then_some(pin)
        });
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        let files_ingress = onion.and_then(|(ingress, witness)| {
            (ingress.is_client() && same_device(&witness)).then_some(ingress)
        });
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if channel != ClientChannel::Session && files_ingress.is_none() {
            return status(StatusCode::FORBIDDEN, "");
        }
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if channel == ClientChannel::Files && !self.mapper.files_current(&identity) {
            return status(StatusCode::FORBIDDEN, "");
        }
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if matches!(
            channel,
            ClientChannel::Dod
                | ClientChannel::Assistant
                | ClientChannel::Endpoint
                | ClientChannel::DodAction
        ) && !identity.caps.observe
        {
            return status(StatusCode::FORBIDDEN, "");
        }
        if channel.domain_route().is_some()
            && (!exact_client_upgrade(&request, subprotocol)
                || scope.is_none()
                || !self.mapper.client_domain_identity_current(&identity))
        {
            return status(StatusCode::FORBIDDEN, "");
        }
        #[cfg(not(all(target_os = "linux", feature = "onion-files")))]
        let _ = onion;
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        let publication = files_ingress
            .as_ref()
            .filter(|_| {
                #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
                if scope.as_ref().is_some_and(|scope| scope.rollover.is_some()) {
                    return true;
                }
                channel != ClientChannel::Session
            })
            .map(|ingress| ingress.publication().clone());
        // Register before `connect`: a revocation then either sees the entry
        // or `connect` sees the revoked device.
        let Some(closed) = self.live.register_channel(connection, device, channel) else {
            return status(
                StatusCode::TOO_MANY_REQUESTS,
                "channel capacity unavailable",
            );
        };
        let guard = LiveGuard {
            live: self.live.clone(),
            connection,
        };
        let connected = if channel.domain_route().is_some() {
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            {
                let policy = Arc::clone(&self.mapper);
                let admitted = identity.clone();
                let connection_closed = closed.clone();
                let Some(route) = scope.clone() else {
                    return status(StatusCode::FORBIDDEN, "");
                };
                self.host.connect_client_domain(
                    identity,
                    channel,
                    Arc::new(move |write| {
                        let retired = connection_closed.borrow();
                        if *retired {
                            return Err(harw_protocol::PortError::Revoked);
                        }
                        let result = policy.with_human_policy(&mut || {
                            if !policy.client_domain_identity_current(&admitted) {
                                return Err(harw_protocol::PortError::Revoked);
                            }
                            route
                                .with_live_mutation(&mut *write)
                                .ok_or(harw_protocol::PortError::Revoked)?
                        });
                        drop(retired);
                        result
                    }),
                )
            }
            #[cfg(not(all(target_os = "linux", feature = "onion-files")))]
            {
                Err(HostError::Revoked)
            }
        } else {
            self.host.connect(identity)
        };
        let mut port = match connected {
            Ok(port) => port,
            Err(HostError::Revoked | HostError::Denied(_)) => {
                return status(StatusCode::FORBIDDEN, "refused by host");
            }
            Err(error) => {
                tracing::warn!(%error, "host refused connection");
                return status(StatusCode::SERVICE_UNAVAILABLE, "host unavailable");
            }
        };
        if let Some(scope) = scope.clone() {
            let policy = Arc::clone(&self.mapper);
            let admitted = port.identity().clone();
            port.bind_transport_admission(Arc::new(move || {
                scope.current()
                    && (channel.domain_route().is_none()
                        || policy.client_domain_identity_current(&admitted))
            }));
        }
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        let mut assistant_delivery = None;
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        let mut assistant_submit = None;
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if let Some(ingress) = files_ingress {
            // Only a private same-request witness from the authenticated
            // client Onion session may carry a separate plan-status grant.
            if channel == ClientChannel::Session
                && exact_client_upgrade(&request, subprotocol)
                && let Some(route) = scope.clone()
            {
                let policy = Arc::clone(&self.mapper);
                let admitted = port.identity().clone();
                let connection_closed = closed.clone();
                let gate: harw_session_host::host::plan_status::PlanStatusGate =
                    Arc::new(move |write| {
                        use harw_protocol::PortError;
                        let retired = connection_closed.borrow();
                        if *retired {
                            return Err(PortError::Revoked);
                        }
                        policy.with_human_policy(&mut || {
                            if !policy.client_domain_identity_current(&admitted) {
                                return Err(PortError::Revoked);
                            }
                            route
                                .with_live_mutation(&mut *write)
                                .ok_or(PortError::Revoked)?
                        })
                    });
                // A missing service must leave the ordinary chat available.
                let _ = port.bind_plan_status_carrier(gate);
            }
            if channel == ClientChannel::Assistant
                && (!self.host.persistent_uia_presentation_available()
                    || !port.bind_persistent_uia_client(&ingress))
            {
                return status(StatusCode::NOT_FOUND, "");
            }
            if channel == ClientChannel::Assistant
                && self.host.persistent_uia_history_available()
                && let Some(scope) = scope.as_ref()
                && self
                    .mapper
                    .with_human_policy(&mut || {
                        if self
                            .mapper
                            .personal_uia_submit_identity_current(port.identity())
                        {
                            Ok(())
                        } else {
                            Err(harw_protocol::PortError::Revoked)
                        }
                    })
                    .is_ok()
                && let Some((gate, carrier)) = persistent_uia_send::gate(
                    &ingress,
                    port.identity().clone(),
                    self.mapper.clone(),
                    scope.clone(),
                    closed.clone(),
                    |mapper, identity| mapper.personal_uia_submit_identity_current(identity),
                )
                && port.bind_persistent_uia_delivery_gate(gate.clone()).is_ok()
            {
                assistant_delivery = Some(carrier);
                if port.identity().caps.steer
                    && let Some(submit) = self.personal_uia_submit.get()
                    && port.bind_persistent_uia_send_gate(gate).is_ok()
                {
                    assistant_submit = Some(assistant_submission::Mount {
                        port: submit.clone(),
                    });
                }
            }
            if channel == ClientChannel::Session {
                #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
                if let Some(rollover) = scope.as_ref().and_then(|scope| scope.rollover.as_ref()) {
                    if let Some(logical) = rollover.logical_locator() {
                        port.bind_managed_fleet_turn_onion(&ingress, logical);
                    }
                } else {
                    port.bind_fleet_turn_onion(&ingress);
                }
                #[cfg(not(feature = "onion-rollover"))]
                port.bind_fleet_turn_onion(&ingress);
            }
            if matches!(channel, ClientChannel::Dod | ClientChannel::DodAction)
                || (channel == ClientChannel::Session && !managed)
            {
                let dod_identity = port.identity().clone();
                let dod_mapper = Arc::clone(&self.mapper);
                let dod_admission = admission.clone();
                let dod_scope = scope.clone();
                let decision_mapper = Arc::clone(&self.mapper);
                let decision_identity = dod_identity.clone();
                let decision_scope = scope.clone();
                let connection_closed = closed.clone();
                let dod_bound = port.bind_dod_read(
                    &ingress,
                    channel,
                    Arc::new(move || {
                        dod_admission
                            .as_ref()
                            .is_some_and(ListenerAdmission::enabled)
                            && dod_scope.as_ref().is_none_or(|scope| scope.current())
                            && dod_mapper.dod_owner_current(&dod_identity)
                    }),
                    Arc::new(move |write| {
                        let closed = connection_closed.borrow();
                        if *closed {
                            return Err(harw_protocol::PortError::Revoked);
                        }
                        let scope = decision_scope
                            .as_ref()
                            .ok_or(harw_protocol::PortError::Revoked)?;
                        let result = decision_mapper.with_human_policy(&mut || {
                            if !decision_mapper.dod_owner_current(&decision_identity) {
                                return Err(harw_protocol::PortError::Revoked);
                            }
                            scope
                                .with_live_mutation(&mut *write)
                                .ok_or(harw_protocol::PortError::Revoked)?
                        });
                        drop(closed);
                        result
                    }),
                );
                if matches!(channel, ClientChannel::Dod | ClientChannel::DodAction) && !dod_bound {
                    return status(StatusCode::FORBIDDEN, "");
                }
            }
            if channel == ClientChannel::Files || (channel == ClientChannel::Session && !managed) {
                let identity = port.identity().clone();
                let mapper = Arc::clone(&self.mapper);
                let files_scope = scope.clone();
                port.bind_cloud_files(
                    &ingress,
                    Arc::new(move |owner_only| {
                        files_scope.as_ref().is_some_and(|scope| scope.current())
                            && if owner_only {
                                mapper.files_owner_current(&identity)
                            } else {
                                mapper.files_current(&identity)
                            }
                    }),
                );
            }
        }
        if scope.as_ref().is_some_and(|scope| !scope.current()) {
            return status(StatusCode::SERVICE_UNAVAILABLE, "publication draining");
        }
        let limits = if let Some((bytes, items)) = channel.domain_limits() {
            WsLimits {
                max_message_bytes: self.limits.max_message_bytes.min(bytes),
                max_frame_bytes: self.limits.max_frame_bytes.min(bytes),
                max_in_flight: self.limits.max_in_flight.min(items),
                response_buffer: self.limits.response_buffer.min(items + 1),
                ..self.limits
            }
        } else if matches!(channel, ClientChannel::Assistant | ClientChannel::Endpoint) {
            let ceiling = MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES;
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            let ceiling = if assistant_submit.is_some() {
                harw_protocol::uia::MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES
            } else {
                ceiling
            };
            // Only a bound human owner can negotiate the larger review methods. The
            // codec still enforces the smaller per-method limits, including
            // the 16 KiB chat ceiling, on this same Assistant path.
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            let ceiling = if channel == ClientChannel::Assistant
                && assistant_delivery.is_some()
                && port.identity().caps.approve
                && port.identity().caps.steer
                && port.identity().principal.tier() == harw_types::PermissionTier::Owner
                && (self.host.persistent_uia_workbench_available()
                    || self.host.persistent_uia_learning_available()
                    || self.host.persistent_uia_memory_available()
                    || self.host.persistent_uia_planning_available()
                    || self.host.persistent_uia_outreach_available()
                    || self.host.persistent_uia_scheduling_available())
            {
                harw_protocol::channel::MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES
            } else {
                ceiling
            };
            WsLimits {
                max_message_bytes: self.limits.max_message_bytes.min(ceiling),
                max_frame_bytes: self.limits.max_frame_bytes.min(ceiling),
                max_in_flight: self.limits.max_in_flight.min(1),
                ..self.limits
            }
        } else {
            self.limits
        };
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        let assistant_host = matches!(channel, ClientChannel::Assistant | ClientChannel::Endpoint)
            .then(|| {
                (
                    self.host.clone(),
                    self.endpoints.clone(),
                    self.mapper.clone(),
                )
            });
        match upgrade::upgrade_server_for(
            request,
            limits.tungstenite_config(),
            path,
            subprotocol,
            move |ws| async move {
                let _guard = guard;
                // The HTTP witness does not survive an upgrade. Move only its
                // accepted same-request decision into the actual upgraded task;
                // a new per-task sender keeps the derived status authority live
                // and is dropped on peer close, cancellation or upgrade-task exit.
                let _status_lifetime = owner_pin.map(|pin| {
                    let (sender, receiver) = watch::channel(false);
                    port.bind_direct_owner_status_scoped(
                        pin,
                        receiver,
                        closed.clone(),
                        admission.clone(),
                    );
                    sender
                });
                let port = Arc::new(port);
                let ports = if channel == ClientChannel::Session {
                    HostConnection::bind_direct_owner_connection(&port);
                    Ports::all(Arc::clone(&port))
                } else {
                    Ports::session_only(port.clone())
                };
                #[cfg(all(target_os = "linux", feature = "onion-files"))]
                let ports = if let Some((host, relay, mapper)) = assistant_host {
                    // A diagnostics-only host may have no personal Assistant.
                    // Give its independent authenticated visit a socket gate,
                    // without creating an Assistant delivery or send grant.
                    let mut slot = assistant_delivery.clone();
                    let endpoint = scope
                        .clone()
                        .filter(|_| {
                            channel == ClientChannel::Endpoint
                                && host.endpoint_memberships_available()
                        })
                        .and_then(|scope| {
                            endpoint::Binding::new(
                                relay,
                                port.clone(),
                                scope,
                                mapper,
                                closed.clone(),
                                slot.get_or_insert_with(Default::default).clone(),
                            )
                        });
                    let reader = Arc::new(
                        assistant::Reader::new(
                            port.clone(),
                            host,
                            assistant_submit,
                            assistant_delivery,
                        )
                        .with_endpoint(endpoint),
                    );
                    if let Some(slot) = slot {
                        Ports::assistant_with_carrier_gate(port.clone(), reader, move |gate| {
                            let _ = slot.set(gate);
                        })
                    } else {
                        Ports::assistant_only(port.clone(), reader)
                    }
                } else {
                    ports
                };
                let ports = if matches!(channel, ClientChannel::Dod | ClientChannel::DodAction)
                    || (channel == ClientChannel::Session && !managed)
                {
                    let port = Arc::clone(&port);
                    ports.with_dod_carrier(move |gate| port.bind_dod_carrier(gate))
                } else if channel.domain_route().is_some() {
                    let port = Arc::clone(&port);
                    ports.with_client_carrier(move |gate| port.bind_client_domain_carrier(gate))
                } else {
                    ports
                };
                let allowed = move |method: &str| channel.admits_on_visit(method, managed);
                let end = if let Some(scope) = scope {
                    let authority = Arc::new(ClientConnectionAdmission {
                        channel,
                        exact_dod_upgrade,
                        scope,
                        port,
                        revoked: closed,
                    });
                    serve_admitted_scoped_connection_until(ws, ports, limits, authority, allowed)
                        .await
                } else {
                    serve_scoped_connection_until(
                        ws,
                        ports,
                        limits,
                        connection_retired(closed, None),
                        allowed,
                    )
                    .await
                };
                // A transport diagnostic may contain peer-controlled frame data.
                if channel != ClientChannel::Dod {
                    tracing::debug!(?end, "session connection ended");
                }
            },
        ) {
            Ok(response) => {
                #[cfg(all(target_os = "linux", feature = "onion-files"))]
                let response = match publication {
                    Some(publication) => channel_publication_headers(response, &publication),
                    None => response,
                };
                response.map(|_: Empty<Bytes>| Full::new(Bytes::new()))
            }
            Err(rejection) => upgrade::rejection_response(&rejection),
        }
    }
}

#[cfg(all(target_os = "linux", feature = "onion-files"))]
fn channel_publication_headers<B>(
    mut response: Response<B>,
    publication: &harw_onion::OnionPublication,
) -> Response<B> {
    let headers = response.headers_mut();
    if let Ok(service) = http::HeaderValue::from_str(publication.service_id().as_str()) {
        headers.insert(ONION_SERVICE_HEADER, service);
    }
    headers.insert(
        ONION_LOCATOR_GENERATION_HEADER,
        http::HeaderValue::from(publication.locator_generation().get()),
    );
    headers.insert(
        ONION_PUBLICATION_GENERATION_HEADER,
        http::HeaderValue::from(publication.generation()),
    );
    response
}

/// Owner-authorized account operations on the authenticated node listener.
pub trait ProviderLink: Send + Sync {
    /// Check the operator's device grant and apply a bounded account request.
    fn handle<'a>(
        &'a self,
        identity: harw_session_host::ClientIdentity,
        method: http::Method,
        body: Bytes,
    ) -> Pin<Box<dyn Future<Output = StatusCode> + Send + 'a>>;
}

/// Optional handler for exactly the fixed owner proof path on the
/// authenticated node transport. It must enforce the independent Hub pin
/// and never invoke the session/device identity mapper.
pub trait OwnerObserveProofHandler: Send + Sync {
    /// Evaluate one bounded Hub proof on the original accepted request.
    fn handle(
        &self,
        request: Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + '_>>;
}

fn box_response(response: Response<Full<Bytes>>) -> Response<NodeBody> {
    response.map(|body| body.map_err(|never| match never {}).boxed())
}

/// Tower service mounted on the node transport: takes the peer the transport
/// injected and hands it to the [`UpgradeHandler`].
#[derive(Clone)]
pub struct ListenerService {
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    terminal: Option<terminal::TerminalRoute>,
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    operator_command: Option<operator_command::CommandRoute>,
    onion: Option<Arc<OnionIngress>>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    rollover: Option<rollover::ScopedPublication>,
    provider_link: Option<Arc<dyn ProviderLink>>,
    direct_owner_status: Option<Arc<OwnerProcessPin>>,
    owner_observe_proof: Option<(OwnerProofIngress, Arc<dyn OwnerObserveProofHandler>)>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    hub_successor_proof: Option<Arc<dyn HubSuccessorProofHandler>>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    managed_owner_status: Option<Arc<managed_status::Mount>>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    managed_status_carrier: Option<managed_status::Carrier>,
    proof_configured: bool,
    admission: Arc<OnceLock<ListenerAdmission>>,
    handler: Arc<UpgradeHandler>,
}

impl ListenerService {
    fn owner_proof(&self) -> Option<Arc<dyn OwnerObserveProofHandler>> {
        let (lane, proof) = self.owner_observe_proof.as_ref()?;
        if *lane == OwnerProofIngress::OnionOnly {
            #[cfg(any(
                feature = "onion-files",
                feature = "onion-terminal",
                feature = "onion-operator-command"
            ))]
            if self
                .onion
                .as_ref()
                .is_some_and(|ingress| ingress.is_client())
            {
                return Some(proof.clone());
            }
            return None;
        }
        Some(proof.clone())
    }
}

impl tower_service::Service<Request<Incoming>> for ListenerService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let Some(admission) = self
            .admission
            .get()
            .filter(|scope| scope.enabled())
            .cloned()
        else {
            return Box::pin(async {
                Ok(box_response(status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "listener disabled",
                )))
            });
        };
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if let Some(selected) = managed_status::RequestKind::for_path(request.uri().path()) {
            let mount = self.managed_owner_status.clone();
            let carrier = self.managed_status_carrier.clone();
            let route = self.rollover.clone();
            let onion = self.onion.clone();
            let handler = Arc::clone(&self.handler);
            return Box::pin(async move {
                Ok(managed_status::serve(
                    request, selected, mount, carrier, route, onion, admission, handler,
                )
                .await)
            });
        }
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if self
            .managed_status_carrier
            .as_ref()
            .is_some_and(|carrier| !carrier.select_other())
        {
            return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
        }
        if request.uri().path() == HUB_SUCCESSOR_PROOF_PATH {
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            {
                let proof = self.hub_successor_proof.clone();
                let host = Arc::clone(&self.handler.host);
                let onion = self.onion.clone();
                let route = self.rollover.clone();
                return Box::pin(async move {
                    Ok(hub_successor::serve(request, proof, admission, host, onion, route).await)
                });
            }
            #[cfg(not(all(target_os = "linux", feature = "onion-rollover")))]
            return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
        }
        if matches!(
            request.uri().path(),
            harw_protocol::onion_rollover::PROBE_PATH
                | harw_protocol::onion_rollover::STATE_PATH
                | harw_protocol::onion_rollover::COMMITTED_PATH
        ) {
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            if let Some(rollover) = self.rollover.clone() {
                let handler = Arc::clone(&self.handler);
                return Box::pin(async move {
                    Ok(rollover
                        .control_request(&handler, &admission, request)
                        .await)
                });
            }
            return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
        }
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        if let Some(rollover) = self.rollover.as_ref() {
            if !rollover.mutating() {
                return Box::pin(async {
                    Ok(box_response(status(StatusCode::SERVICE_UNAVAILABLE, "")))
                });
            }
            let path = request.uri().path();
            let owner_proof = path == OWNER_PROOF_PATH
                && matches!(
                    &self.owner_observe_proof,
                    Some((OwnerProofIngress::OnionOnly, _))
                );
            if !managed_client_path(path) && !owner_proof {
                return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
            }
        }
        let scope = Arc::new(ClientStreamScope {
            admission: admission.clone(),
            onion: self.onion.clone(),
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            rollover: self.rollover.clone(),
        });
        #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
        if request.uri().path() == harw_protocol::terminal::TERMINAL_WS_PATH {
            let route = self.terminal.clone();
            let handler = Arc::clone(&self.handler);
            return Box::pin(async move {
                let Some(route) = route else {
                    return Ok(box_response(status(StatusCode::NOT_FOUND, "")));
                };
                Ok(box_response(route.upgrade(&handler, scope, request).await))
            });
        }
        #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
        if request.uri().path() == harw_protocol::operator_command::PATH {
            let route = self.operator_command.clone().zip(self.onion.clone());
            let handler = Arc::clone(&self.handler);
            return Box::pin(async move {
                let Some((route, ingress)) = route else {
                    return Ok(box_response(status(StatusCode::NOT_FOUND, "")));
                };
                Ok(box_response(
                    route.upgrade(&handler, ingress, scope, request).await,
                ))
            });
        }
        if request.uri().path() == OWNER_PROOF_PATH {
            let proof = self.owner_proof();
            let host = Arc::clone(&self.handler.host);
            return Box::pin(async move {
                let Some(proof) = proof else {
                    return Ok(box_response(status(StatusCode::NOT_FOUND, "")));
                };
                let forbidden = || box_response(status(StatusCode::FORBIDDEN, ""));
                let live = || scope.current() && !host.is_draining();
                if !live() {
                    return Ok(forbidden());
                }
                tokio::select! {
                    biased;
                    () = scope.current_retired() => Ok(forbidden()),
                    answer = proof.handle(request) => {
                        if live() { Ok(answer) } else { Ok(forbidden()) }
                    }
                }
            });
        }
        let channel = match request.uri().path() {
            "/v1/provider-link/chatgpt" => ClientChannel::Session,
            path => match ClientChannel::from_session_path(path) {
                Some(channel) => channel,
                None => {
                    return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
                }
            },
        };
        if channel != ClientChannel::Session {
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            let allowed = self
                .onion
                .as_ref()
                .is_some_and(|ingress| ingress.is_client());
            #[cfg(not(all(target_os = "linux", feature = "onion-files")))]
            let allowed = false;
            if !allowed {
                return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
            }
        }
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if (channel == ClientChannel::Assistant
            && (!self.handler.host.persistent_uia_presentation_available()
                || request.uri().query().is_some()))
            || (channel == ClientChannel::Endpoint
                && (!self.handler.host.endpoint_memberships_available()
                    || request.uri().query().is_some()))
        {
            return Box::pin(async { Ok(box_response(status(StatusCode::NOT_FOUND, ""))) });
        }
        let peer = peer_of(&request);
        let handler = Arc::clone(&self.handler);
        if request.uri().path() == "/v1/provider-link/chatgpt" {
            let link = self.provider_link.clone();
            return Box::pin(async move {
                let Some(link) = link else {
                    return Ok(box_response(provider_link_unavailable()));
                };
                let Ok(peer) = peer else {
                    return Ok(box_response(status(StatusCode::NOT_FOUND, "")));
                };
                let (parts, body) = request.into_parts();
                if !matches!(
                    parts.method,
                    http::Method::POST | http::Method::GET | http::Method::DELETE
                ) {
                    return Ok(box_response(status(StatusCode::METHOD_NOT_ALLOWED, "")));
                }
                let collect = Limited::new(body, 64 * 1024).collect();
                let body =
                    match tokio::time::timeout(std::time::Duration::from_secs(5), collect).await {
                        Ok(Ok(collected)) => collected.to_bytes(),
                        Ok(Err(_)) => {
                            return Ok(box_response(status(StatusCode::PAYLOAD_TOO_LARGE, "")));
                        }
                        Err(_) => return Ok(box_response(status(StatusCode::REQUEST_TIMEOUT, ""))),
                    };
                let connection = ConnectionId::next();
                let Ok(identity) = handler.mapper.map(&peer, connection).await else {
                    return Ok(box_response(status(StatusCode::FORBIDDEN, "")));
                };
                if !admission.enabled()
                    || identity.connection != connection
                    || identity.device.is_none()
                {
                    return Ok(box_response(status(StatusCode::FORBIDDEN, "")));
                }
                Ok(box_response(status(
                    link.handle(identity, parts.method, body).await,
                    "",
                )))
            });
        }
        let direct = self
            .direct_owner_status
            .clone()
            .filter(|_| {
                channel == ClientChannel::Session
                    && (!self.proof_configured
                        || self.owner_proof().is_some() && !self.handler.host.is_draining())
            })
            .and_then(|pin| {
                owner_process_channel_binding_of(&request).map(|witness| (pin, witness))
            });
        let onion = self.onion.clone().and_then(|ingress| {
            owner_process_channel_binding_of(&request).map(|binding| (ingress, binding))
        });
        Box::pin(async move {
            Ok(box_response(
                handler
                    .handle_with_owner_status(request, peer, direct, onion, Some(scope), channel)
                    .await,
            ))
        })
    }
}

#[cfg(all(target_os = "linux", feature = "onion-rollover"))]
fn managed_client_path(path: &str) -> bool {
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    if path == harw_protocol::terminal::TERMINAL_WS_PATH {
        return true;
    }
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    if path == harw_protocol::operator_command::PATH {
        return true;
    }
    ClientChannel::from_session_path(path).is_some()
}

/// Explicit ingress for the fixed owner route and fenced device reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerProofIngress {
    /// Streams delivered by the trusted established-stream inlet.
    EstablishedStreamOnly,
    /// Real sealed client Onion streams delivered by the embedded publisher.
    OnionOnly,
    /// Explicit loopback laboratory only. Never a non-loopback socket.
    LoopbackLabOnly,
}

/// The own-cloud session listener.
pub struct NodeListener {
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    terminal: Option<terminal::TerminalRoute>,
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    operator_command: Option<operator_command::CommandRoute>,
    provider_link: Option<Arc<dyn ProviderLink>>,
    direct_owner_status: Option<Arc<OwnerProcessPin>>,
    owner_observe_proof: Option<(OwnerProofIngress, Arc<dyn OwnerObserveProofHandler>)>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    hub_successor_proof: Option<Arc<dyn HubSuccessorProofHandler>>,
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    managed_owner_status: Option<Arc<managed_status::Mount>>,
    admission: Arc<OnceLock<ListenerAdmission>>,
    server: NodeTransportServer,
    handler: Arc<UpgradeHandler>,
}

impl NodeListener {
    /// Compose a listener from an authenticated transport server, the host
    /// and an identity mapper.
    #[must_use]
    pub fn new(
        server: NodeTransportServer,
        host: Arc<SessionHost>,
        mapper: Arc<dyn IdentityMapper>,
        limits: WsLimits,
    ) -> Self {
        Self {
            server,
            #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
            terminal: None,
            #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
            operator_command: None,
            provider_link: None,
            direct_owner_status: None,
            owner_observe_proof: None,
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            hub_successor_proof: None,
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            managed_owner_status: None,
            admission: Arc::new(OnceLock::new()),
            handler: Arc::new(UpgradeHandler::new(host, mapper, limits)),
        }
    }

    /// Expose a separately authorized local diagnostic source. Reverse
    /// Android visits do not require a local recording policy.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    #[must_use]
    pub fn with_endpoint_diagnostics(self, port: Arc<dyn ServerDiagnostics>) -> Self {
        let _ = self.handler.endpoints.server.set(port);
        self
    }

    /// Opt in locally to submission on the exact authenticated Assistant
    /// carrier. A disabled or missing ordered gate leaves both reads usable.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    #[must_use]
    pub fn with_personal_uia_submit(self, port: Arc<dyn PersonalUiaSubmitPort>) -> Self {
        let _ = self.handler.personal_uia_submit.set(port);
        self
    }

    /// Mount the operator command service for the node identity proved by this listener.
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    pub fn with_operator_commands(
        mut self,
        service: Arc<harw_terminal::operator_command::OperatorCommandService>,
    ) -> Result<Self, ListenerError> {
        if service.node() != self.server.node_id() {
            return Err(ListenerError::Host(
                "operator command config names a different node".into(),
            ));
        }
        self.operator_command = Some(operator_command::CommandRoute::new(service));
        Ok(self)
    }

    /// Mount the terminal service for the node identity proved by this listener.
    /// A generic or TCP inlet still cannot address the terminal route.
    #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
    pub fn with_terminal(
        mut self,
        broker: Arc<harw_terminal::TerminalService>,
    ) -> Result<Self, ListenerError> {
        if broker.node() != self.server.node_id() {
            return Err(ListenerError::Host(
                "terminal config names a different node".into(),
            ));
        }
        self.terminal = Some(terminal::TerminalRoute::new(broker));
        Ok(self)
    }

    /// Enable account requests on this listener with a device-specific owner policy.
    #[must_use]
    pub fn with_provider_link(mut self, link: Arc<dyn ProviderLink>) -> Self {
        self.provider_link = Some(link);
        self
    }

    /// Opt in to one exact, coarse read on an independently authenticated
    /// owner Session connection. The pin must have been configured at
    /// trusted startup for this listener's actual host. No Hub request,
    /// local socket, fallback transport, or connection impersonation.
    #[must_use]
    pub fn with_direct_owner_status(mut self, pin: Arc<OwnerProcessPin>) -> Self {
        self.direct_owner_status = Some(pin);
        self
    }

    /// Mount the fixed non-upgrading proof route. Independent owner process
    /// custody and exact Hub trust must already have been configured.
    #[must_use]
    pub fn with_owner_observe_proof(
        mut self,
        proof: Arc<dyn OwnerObserveProofHandler>,
        ingress: OwnerProofIngress,
    ) -> Self {
        self.owner_observe_proof = Some((ingress, proof));
        self
    }

    /// Opt in to the fixed Hub successor proof route after independently
    /// provisioning the Client authority and Hub/Owner trust in the handler.
    /// Only a managed publication backed by a completed Commit can serve it.
    /// Genesis enrollment requires a separate operator-verified path.
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    #[must_use]
    pub fn with_hub_successor_proof(mut self, proof: Arc<dyn HubSuccessorProofHandler>) -> Self {
        self.hub_successor_proof = Some(proof);
        self
    }

    /// Opt in to separately authenticated Status and proof visits on a
    /// committed managed Client publication. This mode disables static
    /// direct Owner Status and static proofs on this listener.
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    #[must_use]
    pub fn with_managed_owner_status(
        mut self,
        pin: Arc<OwnerProcessPin>,
        handler: Arc<dyn ManagedOwnerStatusHandler>,
    ) -> Self {
        self.managed_owner_status = Some(Arc::new(managed_status::Mount::new(pin, handler)));
        self
    }

    fn owner_lane(&self, established: bool) -> ListenerService {
        #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
        let managed_status = self.managed_owner_status.is_some();
        #[cfg(not(all(target_os = "linux", feature = "onion-rollover")))]
        let managed_status = false;
        let signed = self
            .owner_observe_proof
            .as_ref()
            .filter(|(selected, _)| {
                !managed_status && established != (*selected == OwnerProofIngress::LoopbackLabOnly)
            })
            .cloned();
        ListenerService {
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            rollover: None,
            #[cfg(all(target_os = "linux", feature = "onion-terminal"))]
            terminal: established.then(|| self.terminal.clone()).flatten(),
            #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
            operator_command: established.then(|| self.operator_command.clone()).flatten(),
            onion: None,
            provider_link: self.provider_link.clone(),
            direct_owner_status: self.direct_owner_status.clone().filter(|_| !managed_status),
            owner_observe_proof: signed,
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            hub_successor_proof: if established {
                self.hub_successor_proof.clone()
            } else {
                None
            },
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            managed_owner_status: self.managed_owner_status.clone().filter(|_| established),
            #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
            managed_status_carrier: None,
            proof_configured: self.owner_observe_proof.is_some(),
            admission: self.admission.clone(),
            handler: self.handler.clone(),
        }
    }

    /// The per-request handler.
    #[must_use]
    pub fn handler(&self) -> &Arc<UpgradeHandler> {
        &self.handler
    }

    /// A revoker whose live-connection table is this listener's, so
    /// revoking a device closes its open connections.
    #[must_use]
    pub fn revoker(&self) -> HostRevoker {
        HostRevoker::new(Arc::clone(&self.handler.host)).with_live(self.handler.live.clone())
    }

    /// Activate a logical accepted-stream listener without binding a socket.
    pub fn activate_accepted(&self) -> Result<ListenerActivation, ListenerError> {
        self.activate(None)
    }

    /// Activate the listener for an actual bound TCP address.
    pub fn activate_tcp(
        &self,
        listener: &TcpListener,
    ) -> Result<ListenerActivation, ListenerError> {
        self.activate(Some(
            listener
                .local_addr()
                .map_err(|error| ListenerError::Io(error.to_string()))?,
        ))
    }

    fn activate(&self, address: Option<SocketAddr>) -> Result<ListenerActivation, ListenerError> {
        if self.admission.get().is_some() {
            return Err(ListenerError::Host(
                "node listener has already been activated".into(),
            ));
        }
        if matches!(
            self.owner_observe_proof.as_ref(),
            Some((OwnerProofIngress::LoopbackLabOnly, _))
        ) && !address.is_some_and(|addr| addr.ip().is_loopback())
        {
            return Err(ListenerError::Io(
                "owner proof requires a loopback laboratory socket".into(),
            ));
        }
        let lease = self
            .handler
            .host
            .register_listener_scoped(GatewayListenerInfo {
                name: NODE_LISTENER.to_owned(),
                kind: ListenerKind::Node,
                address: address.map_or_else(|| "accepted-stream".into(), |addr| addr.to_string()),
                enabled: true,
            })
            .map_err(|error| ListenerError::Host(error.to_string()))?;
        self.admission
            .set(lease.admission())
            .map_err(|_| ListenerError::Host("node listener has already been activated".into()))?;
        Ok(ListenerActivation {
            lease,
            address,
            owner: self.admission.clone(),
        })
    }

    /// Serve TCP and the associated accepted-stream inlet until shutdown.
    pub async fn serve<F>(&self, listener: TcpListener, shutdown: F) -> Result<(), ListenerError>
    where
        F: Future<Output = ()>,
    {
        let activation = self.activate_tcp(&listener)?;
        self.serve_activated(Some(listener), activation, shutdown)
            .await
    }

    /// Drive the exact activated registration. Cancellation drops its lease
    /// and invalidates every request, handshake and upgraded inlet clone.
    pub async fn serve_activated<F>(
        &self,
        listener: Option<TcpListener>,
        activation: ListenerActivation,
        shutdown: F,
    ) -> Result<(), ListenerError>
    where
        F: Future<Output = ()>,
    {
        let address = listener
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()
            .map_err(|error| ListenerError::Io(error.to_string()))?;
        if !Arc::ptr_eq(&self.admission, &activation.owner) || activation.address != address {
            return Err(ListenerError::Host(
                "activation does not belong to this node listener".into(),
            ));
        }
        let admission = activation.lease.admission();
        let shutdown = async move {
            tokio::select! {
                () = shutdown => {}
                () = admission.retired() => {}
            }
            drop(activation);
        };
        let Some(listener) = listener else {
            shutdown.await;
            return Ok(());
        };
        let service = self.owner_lane(false);
        let admission = self
            .admission
            .get()
            .cloned()
            .ok_or_else(|| ListenerError::Host("missing listener activation".into()))?;
        let retirement = admission.clone();
        self.server
            .serve_upgradable_gated_until(
                listener,
                service,
                shutdown,
                move || admission.enabled(),
                move || {
                    let retirement = retirement.clone();
                    async move { retirement.retired().await }
                },
            )
            .await
            .map_err(map_upgrade_error)
    }

    /// A handle for already accepted byte streams. It remains tied to this
    /// listener's activation, including after retirement or replacement.
    #[must_use]
    pub fn intake(&self) -> StreamIntake {
        StreamIntake {
            server: self.server.clone(),
            service: self.owner_lane(true),
        }
    }
}

/// Owns the logical registration. Dropping this guard retires its exact owner.
pub struct ListenerActivation {
    lease: ListenerLease,
    address: Option<SocketAddr>,
    owner: Arc<OnceLock<ListenerAdmission>>,
}

fn map_upgrade_error(error: UpgradeError) -> ListenerError {
    match error {
        UpgradeError::NotImplemented(what) => ListenerError::NotImplemented(what),
        other => ListenerError::Io(other.to_string()),
    }
}

/// Serves already-accepted byte streams (onion) with the same node handshake,
/// identity mapping and live-connection table as [`NodeListener::serve`].
/// Revocation and the shutdown of `serve` close these connections too, and the
/// `node` listener must be registered and enabled to start a handshake.
/// Unknown or disabled listeners close the stream without processing it.
/// In-flight handshakes retain the ordinary timeout; subsequent HTTP requests
/// still pass the request-time listener check.
#[derive(Clone)]
pub struct StreamIntake {
    server: NodeTransportServer,
    service: ListenerService,
}

impl StreamIntake {
    /// Attach explicit fleet coordination to an already mounted C1 service.
    #[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
    pub fn install_fleet_processes(
        &self,
        gate: Arc<dyn harw_protocol::fleet_process::ProcessAuthorizer>,
    ) -> Result<(), ListenerError> {
        self.service
            .operator_command
            .as_ref()
            .ok_or_else(|| {
                ListenerError::Host(
                    "fleet process dispatch needs the dedicated command service".into(),
                )
            })?
            .install_fleet(gate)
            .map_err(|_| ListenerError::Host("fleet process dispatch already mounted".into()))
    }
    /// Only the embedded v3 Onion service can supply this stream. Neither
    /// direct TCP nor the generic established-stream intake carries this proof.
    #[cfg(any(
        feature = "onion-files",
        feature = "onion-terminal",
        feature = "onion-operator-command"
    ))]
    pub async fn serve_onion(
        &self,
        stream: harw_onion::AcceptedOnionStream,
        timeout: std::time::Duration,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        if !ingress.is_client()
            || ingress.publication().locator_generation()
                != harw_onion::rotation::LocatorGeneration::FIRST
        {
            return Err(ListenerError::UnknownPeer);
        }
        let mut intake = self.clone();
        intake.service.onion = Some(Arc::new(ingress));
        intake.serve(io, timeout).await
    }

    /// Serve one connection over `io` until it ends. If the listener is not
    /// enabled, drop the stream immediately and return `Ok(())`.
    ///
    /// # Errors
    /// [`ListenerError::NotImplemented`] while the transport upgrade is a
    /// stub; [`ListenerError::Io`] for other transport failures.
    pub async fn serve<I>(
        &self,
        io: I,
        handshake_timeout: std::time::Duration,
    ) -> Result<(), ListenerError>
    where
        I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let Some(admission) = self.service.admission.get().filter(|scope| scope.enabled()) else {
            return Ok(());
        };
        tokio::select! {
            biased;
            () = admission.retired() => Ok(()),
            result = self.server.serve_upgradable_io(io, self.service.clone(), handshake_timeout) => {
                result.map_err(map_upgrade_error)
            }
        }
    }
}

#[cfg(test)]
mod provider_link_tests {
    use super::*;
    use hyper::body::Body as _;

    #[test]
    fn unavailable_is_404_with_header_and_empty_body() {
        let response = provider_link_unavailable();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(PROVIDER_LINK_HEADER),
            Some(&http::HeaderValue::from_static(PROVIDER_LINK_UNAVAILABLE))
        );
        assert!(response.body().is_end_stream());
    }

    #[test]
    fn plain_not_found_has_no_provider_link_header() {
        let response = status(StatusCode::NOT_FOUND, "");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().get(PROVIDER_LINK_HEADER).is_none());
    }
}
