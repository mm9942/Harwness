//! Connection driver (W00 §3.2–§3.4, §4).
//!
//! One task per WebSocket connection. It owns the socket and runs a single
//! `select!` loop over:
//! 1. shutdown (drain),
//! 2. inbound messages (requests → spawned dispatch tasks),
//! 3. finished dispatches (rotating fairly with input, frames and pings),
//! 4. attachment frames (fair: every attachment holds at most
//!    [`WsLimits::attachment_buffer`] frames in the shared outbound channel,
//!    so a delta flood on one session cannot starve another session or an
//!    RPC response — WS-06, WS-07),
//! 5. keep-alive ping, idle timeout and the hard connection limit of
//!    [`WsLimits::renewal`], which ends a long-lived connection as draining,
//! 6. answers to sealed file frames, only when nothing above is ready, so a
//!    control message waits behind at most the part being written.
//!
//! Sealed file frames (`cloud_files.v2`) are the only binary input. They are
//! accepted after negotiation on a connection whose method table admits them,
//! at most [`MAX_FILE_FRAMES_IN_FLIGHT`] at once, and answered in any order.
//!
//! Hello gate: until a `session.hello` succeeds, every other method gets
//! `HELLO_REQUIRED` without reaching the port, and the connection closes
//! when hello does not succeed within [`WsLimits::hello_timeout`].
//!
//! R18: the caps granted in the hello acknowledgement are kept for the
//! dispatcher's cap gate on `tool.*`/`gateway.*` ([`crate::dispatch::required_cap`]);
//! an acknowledgement that does not decode grants nothing (fail closed).

use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use std::time::Duration;

mod arbitration;
mod domain;
mod frames;
mod plan_status;
use arbitration::{Arbitration, Ready};
use futures_util::SinkExt;
use harw_protocol::cloud_files_v2::{
    CLOUD_FILES_V2_FEATURE, MAX_FILE_FRAMES_IN_FLIGHT, SealedFileFrame,
};
use harw_protocol::methods::{
    METHOD_CLOUD_FILES_FRAME, METHOD_TOOL_CALL, METHOD_TOOL_CANCEL, METHOD_TOOL_LIST,
};
use harw_protocol::session_wire::{HelloAck, error_codes};
use harw_protocol::{ClientCaps, RequestEnvelope, SessionPort, ToolPort};
use harw_types::SessionId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::codec::{CloseReason, CodecError, Inbound, decode, encode_response, error_response};
use crate::dispatch::{
    Dispatched, Ports, dispatch_ports_with_background_results, file_frame, is_hello, wake,
};
use crate::limits::{WsLimits, application_bytes};
use crate::response_guard::PrivateResponseGuard;

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// Time for one sealed part on a slow route. It stays below the idle timeout
/// of 60 seconds, because the loop reads nothing while it writes.
const SEALED_FILE_WRITE_TIMEOUT: Duration = Duration::from_secs(45);

/// How a connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionEnd {
    /// This side closed the connection for `reason`.
    Closed(CloseReason),
    /// The peer closed the connection or the stream ended.
    PeerClosed,
    /// Reading or writing the socket failed.
    Transport(String),
}

/// One frame travelling from an attachment pump to the writer. The permit is
/// the attachment's buffer slot; it is released once the frame is written.
struct Outbound {
    session: SessionId,
    epoch: u64,
    message: Result<Message, CloseReason>,
    terminal: Option<CloseReason>,
    _bytes: Option<OwnedSemaphorePermit>,
    _slot: OwnedSemaphorePermit,
}

struct Attachment {
    epoch: u64,
    pump: JoinHandle<()>,
    plan_binding: Option<harw_protocol::plan_status::PlanStatusReply>,
}

/// A finished dispatch plus the request id it answers.
struct Finished {
    request_id: String,
    dispatched: Dispatched,
    // Retain the admission through queueing and the final socket write.
    _slot: OwnedSemaphorePermit,
}

/// The answer to one sealed file frame, ready to be written.
struct AnsweredFrame {
    id: String,
    message: Result<Message, CodecError>,
}

/// Drive one upgraded WebSocket connection against `port` until it ends.
///
/// `port` is already bound to the connection's authenticated identity; this
/// function never looks at identity. `shutdown` flipping to `true` closes the
/// connection with [`CloseReason::Draining`]. Session methods only; use
/// [`serve_connection_with`] to also serve `tool.*` and `gateway.*`.
pub async fn serve_connection<S>(
    ws: WebSocketStream<S>,
    port: Arc<dyn SessionPort>,
    limits: WsLimits,
    shutdown: watch::Receiver<bool>,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_connection_with(ws, Ports::session_only(port), limits, shutdown).await
}

/// Like [`serve_connection`], serving every table `ports` offers (R18).
pub async fn serve_connection_with<S>(
    ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    mut shutdown: watch::Receiver<bool>,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_connection_until(ws, ports, limits, async move {
        let _ = shutdown.wait_for(|requested| *requested).await;
        CloseReason::Draining
    })
    .await
}

