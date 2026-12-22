//! Separate Owner status and proof visits on the enrolled first Client route.
//!
//! This generation-one lane is off unless the operator mounted a handler for
//! it, and the first signed Commit closes it for good. It has its own paths,
//! stamp and witness and never serves a visit of the managed successor lane.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use harw_node_transport::{NodeBody, OwnerProcessChannelBinding, owner_process_channel_binding_of};
use harw_onion::OnionPublication;
use harw_protocol::{
    methods::{
        METHOD_DIRECT_OWNER_STATUS_FENCED, METHOD_RESERVE_OWNER_OBSERVATION, METHOD_SESSION_HELLO,
    },
    onion_rollover::{
        Digest, RouteScope, RouteVersion,
        hub_observer::genesis_status::{
            GENESIS_OWNER_PROOF_PATH, GENESIS_OWNER_STATUS_SUBPROTOCOL,
            GENESIS_OWNER_STATUS_WS_PATH, GenesisStatusClient, GenesisStatusStamp,
        },
    },
};
use harw_session_host::{
    ConnectionId, HostConnection, ManagedOwnerStatusPublication, OwnerProcessPin, SessionHost,
    listeners::ListenerAdmission,
};
use harw_session_ws::{
    WsLimits,
    codec::CloseReason,
    conn::{ConnectionAdmission, serve_admitted_scoped_connection_until},
    dispatch::Ports,
    upgrade,
};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use tokio::{sync::watch, time::Instant};

use super::ScopedPublication;
use crate::{
    ListenerError, LiveGuard, OnionIngress, UpgradeHandler, box_response,
    channel_publication_headers, status,
};

const SELECT_TIMEOUT: Duration = Duration::from_secs(3);
const PROOF_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// Trusted Owner deployment supplies only the signed genesis proof policy and
/// proof custody, under its own explicit opt-in. The listener supplies the
/// accepted publication and original device binding.
pub trait GenesisOwnerStatusHandler: Send + Sync {
    fn select_stamp<'a>(
        &'a self,
        publication: &'a GenesisStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Result<GenesisStatusStamp, ListenerError>> + Send + 'a>>;

    fn handle_proof<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a GenesisStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + 'a>>;
}

pub(crate) struct Mount {
    pin: Arc<OwnerProcessPin>,
    handler: Arc<dyn GenesisOwnerStatusHandler>,
    current: Mutex<Option<Arc<GenesisStatusPublication>>>,
}

impl Mount {
    pub(crate) fn new(
        pin: Arc<OwnerProcessPin>,
        handler: Arc<dyn GenesisOwnerStatusHandler>,
    ) -> Self {
        Self {
            pin,
            handler,
            current: Mutex::new(None),
        }
    }

    fn capture(
        &self,
        ingress: &OnionIngress,
        route: ScopedPublication,
        listener: ListenerAdmission,
        host: Arc<SessionHost>,
    ) -> Option<Arc<GenesisStatusPublication>> {
        let publication = ingress.publication();
        if !ingress.is_client() || !route.is_same_launch(publication) || host.is_draining() {
            return None;
        }
        route
            .with_client_genesis(|scope, genesis, record| {
                let tuple = GenesisStatusClient::from_publication(scope, genesis, record).ok()?;
                let mut slot = self.current.lock().ok()?;
                if let Some(witness) = slot.as_ref() {
                    if witness.state.physical.same_launch(publication) {
                        return (witness.tuple == tuple).then(|| Arc::clone(witness));
                    }
                    if publication.generation() <= witness.state.physical.generation() {
                        return None;
                    }
                    witness.state.superseded.send_replace(true);
                }
                let state = Arc::new(Launch {
                    route: route.clone(),
                    physical: publication.clone(),
                    listener,
                    host,
                    scope: Arc::clone(scope),
                    genesis: genesis.clone(),
                    record,
                    superseded: watch::channel(false).0,
                });
                let witness = Arc::new(GenesisStatusPublication {
                    state: Arc::clone(&state),
                    launch: state,
                    tuple,
                });
                *slot = Some(Arc::clone(&witness));
                Some(witness)
            })
            .flatten()
    }
}

/// The enrolled first Client route on one exact sealed accepted publisher
/// launch, while the durable journal has no signed Commit.
pub struct GenesisStatusPublication {
    state: Arc<Launch>,
    launch: Arc<dyn ManagedOwnerStatusPublication>,
    tuple: GenesisStatusClient,
}

impl GenesisStatusPublication {
    #[must_use]
    pub fn client_scope(&self) -> &RouteScope {
        &self.state.scope
    }

    #[must_use]
    pub fn genesis_route(&self) -> &RouteVersion {
        &self.state.genesis
    }

    /// The enrolled root anchor, not a decision digest.
    #[must_use]
    pub fn genesis_record(&self) -> Digest {
        self.state.record
    }

