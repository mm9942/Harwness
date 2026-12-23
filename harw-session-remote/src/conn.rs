//! Connecting, upgrade, hello and request correlation (S06).
//!
//! One [`RemoteConnection`] is one upgraded `harw.session.v1` WebSocket that
//! carries many sessions (R1). Layout:
//!
//! - A single supervisor task owns the socket. It reads and writes
//!   concurrently (the socket is split), so a large outbound message can never
//!   deadlock against inbound traffic.
//! - Callers register a pending request (unique id) in shared state, hand the
//!   envelope to the writer, and await a oneshot. The reader resolves it when
//!   the response with that id arrives, so any number of requests can be in
//!   flight and answered in any order.
//! - A sealed file frame (`cloud_files.v2`, Files connections only) is a
//!   binary request with an id of the same counter and gets a binary answer.
//!   At most [`MAX_FILE_FRAMES_IN_FLIGHT`] are open. The writer takes one only
//!   when no JSON request waits. An open frame fails with a retryable error
//!   when the connection ends; it is never sent again here.
//! - `event.frame` notifications are routed by session id to the
//!   [`RemoteFrames`] of that attachment. A response id the client never
//!   issued, a request from the host, or an undecodable message is a protocol
//!   violation and ends the connection (fail closed).
//! - When the connection ends, hello, frame streams and later requests keep
//!   the typed [`PortError`]. Established requests still waiting for a reply
//!   report unconfirmed delivery.
//! - A node connection has a [`RenewalLimits`] policy. At its soft limit it
//!   reports that a successor is due, at its hard limit it ends with a
//!   transport error. The successor is an ordinary, freshly authenticated
//!   connection; only resume cursors are carried over, never a request,
//!   subscription or approval.
//!
//! Slow consumers (R6): each attachment has a bounded frame queue. When a
//! consumer lets it fill up, the queue ends with a [`SessionFrame::Lagged`]
//! marker and the client stops delivering to that attachment. The reader
//! never blocks on a consumer. The marker uses a host cursor and preserves
//! the last queued checkpoint when the next frame advances the durable position.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use futures_util::{SinkExt, StreamExt};
use harw_node_transport::{
    ClientOptions, LocalNode, NodeTransportClient, NodeVerifier, UpgradeError, UpgradedIo,
    empty_body,
};
#[cfg(feature = "onion-files")]
pub use harw_onion::DialedOnionStream;
use harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE;
use harw_protocol::channel::{
    CLIENT_ONION_SERVICE, ClientChannel, ONION_LOCATOR_GENERATION_HEADER,
    ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
};
use harw_protocol::cloud_files::{ChunkRequest, FileChunk};
use harw_protocol::cloud_files_v2::{
    CLOUD_FILES_V2_FEATURE, MAX_FILE_FRAMES_IN_FLIGHT, SealedFileFrame,
};
use harw_protocol::methods::{
    METHOD_CLOUD_FILES_FRAME, METHOD_DOD_WAKE, METHOD_SESSION_HELLO, NOTIF_EVENT_FRAME,
};
use harw_protocol::session_wire::{
    HelloAck, HelloParams, INITIAL_ATTACH_CONTROL_MAX_BYTES, INITIAL_ATTACH_CONTROL_MAX_FRAMES,
    SESSION_WIRE_MINOR, features,
};
use harw_protocol::{
    ClientCaps, Cursor, FrameEnvelope, FrameSource, PortError, PortFuture, ProtocolVersion,
    RequestEnvelope, ResponseEnvelope, SessionEvent, SessionFrame,
};
use harw_session_ws::codec::{
    Inbound, decode, decode_frame_notification, encode_request, peer_close_error,
    websocket_port_error,
};
use harw_session_ws::limits::{RenewalLimits, application_bytes};
use harw_session_ws::{Role, WebSocketStream, WsLimits, upgrade};
use harw_types::{NodeId, SessionId};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::RemoteError;
use crate::channel_manager::renewal::Renewal;

mod plan_status;
pub(crate) mod wake;

/// Frames queued per attachment before the consumer is declared lagging.
const FRAME_QUEUE_CAP: usize = 1024;

/// Requests buffered between callers and the writer.
const OUTBOUND_BUFFER: usize = 64;

/// Slack kept for the request envelope when checking the outbound size cap.
const ENVELOPE_SLACK: usize = 512;

/// Where a host is reached. An endpoint is a locator only; identity comes
/// from the transport (`SO_PEERCRED` on the host side for UDS, the pinned
/// node key for the node transport).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// Local AF_UNIX socket path.
    Unix(PathBuf),
    /// Own-cloud node.
    Node(NodeEndpoint),
}

/// Own-cloud node locator plus the node identity it must prove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeEndpoint {
    /// Where to dial (not identity).
    pub addr: SocketAddr,
    /// Node that must authenticate there (pinned key via the verifier).
    pub expected_node: NodeId,
}

/// Options shared by every connect path.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Presence label sent in `session.hello` (audit/display only).
    pub client_label: String,
    /// Caps to request; `None` asks for the full ceiling (can only narrow).
    pub requested_caps: Option<ClientCaps>,
    /// Optional features to request in `session.hello` (see `harw_protocol::session_wire::features`); the host answers with the subset it implements in `HelloAck::features`. Empty by default.
    pub features: Vec<String>,
    /// Client-side WebSocket limits.
    pub limits: WsLimits,
}

impl ConnectOptions {
    /// Defaults for `client_label`.
    #[must_use]
    pub fn new(client_label: impl Into<String>) -> Self {
        Self {
            client_label: client_label.into(),
            requested_caps: None,
            features: Vec::new(),
            limits: WsLimits::default(),
        }
    }

    /// Request the dedicated UIA model challenge without changing requested
    /// caps or adding general `stepup`. Check [`HelloAck::supports_uia_models_stepup`]
    /// on the same connection before presenting this operation.
    #[must_use]
    pub fn with_uia_models_stepup(mut self) -> Self {
        for feature in [features::MANAGE, features::UIA_MODELS_STEPUP_V1] {
            if !self.features.iter().any(|name| name == feature) {
                self.features.push(feature.to_owned());
            }
        }
        self
    }

    /// Advertise support when the calling application renders typed background results.
    #[must_use]
    pub fn with_background_results(mut self) -> Self {
        let feature = harw_protocol::session_wire::features::BACKGROUND_RESULTS_V1;
        if !self.features.iter().any(|name| name == feature) {
            self.features.push(feature.to_owned());
        }
        self
    }
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// What a successful response changes in the attachment map. Applied by the
/// reader in the same step that resolves the request, so no frame sent after
/// the response can arrive before the subscription exists.
enum WireReply {
    Json(Value),
    FileChunk(FileChunk),
    FileFrame(SealedFileFrame),
}

pub(crate) enum Effect {
    FilePull(u64),
    FileFrame,
    None,
    Subscribe(SessionId, Arc<Subscription>),
    Unsubscribe(SessionId),
}

struct Pending {
    method: &'static str,
    reply: oneshot::Sender<Result<WireReply, PortError>>,
    effect: Effect,
}

/// Whether the caller of a queued file frame still waits. If it left, its
/// unsent request is forgotten, which also frees its slot.
fn file_frame_wanted(pending: &mut HashMap<String, Pending>, id: &str) -> bool {
    let wanted = pending
        .get(id)
        .is_some_and(|waiting| !waiting.reply.is_closed());
    if !wanted {
        pending.remove(id);
    }
    wanted
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Pending>,
    /// Encoded file frames the writer has not taken yet. Each one also has a
    /// pending entry, so their number is bounded.
    queued_files: VecDeque<(String, harw_session_ws::Message)>,
    subs: HashMap<SessionId, Arc<Subscription>>,
    /// Newest seen frame cursor per session (h19: attach/resume path). The
    /// client presents it as `AttachParams::from` on a re-attach.
    resume_cursors: crate::reconnect::ResumeCursors,
    /// Set with the first cursor recorded or taken over. From then on
    /// `resume_cursors` is only merged into, never replaced as a whole.
    cursors_known: bool,
    /// Set once; after that no request is accepted.
    end: Option<PortError>,
}

struct Shared {
    state: Mutex<State>,
    /// A file frame was queued for the writer.
    file_ready: Notify,
    last_inbound: Mutex<tokio::time::Instant>,
    next_id: AtomicU64,
    peer_revoked: CancellationToken,
    /// Lifetime budget; `None` without a policy (local sockets).
    renewal: Option<Renewal>,
    /// The channel manager put a successor in this connection's place.
    superseded: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn new(renewal: Option<Renewal>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            file_ready: Notify::new(),
            last_inbound: Mutex::new(tokio::time::Instant::now()),
            next_id: AtomicU64::new(1),
            peer_revoked: CancellationToken::new(),
            renewal,
            superseded: CancellationToken::new(),
        }
    }

    fn record_traffic(&self, message: &harw_session_ws::Message) {
        if let Some(renewal) = &self.renewal {
            renewal.record(application_bytes(message));
        }
    }

    /// h19: record the newest frame cursor seen for `session` (monotonic;
    /// used by `RemoteConnection::resume_cursor` on a re-attach).
    fn record_resume_cursor(&self, session: &SessionId, cursor: Cursor) {
        let mut state = lock(&self.state);
        state.cursors_known = true;
        state
            .resume_cursors
            .record(session, cursor)
            .map_err(|error| tracing::warn!(%error, "resume cursor record failed"))
            .ok();
    }

    fn end_error(&self) -> PortError {
        lock(&self.state)
            .end
            .clone()
            .unwrap_or_else(|| PortError::Transport("connection closed".to_owned()))
    }

    /// Resolve the request a response answers. An id the client did not issue
    /// (or already answered) is a protocol violation.
    fn on_response(&self, response: ResponseEnvelope) -> Result<(), PortError> {
        let ResponseEnvelope {
            id, result, error, ..
        } = response;
        let (pending, replaced) = {
            let mut state = lock(&self.state);
            let Some(pending) = state.pending.remove(&id) else {
                return Err(PortError::Protocol(format!(
                    "response for unknown request id {id:?}"
                )));
            };
            let mut replaced = None;
            if error.is_none() {
                match &pending.effect {
                    Effect::Subscribe(session, sub) => {
                        replaced = state.subs.insert(session.clone(), Arc::clone(sub));
                    }
                    Effect::Unsubscribe(session) => {
                        replaced = state.subs.remove(session);
                        state.resume_cursors.remove(session);
                    }
                    Effect::FilePull(_) | Effect::FileFrame => {
                        return Err(PortError::Protocol("expected binary file chunk".into()));
                    }
                    Effect::None => {}
                }
            }
            (pending, replaced)
        };
        if let Some(old) = replaced {
            old.close(StreamEnd::Clean);
        }
        let outcome = match (error, result) {
            (Some(error), _) => Err(PortError::from_code(error.code, error.message)),
            (None, result) => Ok(WireReply::Json(result.unwrap_or(Value::Null))),
        };
        // The caller may have gone away; that is not an error here.
        let _ = pending.reply.send(outcome);
        Ok(())
    }

    fn on_file_chunk(&self, data: &[u8]) -> Result<(), PortError> {
        let (id, chunk) = harw_session_ws::file_chunk::decode(data)
            .map_err(|_| PortError::Protocol("malformed binary file chunk".into()))?;
        let mut state = lock(&self.state);
        if !matches!(state.pending.get(&id).map(|p| &p.effect),
            Some(Effect::FilePull(offset)) if *offset == chunk.offset)
        {
            return Err(PortError::Protocol("unexpected binary file chunk".into()));
        }
        if let Some(pending) = state.pending.remove(&id) {
            let _ = pending.reply.send(Ok(WireReply::FileChunk(chunk)));
        }
        Ok(())
    }

    /// Register one encoded file frame and hand it to the writer. A caller
    /// that leaves before the frame is written frees its slot and nothing is
    /// sent. After that the slot stays taken until the answer arrives, because
    /// the host still counts the frame and closes on one too many.
    fn queue_file_frame(
        &self,
        id: String,
        message: harw_session_ws::Message,
        lifetime: Option<&ChannelLiveness>,
    ) -> Result<oneshot::Receiver<Result<WireReply, PortError>>, PortError> {
        let (reply, answer) = oneshot::channel();
        {
            let mut state = lock(&self.state);
            if let Some(error) = &state.end {
                return Err(error.clone());
            }
            ChannelLiveness::require(lifetime)?;
            let State {
                pending,
                queued_files,
                ..
            } = &mut *state;
            queued_files.retain(|(id, _)| file_frame_wanted(pending, id));
            let open = pending
                .values()
                .filter(|waiting| matches!(waiting.effect, Effect::FileFrame))
                .count();
            if open >= MAX_FILE_FRAMES_IN_FLIGHT {
                return Err(PortError::Busy("too many file frames in flight".into()));
            }
            pending.insert(
                id.clone(),
                Pending {
                    method: METHOD_CLOUD_FILES_FRAME,
                    reply,
                    effect: Effect::FileFrame,
                },
            );
            queued_files.push_back((id, message));
        }
        self.file_ready.notify_one();
        Ok(answer)
    }

    /// The next queued file frame whose caller still waits.
    fn take_file_frame(&self) -> Option<harw_session_ws::Message> {
        let mut state = lock(&self.state);
        while let Some((id, message)) = state.queued_files.pop_front() {
            if file_frame_wanted(&mut state.pending, &id) {
                return Some(message);
            }
        }
        None
    }