/// Mount only the tool lifecycle methods on a separately authenticated agent socket.
pub async fn serve_tool_connection<S, P>(
    ws: WebSocketStream<S>,
    port: Arc<P>,
    limits: WsLimits,
    shutdown: watch::Receiver<bool>,
    current: impl Fn() -> bool + Send + Sync + 'static,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    P: SessionPort + ToolPort + 'static,
{
    let mut ports = Ports::session_only(port.clone());
    ports.tools = Some(port);
    serve_admitted_connection_until(
        ws,
        ports,
        limits,
        Arc::new(AgentToolAdmission { shutdown, current }),
    )
    .await
}

struct AgentToolAdmission<F> {
    shutdown: watch::Receiver<bool>,
    current: F,
}

impl<F: Fn() -> bool + Send + Sync + 'static> ConnectionAdmission for AgentToolAdmission<F> {
    fn admit_request(&self) -> Result<(), CloseReason> {
        if *self.shutdown.borrow() {
            Err(CloseReason::Draining)
        } else if !(self.current)() {
            Err(CloseReason::Revoked)
        } else {
            Ok(())
        }
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.admit_request()
    }

    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        Box::pin(async move {
            let mut shutdown = self.shutdown.clone();
            let mut refresh = interval(Duration::from_millis(250));
            loop {
                if let Err(reason) = self.admit_request() {
                    return reason;
                }
                tokio::select! {
                    _ = shutdown.wait_for(|requested| *requested) => return CloseReason::Draining,
                    _ = refresh.tick() => {}
                }
            }
        })
    }

    fn method_allowed(&self, method: &str) -> bool {
        is_hello(method)
            || matches!(
                method,
                METHOD_TOOL_LIST | METHOD_TOOL_CALL | METHOD_TOOL_CANCEL
            )
    }
}

/// Drive a connection until its independently controlled scope retires.
pub async fn serve_connection_until<S>(
    ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    shutdown: impl Future<Output = CloseReason> + Send,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_scoped_connection_until(ws, ports, limits, shutdown, |_| true).await
}

/// Authority for a connection whose transport or private application scope
/// can retire independently of the underlying socket. Implementations must
/// check the exact admission, without waiting or doing network I/O.
pub trait ConnectionAdmission: Send + Sync + 'static {
    fn admit_request(&self) -> Result<(), CloseReason>;
    fn admit_reply(&self) -> Result<(), CloseReason>;
    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>>;

    /// Some admitted transports expose only one application's RPCs.
    fn method_allowed(&self, _method: &str) -> bool {
        true
    }

    /// Dedicated visits supply the channel authenticated during this upgrade.
    /// No client-supplied field may select the visit or change its bounds.
    fn isolated_domain(&self) -> Option<harw_protocol::channel::ClientChannel> {
        None
    }

    /// True only for a dedicated DoD route authenticated by the listener.
    /// Generic session ports and method allow-lists cannot establish this.
    fn authenticated_dod(&self) -> bool {
        false
    }
}

/// Drive a connection with the admitted transport's method policy.
pub async fn serve_admitted_connection_until<S>(
    ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    admission: Arc<dyn ConnectionAdmission>,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_admitted_scoped_connection_until(ws, ports, limits, admission, |_| true).await
}

/// Drive an admitted transport with an additional per-channel RPC allow-list.
pub async fn serve_admitted_scoped_connection_until<S>(
    ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    admission: Arc<dyn ConnectionAdmission>,
    method_allowed: impl Fn(&str) -> bool + Send,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let retired = admission.clone();
    drive_connection(
        ws,
        ports,
        limits,
        async move { retired.retired().await },
        method_allowed,
        Some(admission),
    )
    .await
}

/// Apply the admitted, immutable channel method table before dispatch.
pub async fn serve_scoped_connection_until<S>(
    ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    shutdown: impl Future<Output = CloseReason> + Send,
    method_allowed: impl Fn(&str) -> bool + Send,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    drive_connection(ws, ports, limits, shutdown, method_allowed, None).await
}