    /// The same allocation on the original device visit and the Hub request.
    #[must_use]
    pub fn launch(&self) -> &Arc<dyn ManagedOwnerStatusPublication> {
        &self.launch
    }

    #[must_use]
    pub fn is_current(&self) -> bool {
        self.state.with_current(|| ()).is_some()
    }
}

struct Launch {
    route: ScopedPublication,
    physical: OnionPublication,
    listener: ListenerAdmission,
    host: Arc<SessionHost>,
    scope: Arc<RouteScope>,
    genesis: RouteVersion,
    record: Digest,
    superseded: watch::Sender<bool>,
}

impl Launch {
    /// Hold ordered short guards through a single immediate poll of raw I/O.
    /// No async wait, parsing, or application work runs under the guards.
    fn with_current<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        self.route
            .with_client_genesis(|scope, version, record| {
                if scope != &self.scope || version != &self.genesis || record != self.record {
                    return None;
                }
                let superseded = self.superseded.borrow();
                if *superseded || self.host.is_draining() {
                    return None;
                }
                self.physical
                    .with_live(|| self.listener.with_live_registration(effect))
                    .flatten()
            })
            .flatten()
    }

    async fn retired(&self) {
        let mut superseded = self.superseded.subscribe();
        tokio::select! {
            biased;
            () = self.route.genesis_retired() => {},
            () = self.listener.retired() => {},
            _ = superseded.wait_for(|superseded| *superseded) => {},
        }
    }
}