    /// Wait for a file frame to write. A frame leaves the queue only when this
    /// returns it, so the writer may drop the wait at any time.
    async fn next_file_frame(&self) -> harw_session_ws::Message {
        loop {
            if let Some(message) = self.take_file_frame() {
                return message;
            }
            self.file_ready.notified().await;
        }
    }

    /// Resolve the file frame a sealed answer belongs to. An answer to an
    /// unknown frame or to one that was never sent is a protocol violation.
    fn on_file_frame(&self, data: &[u8]) -> Result<(), PortError> {
        let (id, frame) = harw_session_ws::file_chunk::decode_sealed(data)
            .map_err(|_| PortError::Protocol("malformed sealed file frame".into()))?;
        let mut state = lock(&self.state);
        if !matches!(
            state.pending.get(&id).map(|waiting| &waiting.effect),
            Some(Effect::FileFrame)
        ) || state.queued_files.iter().any(|(queued, _)| *queued == id)
        {
            return Err(PortError::Protocol("unexpected sealed file frame".into()));
        }
        if let Some(pending) = state.pending.remove(&id) {
            // The caller may have gone away; that is not an error here.
            let _ = pending.reply.send(Ok(WireReply::FileFrame(frame)));
        }
        Ok(())
    }

    /// Route one frame to its attachment. Frames of sessions without a
    /// subscription (detached, never attached) are dropped.
    fn on_frame(&self, envelope: FrameEnvelope) {
        let session = envelope.session_id.clone();
        let cursor = envelope.cursor;
        let sub = lock(&self.state).subs.get(&session).cloned();
        let Some(sub) = sub else {
            tracing::trace!(session = %session.as_str(), "frame for a session without attachment");
            return;
        };
        match sub.push(envelope) {
            Push::Open => {
                // Only an accepted replay or live frame advances the checkpoint.
                self.record_resume_cursor(&session, cursor);
            }
            Push::Control => {}
            Push::Closed => {
                let mut state = lock(&self.state);
                if state
                    .subs
                    .get(&session)
                    .is_some_and(|current| Arc::ptr_eq(current, &sub))
                {
                    state.subs.remove(&session);
                    // The attachment ended: do not keep its cursor around.
                    state.resume_cursors.remove(&session);
                }
            }
        }
    }

    /// Fail one request that was never sent.
    fn fail_request(&self, id: &str, error: PortError) {
        let pending = lock(&self.state).pending.remove(id);
        if let Some(pending) = pending {
            let _ = pending.reply.send(Err(error));
        }
    }

    /// The connection is over: fail everything, once.
    fn finish(&self, error: &PortError) {
        let (pending, subs) = {
            let mut state = lock(&self.state);
            if state.end.is_some() {
                return;
            }
            state.end = Some(error.clone());
            state.queued_files.clear();
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.subs),
            )
        };
        for (_, pending) in pending {
            // A terminal socket cause says nothing about whether an already
            // pending operation committed. Only a correlated RPC response
            // can report a conclusive refusal to that caller.
            let reply_error = if pending.method == METHOD_SESSION_HELLO
                || matches!(error, PortError::Transport(_))
            {
                error.clone()
            } else {
                PortError::Transport(format!(
                    "reply to {} was not received before the connection ended ({error})",
                    pending.method
                ))
            };
            let _ = pending.reply.send(Err(reply_error));
        }
        for (_, sub) in subs {
            sub.close(StreamEnd::Error(error.clone()));
        }
    }
}

// ---------------------------------------------------------------------------
// Attachment frame queue
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum StreamEnd {
    Clean,
    Error(PortError),
}

#[derive(Debug, PartialEq, Eq)]
enum Push {
    Open,
    Control,
    Closed,
}

#[derive(Default)]
struct SubState {
    plan: plan_status::Observation,
    queue: VecDeque<QueuedFrame>,
    end: Option<StreamEnd>,
    consumer_gone: bool,
    initial_ready: bool,
    queued_controls: usize,
    queued_control_bytes: usize,
    last_checkpoint: Option<Cursor>,
}

struct QueuedFrame {
    envelope: FrameEnvelope,
    control_bytes: usize,
}

/// Bounded frame queue of one attachment.
pub(crate) struct Subscription {
    state: Mutex<SubState>,
    notify: Notify,
}

impl Subscription {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SubState::default()),
            notify: Notify::new(),
        })
    }

    fn push(&self, envelope: FrameEnvelope) -> Push {
        let mut state = lock(&self.state);
        if state.consumer_gone || state.end.is_some() {
            return Push::Closed;
        }
        if matches!(
            &envelope.frame,
            SessionFrame::Resync { .. }
                | SessionFrame::HistoryReplaced { .. }
                | SessionFrame::Session(SessionEvent::SessionClosed { .. })
        ) {
            state.plan.retire();
        }
        let terminal = matches!(
            &envelope.frame,
            SessionFrame::Lagged { .. } | SessionFrame::Revoked | SessionFrame::HostDraining { .. }
        );
        let readiness =
            !state.initial_ready && matches!(&envelope.frame, SessionFrame::Presence { .. });
        let initial_control = !state.initial_ready
            && matches!(
                &envelope.frame,
                SessionFrame::ApprovalRequested(_)
                    | SessionFrame::Holder { .. }
                    | SessionFrame::Session(SessionEvent::SessionError { .. })
                    | SessionFrame::Presence { .. }
            );
        let control_bytes = if initial_control {
            serde_json::to_vec(&envelope).map_or(0, |bytes| bytes.len())
        } else {
            0
        };
        let fits = if initial_control {
            control_bytes > 0
                && state.queued_controls < INITIAL_ATTACH_CONTROL_MAX_FRAMES
                && state.queued_control_bytes.saturating_add(control_bytes)
                    <= INITIAL_ATTACH_CONTROL_MAX_BYTES
        } else {
            state.queue.len() - state.queued_controls < FRAME_QUEUE_CAP
        };

        // Terminal frames use the same extra slot as a locally generated Lagged.
        let result = if !fits && !terminal {
            let resume_from = state
                .last_checkpoint
                .filter(|last| envelope.cursor.is_durably_ahead_of(last))
                .unwrap_or(envelope.cursor);
            let marker = FrameEnvelope {
                session_id: envelope.session_id,
                cursor: resume_from,
                frame: SessionFrame::Lagged { resume_from },
            };
            state.queue.push_back(QueuedFrame {
                envelope: marker,
                control_bytes: 0,
            });
            state.end = Some(StreamEnd::Clean);
            Push::Closed
        } else {
            let approval_notice = matches!(
                &envelope.frame,
                SessionFrame::Session(SessionEvent::SessionError { message, .. })
                    if message == APPROVAL_REPLAY_INCOMPLETE_NOTICE
            );
            if initial_control {
                state.initial_ready |= readiness;
                state.queued_controls += 1;
                state.queued_control_bytes += control_bytes;
            }
            let cursor = envelope.cursor;
            state.queue.push_back(QueuedFrame {
                envelope,
                control_bytes,
            });
            if terminal {
                state.end = Some(StreamEnd::Clean);
                Push::Closed
            } else if (initial_control && !readiness) || approval_notice {
                // The roster can carry the host's head ahead of replayed state.
                Push::Control
            } else {
                if state.last_checkpoint.is_none_or(|last| cursor >= last) {
                    state.last_checkpoint = Some(cursor);
                }
                Push::Open
            }
        };
        drop(state);
        self.notify.notify_one();
        result
    }

    fn close(&self, end: StreamEnd) {
        let mut state = lock(&self.state);
        if state.end.is_none() {
            state.end = Some(end);
        }
        drop(state);
        self.notify.notify_one();
    }

    async fn next(&self) -> Result<Option<FrameEnvelope>, PortError> {
        loop {
            {
                let mut state = lock(&self.state);
                if let Some(frame) = state.queue.pop_front() {
                    if frame.control_bytes > 0 {
                        state.queued_controls -= 1;
                        state.queued_control_bytes -= frame.control_bytes;
                    }
                    return Ok(Some(frame.envelope));
                }
                match state.end.clone() {
                    Some(StreamEnd::Clean) => return Ok(None),
                    Some(StreamEnd::Error(error)) => {
                        // Report the failure once; afterwards the stream is over.
                        state.end = Some(StreamEnd::Clean);
                        return Err(error);
                    }
                    None => {}
                }
            }
            self.notify.notified().await;
        }
    }
}

/// The frames of one attachment, as a [`FrameSource`].
pub struct RemoteFrames {
    sub: Arc<Subscription>,
    lifetime: Option<ChannelLiveness>,
}

impl fmt::Debug for RemoteFrames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RemoteFrames")
    }
}

impl RemoteFrames {
    pub(crate) fn new(sub: Arc<Subscription>, connection: &RemoteConnection) -> Self {
        Self {
            sub,
            lifetime: connection.lifetime.clone(),
        }
    }
}

impl FrameSource for RemoteFrames {
    fn plan_status_head(&self) -> Option<Cursor> {
        ChannelLiveness::require(self.lifetime.as_ref()).ok()?;
        lock(&self.sub.state).ready_plan_head()
    }

    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
        Box::pin(async move {
            ChannelLiveness::require(self.lifetime.as_ref())?;
            let frame = self.sub.next().await?;
            ChannelLiveness::require(self.lifetime.as_ref())?;
            Ok(frame)
        })
    }
}

impl Drop for RemoteFrames {
    fn drop(&mut self) {
        // The reader stops delivering to an attachment nobody reads.
        lock(&self.sub.state).consumer_gone = true;
    }
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

/// Lifetime of an exact platform network and optional protected-route owner.
/// Retiring either owner interrupts pending I/O and closes this carrier.
#[derive(Clone, Debug)]
pub struct ChannelLiveness {
    network: CancellationToken,
    owner: Option<CancellationToken>,
}

impl ChannelLiveness {
    #[must_use]
    pub fn new(network: CancellationToken, owner: Option<CancellationToken>) -> Self {
        Self { network, owner }
    }

    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.network.is_cancelled()
            || self
                .owner
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    pub async fn retired(&self) {
        tokio::select! {
            () = self.network.cancelled() => {},
            () = async {
                match self.owner.as_ref() {
                    Some(owner) => owner.cancelled().await,
                    None => std::future::pending().await,
                }
            } => {},
        }
    }

    #[cfg(all(feature = "onion-vpn", unix))]
    pub(crate) fn scope_onion(&self, io: harw_onion::OnionStream) -> harw_onion::OnionStream {
        let io = harw_onion::scope_onion_stream(io, &self.network);
        match &self.owner {
            Some(owner) => harw_onion::scope_onion_stream(io, owner),
            None => io,
        }
    }

    fn require(lifetime: Option<&Self>) -> Result<(), PortError> {
        if lifetime.is_some_and(Self::is_retired) {
            return Err(PortError::Transport("channel route retired".into()));
        }
        Ok(())
    }
}

#[cfg(feature = "onion-files")]
mod domain_visit;
#[cfg(feature = "onion-files")]
pub use domain_visit::DomainVisit;
#[cfg(feature = "onion-files")]
pub(crate) type PinnedDomains = Arc<
    dyn Fn(
            ClientChannel,
            Arc<DomainVisit>,
            ConnectOptions,
            tokio::time::Instant,
            crate::ConnectCancellation,
        ) -> PortFuture<'static, Arc<RemoteConnection>>
        + Send
        + Sync,
>;

/// Why an isolated service did not open, as a fixed text without the source,
/// which may name the endpoint. The phone matches these texts exactly
/// (`mobile_list_failure`). Only a 404 of the verified server proves that it
/// does not know the service.
#[cfg(feature = "onion-files")]
pub(crate) fn isolated_service_error(failure: &crate::ConnectFailure) -> PortError {
    use crate::{ConnectFailureKind, ConnectStage};
    let detail = match (failure.stage(), failure.kind()) {
        (ConnectStage::Upgrade, ConnectFailureKind::UnsupportedRoute) => {
            "isolated service not offered by this server"
        }
        (_, ConnectFailureKind::Unavailable | ConnectFailureKind::Timeout) => {
            "isolated service unreachable"
        }
        _ => "isolated service unavailable",
    };
    PortError::Transport(detail.into())
}

/// An upgraded, hello-completed connection. Owned by [`crate::RemotePort`].
pub struct RemoteConnection {
    // Set only by the authenticated, dedicated Client Onion upgrade.
    pub(crate) isolated_domain: Option<harw_protocol::channel::ClientChannel>,
    #[cfg(feature = "onion-files")]
    pub(crate) authenticated_key: Option<[u8; 32]>,
    #[cfg(feature = "onion-files")]
    wake_inspection: Option<Box<tokio::sync::Mutex<Option<harw_protocol::dod::WakeReply>>>>,
    #[cfg(feature = "onion-files")]
    pub(crate) pinned_domains: Option<PinnedDomains>,
    #[cfg(feature = "onion-files")]
    pub(crate) domain_scope: std::sync::Mutex<std::sync::Weak<DomainVisit>>,
    shared: Arc<Shared>,
    out: mpsc::Sender<wake::Outgoing>,
    driver: AbortHandle,
    hello: HelloAck,
    #[cfg(feature = "onion-files")]
    hello_features_filtered: bool,
    // Only set by the successful NodeTransport upgrade, never from a hello
    // field, a Unix socket, or a caller-provided raw I/O stream.
    authenticated_node: Option<NodeId>,
    offered_direct_owner_status: bool,
    offered_onion_files: bool,
    max_message_bytes: usize,
    max_pending: usize,
    lifetime: Option<ChannelLiveness>,
}

impl fmt::Debug for RemoteConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("RemoteConnection");
        if !self
            .hello
            .features
            .iter()
            .any(|name| name == features::DOD_WAKE_V1)
        {
            debug.field("hello", &self.hello);
        }
        debug.finish_non_exhaustive()
    }
}