async fn drive_connection<S>(
    mut ws: WebSocketStream<S>,
    ports: Ports,
    limits: WsLimits,
    shutdown: impl Future<Output = CloseReason> + Send,
    method_allowed: impl Fn(&str) -> bool + Send,
    admission: Option<Arc<dyn ConnectionAdmission>>,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // A task can observe a transient denial without resolving the external
    // retirement future. Latch it for the driver and its other detached tasks.
    let (denial_tx, mut denials) = watch::channel(None);
    let _carrier_lifetime = CarrierLifetime(denial_tx.clone());
    if let Some(bind) = ports.carrier_binder() {
        let carrier = denial_tx.subscribe();
        bind(Arc::new(move |write| {
            // A read guard excludes retire_carrier's monotone write only for
            // the local decision, without carrying a guard across any await.
            let retired = carrier.borrow();
            if retired.is_some() {
                return Err(harw_protocol::PortError::Revoked);
            }
            let result = write();
            drop(retired);
            result
        }));
    }
    let mut shutdown = std::pin::pin!(async {
        tokio::select! {
            biased;
            reason = shutdown => reason,
            reason = async {
                let Ok(reason) = denials.wait_for(Option::is_some).await else {
                    return CloseReason::Draining;
                };
                reason.unwrap_or(CloseReason::Draining)
            } => reason,
        }
    });
    let in_flight = Arc::new(Semaphore::new(limits.max_in_flight.max(1)));
    let (done_tx, mut done_rx) = mpsc::channel::<Finished>(limits.response_buffer.max(1));
    let (frames, mut frame_rx) = frames::FrameQueue::new(&limits);
    let mut pending_attachments = HashSet::new();

    let mut attachments: HashMap<SessionId, Attachment> = HashMap::new();
    let mut in_flight_ids: HashSet<String> = HashSet::new();
    let mut pending_file_pull = None;
    // Room for every open frame. The driver keeps a sender, so this queue
    // never ends before the connection does.
    let (answered_tx, mut answered_rx) = mpsc::channel::<AnsweredFrame>(MAX_FILE_FRAMES_IN_FLIGHT);
    let mut open_file_frames = 0_usize;
    let mut next_epoch: u64 = 0;
    let mut hello_done = false;
    let mut hello_pending: Option<PendingHello> = None;
    let domain = admission
        .as_ref()
        .and_then(|authority| authority.isolated_domain());
    let wake_available = cfg!(feature = "private-payload-logs")
        && domain.is_none()
        && admission
            .as_ref()
            .is_some_and(|scope| scope.authenticated_dod())
        && ports.dod_carrier.is_some()
        && ports.tools.is_none()
        && ports.gateway.is_none()
        && ports.agent_tools.is_none()
        && ports.assistant_presentation.is_none();
    let mut wake_active = false;
    let mut plan_enabled = false;
    let mut pending_plan = None;
    let mut negotiated = None;
    let mut granted = ClientCaps::NONE;
    let mut cloud_files = false;
    let mut sealed_files = false;
    let mut background_results = false;

    let hello_deadline = Instant::now() + limits.hello_timeout;
    let mut last_inbound = Instant::now();
    let mut ping = interval(limits.ping_interval);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping.reset();

    // The hard connection limit counts application payload in both directions.
    let traffic = AtomicU64::new(0);
    let retire_at = limits
        .renewal
        .and_then(|renewal| Instant::now().checked_add(renewal.max_age));
    let metered = |message: Result<Message, CodecError>| {
        if let Ok(message) = &message {
            traffic.fetch_add(application_bytes(message), Ordering::Relaxed);
        }
        message
    };

    let mut arbitration = Arbitration::default();
    let end = loop {
        if limits
            .renewal
            .is_some_and(|renewal| traffic.load(Ordering::Relaxed) >= renewal.max_bytes)
        {
            break close(&mut ws, CloseReason::Draining, &denial_tx).await;
        }
        let idle_deadline = last_inbound + limits.idle_timeout;
        let ready = tokio::select! {
            biased;

            reason = shutdown.as_mut() => break close(&mut ws, reason, &denial_tx).await,

            () = sleep_until(hello_deadline), if !hello_done => {
                break close(&mut ws, CloseReason::HelloTimeout, &denial_tx).await;
            }

            () = sleep_until(idle_deadline) => {
                break close(&mut ws, CloseReason::IdleTimeout, &denial_tx).await;
            }

            () = sleep_until(retire_at.unwrap_or(idle_deadline)), if retire_at.is_some() => {
                break close(&mut ws, CloseReason::Draining, &denial_tx).await;
            }

            event = arbitration.next(&mut ws, &mut done_rx, &mut frame_rx, &mut ping) => event,

            // Last on purpose: input, replies, session frames and pings are
            // served between two parts, so none of them waits behind more
            // than the part being written.
            Some(answered) = answered_rx.recv() => {
                in_flight_ids.remove(&answered.id);
                open_file_frames = open_file_frames.saturating_sub(1);
                let Ok(message) = answered.message else {
                    break close(&mut ws, CloseReason::Internal, &denial_tx).await;
                };
                if let Err(end) = send(
                    &mut ws,
                    metered(Ok(message)),
                    limits.idle_timeout.min(SEALED_FILE_WRITE_TIMEOUT),
                    admission.as_deref(),
                    &denial_tx,
                    shutdown.as_mut(),
                )
                .await
                {
                    break end;
                }
                // The peer took the whole part. Its pongs may be waiting
                // unread, so the write must not count as silence.
                last_inbound = Instant::now();
                continue;
            }
        };
        match ready {
            Ready::Inbound(inbound) => {
                let Some(inbound) = inbound else {
                    break ConnectionEnd::PeerClosed;
                };
                let message = match inbound {
                    Ok(message) => message,
                    Err(error) => break ConnectionEnd::Transport(error.to_string()),
                };
                last_inbound = Instant::now();
                traffic.fetch_add(application_bytes(&message), Ordering::Relaxed);
                // Any other binary message falls through and is refused.
                if let Message::Binary(data) = &message
                    && sealed_files
                    && method_allowed(METHOD_CLOUD_FILES_FRAME)
                    && domain.is_none_or(|channel| {
                        channel.session_method_allowed(METHOD_CLOUD_FILES_FRAME)
                    })
                    && admission
                        .as_ref()
                        .is_none_or(|scope| scope.method_allowed(METHOD_CLOUD_FILES_FRAME))
                {
                    if let Err(reason) = admit_carrier(&denial_tx, || {
                        admission
                            .as_ref()
                            .map_or(Ok(()), |scope| scope.admit_request())
                    }) {
                        break close(&mut ws, reason, &denial_tx).await;
                    }
                    let (id, frame) = match crate::file_chunk::decode_sealed(data) {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            break close(&mut ws, error.close_reason(), &denial_tx).await;
                        }
                    };
                    // Ids are unique across JSON requests and frames. A client
                    // that miscounts its own frames is not answered as busy.
                    if open_file_frames >= MAX_FILE_FRAMES_IN_FLIGHT || in_flight_ids.contains(&id)
                    {
                        break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                    }
                    in_flight_ids.insert(id.clone());
                    open_file_frames += 1;
                    spawn_file_frame(
                        id,
                        frame,
                        Arc::clone(&ports.session),
                        admission.clone(),
                        denial_tx.clone(),
                        answered_tx.clone(),
                    );
                    continue;
                }
                match decode(message, &limits) {
                    Ok(Inbound::Request(request)) => {
                        if let Err(reason) = admit_carrier(&denial_tx, || {
                            admission
                                .as_ref()
                                .map_or(Ok(()), |scope| scope.admit_request())
                        }) {
                            break close(&mut ws, reason, &denial_tx).await;
                        }
                        // Keep echoed IDs shorter than any bearer, including
                        // on malformed, premature or wrong-channel requests.
                        let wake_visit = wake_active || wake::handles(&request);
                        if ((domain.is_some() || wake_visit) && !domain::valid_id(&request.id))
                            || (wake_visit
                                && request.id.len()
                                    >= harw_protocol::dod::WakeRequest::MIN_TOKEN_BYTES)
                        {
                            break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                        }
                        let plan_attempt = plan_status::prepare(
                            &request,
                            &attachments,
                            plan_enabled && pending_plan.is_none(),
                        );
                        if plan_attempt.is_err()
                            || !wake::allowed(&request, wake_available, wake_active)
                            || !method_allowed(&request.method)
                            || domain.is_some_and(|channel| {
                                !channel.session_method_allowed(&request.method)
                                    || (hello_done
                                        && !negotiated.as_ref().is_some_and(|ack| {
                                            channel.negotiated_domain_method(&request.method, ack)
                                        }))
                            })
                            || admission
                                .as_ref()
                                .is_some_and(|scope| !scope.method_allowed(&request.method))
                        {
                            let error = error_response(
                                request.id,
                                error_codes::METHOD_NOT_FOUND,
                                "method not admitted on this channel",
                            );
                            if let Err(end) = send(
                                &mut ws,
                                metered(encode_response(&error)),
                                WRITE_TIMEOUT,
                                admission.as_deref(),
                                &denial_tx,
                                shutdown.as_mut(),
                            )
                            .await
                            {
                                break end;
                            }
                            continue;
                        }
                        if wake_active && !in_flight_ids.is_empty() {
                            let busy = error_response(
                                request.id,
                                error_codes::BUSY,
                                "DoD wake request pending",
                            );
                            if let Err(end) = send(
                                &mut ws,
                                metered(encode_response(&busy)),
                                WRITE_TIMEOUT,
                                admission.as_deref(),
                                &denial_tx,
                                shutdown.as_mut(),
                            )
                            .await
                            {
                                break end;
                            }
                            continue;
                        }
                        let is_file_pull =
                            request.method == harw_protocol::methods::METHOD_CLOUD_FILE_CHUNK;
                        if hello_done
                            && !cloud_files
                            && (is_file_pull
                                || request.method == harw_protocol::methods::METHOD_CLOUD_FILES)
                        {
                            let denied = error_response(
                                request.id,
                                error_codes::DENIED,
                                "Cloud Files unavailable",
                            );
                            if let Err(end) = send(
                                &mut ws,
                                metered(encode_response(&denied)),
                                WRITE_TIMEOUT,
                                admission.as_deref(),
                                &denial_tx,
                                shutdown.as_mut(),
                            )
                            .await
                            {
                                break end;
                            }
                            continue;
                        }
                        if is_file_pull && pending_file_pull.is_some() {
                            let busy = error_response(
                                request.id,
                                error_codes::BUSY,
                                "another file pull is pending",
                            );
                            if let Err(end) = send(
                                &mut ws,
                                metered(encode_response(&busy)),
                                WRITE_TIMEOUT,
                                admission.as_deref(),
                                &denial_tx,
                                shutdown.as_mut(),
                            )
                            .await
                            {
                                break end;
                            }
                            continue;
                        }
                        let pull_id = is_file_pull.then(|| request.id.clone());
                        let attach_id = (request.method
                            == harw_protocol::methods::METHOD_SESSION_ATTACH)
                            .then(|| request.id.clone());
                        let outcome = admit_request(
                            request,
                            &ports,
                            granted,
                            background_results,
                            &limits,
                            &in_flight,
                            &done_tx,
                            &denial_tx,
                            &mut in_flight_ids,
                            &mut hello_pending,
                            hello_done,
                            attachments.len().saturating_add(pending_attachments.len()),
                            admission.as_ref(),
                        );
                        if outcome.is_none()
                            && let Some(id) = attach_id
                        {
                            pending_attachments.insert(id);
                        }
                        if outcome.is_none() && pull_id.is_some() {
                            pending_file_pull = pull_id;
                        }
                        if outcome.is_none()
                            && let Ok(Some(plan)) = plan_attempt
                        {
                            plan.consume(&mut attachments);
                            pending_plan = Some(plan);
                        }
                        if let Some(response) = outcome
                            && let Err(end) = send(
                                &mut ws,
                                metered(encode_response(&response)),
                                WRITE_TIMEOUT,
                                admission.as_deref(),
                                &denial_tx,
                                shutdown.as_mut(),
                            )
                            .await
                        {
                            break end;
                        }
                    }
                    // v1 servers send no requests, so any response or
                    // notification from the client is a protocol violation
                    // (WS-05: unknown response id → fail closed).
                    Ok(Inbound::Response(_) | Inbound::Notification(_)) => {
                        break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                    }
                    Ok(Inbound::Ping(_) | Inbound::Pong) => {}
                    Ok(Inbound::Close) => break ConnectionEnd::PeerClosed,
                    Err(error) => break close(&mut ws, error.close_reason(), &denial_tx).await,
                }
            }

            Ready::Reply(finished) => {
                let Some(finished) = finished else {
                    break ConnectionEnd::Transport("dispatch channel closed".into());
                };
                in_flight_ids.remove(&finished.request_id);
                pending_attachments.remove(&finished.request_id);
                if !plan_status::finish(&mut pending_plan, &mut attachments, &finished) {
                    break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                }
                if pending_file_pull.as_ref() == Some(&finished.request_id) {
                    pending_file_pull = None;
                }
                let mut failed_wake_hello = false;
                if hello_pending
                    .as_ref()
                    .is_some_and(|pending| pending.id == finished.request_id)
                    && let Some(pending) = hello_pending.take()
                    && let Dispatched::Response(response) = &finished.dispatched
                {
                    hello_done = response.error.is_none();
                    failed_wake_hello = pending.wake && !hello_done;
                    if let Some(ack) = hello_ack(response) {
                        if pending.wake || wake::requested(&ack.features) {
                            if !pending.wake || !wake::negotiated(&ack) {
                                break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                            }
                            wake_active = true;
                        }
                        if domain.is_some_and(|channel| {
                            !channel.domain_hello(ack.wire_minor, ack.granted, &ack.features)
                        }) {
                            break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                        }
                        granted = ack.granted;
                        plan_enabled = pending.plan_status
                            && domain.is_none()
                            && ports.dod_carrier.is_none()
                            && ports.agent_tools.is_none()
                            && ports.assistant_presentation.is_none()
                            && harw_protocol::plan_status::negotiated(&ack);
                        cloud_files = ack.wire_minor >= harw_protocol::cloud_files::WIRE_MINOR
                            && ack.features.iter().any(|f| {
                                f == harw_protocol::session_wire::features::CLOUD_FILES_V1
                            });
                        sealed_files = ack.wire_minor >= harw_protocol::cloud_files::WIRE_MINOR
                            && ack.features.iter().any(|f| f == CLOUD_FILES_V2_FEATURE);
                        background_results = pending.background_results
                            && ack.granted.observe
                            && ack.features.iter().any(|f| {
                                f == harw_protocol::session_wire::features::BACKGROUND_RESULTS_V1
                            });
                        if domain.is_some() {
                            negotiated = Some(ack);
                        }
                    } else if hello_done && (domain.is_some() || pending.wake) {
                        break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                    }
                }
                let result = match finished.dispatched {
                    Dispatched::FileChunk(chunk) => {
                        let Ok(message) = crate::file_chunk::encode(&finished.request_id, &chunk)
                        else {
                            break close(&mut ws, CloseReason::Internal, &denial_tx).await;
                        };
                        send(
                            &mut ws,
                            metered(Ok(message)),
                            limits.idle_timeout.min(FILE_WRITE_TIMEOUT),
                            admission.as_deref(),
                            &denial_tx,
                            shutdown.as_mut(),
                        )
                        .await
                    }
                    Dispatched::Response(response) => {
                        send(
                            &mut ws,
                            metered(encode_response(&response)),
                            WRITE_TIMEOUT,
                            admission.as_deref(),
                            &denial_tx,
                            shutdown.as_mut(),
                        )
                        .await
                    }
                    Dispatched::GuardedResponse { response, guard } => {
                        send_with_guard(
                            &mut ws,
                            metered(encode_response(&response)),
                            WRITE_TIMEOUT,
                            admission.as_deref(),
                            &denial_tx,
                            shutdown.as_mut(),
                            Some(&guard),
                        )
                        .await
                    }
                    Dispatched::Attached {
                        response,
                        session_id,
                        source,
                    } => {
                        let sent = send(
                            &mut ws,
                            metered(encode_response(&response)),
                            WRITE_TIMEOUT,
                            admission.as_deref(),
                            &denial_tx,
                            shutdown.as_mut(),
                        )
                        .await;
                        if sent.is_ok() {
                            next_epoch += 1;
                            if let Some(old) = attachments.insert(
                                session_id.clone(),
                                Attachment {
                                    epoch: next_epoch,
                                    plan_binding: None,
                                    pump: frames.spawn(
                                        session_id,
                                        next_epoch,
                                        source,
                                        background_results,
                                    ),
                                },
                            ) {
                                old.pump.abort();
                            }
                        }
                        sent
                    }
                    Dispatched::Detached {
                        response,
                        session_id,
                    } => {
                        if let Some(old) = attachments.remove(&session_id) {
                            old.pump.abort();
                        }
                        send(
                            &mut ws,
                            metered(encode_response(&response)),
                            WRITE_TIMEOUT,
                            admission.as_deref(),
                            &denial_tx,
                            shutdown.as_mut(),
                        )
                        .await
                    }
                };
                if let Err(end) = result {
                    break end;
                }
                if failed_wake_hello {
                    // A rejected registration handshake cannot retry as a read.
                    break close(&mut ws, CloseReason::ProtocolError, &denial_tx).await;
                }
            }

            Ready::Frame(frame) => {
                let Some(outbound) = frame else { continue };
                let current = attachments
                    .get(&outbound.session)
                    .map(|attachment| attachment.epoch);
                if current != Some(outbound.epoch) {
                    // Frame of a detached or replaced attachment.
                    continue;
                }
                let message = match outbound.message {
                    Ok(message) => message,
                    Err(reason) => break close(&mut ws, reason, &denial_tx).await,
                };
                if let Err(end) = send(
                    &mut ws,
                    metered(Ok(message)),
                    WRITE_TIMEOUT,
                    admission.as_deref(),
                    &denial_tx,
                    shutdown.as_mut(),
                )
                .await
                {
                    break end;
                }
                if let Some(reason) = outbound.terminal {
                    break close(&mut ws, reason, &denial_tx).await;
                }
            }

            Ready::Ping => {
                if let Err(end) = send(
                    &mut ws,
                    Ok(Message::Ping(Default::default())),
                    WRITE_TIMEOUT,
                    admission.as_deref(),
                    &denial_tx,
                    shutdown.as_mut(),
                )
                .await
                {
                    break end;
                }
            }
        }
    };

    // A peer EOF or write failure also ends new effects before attachment
    // cleanup can yield. Work already accepted by its domain owner stays there.
    let reason = match &end {
        ConnectionEnd::Closed(reason) => *reason,
        ConnectionEnd::PeerClosed => CloseReason::Normal,
        ConnectionEnd::Transport(_) => CloseReason::Draining,
    };
    retire_carrier(&denial_tx, reason);
    for (session, attachment) in attachments.drain() {
        attachment.pump.abort();
        // Best effort: the host also cleans up when the stream is dropped.
        let _ = tokio::time::timeout(limits.hello_timeout, ports.session.detach(session)).await;
    }
    end
}

