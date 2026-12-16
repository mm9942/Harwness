//! Separate Owner status and proof visits on a signed managed Client publication.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, Weak},
    task::{Context, Poll},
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
        hub_observer::managed_status::{
            MANAGED_OWNER_PROOF_PATH, MANAGED_OWNER_STATUS_SUBPROTOCOL,
            MANAGED_OWNER_STATUS_WS_PATH, ManagedStatusClient, ManagedStatusStamp,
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
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    time::Instant,
};

use crate::{
    ListenerError, LiveGuard, OnionIngress, UpgradeHandler, box_response,
    channel_publication_headers, rollover::ScopedPublication, status,
};

const SELECT_TIMEOUT: Duration = Duration::from_secs(3);
const PROOF_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// Trusted Owner deployment supplies only observer policy and proof custody.
/// The listener supplies the accepted publication and original device binding.
pub trait ManagedOwnerStatusHandler: Send + Sync {
    fn select_stamp<'a>(
        &'a self,
        publication: &'a ManagedStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Result<ManagedStatusStamp, ListenerError>> + Send + 'a>>;

    fn handle_proof<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a ManagedStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + 'a>>;
}

pub(super) struct Mount {
    pin: Arc<OwnerProcessPin>,
    handler: Arc<dyn ManagedOwnerStatusHandler>,
    current: Mutex<Option<Arc<ManagedStatusPublication>>>,
}