impl RemoteConnection {
    /// Retain the application's authenticated Onion dialer with this exact
    /// Session connection. The association grants no application privileges.
    /// Each result must prove the same server identity and key, host epoch,
    /// dedicated upgrade and negotiated scope before any RPC is submitted.
    #[cfg(feature = "onion-files")]
    #[must_use]
    pub fn with_pinned_domains<F, Fut>(mut self, acquire: F) -> Self
    where
        F: Fn(
                ClientChannel,
                Arc<DomainVisit>,
                ConnectOptions,
                tokio::time::Instant,
                crate::ConnectCancellation,
            ) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<Arc<Self>, crate::ConnectFailure>> + Send + 'static,
    {
        self.pinned_domains = Some(Arc::new(
            move |channel, scope, options, deadline, cancel| {
                let visit = acquire(channel, scope, options, deadline, cancel);
                Box::pin(async move {
                    visit
                        .await
                        .map_err(|failure| isolated_service_error(&failure))
                })
            },
        ));
        self
    }

    /// The host's `session.hello` acknowledgement for this connection.
    #[must_use]
    pub fn hello_ack(&self) -> &HelloAck {
        &self.hello
    }

    /// Strict channel negotiation must check the peer's original feature list.
    /// The compatibility view exposed by `hello_ack` can omit a Files claim.
    #[cfg(feature = "onion-files")]
    pub(crate) fn exact_hello_ack(&self) -> Option<&HelloAck> {
        (!self.hello_features_filtered).then_some(&self.hello)
    }

    /// The peer identity authenticated before the node transport upgraded.
    #[must_use]
    pub fn authenticated_node(&self) -> Option<&NodeId> {
        self.authenticated_node.as_ref()
    }

    /// True only after an authenticated WebSocket bearer revocation close.
    /// Request-specific domain errors do not revoke this bearer.
    #[must_use]
    pub fn peer_revoked(&self) -> bool {
        self.shared.peer_revoked.is_cancelled()
    }

    /// Wait for an authenticated WebSocket revocation close on this bearer.
    /// Domain errors, EOF and local retirement leave this signal unset.
    pub async fn wait_for_peer_revocation(&self) {
        self.shared.peer_revoked.cancelled().await;
    }

    /// Check only this exact transport, including its peer's periodic WebSocket
    /// pings. An unrelated SessionQuery channel cannot demonstrate liveness of
    /// Chat, nor should its failure force a reconnect of every attachment.
    ///
    /// # Errors
    /// Returns the original link termination or a bounded silence timeout.
    pub fn check_session_link(&self, max_silence: std::time::Duration) -> Result<(), PortError> {
        self.require_live()?;
        if lock(&self.shared.last_inbound).elapsed() > max_silence {
            return Err(PortError::Transport(
                "no recent session frames or heartbeat".into(),
            ));
        }
        Ok(())
    }

    /// Whether this carrier's exact platform route has expired.
    #[must_use]
    pub fn route_retired(&self) -> bool {
        self.lifetime
            .as_ref()
            .is_some_and(ChannelLiveness::is_retired)
    }

    /// Whether this live connection reached its soft limit and no successor
    /// took its place yet. False while a failed attempt backs off.
    #[must_use]
    pub fn renewal_due(&self) -> bool {
        self.shared.renewal.as_ref().is_some_and(Renewal::is_due)
            && !self.superseded()
            && self.require_live().is_ok()
    }

    /// Wait until a fresh connection should replace this one; pending forever
    /// without a renewal policy. The owner opens a candidate through its
    /// ordinary connect path, attaches it from the observed cursor and only
    /// then drops the old port. It never resends a request.
    pub async fn wait_for_renewal(&self) {
        match &self.shared.renewal {
            Some(renewal) => renewal.wait().await,
            None => std::future::pending().await,
        }
    }

    /// A candidate failed: postpone the next one. This connection stays in
    /// service until its hard limit.
    pub fn renewal_failed(&self) {
        if let Some(renewal) = &self.shared.renewal {
            renewal.failed();
        }
    }

    /// Whether the channel manager already hands out a successor. Calls and
    /// attachments of this connection still finish here.
    #[must_use]
    pub fn superseded(&self) -> bool {
        self.shared.superseded.is_cancelled()
    }

    /// Wait until the channel manager hands out a successor.
    pub async fn wait_for_successor(&self) {
        self.shared.superseded.cancelled().await;
    }

    pub(crate) fn supersede(&self) {
        self.shared.superseded.cancel();
    }

    /// Take over the resume cursors of `previous`, so an explicit resume on
    /// this connection continues where the old one was observed. Refused
    /// (`false`) unless both connections authenticated the same node and key
    /// and serve the same host epoch. A fresh connection takes over every
    /// cursor; one that already knows cursors only merges those of sessions
    /// attached on `previous`, and none of its own ever moves backwards.
    /// Pending requests, subscriptions and approval state stay with the old
    /// connection.
    pub fn continue_from(&self, previous: &Self) -> bool {
        if self.authenticated_node.is_none()
            || self.authenticated_node != previous.authenticated_node
            || self.hello.host_epoch != previous.hello.host_epoch
        {
            return false;
        }
        #[cfg(feature = "onion-files")]
        if self.authenticated_key != previous.authenticated_key {
            return false;
        }
        // The two connection locks are never held together.
        let (cursors, attached) = {
            let state = lock(&previous.shared.state);
            (
                state.resume_cursors.clone(),
                state.subs.keys().cloned().collect::<Vec<_>>(),
            )
        };
        let mut state = lock(&self.shared.state);
        let state = &mut *state;
        if !state.cursors_known && state.subs.is_empty() {
            state.resume_cursors = cursors;
            state.cursors_known = true;
            return true;
        }
        for session in attached {
            if state.subs.contains_key(&session) {
                continue;
            }
            if let Ok(Some(cursor)) = cursors.cursor(&session) {
                state.cursors_known = true;
                let _ = state.resume_cursors.record(&session, cursor);
            }
        }
        true
    }

    /// Retire an optional isolated stream without waiting for its peer to
    /// acknowledge a close frame. Resolve its pending calls and attachments.
    pub fn abort_transport(&self) {
        self.shared.finish(&PortError::Transport(
            "connection retired locally".to_owned(),
        ));
        self.driver.abort();
    }

    pub(crate) fn require_cloud_files(&self) -> Result<(), PortError> {
        if !self.offered_onion_files
            || self.authenticated_node.is_none()
            || self.hello.wire_minor < harw_protocol::cloud_files::WIRE_MINOR
            || !self
                .hello
                .features
                .iter()
                .any(|f| f == features::CLOUD_FILES_V1)
        {
            return Err(PortError::Denied(
                "Cloud Files requires a negotiated pinned Onion session".into(),
            ));
        }
        self.require_live()
    }

    pub(crate) async fn file_chunk(&self, pull: ChunkRequest) -> Result<FileChunk, PortError> {
        self.require_cloud_files()?;
        let params =
            serde_json::to_value(&pull).map_err(|_| PortError::Protocol("invalid pull".into()))?;
        match self
            .request(
                harw_protocol::methods::METHOD_CLOUD_FILE_CHUNK,
                params,
                Effect::FilePull(pull.offset),
            )
            .await?
        {
            WireReply::FileChunk(chunk) => Ok(chunk),
            _ => Err(PortError::Protocol("expected file chunk".into())),
        }
    }

    /// Whether this Files connection negotiated sealed file frames
    /// (`cloud_files.v2`) with its authenticated node. This states what was
    /// agreed at hello and does not check that the connection is still alive.
    #[must_use]
    pub fn cloud_files_v2(&self) -> bool {
        self.authenticated_node.is_some()
            && self
                .hello
                .features
                .iter()
                .any(|name| name == CLOUD_FILES_V2_FEATURE)
    }

    /// Send one opaque sealed file frame and await its answer. There is no
    /// timeout and no second attempt: after a lost connection the outcome is
    /// open, and only the transfer engine knows what may be repeated.
    pub(crate) async fn file_frame(
        &self,
        frame: SealedFileFrame,
    ) -> Result<SealedFileFrame, PortError> {
        if !self.cloud_files_v2() {
            return Err(PortError::Denied(
                "sealed Cloud Files not negotiated".into(),
            ));
        }
        self.require_live()?;
        let id = format!("c{}", self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let message = harw_session_ws::file_chunk::encode_sealed(&id, &frame)
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        drop(frame);
        if message.len() > self.max_message_bytes {
            return Err(PortError::Denied(format!(
                "file frame of {} bytes exceeds the {} byte message limit; nothing was sent",
                message.len(),
                self.max_message_bytes
            )));
        }
        let answer = self
            .shared
            .queue_file_frame(id, message, self.lifetime.as_ref())?;
        // A dropped sender means that the connection broke on this answer.
        let outcome = answer.await.map_err(|_| {
            PortError::Transport("connection ended before the file frame was answered".into())
        })?;
        ChannelLiveness::require(self.lifetime.as_ref())?;
        match outcome? {
            WireReply::FileFrame(frame) => Ok(frame),
            _ => Err(PortError::Protocol("expected a sealed file frame".into())),
        }
    }

    pub(crate) fn require_direct_owner_status(&self) -> Result<(), PortError> {
        if self.authenticated_node.is_none()
            || !self.offered_direct_owner_status
            || !self.hello.granted.observe
            || !self
                .hello
                .features
                .iter()
                .any(|feature| feature == features::DIRECT_OWNER_STATUS_V1)
        {
            return Err(PortError::Denied(
                "direct owner status was not negotiated on an authenticated Observe connection"
                    .to_owned(),
            ));
        }
        self.require_live()
    }

    pub(crate) fn require_live(&self) -> Result<(), PortError> {
        ChannelLiveness::require(self.lifetime.as_ref())?;
        match lock(&self.shared.state).end.as_ref() {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) fn abort_transport_with(&self, error: &PortError) {
        self.shared.finish(error);
        self.driver.abort();
    }

    /// Cursor to resume `session` from, if one was recorded (h19: the
    /// connection reader records the cursor of every frame delivered to a
    /// live attachment; only an explicit resume presents it as
    /// `AttachParams::from`, see `RemotePort::attach_with_resume`, and a
    /// cursor is never fabricated). Entries are dropped on detach or when
    /// the attachment ends.
    #[must_use]
    pub fn resume_cursor(&self, session: &SessionId) -> Option<Cursor> {
        lock(&self.shared.state)
            .resume_cursors
            .cursor(session)
            .ok()
            .flatten()
    }

    /// Largest message this client sends. A larger request is refused locally
    /// with [`PortError::Denied`] and the connection stays usable.
    #[must_use]
    pub fn max_message_bytes(&self) -> usize {
        self.max_message_bytes
    }

    /// Send one request and await its response (correlated by id).
    async fn request(
        &self,
        method: &'static str,
        params: Value,
        effect: Effect,
    ) -> Result<WireReply, PortError> {
        let mut envelope = wake::Outgoing(RequestEnvelope {
            jsonrpc: "2.0".to_owned(),
            id: String::new(),
            method: method.to_owned(),
            params,
            protocol: ProtocolVersion::default(),
        });
        self.require_live()?;
        if method == METHOD_DOD_WAKE && self.isolated_domain != Some(ClientChannel::Dod) {
            return Err(PortError::Denied(
                "DoD wake requires a private channel".into(),
            ));
        }
        if self
            .isolated_domain
            .is_some_and(|channel| !channel.negotiated_domain_method(method, &self.hello))
        {
            return Err(PortError::Denied(
                "method not negotiated on this channel".into(),
            ));
        }
        let params_len = envelope.params_len()?;
        // The slack counts as well, so the two numbers never contradict each
        // other. `Denied` tells the caller that delivery is not in doubt.
        let request_len = params_len.saturating_add(ENVELOPE_SLACK);
        if request_len > self.max_message_bytes {
            return Err(PortError::Denied(format!(
                "request of {request_len} bytes exceeds the {} byte message limit; \
                 nothing was sent",
                self.max_message_bytes
            )));
        }
        // While waiting for queue space the caller can cancel without leaving
        // a pending request that was never handed to the writer.
        let slot = if self.isolated_domain.is_some() {
            self.out.try_reserve().map_err(|error| match error {
                mpsc::error::TrySendError::Full(()) => {
                    PortError::Busy("channel writer busy".into())
                }
                mpsc::error::TrySendError::Closed(()) => self.shared.end_error(),
            })?
        } else {
            self.out
                .reserve()
                .await
                .map_err(|_| self.shared.end_error())?
        };
        let id = format!("c{}", self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let (reply, answer) = oneshot::channel();
        {
            let mut state = lock(&self.shared.state);
            if let Some(error) = &state.end {
                return Err(error.clone());
            }
            ChannelLiveness::require(self.lifetime.as_ref())?;
            if state.pending.len() >= self.max_pending {
                return Err(PortError::Busy("too many pending requests".into()));
            }
            if matches!(effect, Effect::FilePull(_))
                && state
                    .pending
                    .values()
                    .any(|p| matches!(p.effect, Effect::FilePull(_)))
            {
                return Err(PortError::Busy("another file pull is pending".into()));
            }
            state.pending.insert(
                id.clone(),
                Pending {
                    method,
                    reply,
                    effect,
                },
            );
        }
        envelope.0.id = id;
        slot.send(envelope);
        match answer.await {
            Ok(outcome) => {
                ChannelLiveness::require(self.lifetime.as_ref())?;
                outcome
            }
            Err(_) => Err(self.shared.end_error()),
        }
    }

    /// [`Self::request`] with typed params and result.
    pub(crate) async fn call<P, R>(
        &self,
        method: &'static str,
        params: &P,
        effect: Effect,
    ) -> Result<R, PortError>
    where
        P: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let params = serde_json::to_value(params)
            .map_err(|error| PortError::Protocol(format!("encode params: {error}")))?;
        let WireReply::Json(result) = self.request(method, params, effect).await? else {
            return Err(PortError::Protocol("unexpected file chunk".into()));
        };
        serde_json::from_value(result)
            .map_err(|error| PortError::Protocol(format!("undecodable {method} result: {error}")))
    }
}

/// Take over an upgraded client socket: start the supervisor and complete
/// `session.hello`.
pub(crate) async fn start<S>(
    ws: WebSocketStream<S>,
    options: &ConnectOptions,
    authenticated_node: Option<NodeId>,
    pinned_onion: bool,
) -> Result<RemoteConnection, PortError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if wake::requested(options) {
        return Err(PortError::Denied(
            "DoD wake requires a private channel".into(),
        ));
    }
    // A caller without a reconnect owner must not get a hard limit silently,
    // so only an explicitly configured policy applies here.
    start_socket(
        ws,
        options,
        authenticated_node,
        pinned_onion,
        None,
        options.limits.renewal,
    )
    .await
}

/// [`start`] for a managed route. Every node connection gets a renewal policy.
pub(crate) async fn start_with_liveness<S>(
    ws: WebSocketStream<S>,
    options: &ConnectOptions,
    authenticated_node: Option<NodeId>,
    pinned_onion: bool,
    lifetime: Option<ChannelLiveness>,
) -> Result<RemoteConnection, PortError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    start_socket(
        ws,
        options,
        authenticated_node,
        pinned_onion,
        lifetime,
        Some(node_renewal(options, pinned_onion)),
    )
    .await
}