impl ManagedOwnerStatusPublication for Launch {
    fn is_current(&self) -> bool {
        self.with_current(|| ()).is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestKind {
    Status,
    Proof,
}

impl RequestKind {
    pub(crate) fn for_path(path: &str) -> Option<Self> {
        match path {
            GENESIS_OWNER_STATUS_WS_PATH => Some(Self::Status),
            GENESIS_OWNER_PROOF_PATH => Some(Self::Proof),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Lane {
    Unselected,
    Other,
    Genesis(Arc<Delivery>),
}

/// Irreversibly classify the original TLS stream before producing a response.
#[derive(Clone)]
pub(crate) struct Carrier(watch::Sender<Lane>);

impl Carrier {
    pub(crate) fn new() -> Self {
        Self(watch::channel(Lane::Unselected).0)
    }

    pub(crate) fn select_other(&self) -> bool {
        self.0.send_if_modified(|lane| {
            if matches!(lane, Lane::Unselected) {
                *lane = Lane::Other;
                true
            } else {
                false
            }
        });
        matches!(&*self.0.borrow(), Lane::Other)
    }

    fn select_genesis(&self, delivery: Arc<Delivery>) -> bool {
        self.0.send_if_modified(|lane| {
            if matches!(lane, Lane::Unselected) {
                *lane = Lane::Genesis(delivery);
                true
            } else {
                false
            }
        })
    }

    pub(crate) fn write(&self, write: &mut dyn FnMut()) -> bool {
        match &*self.0.borrow() {
            Lane::Unselected | Lane::Other => {
                write();
                true
            }
            Lane::Genesis(delivery) => delivery.write(write),
        }
    }

    pub(crate) async fn retired(&self) {
        let mut lane = self.0.subscribe();
        let delivery = lane
            .wait_for(|lane| !matches!(lane, Lane::Unselected))
            .await
            .ok()
            .and_then(|lane| match &*lane {
                Lane::Genesis(delivery) => Some(Arc::clone(delivery)),
                _ => None,
            });
        if let Some(delivery) = delivery {
            tokio::select! {
                biased;
                () = delivery.publication.state.retired() => {},
                () = async {
                    if let Some(deadline) = delivery.deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        } else {
            std::future::pending::<()>().await;
        }
    }
}

struct Delivery {
    publication: Arc<GenesisStatusPublication>,
    visit: OnceLock<Visit>,
    deadline: Option<Instant>,
}

struct Visit {
    closed: watch::Receiver<bool>,
    port: Weak<HostConnection>,
}

impl Delivery {
    fn write(&self, write: &mut dyn FnMut()) -> bool {
        self.publication
            .state
            .with_current(|| {
                if self
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return false;
                }
                if let Some(visit) = self.visit.get() {
                    let closed = visit.closed.borrow();
                    if *closed
                        || !visit
                            .port
                            .upgrade()
                            .is_some_and(|port| port.identity_is_current())
                    {
                        return false;
                    }
                    write();
                } else {
                    write();
                }
                true
            })
            .unwrap_or(false)
    }
}

pub(crate) async fn serve(
    request: Request<Incoming>,
    kind: RequestKind,
    mount: Option<Arc<Mount>>,
    carrier: Option<Carrier>,
    route: Option<ScopedPublication>,
    ingress: Option<Arc<OnionIngress>>,
    listener: ListenerAdmission,
    handler: Arc<UpgradeHandler>,
) -> Response<NodeBody> {
    let (Some(mount), Some(carrier), Some(route), Some(ingress)) = (mount, carrier, route, ingress)
    else {
        return missing();
    };
    if request.uri().query().is_some()
        || request.uri().authority().is_some()
        || request.uri().scheme().is_some()
    {
        return missing();
    }
    let Some(publication) = mount.capture(&ingress, route, listener, Arc::clone(&handler.host))
    else {
        return missing();
    };
    let Some(channel) =
        owner_process_channel_binding_of(&request).filter(|channel| !channel.is_dialer())
    else {
        return refused();
    };
    if !publication.is_current() {
        return refused();
    }
    let delivery = Arc::new(Delivery {
        publication: Arc::clone(&publication),
        visit: OnceLock::new(),
        deadline: (kind == RequestKind::Proof).then(|| Instant::now() + PROOF_DELIVERY_TIMEOUT),
    });
    if !carrier.select_genesis(Arc::clone(&delivery)) {
        return refused();
    }

    let mut response = match kind {
        RequestKind::Status => {
            tokio::select! {
                biased;
                () = publication.state.retired() => refused(),
                answer = status_upgrade(request, &handler, &mount, &channel, delivery) => answer,
            }
        }
        RequestKind::Proof => tokio::select! {
            biased;
            () = publication.state.retired() => refused(),
            () = channel.retired() => refused(),
            answer = mount.handler.handle_proof(request, &publication) => {
                if publication.is_current() && channel.is_live() { answer } else { refused() }
            }
        },
    };
    if !publication.is_current() {
        response = refused();
    }
    // The Hub verifies the exporter-bound signature while this exact HTTP
    // witness is still live. The genesis lane still refuses a second request.
    let keeps_witness = response.status() == StatusCode::SWITCHING_PROTOCOLS
        || (kind == RequestKind::Proof && response.status() == StatusCode::OK);
    if !keeps_witness {
        response.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
    }
    response
}

async fn status_upgrade(
    request: Request<Incoming>,
    handler: &UpgradeHandler,
    mount: &Mount,
    channel: &OwnerProcessChannelBinding,
    delivery: Arc<Delivery>,
) -> Response<NodeBody> {
    let publication = &delivery.publication;
    if request
        .headers()
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .count()
        != 1
        || request
            .headers()
            .get(http::header::SEC_WEBSOCKET_PROTOCOL)
            .is_none_or(|value| value.as_bytes() != GENESIS_OWNER_STATUS_SUBPROTOCOL.as_bytes())
    {
        return refused();
    }
    if let Err(rejection) = upgrade::validate_upgrade_for(
        &request,
        GENESIS_OWNER_STATUS_WS_PATH,
        GENESIS_OWNER_STATUS_SUBPROTOCOL,
    ) {
        return box_response(upgrade::rejection_response(&rejection));
    }
    let scope = publication.client_scope();
    let same_peer = || {
        channel.peer().node_id.as_str() == scope.recipient_node
            && channel.verified_peer_key_fingerprint() == Some(scope.recipient_fingerprint)
    };
    if !same_peer() {
        return refused();
    }
    let connection = ConnectionId::next();
    let work = async {
        let identity = handler.mapper.map(channel.peer(), connection).await?;
        let stamp = mount.handler.select_stamp(publication).await?;
        Ok::<_, ListenerError>((identity, stamp))
    };
    let Ok(Ok((identity, stamp))) = tokio::time::timeout(SELECT_TIMEOUT, work).await else {
        return refused();
    };
    if !same_peer()
        || !publication.is_current()
        || identity.connection != connection
        || identity.authenticated_node.as_ref() != Some(&channel.peer().node_id)
        || identity.authenticated_key_fingerprint != Some(scope.recipient_fingerprint)
        || identity
            .tenant
            .as_ref()
            .is_none_or(|tenant| tenant.as_str() != scope.tenant)
        || !identity.caps.observe
        || stamp.client() != publication.tuple
    {
        return refused();
    }
    let Some(device) = identity.device.clone() else {
        return refused();
    };
    let Some(closed) = handler
        .live
        .register_managed_owner_status(connection, device)
    else {
        return refused();
    };
    let guard = LiveGuard {
        live: handler.live.clone(),
        connection,
    };
    // Live membership compares the complete identity to DeviceRecord.
    // Keep that enrollment intact. The mandatory genesis binding below
    // limits Hello to OBSERVE and the socket admits only status methods.
    let Ok(mut port) = handler.host.connect(identity) else {
        return refused();
    };
    let (task, task_closed) = watch::channel(false);
    if port
        .bind_genesis_owner_status(
            mount.pin.clone(),
            task_closed,
            closed.clone(),
            publication.state.listener.clone(),
            stamp,
            Arc::clone(publication.launch()),
        )
        .is_err()
    {
        return refused();
    }
    let port = Arc::new(port);
    HostConnection::bind_direct_owner_connection(&port);
    let visit = Visit {
        closed: closed.clone(),
        port: Arc::downgrade(&port),
    };
    if delivery.visit.set(visit).is_err() {
        return refused();
    }

    let limits = WsLimits {
        max_message_bytes: handler.limits.max_message_bytes.min(MAX_MESSAGE_BYTES),
        max_frame_bytes: handler.limits.max_frame_bytes.min(MAX_MESSAGE_BYTES),
        max_in_flight: handler.limits.max_in_flight.min(1),
        ..handler.limits
    };
    let physical = publication.state.physical.clone();
    let publication = Arc::clone(publication);
    let Ok(response) = upgrade::upgrade_server_for(
        request,
        limits.tungstenite_config(),
        GENESIS_OWNER_STATUS_WS_PATH,
        GENESIS_OWNER_STATUS_SUBPROTOCOL,
        move |socket| async move {
            let (_guard, _task) = (guard, task);
            let admission = Arc::new(StatusAdmission {
                publication,
                port: Arc::clone(&port),
                closed,
            });
            let _ = serve_admitted_scoped_connection_until(
                socket,
                Ports::session_only(port),
                limits,
                admission,
                allowed_status_method,
            )
            .await;
        },
    ) else {
        return refused();
    };
    channel_publication_headers(response, &physical)
        .map(|body| body.map_err(|never| match never {}).boxed())
}

fn allowed_status_method(method: &str) -> bool {
    matches!(
        method,
        METHOD_SESSION_HELLO | METHOD_RESERVE_OWNER_OBSERVATION | METHOD_DIRECT_OWNER_STATUS_FENCED
    )
}

struct StatusAdmission {
    publication: Arc<GenesisStatusPublication>,
    port: Arc<HostConnection>,
    closed: watch::Receiver<bool>,
}

impl ConnectionAdmission for StatusAdmission {
    fn admit_request(&self) -> Result<(), CloseReason> {
        if *self.closed.borrow() || !self.port.identity_is_current() {
            return Err(CloseReason::Revoked);
        }
        if !self.publication.is_current() {
            return Err(CloseReason::Draining);
        }
        Ok(())
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.admit_request()
    }

    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        let mut closed = self.closed.clone();
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = closed.wait_for(|closed| *closed) => CloseReason::Revoked,
                () = self.publication.state.retired() => CloseReason::Draining,
            }
        })
    }
}

fn missing() -> Response<NodeBody> {
    box_response(status(StatusCode::NOT_FOUND, ""))
}

fn refused() -> Response<NodeBody> {
    box_response(status(StatusCode::FORBIDDEN, ""))
}

#[cfg(test)]
mod tests {
    use harw_protocol::onion_rollover::hub_observer::managed_status::{
        MANAGED_OWNER_PROOF_PATH, MANAGED_OWNER_STATUS_WS_PATH,
    };

    use super::*;

    #[test]
    fn genesis_status_allows_only_the_three_exact_methods() {
        for method in [
            METHOD_SESSION_HELLO,
            METHOD_RESERVE_OWNER_OBSERVATION,
            METHOD_DIRECT_OWNER_STATUS_FENCED,
        ] {
            assert!(allowed_status_method(method));
        }
        for method in [
            "session.direct_owner_status",
            "session.attach",
            "session.list",
            "turn.submit",
            "approval.respond",
        ] {
            assert!(!allowed_status_method(method));
        }
    }

    #[test]
    fn genesis_and_managed_lanes_never_share_a_path() {
        assert!(RequestKind::for_path(GENESIS_OWNER_STATUS_WS_PATH) == Some(RequestKind::Status));
        assert!(RequestKind::for_path(GENESIS_OWNER_PROOF_PATH) == Some(RequestKind::Proof));
        for path in [
            MANAGED_OWNER_STATUS_WS_PATH,
            MANAGED_OWNER_PROOF_PATH,
            harw_protocol::owner_placement::OWNER_PROOF_PATH,
        ] {
            assert!(RequestKind::for_path(path).is_none());
        }
        for path in [GENESIS_OWNER_STATUS_WS_PATH, GENESIS_OWNER_PROOF_PATH] {
            assert!(crate::managed_status::RequestKind::for_path(path).is_none());
        }
    }

    #[test]
    fn a_stream_released_to_other_requests_stays_released() {
        let carrier = Carrier::new();
        let mut writes = 0;
        assert!(carrier.write(&mut || writes += 1));
        assert!(carrier.select_other());
        assert!(carrier.clone().select_other());
        assert!(carrier.write(&mut || writes += 1));
        assert_eq!(writes, 2);
    }
}