struct PendingHello {
    id: String,
    background_results: bool,
    plan_status: bool,
    wake: bool,
}

/// Only a decoded acknowledgement enables optional capabilities.
fn hello_ack(response: &harw_protocol::ResponseEnvelope) -> Option<HelloAck> {
    if response.error.is_some() {
        return None;
    }
    response
        .result
        .clone()
        .and_then(|result| serde_json::from_value::<HelloAck>(result).ok())
}

/// Check one request against the hello gate, duplicate ids and the
/// in-flight bound. Returns an immediate error response, or `None` when a
/// dispatch task was spawned.
#[allow(clippy::too_many_arguments)]
fn admit_request(
    request: RequestEnvelope,
    ports: &Ports,
    granted: ClientCaps,
    background_results: bool,
    limits: &WsLimits,
    in_flight: &Arc<Semaphore>,
    done_tx: &mpsc::Sender<Finished>,
    denial_tx: &watch::Sender<Option<CloseReason>>,
    in_flight_ids: &mut HashSet<String>,
    hello_pending: &mut Option<PendingHello>,
    hello_done: bool,
    attached: usize,
    admission: Option<&Arc<dyn ConnectionAdmission>>,
) -> Option<harw_protocol::ResponseEnvelope> {
    let id = request.id.clone();
    if in_flight_ids.contains(&id) {
        return Some(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "duplicate request id while in flight",
        ));
    }
    let hello = is_hello(&request.method);
    if hello && (hello_done || hello_pending.is_some()) {
        return Some(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "session.hello already sent",
        ));
    }
    if !hello && !hello_done {
        return Some(error_response(
            id,
            error_codes::HELLO_REQUIRED,
            "session.hello required first",
        ));
    }
    if request.method == harw_protocol::methods::METHOD_SESSION_ATTACH
        && attached >= limits.max_attachments
    {
        return Some(error_response(
            id,
            error_codes::BUSY,
            "too many attached sessions",
        ));
    }
    let Ok(permit) = Arc::clone(in_flight).try_acquire_owned() else {
        return Some(error_response(
            id,
            error_codes::BUSY,
            "too many requests in flight",
        ));
    };
    in_flight_ids.insert(id.clone());
    if hello {
        use harw_protocol::session_wire::features;
        let background_results = request
            .params
            .get("features")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name.as_str() == Some(features::BACKGROUND_RESULTS_V1))
            });
        *hello_pending = Some(PendingHello {
            id: id.clone(),
            background_results,
            plan_status: plan_status::offered(&request),
            wake: wake::handles(&request),
        });
    }
    let ports = ports.clone();
    let done_tx = done_tx.clone();
    let denial_tx = denial_tx.clone();
    let admission = admission.cloned();
    let wake_request = wake::handles(&request);
    let plan_request = request.method == harw_protocol::methods::METHOD_PLAN_STATUS;
    let budget = if wake_request {
        Some(harw_protocol::dod::MAX_WAKE_MESSAGE_BYTES.min(limits.max_message_bytes))
    } else if plan_request {
        Some(plan_status::MAX_MESSAGE_BYTES.min(limits.max_message_bytes))
    } else {
        admission
            .as_ref()
            .and_then(|authority| authority.isolated_domain())
            .and_then(|channel| channel.domain_limits())
            .map(|(bytes, _)| bytes.min(limits.max_message_bytes))
    };
    let deadline = Instant::now() + domain::RPC_LIFETIME;
    tokio::spawn(async move {
        if admit_carrier(&denial_tx, || {
            admission
                .as_ref()
                .map_or(Ok(()), |scope| scope.admit_request())
        })
        .is_err()
        {
            return;
        }
        // After the operation enters its domain owner, it keeps that owner's
        // lifecycle. Transport retirement neither replays it nor fabricates an outcome.
        let execute = async {
            let dispatched = if wake_request {
                wake::execute(ports.session, request).await
            } else if plan_request {
                plan_status::execute(ports.session, request).await
            } else {
                dispatch_ports_with_background_results(&ports, granted, background_results, request)
                    .await
            };
            let delivery = done_tx.reserve_owned().await.ok()?;
            Some((dispatched, delivery))
        };
        let completed = if budget.is_some() {
            tokio::select! {
                biased;
                () = sleep_until(deadline) => {
                    // Closing leaves the outcome unknown. A control operation
                    // already committed by its owner must never be replayed.
                    retire_carrier(&denial_tx, CloseReason::IdleTimeout);
                    return;
                }
                result = execute => result,
            }
        } else {
            execute.await
        };
        let Some((dispatched, delivery)) = completed else {
            return;
        };
        if admit_carrier(&denial_tx, || {
            admission
                .as_ref()
                .map_or(Ok(()), |scope| scope.admit_reply())
        })
        .is_err()
        {
            return;
        }
        if budget.is_some_and(|bytes| !domain::fits(&dispatched, bytes)) {
            retire_carrier(&denial_tx, CloseReason::MessageTooBig);
            return;
        }
        // Detach of an unknown session still answers; the writer ignores it.
        let _ = delivery.send(Finished {
            request_id: id,
            dispatched,
            _slot: permit,
        });
    });
    None
}