/// The configured policy, or the default of a node connection. A connection
/// that can carry Cloud Files needs the larger limit of running downloads.
fn node_renewal(options: &ConnectOptions, pinned_onion: bool) -> RenewalLimits {
    options.limits.renewal.unwrap_or_else(|| {
        if pinned_onion
            && options
                .features
                .iter()
                .any(|name| name == features::CLOUD_FILES_V1 || name == CLOUD_FILES_V2_FEATURE)
        {
            RenewalLimits::FILE_TRANSFERS
        } else {
            RenewalLimits::DEFAULT
        }
    })
}

/// Offer sealed file frames beside v1 on a Files visit that carries nothing
/// else, and on no other connection. An older host ignores the unknown name
/// and keeps serving v1.
pub(crate) fn settle_files_offer(options: &mut ConnectOptions, channel: ClientChannel) {
    options
        .features
        .retain(|name| name != CLOUD_FILES_V2_FEATURE);
    if channel == ClientChannel::Files
        && options.requested_caps == Some(ClientCaps::NONE)
        && !options.features.is_empty()
        && options
            .features
            .iter()
            .all(|name| name == features::CLOUD_FILES_V1)
    {
        options.features.push(CLOUD_FILES_V2_FEATURE.to_owned());
    }
}

/// Shared body of [`start`] and [`start_with_liveness`]. `renewal` applies
/// only to an authenticated node, never to a local socket.
async fn start_socket<S>(
    ws: WebSocketStream<S>,
    options: &ConnectOptions,
    authenticated_node: Option<NodeId>,
    pinned_onion: bool,
    lifetime: Option<ChannelLiveness>,
    renewal: Option<RenewalLimits>,
) -> Result<RemoteConnection, PortError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ChannelLiveness::require(lifetime.as_ref())?;
    let private_wake = wake::requested(options);
    let limits = options.limits;
    let renewal = renewal.filter(|_| authenticated_node.is_some());
    let shared = Arc::new(Shared::new(renewal.map(Renewal::new)));
    let (out, mut out_rx) = mpsc::channel::<wake::Outgoing>(OUTBOUND_BUFFER);
    let (mut sink, mut stream) = ws.split();

    let offered_onion_files = pinned_onion
        && authenticated_node.is_some()
        && options
            .features
            .iter()
            .any(|f| f == features::CLOUD_FILES_V1);
    let offered_sealed_files =
        offered_onion_files && options.features.iter().any(|f| f == CLOUD_FILES_V2_FEATURE);
    let task_shared = Arc::clone(&shared);
    let task_lifetime = lifetime.clone();
    let supervisor = AbortOnDropHandle::new(tokio::spawn(async move {
        let reader = async {
            loop {
                let Some(item) = stream.next().await else {
                    break PortError::Transport("host closed the connection".to_owned());
                };
                if let Err(error) = ChannelLiveness::require(task_lifetime.as_ref()) {
                    break error;
                }
                let message = match item {
                    Ok(harw_session_ws::Message::Close(frame)) => {
                        if frame.as_ref().is_some_and(|frame| {
                            u16::from(frame.code)
                                == harw_session_ws::codec::CloseReason::Revoked.code()
                        }) {
                            task_shared.peer_revoked.cancel();
                        }
                        break peer_close_error(frame);
                    }
                    Ok(message) => message,
                    Err(error) => break websocket_port_error(error),
                };
                *lock(&task_shared.last_inbound) = tokio::time::Instant::now();
                task_shared.record_traffic(&message);
                if let harw_session_ws::Message::Binary(bytes) = &message
                    && offered_onion_files
                {
                    let handled = if harw_session_ws::file_chunk::is_sealed(bytes) {
                        task_shared.on_file_frame(bytes)
                    } else {
                        task_shared.on_file_chunk(bytes)
                    };
                    if let Err(error) = handled {
                        break error;
                    }
                    continue;
                }
                match decode(message, &limits) {
                    Ok(Inbound::Response(response)) => {
                        if let Err(error) = task_shared.on_response(response) {
                            break error;
                        }
                    }
                    Ok(Inbound::Notification(_)) if private_wake => {
                        break PortError::Protocol("unsolicited notification".into());
                    }
                    Ok(Inbound::Notification(notification)) => {
                        if notification.method == NOTIF_EVENT_FRAME {
                            match decode_frame_notification(&notification) {
                                Ok(envelope) => task_shared.on_frame(envelope),
                                Err(error) => break PortError::Protocol(error.to_string()),
                            }
                        } else {
                            tracing::debug!(
                                method = %notification.method,
                                "ignoring unknown notification"
                            );
                        }
                    }
                    Ok(Inbound::Request(_)) => {
                        break PortError::Protocol("host sent a request".to_owned());
                    }
                    Ok(Inbound::Ping(_) | Inbound::Pong) => {}
                    Ok(Inbound::Close) => break peer_close_error(None),
                    Err(error) => break PortError::Protocol(error.to_string()),
                }
            }
        };
        let writer = async {
            loop {
                // JSON first: a request waits behind at most the file part
                // that is being written.
                let message = tokio::select! {
                    biased;
                    request = out_rx.recv() => {
                        let Some(request) = request else {
                            let _ = tokio::time::timeout(limits.idle_timeout, sink.close()).await;
                            break PortError::Transport("connection closed locally".to_owned());
                        };
                        match encode_request(&request.0) {
                            // Leaving this branch drops the request before the write.
                            Ok(message) => message,
                            Err(error) => {
                                task_shared.fail_request(
                                    &request.0.id,
                                    PortError::Protocol(error.to_string()),
                                );
                                continue;
                            }
                        }
                    }
                    message = task_shared.next_file_frame() => message,
                };
                task_shared.record_traffic(&message);
                let mut send = std::pin::pin!(sink.send(message));
                let write = poll_fn(|cx| {
                    if let Err(error) = ChannelLiveness::require(task_lifetime.as_ref()) {
                        return Poll::Ready(Err(error));
                    }
                    send.as_mut()
                        .poll(cx)
                        .map(|result| result.map_err(websocket_port_error))
                });
                match tokio::time::timeout(limits.idle_timeout, write).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => break error,
                    Err(_) => {
                        break PortError::Transport("connection write timed out".into());
                    }
                }
            }
        };
        let end = tokio::select! {
            biased;
            () = async {
                match task_lifetime.as_ref() {
                    Some(lifetime) => lifetime.retired().await,
                    None => std::future::pending().await,
                }
            } => PortError::Transport("channel route retired".into()),
            () = async {
                match task_shared.renewal.as_ref() {
                    Some(renewal) => renewal.expired().await,
                    None => std::future::pending().await,
                }
            } => PortError::Transport("connection reached its renewal limit".into()),
            end = reader => end,
            end = writer => end,
        };
        let end = if private_wake { wake::redact(end) } else { end };
        task_shared.finish(&end);
    }));
    let driver = supervisor.abort_handle();
    let mut connection = RemoteConnection {
        isolated_domain: None,
        #[cfg(feature = "onion-files")]
        authenticated_key: None,
        #[cfg(feature = "onion-files")]
        wake_inspection: private_wake.then(Box::default),
        #[cfg(feature = "onion-files")]
        pinned_domains: None,
        #[cfg(feature = "onion-files")]
        domain_scope: std::sync::Mutex::default(),
        shared,
        out,
        driver,
        hello: HelloAck {
            wire_minor: 0,
            features: Vec::new(),
            host_epoch: 0,
            granted: ClientCaps::NONE,
        },
        #[cfg(feature = "onion-files")]
        hello_features_filtered: false,
        authenticated_node,
        offered_onion_files,
        offered_direct_owner_status: options
            .features
            .iter()
            .any(|feature| feature == features::DIRECT_OWNER_STATUS_V1),
        max_message_bytes: limits.max_message_bytes,
        max_pending: limits.max_in_flight.clamp(1, 256),
        lifetime,
    };
    let mut params = HelloParams {
        client_label: options.client_label.clone(),
        wire_minor: SESSION_WIRE_MINOR,
        features: options
            .features
            .iter()
            .filter(|name| match name.as_str() {
                features::CLOUD_FILES_V1 => offered_onion_files,
                CLOUD_FILES_V2_FEATURE => offered_sealed_files,
                _ => true,
            })
            .cloned()
            .collect(),
        requested_caps: options.requested_caps,
    };
    // Older setup carriers reject a second offered name before negotiation.
    // Encode just this exact pair or triple as the setup-specific minor offer.
    use harw_protocol::channel::{
        ASSISTANT_SETUP_FEATURE, ASSISTANT_SETUP_PROPOSAL_FEATURE, ASSISTANT_SETUP_PROPOSAL_MINOR,
        ASSISTANT_SETUP_STEPS_FEATURE, ASSISTANT_SETUP_STEPS_MINOR,
    };
    if matches!(options.features.as_slice(), [base, extra]
        if base == ASSISTANT_SETUP_FEATURE && extra == ASSISTANT_SETUP_PROPOSAL_FEATURE)
        && params.requested_caps == Some(ClientCaps::OBSERVE)
    {
        params.features.truncate(1);
        params.wire_minor = ASSISTANT_SETUP_PROPOSAL_MINOR;
    }
    if matches!(options.features.as_slice(), [base, proposal, steps]
        if base == ASSISTANT_SETUP_FEATURE
            && proposal == ASSISTANT_SETUP_PROPOSAL_FEATURE
            && steps == ASSISTANT_SETUP_STEPS_FEATURE)
        && params.requested_caps == Some(ClientCaps::OBSERVE)
    {
        params.features.truncate(1);
        params.wire_minor = ASSISTANT_SETUP_STEPS_MINOR;
    }
    // Endpoint hosts refuse a second name as well. Offer v2 by its own minor.
    if matches!(options.features.as_slice(), [base, extra]
        if base == harw_protocol::endpoint::FEATURE && extra == harw_protocol::endpoint::FEATURE_V2)
        && params.requested_caps == Some(ClientCaps::OBSERVE)
    {
        params.features.truncate(1);
        params.wire_minor = harw_protocol::endpoint::V2_MINOR;
    }
    // Memory hosts of v1 refuse a second name too. Offer the rest by minor.
    #[cfg(feature = "onion-files")]
    if matches!(options.features.as_slice(), [base, extra, release]
        if base == harw_protocol::channel::ASSISTANT_MEMORY_FEATURE
            && extra == harw_protocol::channel::ASSISTANT_MEMORY_SPACES_FEATURE
            && release == harw_protocol::channel::ASSISTANT_MEMORY_RELEASE_FEATURE)
        && params.requested_caps == Some(crate::assistant_conversation::SUBMIT_CAPS)
    {
        params.features.truncate(1);
        params.wire_minor = harw_protocol::channel::ASSISTANT_MEMORY_RELEASE_MINOR;
    }
    connection.hello = connection
        .call::<_, HelloAck>(METHOD_SESSION_HELLO, &params, Effect::None)
        .await
        .map_err(|error| {
            if private_wake {
                wake::redact(error)
            } else {
                error
            }
        })?;
    plan_status::verify_negotiation(&connection, &params)?;
    if !private_wake
        && connection
            .hello
            .features
            .iter()
            .any(|name| name == features::DOD_WAKE_V1)
    {
        return Err(PortError::Protocol("unsolicited DoD wake feature".into()));
    }
    // A file feature counts only where this side offered it over a pinned route.
    let files_minor = connection.hello.wire_minor >= harw_protocol::cloud_files::WIRE_MINOR;
    #[cfg(feature = "onion-files")]
    let received = connection.hello.features.len();
    connection
        .hello
        .features
        .retain(|name| match name.as_str() {
            features::CLOUD_FILES_V1 => offered_onion_files && files_minor,
            CLOUD_FILES_V2_FEATURE => offered_sealed_files && files_minor,
            _ => true,
        });
    #[cfg(feature = "onion-files")]
    {
        connection.hello_features_filtered = received != connection.hello.features.len();
    }
    // Before hello, the RAII supervisor aborts a canceled or failed attempt.
    // After hello, retain an explicit abort handle for bounded optional-stream retirement.
    drop(supervisor.detach());
    Ok(connection)
}