impl Mount {
    pub(super) fn new(
        pin: Arc<OwnerProcessPin>,
        handler: Arc<dyn ManagedOwnerStatusHandler>,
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
    ) -> Option<Arc<ManagedStatusPublication>> {
        let publication = ingress.publication();
        if !ingress.is_client() || !route.is_same_launch(publication) || host.is_draining() {
            return None;
        }
        route
            .with_hub_successor(|scope, active, commit| {
                let tuple = ManagedStatusClient::from_publication(scope, active, commit).ok()?;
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
                    active: active.clone(),
                    commit,
                    superseded: watch::channel(false).0,
                });
                let witness = Arc::new(ManagedStatusPublication {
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

/// A signed Client route and one exact sealed accepted publisher launch.
pub struct ManagedStatusPublication {
    state: Arc<Launch>,
    launch: Arc<dyn ManagedOwnerStatusPublication>,
    tuple: ManagedStatusClient,
}

impl ManagedStatusPublication {
    #[must_use]
    pub fn client_scope(&self) -> &RouteScope {
        &self.state.scope
    }

    #[must_use]
    pub fn active_route(&self) -> &RouteVersion {
        &self.state.active
    }

    #[must_use]
    pub fn active_client_record(&self) -> Digest {
        self.state.commit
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
    active: RouteVersion,
    commit: Digest,
    superseded: watch::Sender<bool>,
}

impl Launch {
    /// Hold ordered short guards through a single immediate poll of raw I/O.
    /// No async wait, parsing, or application work runs under the guards.
    fn with_current<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        self.route
            .with_hub_successor(|scope, version, commit| {
                if scope != &self.scope || version != &self.active || commit != self.commit {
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
            () = self.route.mutations_retired() => {},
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
pub(super) enum RequestKind {
    Status,
    Proof,
}

impl RequestKind {
    pub(super) fn for_path(path: &str) -> Option<Self> {
        match path {
            MANAGED_OWNER_STATUS_WS_PATH => Some(Self::Status),
            MANAGED_OWNER_PROOF_PATH => Some(Self::Proof),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Lane {
    Unselected,
    Other,
    Managed(Arc<Delivery>),
}

/// Irreversibly classify the original TLS stream before producing a response.
#[derive(Clone)]
pub(super) struct Carrier(watch::Sender<Lane>);

impl Carrier {
    pub(super) fn new() -> Self {
        Self(watch::channel(Lane::Unselected).0)
    }

    pub(super) fn select_other(&self) -> bool {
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

    fn select_managed(&self, delivery: Arc<Delivery>) -> bool {
        self.0.send_if_modified(|lane| {
            if matches!(lane, Lane::Unselected) {
                *lane = Lane::Managed(delivery);
                true
            } else {
                false
            }
        })
    }

    pub(super) fn write(&self, write: &mut dyn FnMut()) -> bool {
        match &*self.0.borrow() {
            Lane::Unselected | Lane::Other => {
                write();
                true
            }
            Lane::Managed(delivery) => delivery.write(write),
        }
    }

    pub(super) async fn retired(&self) {
        let mut lane = self.0.subscribe();
        let delivery = lane
            .wait_for(|lane| !matches!(lane, Lane::Unselected))
            .await
            .ok()
            .and_then(|lane| match &*lane {
                Lane::Managed(delivery) => Some(Arc::clone(delivery)),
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
    publication: Arc<ManagedStatusPublication>,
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

/// Below TLS, so denial cannot flush already staged Hyper or WebSocket bytes.
pub(super) struct FencedIo<I, F> {
    inner: I,
    fence: F,
}

impl<I, F> FencedIo<I, F> {
    pub(super) fn new(inner: I, fence: F) -> Self {
        Self { inner, fence }
    }
}

impl<I: AsyncRead + Unpin, F: Unpin> AsyncRead for FencedIo<I, F> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<I: Unpin, F: FnMut(&mut dyn FnMut()) -> bool + Unpin> FencedIo<I, F> {
    fn poll_fenced<T>(
        &mut self,
        poll: impl FnOnce(Pin<&mut I>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let mut poll = Some(poll);
        let mut result = None;
        let allowed = (self.fence)(&mut || {
            if let Some(poll) = poll.take() {
                result = Some(poll(Pin::new(&mut self.inner)));
            }
        });
        if allowed && let Some(result) = result {
            return result;
        }
        Poll::Ready(Err(io::Error::from(io::ErrorKind::ConnectionAborted)))
    }
}

impl<I: AsyncWrite + Unpin, F: FnMut(&mut dyn FnMut()) -> bool + Unpin> AsyncWrite
    for FencedIo<I, F>
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_fenced(|io| io.poll_write(cx, bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_fenced(|io| io.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_fenced(|io| io.poll_shutdown(cx))
    }
}

pub(super) async fn serve(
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
    if !carrier.select_managed(Arc::clone(&delivery)) {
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
    // witness is still live. The managed lane still refuses a second request.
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
            .is_none_or(|value| value.as_bytes() != MANAGED_OWNER_STATUS_SUBPROTOCOL.as_bytes())
    {
        return refused();
    }
    if let Err(rejection) = upgrade::validate_upgrade_for(
        &request,
        MANAGED_OWNER_STATUS_WS_PATH,
        MANAGED_OWNER_STATUS_SUBPROTOCOL,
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
    // Keep that enrollment intact. The mandatory managed binding below
    // limits Hello to OBSERVE and the socket admits only status methods.
    let Ok(mut port) = handler.host.connect(identity) else {
        return refused();
    };
    let (task, task_closed) = watch::channel(false);
    if port
        .bind_managed_owner_status(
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
        MANAGED_OWNER_STATUS_WS_PATH,
        MANAGED_OWNER_STATUS_SUBPROTOCOL,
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
    publication: Arc<ManagedStatusPublication>,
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
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn managed_status_allows_only_the_three_exact_methods() {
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
        assert!(RequestKind::for_path(MANAGED_OWNER_STATUS_WS_PATH).is_some());
        assert!(RequestKind::for_path(MANAGED_OWNER_PROOF_PATH).is_some());
        assert!(RequestKind::for_path(harw_protocol::owner_placement::OWNER_PROOF_PATH).is_none());
    }

    #[tokio::test]
    async fn retirement_denies_later_polls_of_a_partial_transport_write() -> io::Result<()> {
        let (writer, mut reader) = tokio::io::duplex(1);
        let live = Arc::new(AtomicBool::new(true));
        let current = Arc::clone(&live);
        let mut io = FencedIo::new(writer, move |poll: &mut dyn FnMut()| {
            if !current.load(Ordering::Acquire) {
                return false;
            }
            poll();
            true
        });
        // The first poll writes one byte and then waits on capacity.
        {
            let mut writing = std::pin::pin!(io.write_all(b"xy"));
            std::future::poll_fn(|cx| {
                assert!(writing.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            live.store(false, Ordering::Release);
            assert_eq!(reader.read_u8().await?, b'x');
            let error = writing
                .await
                .expect_err("the remaining byte must not flush");
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        }
        drop(io);
        assert_eq!(reader.read(&mut [0]).await?, 0);
        Ok(())
    }
}