/// Pass one admitted sealed frame to the port. Admission is checked again
/// before the first effect and before the answer is queued, as for a request.
/// The frame takes no permit of the JSON requests; the caller bounds the count.
fn spawn_file_frame(
    id: String,
    frame: SealedFileFrame,
    session: Arc<dyn SessionPort>,
    admission: Option<Arc<dyn ConnectionAdmission>>,
    denial_tx: watch::Sender<Option<CloseReason>>,
    answered: mpsc::Sender<AnsweredFrame>,
) {
    tokio::spawn(async move {
        if admit_carrier(&denial_tx, || {
            admission
                .as_ref()
                .map_or(Ok(()), |scope| scope.admit_request())
        })
        .is_err()
        {
            return;
        }
        // An accepted operation belongs to the host, which also bounds its
        // time. The end of the connection neither aborts nor repeats it.
        let message = file_frame(session.as_ref(), &id, frame).await;
        if admit_carrier(&denial_tx, || {
            admission
                .as_ref()
                .map_or(Ok(()), |scope| scope.admit_reply())
        })
        .is_err()
        {
            return;
        }
        let _ = answered.send(AnsweredFrame { id, message }).await;
    });
}

/// Records the first terminal decision before any yielding teardown. The
/// driver, detached operations and writer all consult the same monotone state.
struct CarrierLifetime(watch::Sender<Option<CloseReason>>);