fn hello_error(error: PortError) -> RemoteError {
    RemoteError::Connect(format!("session.hello failed: {error}"))
}

fn upgrade_error(error: UpgradeError) -> RemoteError {
    match error {
        UpgradeError::NotImplemented(what) => RemoteError::NotImplemented(what),
        other => RemoteError::Connect(format!("upgrade: {other}")),
    }
}

/// Upgrade over any duplex byte stream (already connected and, where the
/// transport needs it, authenticated) and complete `session.hello`.
///
/// [`connect_unix`] is this over a `UnixStream`; tests use an in-memory
/// duplex.
///
/// # Errors
/// [`RemoteError::Connect`] when the HTTP upgrade is refused, the host picks
/// another subprotocol, hello fails or the whole attempt exceeds
/// `options.limits.hello_timeout`.
pub async fn connect_io<I>(io: I, options: ConnectOptions) -> Result<RemoteConnection, RemoteError>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let limits = options.limits;
    let attempt = async {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
            .await
            .map_err(|error| RemoteError::Connect(format!("http handshake: {error}")))?;
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let (request, key) = upgrade::client_request("localhost")
            .map_err(|error| RemoteError::Connect(format!("upgrade request: {error}")))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| RemoteError::Connect(format!("upgrade request: {error}")))?;
        verify(&response, &key)?;
        let upgraded = hyper::upgrade::on(response)
            .await
            .map_err(|error| RemoteError::Connect(format!("upgrade: {error}")))?;
        let ws = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Client,
            Some(limits.tungstenite_config()),
        )
        .await;
        start(ws, &options, None, false).await.map_err(hello_error)
    };
    match tokio::time::timeout(limits.hello_timeout, attempt).await {
        Ok(result) => result,
        Err(_) => Err(RemoteError::Connect(
            "timed out upgrading and completing session.hello".to_owned(),
        )),
    }
}

fn verify<B>(response: &http::Response<B>, key: &str) -> Result<(), RemoteError> {
    upgrade::verify_client_response(response, key).map_err(|rejection| {
        RemoteError::Connect(format!(
            "host did not accept the session upgrade (HTTP {}): {rejection}",
            response.status()
        ))
    })
}

/// Connect to a local host socket, upgrade and complete `session.hello`.
///
/// # Errors
/// [`RemoteError::Connect`] when the socket cannot be reached, the upgrade is
/// refused or hello fails.
pub async fn connect_unix(
    path: PathBuf,
    options: ConnectOptions,
) -> Result<RemoteConnection, RemoteError> {
    let stream = UnixStream::connect(&path)
        .await
        .map_err(|error| RemoteError::Connect(format!("connect {}: {error}", path.display())))?;
    connect_io(stream, options).await
}

/// Connect to an own-cloud node over the authenticated node transport,
/// upgrade (via `NodeTransportClient::upgrade`, S02) and complete
/// `session.hello`.
///
/// The pinned node identity is verified by the node transport before any
/// upgraded stream exists; no provider credential is sent.
///
/// # Errors
/// [`RemoteError::Connect`] for transport, identity or upgrade failures;
/// [`RemoteError::NotImplemented`] while the node transport upgrade (S02) is
/// still a stub.
pub async fn connect_node(
    endpoint: NodeEndpoint,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
) -> Result<RemoteConnection, RemoteError> {
    let attempt = async {
        let client =
            NodeTransportClient::connect(endpoint.addr, local, &endpoint.expected_node, verifier)
                .await
                .map_err(|error| RemoteError::Connect(format!("node transport: {error}")))?;
        upgrade_node(client, &options).await
    };
    bounded(options.limits.hello_timeout, attempt).await
}

/// Connect to an own-cloud node over an already established byte stream
/// (for example a Tor onion-service stream), authenticate it with the node
/// transport, upgrade and complete `session.hello`.
///
/// The stream is only a locator/transport: it proves nothing about who is on
/// the other end. Identity is the pinned node key of `expected_node`, which
/// the node transport verifies (TLS 1.3 plus the node handshake) before any
/// upgraded stream exists. The whole attempt is bounded by
/// `options.limits.hello_timeout`.
///
/// # Errors
/// [`RemoteError::Connect`] for transport, identity or upgrade failures or a
/// timeout; [`RemoteError::NotImplemented`] while the node transport upgrade
/// is still a stub.
pub async fn connect_node_over<I>(
    io: I,
    expected_node: &NodeId,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
) -> Result<RemoteConnection, RemoteError>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let attempt = async {
        let client =
            NodeTransportClient::connect_over(io, local, expected_node, verifier, transport)
                .await
                .map_err(|error| RemoteError::Connect(format!("node transport: {error}")))?;
        upgrade_node(client, &options).await
    };
    bounded(options.limits.hello_timeout, attempt).await
}

/// Authenticate a dialed v3 Onion stream against the expected source key.
#[cfg(feature = "onion-files")]
pub async fn connect_node_onion_over(
    io: DialedOnionStream,
    expected_node: &NodeId,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
) -> Result<RemoteConnection, RemoteError> {
    connect_node_onion_over_for(
        io,
        expected_node,
        local,
        verifier,
        options,
        transport,
        ClientChannel::Session,
    )
    .await
}

/// The physical Files channel accepts only file methods. It retains the
/// dedicated Arti route proof and current per-export server authorization.
#[cfg(feature = "onion-files")]
pub async fn connect_node_files_channel_over(
    io: DialedOnionStream,
    expected_node: &NodeId,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
) -> Result<RemoteConnection, RemoteError> {
    connect_node_onion_over_for(
        io,
        expected_node,
        local,
        verifier,
        options,
        transport,
        ClientChannel::Files,
    )
    .await
}

#[cfg(feature = "onion-files")]
async fn connect_node_onion_over_for(
    io: DialedOnionStream,
    expected_node: &NodeId,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
    channel: ClientChannel,
) -> Result<RemoteConnection, RemoteError> {
    let attempt = async {
        let client = NodeTransportClient::connect_over(
            io.into_io(),
            local,
            expected_node,
            verifier,
            transport,
        )
        .await
        .map_err(|error| match error {
            harw_node_transport::TransportError::Handshake(
                harw_node_transport::HandshakeError::PeerMismatch { .. }
                | harw_node_transport::HandshakeError::Verify(_),
            ) => RemoteError::SourceIdentity,
            other => RemoteError::Connect(format!("node transport: {other}")),
        })?;
        if verified_node_key(&client, expected_node).is_none() {
            return Err(RemoteError::SourceIdentity);
        }
        upgrade_authenticated_node(client, &options, true, channel).await
    };
    bounded(options.limits.hello_timeout, attempt).await
}

/// Shared authenticated Onion handshake. The caller selected the Onion locator
/// and, when provided, the exact selected listener fingerprint.
#[cfg(feature = "onion-files")]
pub(crate) async fn connect_verified_node_onion(
    io: harw_onion::OnionStream,
    expected_node: &NodeId,
    expected_fingerprint: Option<[u8; 32]>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
) -> Result<RemoteConnection, RemoteError> {
    let attempt = async {
        let client =
            NodeTransportClient::connect_over(io, local, expected_node, verifier, transport)
                .await
                .map_err(|error| match error {
                    harw_node_transport::TransportError::Handshake(
                        harw_node_transport::HandshakeError::PeerMismatch { .. }
                        | harw_node_transport::HandshakeError::Verify(_),
                    ) => RemoteError::SourceIdentity,
                    other => RemoteError::Connect(format!("node transport: {other}")),
                })?;
        let actual =
            verified_node_key(&client, expected_node).ok_or(RemoteError::SourceIdentity)?;
        if expected_fingerprint.is_some_and(|expected| actual != expected) {
            return Err(RemoteError::SourceIdentity);
        }
        upgrade_authenticated_node(client, &options, true, ClientChannel::Session).await
    };
    bounded(options.limits.hello_timeout, attempt).await
}

/// Read the exact sealed verification result while the authenticated HTTP
/// channel is live. A successful upgrade intentionally expires that witness.
pub(crate) fn verified_node_key(
    client: &NodeTransportClient,
    expected: &NodeId,
) -> Option<[u8; 32]> {
    let binding = client.owner_process_channel_binding()?;
    if !binding.is_live() || !binding.is_dialer() || &binding.peer().node_id != expected {
        return None;
    }
    binding
        .verified_peer_key_fingerprint()
        .filter(|key| *key != [0; 32])
}

/// Shared tail of the node connects: upgrade request, response check,
/// websocket framing and `session.hello`.
pub(crate) async fn upgrade_node(
    client: NodeTransportClient,
    options: &ConnectOptions,
) -> Result<RemoteConnection, RemoteError> {
    upgrade_authenticated_node(client, options, false, ClientChannel::Session).await
}

async fn upgrade_authenticated_node(
    client: NodeTransportClient,
    options: &ConnectOptions,
    pinned_onion: bool,
    channel: ClientChannel,
) -> Result<RemoteConnection, RemoteError> {
    #[cfg(feature = "onion-files")]
    let authenticated_key = verified_node_key(&client, &client.peer().node_id);
    let mut options = options.clone();
    settle_files_offer(&mut options, channel);
    options.limits.renewal = Some(node_renewal(&options, pinned_onion));
    let (ws, node) = open_node_socket_for(
        client,
        &options,
        channel,
        harw_onion::rotation::LocatorGeneration::FIRST,
    )
    .await
    .map_err(|error| match error {
        NodeUpgradeError::Wire(error) => error,
        NodeUpgradeError::Transport(error) => upgrade_error(error),
    })?;
    let connection = start(ws, &options, Some(node), pinned_onion)
        .await
        .map_err(hello_error)?;
    #[cfg(feature = "onion-files")]
    let connection = RemoteConnection {
        authenticated_key,
        ..connection
    };
    Ok(connection)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum NodeUpgradeError {
    #[error(transparent)]
    Wire(RemoteError),
    #[error(transparent)]
    Transport(UpgradeError),
}

pub(crate) async fn open_node_socket_for(
    client: NodeTransportClient,
    options: &ConnectOptions,
    channel: ClientChannel,
    expected_locator_generation: harw_onion::rotation::LocatorGeneration,
) -> Result<(WebSocketStream<UpgradedIo>, NodeId), NodeUpgradeError> {
    let (path, subprotocol) = channel.session_wire_route().ok_or_else(|| {
        NodeUpgradeError::Wire(RemoteError::Protocol("unsupported client channel".into()))
    })?;
    let publication = (channel != ClientChannel::Session
        || expected_locator_generation != harw_onion::rotation::LocatorGeneration::FIRST)
        .then_some(expected_locator_generation);
    open_node_socket_for_route(client, options, path, subprotocol, publication).await
}

pub(crate) async fn open_node_socket_for_route(
    client: NodeTransportClient,
    options: &ConnectOptions,
    path: &str,
    subprotocol: &str,
    publication: Option<harw_onion::rotation::LocatorGeneration>,
) -> Result<(WebSocketStream<UpgradedIo>, NodeId), NodeUpgradeError> {
    let (request, key) =
        upgrade::client_request_for("localhost", path, subprotocol).map_err(|error| {
            NodeUpgradeError::Wire(RemoteError::Connect(format!("upgrade request: {error}")))
        })?;
    let request = request.map(|_| empty_body());
    let upgraded = client
        .upgrade(request)
        .await
        .map_err(NodeUpgradeError::Transport)?;
    upgrade::verify_client_response_for(&upgraded.response, &key, subprotocol).map_err(
        |error| {
            NodeUpgradeError::Wire(RemoteError::Protocol(format!(
                "invalid upgrade response: {error}"
            )))
        },
    )?;
    if publication
        .is_some_and(|expected| !matches_publication(upgraded.response.headers(), expected))
    {
        return Err(NodeUpgradeError::Wire(RemoteError::SourceIdentity));
    }
    let authenticated_node = upgraded.peer.node_id;
    let ws = WebSocketStream::from_raw_socket(
        upgraded.io,
        Role::Client,
        Some(options.limits.tungstenite_config()),
    )
    .await;
    Ok((ws, authenticated_node))
}

pub(crate) fn matches_publication(
    headers: &http::HeaderMap,
    expected: harw_onion::rotation::LocatorGeneration,
) -> bool {
    let service = exact_header(headers, ONION_SERVICE_HEADER);
    let generation = |name| {
        exact_header(headers, name)
            .filter(|value| {
                !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|value| value.parse::<u64>().ok())
    };
    let locator_generation = generation(ONION_LOCATOR_GENERATION_HEADER);
    let publication_generation = generation(ONION_PUBLICATION_GENERATION_HEADER);
    service == Some(CLIENT_ONION_SERVICE)
        && locator_generation == Some(expected.get())
        && publication_generation.is_some_and(|generation| generation > 0)
}

fn exact_header<'a>(headers: &'a http::HeaderMap, name: &'static str) -> Option<&'a str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

/// Bounds a node connect attempt by the hello timeout.
pub(crate) async fn bounded<F>(
    timeout: std::time::Duration,
    attempt: F,
) -> Result<RemoteConnection, RemoteError>
where
    F: std::future::Future<Output = Result<RemoteConnection, RemoteError>>,
{
    match tokio::time::timeout(timeout, attempt).await {
        Ok(result) => result,
        Err(_) => Err(RemoteError::Connect(
            "timed out upgrading and completing session.hello".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Literal texts on purpose: the phone matches them exactly.
    #[cfg(feature = "onion-files")]
    #[test]
    fn only_an_upgrade_404_says_that_the_server_lacks_the_service() {
        use crate::{ConnectFailure, ConnectFailureKind as Kind, ConnectStage as Stage};
        let detail = |stage, kind| match isolated_service_error(&ConnectFailure::new(stage, kind)) {
            PortError::Transport(detail) => detail,
            other => other.to_string(),
        };
        assert_eq!(
            detail(Stage::Upgrade, Kind::UnsupportedRoute),
            "isolated service not offered by this server"
        );
        for (stage, kind) in [
            (Stage::TorBootstrap, Kind::Timeout),
            (Stage::Dial, Kind::Unavailable),
            (Stage::Upgrade, Kind::Unavailable),
        ] {
            assert_eq!(detail(stage, kind), "isolated service unreachable");
        }
        for (stage, kind) in [
            (Stage::Configuration, Kind::UnsupportedRoute),
            (Stage::SessionHello, Kind::UnsupportedRoute),
            (Stage::RolloverProbe, Kind::UnsupportedRoute),
            (Stage::Upgrade, Kind::AuthorityDenied),
            (Stage::Upgrade, Kind::PinMismatch),
            (Stage::Upgrade, Kind::Protocol),
            (Stage::Dial, Kind::Cancelled),
        ] {
            assert_eq!(detail(stage, kind), "isolated service unavailable");
        }
    }

    #[test]
    fn uia_models_opt_in_preserves_caps_and_does_not_request_global_stepup() {
        let mut options = ConnectOptions::new("uia fixture");
        assert!(options.features.is_empty());
        options.requested_caps = Some(ClientCaps::OBSERVE);
        options.features.push(features::MANAGE.into());
        let options = options.with_uia_models_stepup().with_uia_models_stepup();
        assert_eq!(options.requested_caps, Some(ClientCaps::OBSERVE));
        assert_eq!(
            options.features,
            [features::MANAGE, features::UIA_MODELS_STEPUP_V1]
        );
    }

    #[test]
    fn late_reply_accounts_for_a_dropped_waiter_without_admitting_unknown_ids() {
        use harw_session_ws::codec::ok_response;
        let shared = Shared::new(None);
        let (reply, waiter) = oneshot::channel();
        lock(&shared.state).pending.insert(
            "c1".into(),
            Pending {
                method: "dod.snapshot",
                reply,
                effect: Effect::None,
            },
        );
        drop(waiter);
        assert!(
            shared
                .on_response(ok_response("c1".into(), Value::Null))
                .is_ok()
        );
        assert!(matches!(
            shared.on_response(ok_response("c1".into(), Value::Null)),
            Err(PortError::Protocol(_))
        ));
        assert!(matches!(
            shared.on_response(ok_response("c99".into(), Value::Null)),
            Err(PortError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn exact_route_retirement_resolves_pending_requests_without_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_session_ws::codec::{encode_response, ok_response};

        for retirement in 0..3 {
            let network = CancellationToken::new();
            let owner = CancellationToken::new();
            let lifetime = ChannelLiveness::new(network.clone(), Some(owner.clone()));
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
            let (received, pending) = oneshot::channel();
            let task = tokio::spawn(async move {
                let hello = server
                    .next()
                    .await
                    .ok_or("missing hello")?
                    .map_err(|_| "read hello")?;
                let Inbound::Request(hello) =
                    decode(hello, &WsLimits::default()).map_err(|_| "decode hello")?
                else {
                    return Err("expected hello");
                };
                let ack = HelloAck {
                    wire_minor: SESSION_WIRE_MINOR,
                    features: Vec::new(),
                    host_epoch: 0,
                    granted: ClientCaps::OBSERVE,
                };
                let response = ok_response(
                    hello.id,
                    serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
                );
                server
                    .send(encode_response(&response).map_err(|_| "encode response")?)
                    .await
                    .map_err(|_| "write hello")?;
                server
                    .next()
                    .await
                    .ok_or("missing pending call")?
                    .map_err(|_| "read pending call")?;
                received.send(()).map_err(|_| "missing request observer")?;
                assert!(!matches!(
                    server.next().await,
                    Some(Ok(harw_session_ws::Message::Text(_)))
                ));
                Ok::<_, &'static str>(())
            });
            let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let mut options = ConnectOptions::new("DoD fixture");
            options.limits.max_in_flight = 1;
            let connection = start_with_liveness(ws, &options, None, false, Some(lifetime)).await?;
            let silence = std::time::Duration::from_secs(60);
            let last = *lock(&connection.shared.last_inbound);
            connection.check_session_link(silence)?;
            *lock(&connection.shared.last_inbound) = last - std::time::Duration::from_secs(61);
            assert!(matches!(
                connection.check_session_link(silence),
                Err(PortError::Transport(_))
            ));
            // The observation is passive. A successful response may establish
            // liveness again without reissuing any application request.
            *lock(&connection.shared.last_inbound) = last;
            connection.check_session_link(silence)?;
            let request = connection.request("dod.snapshot", Value::Null, Effect::None);
            tokio::pin!(request);
            tokio::select! {
                result = &mut request => panic!("unexpected early result: {}", result.err().map_or_else(|| "success".into(), |err| err.to_string())),
                result = pending => result?,
            }
            let second = connection
                .request("dod.snapshot", Value::Null, Effect::None)
                .await;
            assert!(matches!(second, Err(PortError::Busy(_))));
            match retirement {
                0 => connection.abort_transport(),
                1 => network.cancel(),
                _ => owner.cancel(),
            }
            let late = connection
                .request("dod.snapshot", Value::Null, Effect::None)
                .await;
            assert!(matches!(late, Err(PortError::Transport(_))));
            assert!(matches!(request.await, Err(PortError::Transport(_))));
            assert!(!connection.peer_revoked());
            assert!(lock(&connection.shared.state).pending.is_empty());
            tokio::time::timeout(std::time::Duration::from_secs(5), task).await???;
        }
        Ok(())
    }

    type Linked = (RemoteConnection, WebSocketStream<tokio::io::DuplexStream>);

    /// A hello-completed client connection and the raw server side of it.
    async fn linked(
        node: Option<&str>,
        host_epoch: u64,
        renewal: Option<RenewalLimits>,
    ) -> Result<Linked, Box<dyn std::error::Error>> {
        use harw_session_ws::codec::{encode_response, ok_response};

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut options = ConnectOptions::new("renewal fixture");
        options.limits.renewal = renewal;
        let node = node.map(NodeId::try_from_str).transpose()?;
        let (connection, hello) = tokio::join!(start(ws, &options, node, false), async {
            let message = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) =
                decode(message, &WsLimits::default()).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: Vec::new(),
                host_epoch,
                granted: ClientCaps::OBSERVE,
            };
            let response = ok_response(
                hello.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            server
                .send(encode_response(&response).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "write hello")?;
            Ok::<_, &'static str>(())
        });
        hello?;
        Ok((connection?, server))
    }

    #[tokio::test]
    async fn hard_limit_ends_a_node_connection_without_replaying_its_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = RenewalLimits {
            renew_bytes: 1,
            max_bytes: 4096,
            ..RenewalLimits::DEFAULT
        };
        let (connection, mut server) = linked(Some("source"), 0, Some(limits)).await?;
        assert!(connection.renewal_due());
        connection.renewal_failed();
        assert!(!connection.renewal_due());
        connection.require_live()?;

        let session = SessionId::try_from_str("s-limit")?;
        let peer = tokio::spawn(async move {
            let mut filler = heartbeat(&session, 1);
            filler.frame = SessionFrame::Session(SessionEvent::SessionError {
                session_id: session,
                message: "x".repeat(4096),
                retryable: true,
            });
            let mut requests = 0;
            while let Some(Ok(message)) = server.next().await {
                if matches!(message, harw_session_ws::Message::Text(_)) {
                    requests += 1;
                    let filler = harw_session_ws::codec::encode_frame(&filler)
                        .map_err(|_| "encode filler")?;
                    // The client may already have closed its side.
                    let _ = server.send(filler).await;
                }
            }
            Ok::<_, &'static str>(requests)
        });
        let pending = connection
            .request("dod.snapshot", Value::Null, Effect::None)
            .await;
        assert!(matches!(pending, Err(PortError::Transport(_))));
        assert!(matches!(
            connection.require_live(),
            Err(PortError::Transport(_))
        ));
        assert!(!connection.renewal_due());
        assert!(lock(&connection.shared.state).pending.is_empty());
        let requests = tokio::time::timeout(std::time::Duration::from_secs(5), peer).await???;
        assert_eq!(requests, 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_node_connections_get_a_renewal_policy() -> Result<(), Box<dyn std::error::Error>>
    {
        let limits = RenewalLimits {
            renew_bytes: 1,
            ..RenewalLimits::DEFAULT
        };
        let (local, _server) = linked(None, 0, Some(limits)).await?;
        assert!(local.shared.renewal.is_none());
        assert!(!local.renewal_due());
        let (unmanaged, _server) = linked(Some("source"), 0, None).await?;
        assert!(unmanaged.shared.renewal.is_none());

        let mut options = ConnectOptions::new("policy fixture");
        assert_eq!(node_renewal(&options, true), RenewalLimits::DEFAULT);
        options.features.push(features::CLOUD_FILES_V1.into());
        assert_eq!(node_renewal(&options, false), RenewalLimits::DEFAULT);
        assert_eq!(node_renewal(&options, true), RenewalLimits::FILE_TRANSFERS);
        options.limits.renewal = Some(limits);
        assert_eq!(node_renewal(&options, true), limits);
        Ok(())
    }

    #[tokio::test]
    async fn successor_takes_over_cursors_of_the_same_host_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::try_from_str("s-continue")?;
        let observed = heartbeat(&session, 7).cursor;
        let (old, _old_server) = linked(Some("source"), 3, None).await?;
        lock(&old.shared.state)
            .subs
            .insert(session.clone(), Subscription::new());
        old.shared.record_resume_cursor(&session, observed);

        for (node, epoch) in [(Some("source"), 4), (Some("other"), 3), (None, 3)] {
            let (foreign, _server) = linked(node, epoch, None).await?;
            assert!(!foreign.continue_from(&old));
            assert_eq!(foreign.resume_cursor(&session), None);
        }

        let (next, _server) = linked(Some("source"), 3, None).await?;
        assert!(next.continue_from(&old));
        assert_eq!(next.resume_cursor(&session), Some(observed));
        assert!(lock(&next.shared.state).subs.is_empty());

        // The successor moved on, with and without another attachment.
        let newer = heartbeat(&session, 9).cursor;
        next.shared.record_resume_cursor(&session, newer);
        assert!(next.continue_from(&old));
        assert_eq!(next.resume_cursor(&session), Some(newer));

        // Neither does an older cursor of a session that is not attached on
        // the previous connection move it backwards or remove it.
        let (stale, _stale_server) = linked(Some("source"), 3, None).await?;
        stale.shared.record_resume_cursor(&session, observed);
        assert!(next.continue_from(&stale));
        assert_eq!(next.resume_cursor(&session), Some(newer));
        let (empty, _empty_server) = linked(Some("source"), 3, None).await?;
        assert!(next.continue_from(&empty));
        assert_eq!(next.resume_cursor(&session), Some(newer));

        let other = SessionId::try_from_str("s-other")?;
        lock(&next.shared.state)
            .subs
            .insert(other, Subscription::new());
        assert!(next.continue_from(&old));
        assert_eq!(next.resume_cursor(&session), Some(newer));
        Ok(())
    }

    #[tokio::test]
    async fn feature_revocation_and_websocket_revocation_are_distinct()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_protocol::session_wire::error_codes;
        use harw_session_ws::codec::{CloseReason, encode_response, error_response, ok_response};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let task = tokio::spawn(async move {
            let hello = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) =
                decode(hello, &WsLimits::default()).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: Vec::new(),
                host_epoch: 0,
                granted: ClientCaps::OBSERVE,
            };
            let response = ok_response(
                hello.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            server
                .send(encode_response(&response).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "write hello")?;
            let request = server
                .next()
                .await
                .ok_or("missing first call")?
                .map_err(|_| "read first call")?;
            let Inbound::Request(request) =
                decode(request, &WsLimits::default()).map_err(|_| "decode first call")?
            else {
                return Err("expected first call");
            };
            let response = error_response(request.id, error_codes::REVOKED, "feature unavailable");
            server
                .send(encode_response(&response).map_err(|_| "encode revocation")?)
                .await
                .map_err(|_| "write revocation")?;
            server
                .next()
                .await
                .ok_or("missing next call")?
                .map_err(|_| "read next call")?;
            server
                .close(Some(CloseReason::Revoked.to_close_frame()))
                .await
                .map_err(|_| "close")?;
            Ok::<_, &'static str>(())
        });
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let connection = start(ws, &ConnectOptions::new("DoD fixture"), None, false).await?;
        let first = connection
            .request("dod.snapshot", Value::Null, Effect::None)
            .await;
        assert!(matches!(first, Err(PortError::Revoked)));
        assert!(!connection.peer_revoked());
        let (second, ()) = tokio::join!(
            connection.request("dod.snapshot", Value::Null, Effect::None),
            connection.wait_for_peer_revocation(),
        );
        assert!(matches!(second, Err(PortError::Transport(_))));
        assert!(connection.peer_revoked());
        task.await??;
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn managed_successor_requires_one_exact_labeled_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_onion::rotation::LocatorGeneration;
        use harw_protocol::channel::{
            CLIENT_ONION_SERVICE, ONION_LOCATOR_GENERATION_HEADER,
            ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
        };

        let successor = LocatorGeneration::new(2)?;
        let mut headers = http::HeaderMap::new();
        headers.insert(
            ONION_SERVICE_HEADER,
            http::HeaderValue::from_static(CLIENT_ONION_SERVICE),
        );
        headers.insert(
            ONION_LOCATOR_GENERATION_HEADER,
            http::HeaderValue::from_static("2"),
        );
        assert!(!matches_publication(&headers, successor));
        headers.insert(
            ONION_PUBLICATION_GENERATION_HEADER,
            http::HeaderValue::from_static("7"),
        );
        assert!(matches_publication(&headers, successor));
        assert!(!matches_publication(&headers, LocatorGeneration::FIRST));
        for invalid in ["+2", "02", "0", "2,2", "18446744073709551616"] {
            for name in [
                ONION_LOCATOR_GENERATION_HEADER,
                ONION_PUBLICATION_GENERATION_HEADER,
            ] {
                let mut foreign = headers.clone();
                foreign.insert(name, http::HeaderValue::from_static(invalid));
                assert!(!matches_publication(&foreign, successor));
            }
        }
        headers.append(
            ONION_LOCATOR_GENERATION_HEADER,
            http::HeaderValue::from_static("2"),
        );
        assert!(!matches_publication(&headers, successor));
        Ok(())
    }

    #[tokio::test]
    async fn direct_peer_cannot_claim_onion_via_hello() -> Result<(), Box<dyn std::error::Error>> {
        use harw_protocol::SessionPort;
        use harw_protocol::cloud_files::FilesCommand;
        use harw_session_ws::codec::{encode_response, ok_response};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let peer = tokio::spawn(async move {
            let msg = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read")?;
            let Inbound::Request(req) = decode(msg, &WsLimits::default()).map_err(|_| "hello")?
            else {
                return Err("expected hello");
            };
            let hello: HelloParams = serde_json::from_value(req.params).map_err(|_| "params")?;
            assert!(hello.features.is_empty());
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![
                    features::CLOUD_FILES_V1.to_owned(),
                    CLOUD_FILES_V2_FEATURE.to_owned(),
                ],
                host_epoch: 0,
                granted: ClientCaps::NONE,
            };
            let response = ok_response(req.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server
                .send(encode_response(&response).map_err(|_| "encode")?)
                .await
                .map_err(|_| "write")?;
            // Dropping the local client must be the next message. Neither a
            // catalog selector nor a chunk ticket may be sent to this peer.
            assert!(matches!(
                server.next().await,
                None | Some(Ok(harw_session_ws::Message::Close(_)))
            ));
            Ok::<_, &'static str>(())
        });
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut options = ConnectOptions::new("files fixture");
        options.features.push(features::CLOUD_FILES_V1.into());
        options.features.push(CLOUD_FILES_V2_FEATURE.into());
        let connection = start(ws, &options, Some(NodeId::try_from_str("source")?), false).await?;
        assert!(connection.hello.features.is_empty());
        assert!(!connection.cloud_files_v2());
        #[cfg(feature = "onion-files")]
        assert!(connection.exact_hello_ack().is_none());
        let port = crate::RemotePort::new(connection);
        assert!(matches!(
            port.cloud_files(FilesCommand::ListExports).await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            port.cloud_file_chunk(ChunkRequest {
                ticket: "private".into(),
                offset: 0
            })
            .await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            port.cloud_files_frame(SealedFileFrame::new(vec![1])?).await,
            Err(PortError::Denied(_))
        ));
        drop(port);
        tokio::time::timeout(std::time::Duration::from_secs(5), peer).await???;
        Ok(())
    }

    /// A pinned Files connection that offered v1 and v2, and the raw server
    /// side of it. The host granted `granted`.
    async fn linked_files(
        granted: &[&str],
        limits: WsLimits,
    ) -> Result<Linked, Box<dyn std::error::Error>> {
        use harw_session_ws::codec::{encode_response, ok_response};

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut options = ConnectOptions::new("sealed files fixture");
        options.limits = limits;
        options.requested_caps = Some(ClientCaps::NONE);
        options.features.push(features::CLOUD_FILES_V1.into());
        settle_files_offer(&mut options, ClientChannel::Files);
        let node = Some(NodeId::try_from_str("source")?);
        let features = granted.iter().map(|name| (*name).to_owned()).collect();
        let (connection, hello) = tokio::join!(start(ws, &options, node, true), async {
            let message = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(request) =
                decode(message, &WsLimits::default()).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let hello: HelloParams =
                serde_json::from_value(request.params).map_err(|_| "hello params")?;
            assert_eq!(
                hello.features,
                [features::CLOUD_FILES_V1, CLOUD_FILES_V2_FEATURE]
            );
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features,
                host_epoch: 0,
                granted: ClientCaps::NONE,
            };
            let response = ok_response(
                request.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            server
                .send(encode_response(&response).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "write hello")?;
            Ok::<_, &'static str>(())
        });
        hello?;
        Ok((connection?, server))
    }

    const SEALED_FILES: [&str; 2] = [features::CLOUD_FILES_V1, CLOUD_FILES_V2_FEATURE];

    fn sealed(
        id: &str,
        payload: Vec<u8>,
    ) -> Result<harw_session_ws::Message, Box<dyn std::error::Error>> {
        let frame = SealedFileFrame::new(payload)?;
        Ok(harw_session_ws::file_chunk::encode_sealed(id, &frame)?)
    }

    /// The next application message the raw server side receives.
    async fn received(
        server: &mut WebSocketStream<tokio::io::DuplexStream>,
    ) -> Result<harw_session_ws::Message, Box<dyn std::error::Error>> {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), server.next())
            .await?
            .ok_or("client closed the connection")??;
        Ok(message)
    }

    async fn received_sealed(
        server: &mut WebSocketStream<tokio::io::DuplexStream>,
    ) -> Result<(String, Vec<u8>), Box<dyn std::error::Error>> {
        let harw_session_ws::Message::Binary(data) = received(server).await? else {
            return Err("expected a sealed frame".into());
        };
        let (id, frame) = harw_session_ws::file_chunk::decode_sealed(&data)?;
        Ok((id, frame.into_bytes()))
    }

    #[test]
    fn sealed_files_are_offered_only_beside_v1_on_a_bare_files_visit() {
        let offer = |channel, caps, names: &[&str]| {
            let mut options = ConnectOptions::new("offer fixture");
            options.requested_caps = caps;
            options.features = names.iter().map(|name| (*name).to_owned()).collect();
            settle_files_offer(&mut options, channel);
            options
        };
        let v1 = [features::CLOUD_FILES_V1];
        let none = Some(ClientCaps::NONE);
        let mut options = offer(ClientChannel::Files, none, &v1);
        assert_eq!(options.features, SEALED_FILES);
        settle_files_offer(&mut options, ClientChannel::Files);
        assert_eq!(options.features, SEALED_FILES);

        let mixed = [features::CLOUD_FILES_V1, features::MANAGE];
        for (channel, caps, names) in [
            (ClientChannel::Files, none, &mixed[..]),
            (ClientChannel::Files, none, &v1[..0]),
            (ClientChannel::Files, none, &[CLOUD_FILES_V2_FEATURE][..]),
            (ClientChannel::Files, None, &v1[..]),
            (ClientChannel::Files, Some(ClientCaps::OBSERVE), &v1[..]),
            (ClientChannel::Session, none, &SEALED_FILES[..]),
            (ClientChannel::Dod, none, &SEALED_FILES[..]),
            (ClientChannel::Assistant, none, &SEALED_FILES[..]),
        ] {
            let options = offer(channel, caps, names);
            assert!(
                !options
                    .features
                    .iter()
                    .any(|name| name == CLOUD_FILES_V2_FEATURE)
            );
        }

        options.features = vec![CLOUD_FILES_V2_FEATURE.to_owned()];
        assert_eq!(node_renewal(&options, true), RenewalLimits::FILE_TRANSFERS);
        assert_eq!(node_renewal(&options, false), RenewalLimits::DEFAULT);
    }

    #[tokio::test]
    async fn sealed_frames_stay_local_with_a_host_that_only_knows_v1()
    -> Result<(), Box<dyn std::error::Error>> {
        let (connection, mut server) =
            linked_files(&[features::CLOUD_FILES_V1], WsLimits::default()).await?;
        connection.require_cloud_files()?;
        assert!(!connection.cloud_files_v2());
        assert!(matches!(
            connection.file_frame(SealedFileFrame::new(vec![1])?).await,
            Err(PortError::Denied(_))
        ));
        drop(connection);
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), server.next()).await?;
        assert!(matches!(
            next,
            None | Some(Ok(harw_session_ws::Message::Close(_)) | Err(_))
        ));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn eight_sealed_frames_are_open_and_answered_in_any_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let (connection, mut server) = linked_files(&SEALED_FILES, WsLimits::default()).await?;
        assert!(connection.cloud_files_v2());
        let frames = (0..=8_u8)
            .map(|n| SealedFileFrame::new(vec![n, 7]))
            .collect::<Result<Vec<_>, _>>()?;
        let calls = futures_util::future::join_all(
            frames
                .iter()
                .map(|frame| connection.file_frame(frame.clone())),
        );
        let (answers, host) = tokio::join!(calls, async {
            let mut open = Vec::new();
            for _ in 0..MAX_FILE_FRAMES_IN_FLIGHT {
                open.push(received_sealed(&mut server).await?);
            }
            for (id, payload) in open.into_iter().rev() {
                server.send(sealed(&id, payload)?).await?;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        host?;
        assert_eq!(answers.len(), MAX_FILE_FRAMES_IN_FLIGHT + 1);
        for (frame, answer) in frames.iter().zip(&answers).take(MAX_FILE_FRAMES_IN_FLIGHT) {
            assert_eq!(answer.as_ref(), Ok(frame));
        }
        assert!(matches!(answers.last(), Some(Err(PortError::Busy(_)))));
        // The ninth frame never reached the host.
        let quiet = std::time::Duration::from_secs(1);
        assert!(tokio::time::timeout(quiet, server.next()).await.is_err());
        connection.require_live()?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_sealed_frame_keeps_its_slot_only_once_it_was_sent()
    -> Result<(), Box<dyn std::error::Error>> {
        let shared = Shared::new(None);
        let queue = |n: usize| -> Result<_, Box<dyn std::error::Error>> {
            let id = format!("c{n}");
            let message = sealed(&id, vec![1])?;
            Ok(shared.queue_file_frame(id, message, None))
        };
        let sent_id =
            |message: harw_session_ws::Message| -> Result<String, Box<dyn std::error::Error>> {
                let harw_session_ws::Message::Binary(data) = message else {
                    return Err("expected a sealed frame".into());
                };
                Ok(harw_session_ws::file_chunk::decode_sealed(&data)?.0)
            };
        let mut waiting = VecDeque::new();
        for n in 1..=8 {
            waiting.push_back(queue(n)??);
        }
        assert!(matches!(queue(9)?, Err(PortError::Busy(_))));

        // c1 was never sent, so its slot is free and it stays unsent.
        drop(waiting.pop_front());
        waiting.push_back(queue(10)??);
        assert!(!lock(&shared.state).pending.contains_key("c1"));
        for n in [2, 3, 4, 5, 6, 7, 8] {
            assert_eq!(sent_id(shared.next_file_frame().await)?, format!("c{n}"));
        }
        // An answer to a frame that still waits here cannot be genuine.
        let harw_session_ws::Message::Binary(early) = sealed("c10", vec![1])? else {
            return Err("expected a sealed frame".into());
        };
        assert!(matches!(
            shared.on_file_frame(&early),
            Err(PortError::Protocol(_))
        ));
        assert_eq!(sent_id(shared.next_file_frame().await)?, "c10");

        // c2 was sent, so only its late answer frees the slot.
        drop(waiting.pop_front());
        assert!(matches!(queue(11)?, Err(PortError::Busy(_))));
        let harw_session_ws::Message::Binary(late) = sealed("c2", vec![1])? else {
            return Err("expected a sealed frame".into());
        };
        shared.on_file_frame(&late)?;
        assert!(shared.on_file_frame(&late).is_err());

        // The writer skips a frame whose caller left while it was queued.
        drop(queue(12)??);
        let quiet = std::time::Duration::from_secs(1);
        assert!(
            tokio::time::timeout(quiet, shared.next_file_frame())
                .await
                .is_err()
        );
        assert_eq!(lock(&shared.state).pending.len(), waiting.len());

        // The end of the connection drops what is queued and fails the rest.
        waiting.push_back(queue(13)??);
        shared.finish(&PortError::Revoked);
        assert!(lock(&shared.state).queued_files.is_empty());
        for answer in waiting {
            assert!(matches!(answer.await?, Err(PortError::Transport(_))));
        }
        assert!(matches!(queue(14)?, Err(PortError::Revoked)));
        Ok(())
    }

    #[tokio::test]
    async fn a_broken_connection_fails_every_open_sealed_frame_retryably()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_session_ws::codec::{encode_response, ok_response};

        for case in 0..3 {
            let (connection, mut server) = linked_files(&SEALED_FILES, WsLimits::default()).await?;
            let frame = SealedFileFrame::new(vec![1])?;
            let calls = futures_util::future::join_all(
                (0..2).map(|_| connection.file_frame(frame.clone())),
            );
            let (answers, host) = tokio::join!(calls, async {
                let (first, _) = received_sealed(&mut server).await?;
                received_sealed(&mut server).await?;
                match case {
                    0 => server.send(sealed("c999", vec![1])?).await?,
                    1 => {
                        let success = ok_response(first, Value::Null);
                        server.send(encode_response(&success)?).await?;
                    }
                    _ => server.close(None).await?,
                }
                Ok::<_, Box<dyn std::error::Error>>(())
            });
            host?;
            for answer in answers {
                assert!(matches!(answer, Err(PortError::Transport(_))), "{case}");
            }
            assert!(connection.require_live().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_sealed_frame_above_the_message_limit_is_not_sent()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = WsLimits {
            max_message_bytes: 4096,
            ..WsLimits::default()
        };
        let (connection, mut server) = linked_files(&SEALED_FILES, limits).await?;
        let refused = connection
            .file_frame(SealedFileFrame::new(vec![1; 4096])?)
            .await;
        assert!(matches!(refused, Err(PortError::Denied(_))));
        assert!(lock(&connection.shared.state).pending.is_empty());

        let small = SealedFileFrame::new(vec![2])?;
        let (answer, host) = tokio::join!(connection.file_frame(small.clone()), async {
            let (id, payload) = received_sealed(&mut server).await?;
            server.send(sealed(&id, payload)?).await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        host?;
        assert_eq!(answer, Ok(small));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waits_behind_at_most_the_sealed_part_being_written()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_session_ws::codec::{encode_response, ok_response};

        const PARTS: usize = 4;
        let (connection, mut server) = linked_files(&SEALED_FILES, WsLimits::default()).await?;
        let part = SealedFileFrame::new(vec![1; 256 * 1024])?;
        let calls =
            futures_util::future::join_all((0..PARTS).map(|_| connection.file_frame(part.clone())));
        // The first part blocks on the unread socket before the request comes.
        let request = async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            connection
                .request("cloud.files", Value::Null, Effect::None)
                .await
        };
        let (parts, reply, host) = tokio::join!(calls, request, async {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let mut parts = 0;
            let mut parts_before_request = None;
            while parts < PARTS || parts_before_request.is_none() {
                match received(&mut server).await? {
                    harw_session_ws::Message::Binary(data) => {
                        parts += 1;
                        let (id, _) = harw_session_ws::file_chunk::decode_sealed(&data)?;
                        server.send(sealed(&id, vec![2])?).await?;
                    }
                    message => {
                        let Inbound::Request(request) = decode(message, &WsLimits::default())?
                        else {
                            return Err("expected a request".into());
                        };
                        parts_before_request = Some(parts);
                        let response = ok_response(request.id, Value::Null);
                        server.send(encode_response(&response)?).await?;
                    }
                }
            }
            Ok::<_, Box<dyn std::error::Error>>(parts_before_request)
        });
        assert_eq!(host?, Some(1));
        assert!(reply.is_ok());
        assert!(parts.iter().all(Result::is_ok));
        Ok(())
    }

    #[tokio::test]
    async fn missing_socket_is_a_typed_connect_error() {
        let result = connect_unix(
            PathBuf::from("/nonexistent/harw.sock"),
            ConnectOptions::new("t"),
        )
        .await;
        assert!(matches!(result, Err(RemoteError::Connect(_))));
    }

    struct FailingSigner;

    impl harw_node_transport::NodeSigner for FailingSigner {
        fn sign<'a>(&'a self, _transcript: &'a [u8]) -> harw_node_transport::SignFuture<'a> {
            Box::pin(async { Err(harw_node_transport::SignerError::new("test signer")) })
        }
    }

    #[tokio::test]
    async fn connect_over_a_closed_stream_is_a_typed_node_transport_error() -> Result<(), String> {
        let node = NodeId::try_from_str("node-a").map_err(|e| format!("node id: {e}"))?;
        let local = LocalNode::new(
            harw_node_transport::NodeIdentity {
                node_id: node.clone(),
                public_key: vec![0; 1952],
                key_ref: "test".to_owned(),
            },
            Arc::new(FailingSigner),
        );
        let peers = harw_node_transport::PinnedPeers::new();
        let (client, server) = tokio::io::duplex(1024);
        drop(server);
        let result = connect_node_over(
            client,
            &node,
            &local,
            &peers,
            ConnectOptions::new("t"),
            &ClientOptions::default(),
        )
        .await;
        match result {
            Err(RemoteError::Connect(detail)) if detail.starts_with("node transport:") => Ok(()),
            Err(other) => Err(format!("unexpected error: {other}")),
            Ok(_) => Err("connected over a closed stream".to_owned()),
        }
    }

    fn heartbeat(session: &SessionId, live: u32) -> FrameEnvelope {
        FrameEnvelope {
            session_id: session.clone(),
            cursor: harw_protocol::Cursor {
                generation: 0,
                durable: 0,
                live,
            },
            frame: SessionFrame::Heartbeat,
        }
    }

    /// A consumer that lets the queue fill gets a `Lagged` marker at the first
    /// frame that did not fit, then the stream ends (R6).
    #[tokio::test]
    async fn full_frame_queue_ends_with_a_lagged_marker() -> Result<(), String> {
        let session = SessionId::try_from_str("s-1").map_err(|error| error.to_string())?;
        let sub = Subscription::new();
        let total = u32::try_from(FRAME_QUEUE_CAP).map_err(|error| error.to_string())?;
        for live in 0..total {
            assert_eq!(sub.push(heartbeat(&session, live)), Push::Open);
        }
        // The next frame does not fit: marker, then closed.
        assert_eq!(sub.push(heartbeat(&session, total)), Push::Closed);
        assert_eq!(sub.push(heartbeat(&session, total + 1)), Push::Closed);

        for live in 0..total {
            let frame = sub.next().await.map_err(|error| error.to_string())?;
            let frame = frame.ok_or("stream ended early")?;
            assert_eq!(frame.cursor.live, live);
        }
        let marker = sub.next().await.map_err(|error| error.to_string())?;
        let marker = marker.ok_or("no marker")?;
        match marker.frame {
            SessionFrame::Lagged { resume_from } => assert_eq!(resume_from.live, total),
            other => return Err(format!("expected Lagged, got {other:?}")),
        }
        assert!(
            sub.next()
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn full_frame_queue_preserves_the_hosts_terminal_frame() -> Result<(), String> {
        let session = SessionId::try_from_str("s-terminal").map_err(|error| error.to_string())?;
        let total = u32::try_from(FRAME_QUEUE_CAP).map_err(|error| error.to_string())?;
        for frame in [
            SessionFrame::Revoked,
            SessionFrame::HostDraining {
                retry_after_ms: 9_000,
            },
            SessionFrame::Lagged {
                resume_from: heartbeat(&session, 17).cursor,
            },
        ] {
            let sub = Subscription::new();
            for live in 0..total {
                assert_eq!(sub.push(heartbeat(&session, live)), Push::Open);
            }
            let expected = serde_json::to_value(&frame).map_err(|error| error.to_string())?;
            let mut terminal = heartbeat(&session, total);
            terminal.frame = frame;
            assert_eq!(sub.push(terminal), Push::Closed);
            for live in 0..total {
                let queued = sub.next().await.map_err(|error| error.to_string())?;
                assert_eq!(queued.map(|frame| frame.cursor.live), Some(live));
            }
            let final_frame = sub
                .next()
                .await
                .map_err(|error| error.to_string())?
                .ok_or("missing terminal frame")?;
            assert_eq!(
                serde_json::to_value(final_frame.frame).map_err(|error| error.to_string())?,
                expected,
            );
            assert!(
                sub.next()
                    .await
                    .map_err(|error| error.to_string())?
                    .is_none()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_replay_keeps_pending_approval_and_initial_presence() -> Result<(), String> {
        use harw_protocol::{ApprovalRequest, approvals::ApprovalKind};
        use harw_types::{ApprovalId, ReviewDecision, RiskLevel, TurnId, WorkId};

        let session = SessionId::try_from_str("s-attach").map_err(|error| error.to_string())?;
        let sub = Subscription::new();
        let total = u32::try_from(FRAME_QUEUE_CAP).map_err(|error| error.to_string())?;
        let now = "2026-01-01T00:00:00Z"
            .parse()
            .map_err(|_| "fixture timestamp")?;
        let id = ApprovalId::new();
        let request = ApprovalRequest {
            id: id.clone(),
            work_id: WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: "ask_user".into(),
                arguments: Value::Null,
            },
            summary: "Agent question".into(),
            risk: RiskLevel::Low,
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        };
        for live in 0..total {
            assert_eq!(sub.push(heartbeat(&session, live)), Push::Open);
        }
        let mut approval = heartbeat(&session, total);
        approval.frame = SessionFrame::ApprovalRequested(request);
        assert_eq!(sub.push(approval), Push::Control);
        let mut notice = heartbeat(&session, total);
        notice.frame = SessionFrame::Session(SessionEvent::SessionError {
            session_id: session.clone(),
            message: APPROVAL_REPLAY_INCOMPLETE_NOTICE.to_owned(),
            retryable: true,
        });
        assert_eq!(sub.push(notice), Push::Control);
        let mut presence = heartbeat(&session, total);
        presence.frame = SessionFrame::Presence {
            attached: Vec::new(),
        };
        assert_eq!(sub.push(presence), Push::Open);

        // Only the first Presence uses the attach-control budget.
        let mut live_presence = heartbeat(&session, total);
        live_presence.frame = SessionFrame::Presence {
            attached: Vec::new(),
        };
        assert_eq!(sub.push(live_presence), Push::Closed);
        let next = || async { sub.next().await.map_err(|error| error.to_string()) };
        for live in 0..total {
            assert_eq!(next().await?.map(|frame| frame.cursor.live), Some(live));
        }
        assert!(matches!(next().await?.map(|frame| frame.frame),
            Some(SessionFrame::ApprovalRequested(request)) if request.id == id));
        assert!(matches!(next().await?.map(|frame| frame.frame),
            Some(SessionFrame::Session(SessionEvent::SessionError { message, .. }))
                if message == APPROVAL_REPLAY_INCOMPLETE_NOTICE));
        assert!(matches!(
            next().await?.map(|frame| frame.frame),
            Some(SessionFrame::Presence { .. })
        ));
        assert!(matches!(
            next().await?.map(|frame| frame.frame),
            Some(SessionFrame::Lagged { .. })
        ));
        assert!(next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn overflowing_on_a_durable_frame_resumes_before_its_record() -> Result<(), String> {
        let session = SessionId::try_from_str("s-1").map_err(|error| error.to_string())?;
        let sub = Subscription::new();
        let total = u32::try_from(FRAME_QUEUE_CAP).map_err(|error| error.to_string())?;
        for live in 0..total {
            assert_eq!(sub.push(heartbeat(&session, live)), Push::Open);
        }
        let mut dropped = heartbeat(&session, total);
        dropped.cursor.durable = 1;
        assert_eq!(sub.push(dropped), Push::Closed);
        for _ in 0..total {
            assert!(
                sub.next()
                    .await
                    .map_err(|error| error.to_string())?
                    .is_some()
            );
        }
        let marker = sub
            .next()
            .await
            .map_err(|error| error.to_string())?
            .ok_or("no marker")?;
        let expected = heartbeat(&session, total - 1).cursor;
        assert!(
            matches!(marker.frame, SessionFrame::Lagged { resume_from } if resume_from == expected)
        );
        Ok(())
    }

    /// A failed connection is reported to a stream once, then it is over.
    #[tokio::test]
    async fn connection_failure_is_reported_once() -> Result<(), String> {
        let sub = Subscription::new();
        sub.close(StreamEnd::Error(PortError::Transport("gone".into())));
        let first = sub.next().await;
        assert!(
            matches!(&first, Err(PortError::Transport(detail)) if detail == "gone"),
            "{first:?}"
        );
        let second = sub.next().await;
        assert!(matches!(second, Ok(None)), "{second:?}");
        Ok(())
    }

    /// The resume cursor only advances for frames handed to a live
    /// subscription, and is dropped when the attachment ends.
    #[test]
    fn resume_cursor_tracks_delivered_frames_only() -> Result<(), String> {
        let session = SessionId::try_from_str("s-rc").map_err(|error| error.to_string())?;
        let cursor_of = |shared: &Shared| {
            lock(&shared.state)
                .resume_cursors
                .cursor(&session)
                .ok()
                .flatten()
        };
        let shared = Shared::new(None);

        // No subscription: dropped, nothing recorded.
        shared.on_frame(heartbeat(&session, 1));
        assert_eq!(cursor_of(&shared), None);

        // Delivered frame: recorded.
        let sub = Subscription::new();
        lock(&shared.state)
            .subs
            .insert(session.clone(), Arc::clone(&sub));
        shared.on_frame(heartbeat(&session, 2));
        assert_eq!(cursor_of(&shared).map(|c| c.live), Some(2));

        // Overflowing the queue: the lagging frame is not recorded and the
        // ended attachment's entry is removed.
        let total = u32::try_from(FRAME_QUEUE_CAP).map_err(|error| error.to_string())?;
        for live in 3..=total + 1 {
            shared.on_frame(heartbeat(&session, live));
        }
        assert_eq!(cursor_of(&shared).map(|c| c.live), Some(total + 1));
        shared.on_frame(heartbeat(&session, total + 2));
        assert!(lock(&shared.state).subs.is_empty());
        assert_eq!(cursor_of(&shared), None);
        Ok(())
    }
}