impl Drop for CarrierLifetime {
    fn drop(&mut self) {
        // Cancellation can drop this future before the loop reaches its
        // ordinary cleanup. Detached work still needs a terminal admission.
        retire_carrier(&self.0, CloseReason::Draining);
    }
}

fn retire_carrier(
    retirement: &watch::Sender<Option<CloseReason>>,
    reason: CloseReason,
) -> CloseReason {
    retirement.send_if_modified(|current| {
        if current.is_some() {
            return false;
        }
        *current = Some(reason);
        true
    });
    (*retirement.borrow()).unwrap_or(reason)
}

fn admit_carrier(
    retirement: &watch::Sender<Option<CloseReason>>,
    check: impl FnOnce() -> Result<(), CloseReason>,
) -> Result<(), CloseReason> {
    if let Some(reason) = *retirement.borrow() {
        return Err(reason);
    }
    if let Err(reason) = check() {
        return Err(retire_carrier(retirement, reason));
    }
    match *retirement.borrow() {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

async fn send<S, F>(
    ws: &mut WebSocketStream<S>,
    message: Result<Message, crate::codec::CodecError>,
    timeout: Duration,
    admission: Option<&dyn ConnectionAdmission>,
    retirement: &watch::Sender<Option<CloseReason>>,
    shutdown: Pin<&mut F>,
) -> Result<(), ConnectionEnd>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = CloseReason> + ?Sized,
{
    send_with_guard(ws, message, timeout, admission, retirement, shutdown, None).await
}

async fn send_with_guard<S, F>(
    ws: &mut WebSocketStream<S>,
    message: Result<Message, crate::codec::CodecError>,
    timeout: Duration,
    admission: Option<&dyn ConnectionAdmission>,
    retirement: &watch::Sender<Option<CloseReason>>,
    shutdown: Pin<&mut F>,
    guard: Option<&PrivateResponseGuard>,
) -> Result<(), ConnectionEnd>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = CloseReason> + ?Sized,
{
    let message = match message {
        Ok(message) => message,
        Err(error) => {
            tracing::warn!(?error, "session ws: dropping unencodable message");
            return Ok(());
        }
    };
    let mut send_polled = false;
    let result = {
        let mut send = std::pin::pin!(ws.send(message));
        let deadline = tokio::time::Instant::now() + timeout;
        let mut deferred: Option<Pin<Box<tokio::time::Sleep>>> = None;
        let timed_out = || ConnectionEnd::Transport("session transport write timed out".into());
        let write = poll_fn(|cx| {
            if let Some(wait) = &mut deferred {
                std::task::ready!(wait.as_mut().poll(cx));
                deferred = None;
            }
            if tokio::time::Instant::now() >= deadline {
                return Poll::Ready(Err(timed_out()));
            }
            if let Err(reason) = admit_carrier(retirement, || {
                admission.map_or(Ok(()), |scope| scope.admit_reply())
            }) {
                return Poll::Ready(Err(ConnectionEnd::Closed(reason)));
            }
            let mut poll_send = || {
                if tokio::time::Instant::now() >= deadline {
                    return Poll::Ready(Err(timed_out()));
                }
                send_polled = true;
                send.as_mut().poll(cx).map(|result| {
                    result.map_err(|error| ConnectionEnd::Transport(error.to_string()))
                })
            };
            let Some(guard) = guard else {
                return poll_send();
            };
            match guard.try_poll(poll_send) {
                Ok(Some(outcome)) => outcome,
                Ok(None) => {
                    // try_lock has no waker. Resume the same pinned send,
                    // under fresh admission, within the original timeout.
                    let mut wait = Box::pin(tokio::time::sleep(Duration::from_millis(2)));
                    if wait.as_mut().poll(cx).is_ready() {
                        cx.waker().wake_by_ref();
                    } else {
                        deferred = Some(wait);
                    }
                    Poll::Pending
                }
                Err(_) => {
                    // Refuse to flush anything else, even a close frame that
                    // would flush private bytes already staged by tungstenite.
                    let reason = retire_carrier(retirement, CloseReason::Revoked);
                    Poll::Ready(Err(ConnectionEnd::Closed(reason)))
                }
            }
        });
        tokio::select! {
            biased;
            // Dropping the socket on interruption prevents a close handshake
            // from flushing private bytes still buffered by tungstenite.
            reason = shutdown => Err(ConnectionEnd::Closed(reason)),
            _ = tokio::time::sleep_until(deadline) => Err(timed_out()),
            written = write => written,
        }
    };
    // A revocation racing an unstarted ordinary write can still report
    // 4004. Once a send has been polled, closing could flush staged data.
    if !send_polled
        && guard.is_none()
        && matches!(result, Err(ConnectionEnd::Closed(CloseReason::Revoked)))
    {
        return Err(close(ws, CloseReason::Revoked, retirement).await);
    }
    result
}

async fn close<S>(
    ws: &mut WebSocketStream<S>,
    reason: CloseReason,
    retirement: &watch::Sender<Option<CloseReason>>,
) -> ConnectionEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let reason = retire_carrier(retirement, reason);
    let _ = tokio::time::timeout(WRITE_TIMEOUT, ws.close(Some(reason.to_close_frame()))).await;
    ConnectionEnd::Closed(reason)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod renewal_tests {
    use super::*;
    use crate::codec::encode_request;
    use crate::limits::RenewalLimits;
    use futures_util::StreamExt as _;
    use harw_protocol::session_wire::{
        ApprovalRespondParams, AttachAck, AttachParams, CreateParams, HelloParams, HistoryParams,
        InterruptParams, RespondResult, SessionSummary, SetEffortParams, SetModeParams,
        SetModelParams, SubmitParams, SubmitResult,
    };
    use harw_protocol::{FrameEnvelope, FrameSource, PortError, PortFuture, ProtocolVersion};
    use tokio_tungstenite::tungstenite::protocol::Role;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Acknowledges hello and refuses everything else.
    struct HelloPort;

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for HelloPort {
        fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async move {
                Ok(HelloAck {
                    wire_minor: params.wire_minor,
                    features: Vec::new(),
                    host_epoch: 1,
                    granted: ClientCaps::OBSERVE,
                })
            })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Err(PortError::NotFound) })
        }
        refused! {
            create: CreateParams => SessionSummary,
            attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
            detach: SessionId => (),
            history: HistoryParams => Vec<FrameEnvelope>,
            submit: SubmitParams => SubmitResult,
            interrupt: InterruptParams => (),
            resume: SessionId => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    /// Timers other than the hard limit stay out of the way.
    fn limited(renewal: RenewalLimits) -> WsLimits {
        let quiet = Duration::from_secs(24 * 60 * 60);
        WsLimits {
            hello_timeout: quiet,
            ping_interval: quiet,
            idle_timeout: quiet,
            renewal: Some(renewal),
            ..WsLimits::default()
        }
    }

    async fn pair() -> (
        WebSocketStream<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(16 * 1024);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
        )
    }

    fn is_draining(message: &Message) -> bool {
        matches!(message, Message::Close(Some(frame))
            if u16::from(frame.code) == CloseReason::Draining.code())
    }

    #[tokio::test(start_paused = true)]
    async fn maximum_age_closes_the_connection_as_draining() -> TestResult {
        let (mut client, server) = pair().await;
        let (_shutdown, shutdown) = watch::channel(false);
        let limits = limited(RenewalLimits::DEFAULT);
        let opened = Instant::now();
        let end = serve_connection(server, Arc::new(HelloPort), limits, shutdown).await;
        assert_eq!(end, ConnectionEnd::Closed(CloseReason::Draining));
        assert!(opened.elapsed() >= RenewalLimits::DEFAULT.max_age);
        let closed = client.next().await.ok_or("missing close")??;
        assert!(is_draining(&closed));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn traffic_in_both_directions_reaches_the_byte_limit() -> TestResult {
        let (mut client, server) = pair().await;
        let (_shutdown, shutdown) = watch::channel(false);
        let hello = encode_request(&RequestEnvelope {
            jsonrpc: "2.0".into(),
            id: "h".into(),
            method: harw_protocol::methods::METHOD_SESSION_HELLO.into(),
            params: serde_json::json!({"client_label": "t", "wire_minor": 1}),
            protocol: ProtocolVersion::default(),
        })
        .map_err(|_| "encode hello")?;
        // The request alone stays below the limit, its reply crosses it.
        let limits = limited(RenewalLimits {
            max_bytes: application_bytes(&hello) + 1,
            ..RenewalLimits::DEFAULT
        });
        client.send(hello).await?;
        let end = serve_connection(server, Arc::new(HelloPort), limits, shutdown).await;
        assert_eq!(end, ConnectionEnd::Closed(CloseReason::Draining));
        let reply = client.next().await.ok_or("missing hello reply")??;
        assert!(matches!(reply, Message::Text(_)));
        let closed = client.next().await.ok_or("missing close")??;
        assert!(is_draining(&closed));
        Ok(())
    }
}
