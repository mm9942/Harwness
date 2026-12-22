//! The terminal client. No terminal data crosses the session port.
//!
//! Every connection counts its age and traffic. A driver that calls
//! [`TerminalConnection::renew_with`] owns the renewal:
//!
//! - At the soft limit [`TerminalRenewal::prepare`] opens and checks a second,
//!   freshly authenticated socket while the old one stays in service.
//! - [`TerminalConnection::hand_over`] then detaches on the old socket,
//!   attaches the exact detached generation on the new one from the next
//!   output offset, and only then drops the old socket. The host accepts one
//!   writer at a time, so no other order works.
//! - At the hard limit the connection ends with [`Disconnect::Renewal`]. A
//!   pending operation is reported as unknown. Without an owner there is no
//!   hard limit.
//!
//! Input, resize, open and close are never sent a second time, and output that
//! was already received is not requested again. A host allows four terminal
//! sockets per device. At that number it refuses the successor, and the old
//! connection stays in service until its hard limit.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use harw_node_transport::UpgradedIo;
use harw_protocol::terminal::{
    MAX_TERMINAL_BLOCK_BYTES, MAX_TERMINAL_CONTROL_BYTES, TerminalBlock,
    TerminalClientControl as Client, TerminalServerControl as Server, TerminalVersion,
    next_block_offset, validate_directory,
};
use harw_session_ws::limits::{RenewalLimits, application_bytes};
use harw_session_ws::{Message, WebSocketStream};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, timeout_at};

use crate::channel_manager::renewal::Renewal;

pub use harw_protocol::terminal::{
    TerminalErrorCode as Refusal, TerminalHandle, TerminalLimits, TerminalProfileInfo,
    TerminalSize, TerminalSnapshot, TerminalState,
};

mod cursor;
mod renewal;

pub use renewal::TerminalRenewal;

const IMMEDIATE_INPUT_BYTES: usize = 512;
const MAX_IN_FLIGHT_INPUT: usize = 16;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound for output that arrives between the detach request and its reply.
const MAX_HELD_OUTPUT: usize = 8 * 1024 * 1024;

/// The reason a terminal connection could no longer be driven.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum Disconnect {
    #[error("terminal connection ended")]
    Transport,
    #[error("terminal reply timed out")]
    Timeout,
    #[error("invalid terminal protocol data")]
    Protocol,
    #[error("terminal grant refused or revoked")]
    Denied,
    #[error("terminal service could not confirm the result")]
    Unavailable,
    #[error("terminal connection reached its planned age or traffic limit")]
    Renewal,
}

/// A local rejection, or an end to a terminal connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum TerminalError {
    #[error("invalid terminal arguments")]
    Invalid,
    #[error("terminal operation already pending")]
    Pending,
    #[error("terminal operation is not valid in the current attachment state")]
    Attachment,
    #[error("could not generate a terminal open request ID")]
    Random,
    #[error(transparent)]
    Refused(Refusal),
    #[error(transparent)]
    Disconnected(Disconnect),
    #[error("terminal operation outcome is unknown: {0}")]
    OutcomeUnknown(Disconnect),
}

/// A fresh Open request. Keep it through a disconnect to reconcile via List.
#[derive(Debug)]
pub struct OpenIntent {
    request_id: String,
    profile: String,
    size: TerminalSize,
    directory: Option<String>,
    attempted: bool,
}

impl OpenIntent {
    /// A valid explicit profile ID and terminal dimensions are required.
    pub fn new(profile: &str, size: TerminalSize) -> Result<Self, TerminalError> {
        if !valid_label(profile) || size.validate().is_err() {
            return Err(TerminalError::Invalid);
        }
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| TerminalError::Random)?;
        Ok(Self {
            request_id: hex::encode(random),
            profile: profile.to_owned(),
            size,
            directory: None,
            attempted: false,
        })
    }

    /// Starts in this absolute folder on the host. Needs a v3 connection.
    /// The request ID stays the same.
    pub fn with_directory(mut self, directory: &str) -> Result<Self, TerminalError> {
        if self.attempted || validate_directory(directory).is_err() {
            return Err(TerminalError::Invalid);
        }
        self.directory = Some(directory.to_owned());
        Ok(self)
    }

    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Looks for positive evidence in a List reply from the same source.
    /// A missing receipt leaves the attempt unresolved.
    #[must_use]
    pub fn reconcile<'a>(&self, sessions: &'a [TerminalSnapshot]) -> Option<&'a TerminalSnapshot> {
        sessions
            .iter()
            .find(|session| self.matches_receipt(&session.open_request_id, &session.profile))
    }

    /// Checks receipt metadata from the same authorized source.
    #[must_use]
    pub fn matches_receipt(&self, request_id: &str, profile: &str) -> bool {
        self.attempted && self.request_id == request_id && self.profile == profile
    }
}

/// Correlated replies and independent output/lifecycle events. Output bytes
/// are represented by a `TerminalBlock`, whose `Debug` redacts the payload.
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalEvent {
    Listed(Vec<TerminalSnapshot>),
    Opened(TerminalSnapshot),
    OpenReceipt(TerminalSnapshot),
    Attached(TerminalSnapshot),
    Resized(TerminalSize),
    ResizeRefused(TerminalSize),
    Detached(TerminalSnapshot),
    Status(TerminalSnapshot),
    State(TerminalSnapshot),
    Output(TerminalBlock),
    OutputGap { from: u64, to: u64 },
    InputConsumed { offset: u64, bytes: usize },
    Refused(Refusal),
}

/// Exact consumed prefix from the receipt that stopped an optimistic burst.
/// Later blocks on that socket still have an unknown outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartialInputReceipt {
    /// The confirmed input offset following the prefix.
    pub offset: u64,
    /// The number of bytes accepted from this block.
    pub consumed_bytes: usize,
    /// The full length of this block.
    pub requested_bytes: usize,
}

struct Attachment {
    handle: TerminalHandle,
    profile: String,
    request_id: String,
    size: TerminalSize,
    input: u64,
    output: u64,
    output_floor: u64,
}

impl Attachment {
    fn new(snapshot: &TerminalSnapshot, output: u64) -> Self {
        Self {
            handle: snapshot.handle.clone(),
            profile: snapshot.profile.clone(),
            request_id: snapshot.open_request_id.clone(),
            size: snapshot.size,
            input: snapshot.input_offset,
            output,
            output_floor: snapshot.output_start,
        }
    }

    fn owns(&self, snapshot: &TerminalSnapshot) -> bool {
        self.handle == snapshot.handle
            && self.profile == snapshot.profile
            && self.request_id == snapshot.open_request_id
    }
}

enum Pending {
    List,
    Open {
        request_id: String,
        profile: String,
        size: TerminalSize,
    },
    Attach {
        handle: TerminalHandle,
        output_offset: u64,
    },
    Resize(TerminalSize),
    Detach(TerminalHandle),
    Close(TerminalHandle),
    Status(TerminalHandle),
    Input {
        start: u64,
        end: u64,
    },
}

/// One independently authenticated terminal socket with at most one writer.
/// Dropping the connection releases the socket and its server attachment.
/// Drive `next_event` while attached and after each operation submission.
pub struct TerminalConnection<S = UpgradedIo> {
    socket: Option<WebSocketStream<S>>,
    disconnect_reason: Disconnect,
    authenticated_node: NodeId,
    version: TerminalVersion,
    profiles: Vec<TerminalProfileInfo>,
    limits: TerminalLimits,
    attached: Option<Attachment>,
    pending: VecDeque<(Pending, Instant)>,
    partial_input_receipt: Option<PartialInputReceipt>,
    /// Age since the handshake and traffic of both directions.
    budget: Arc<Renewal>,
    /// The hard limit applies only while a driver owns the renewal.
    limited: bool,
    /// Events received during a handover, returned before anything newer.
    held: VecDeque<TerminalEvent>,
    #[cfg(feature = "onion")]
    route: Option<crate::ChannelLiveness>,
    #[cfg(feature = "onion")]
    managed_route_record: Option<harw_protocol::onion_rollover::Digest>,
    #[cfg(feature = "onion")]
    _rollover: Option<(
        std::sync::Arc<crate::rollover::MountedRollover>,
        std::sync::Arc<crate::rollover::RolloverMonitor>,
    )>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TerminalConnection<S> {
    pub(crate) async fn negotiate(
        mut socket: WebSocketStream<S>,
        authenticated_node: NodeId,
        version: TerminalVersion,
    ) -> Result<Self, TerminalError> {
        let budget = Arc::new(Renewal::new(RenewalLimits::DEFAULT));
        let message = encode(&Client::Hello {
            feature: version.feature().into(),
        })?;
        socket
            .send(message)
            .await
            .map_err(|_| TerminalError::Disconnected(Disconnect::Transport))?;
        while let Some(Ok(message)) = socket.next().await {
            match message {
                Message::Text(text) => match Server::decode(text.as_bytes()) {
                    Ok(Server::Ready {
                        feature,
                        profiles,
                        limits,
                    }) if feature == version.feature() && valid_ready(&profiles, limits) => {
                        return Ok(Self {
                            socket: Some(socket),
                            disconnect_reason: Disconnect::Transport,
                            authenticated_node,
                            version,
                            profiles,
                            limits,
                            attached: None,
                            pending: VecDeque::new(),
                            partial_input_receipt: None,
                            budget,
                            limited: false,
                            held: VecDeque::new(),
                            #[cfg(feature = "onion")]
                            route: None,
                            #[cfg(feature = "onion")]
                            managed_route_record: None,
                            #[cfg(feature = "onion")]
                            _rollover: None,
                        });
                    }
                    Ok(Server::Error { code }) => return Err(TerminalError::Refused(code)),
                    _ => return Err(TerminalError::Disconnected(Disconnect::Protocol)),
                },
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => break,
                _ => return Err(TerminalError::Disconnected(Disconnect::Protocol)),
            }
        }
        Err(TerminalError::Disconnected(Disconnect::Transport))
    }

    #[cfg(feature = "onion")]
    pub(crate) fn retain_route(
        &mut self,
        route: crate::ChannelLiveness,
        record: harw_protocol::onion_rollover::Digest,
    ) {
        self.route = Some(route);
        self.managed_route_record = Some(record);
    }

    /// Signed active locator record selected for this authenticated terminal socket.
    #[must_use]
    pub fn managed_route_record(&self) -> Option<harw_protocol::onion_rollover::Digest> {
        #[cfg(feature = "onion")]
        {
            self.managed_route_record
        }
        #[cfg(not(feature = "onion"))]
        {
            None
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) fn monitor_rollover(
        &mut self,
        owner: std::sync::Arc<crate::rollover::MountedRollover>,
    ) {
        let monitor = owner.monitor_session();
        self._rollover = Some((owner, monitor));
    }

    /// Whether this connection's managed carrier has retired.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn route_retired(&self) -> bool {
        self.route
            .as_ref()
            .is_some_and(crate::ChannelLiveness::is_retired)
    }

    #[must_use]
    pub fn authenticated_node(&self) -> &NodeId {
        &self.authenticated_node
    }

    #[must_use]
    pub fn profiles(&self) -> &[TerminalProfileInfo] {
        &self.profiles
    }

    #[must_use]
    pub const fn limits(&self) -> TerminalLimits {
        self.limits
    }

    /// Whether this host can start a terminal in a chosen folder.
    #[must_use]
    pub fn supports_directory(&self) -> bool {
        self.version.at_least(TerminalVersion::V3)
    }

    /// The next received output offset. Resume only from what you rendered.
    #[must_use]
    pub fn output_offset(&self) -> Option<u64> {
        self.attached.as_ref().map(|attachment| attachment.output)
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[must_use]
    pub fn partial_input_receipt(&self) -> Option<PartialInputReceipt> {
        self.partial_input_receipt
    }

    pub async fn begin_list(&mut self) -> Result<(), TerminalError> {
        self.control(Client::List, Pending::List).await
    }

    #[cfg(feature = "onion")]
    pub(crate) async fn lookup_saved_open(
        &mut self,
        request_id: &str,
        profile: &TerminalProfileInfo,
    ) -> Result<Option<TerminalSnapshot>, TerminalError> {
        if !valid_id(request_id) {
            return Err(TerminalError::Invalid);
        }
        if !self.profiles().contains(profile) {
            return Err(TerminalError::Refused(Refusal::Denied));
        }
        self.begin_list().await?;
        match self.next_event().await? {
            TerminalEvent::Listed(sessions) => Ok(sessions
                .into_iter()
                .find(|row| row.open_request_id == request_id && row.profile == profile.id)),
            TerminalEvent::Refused(code) => Err(TerminalError::Refused(code)),
            _ => Err(TerminalError::Disconnected(Disconnect::Protocol)),
        }
    }

    /// Sends the single Open attempt. An older host cannot start in a chosen
    /// folder. That is refused here, and the intent stays unattempted.
    pub async fn begin_open(&mut self, intent: &mut OpenIntent) -> Result<(), TerminalError> {
        self.require_idle()?;
        self.require_unattached()?;
        if intent.attempted {
            return Err(TerminalError::Invalid);
        }
        if !self
            .profiles
            .iter()
            .any(|profile| profile.id == intent.profile)
        {
            return Err(TerminalError::Refused(Refusal::Denied));
        }
        if intent.directory.is_some() && !self.supports_directory() {
            return Err(TerminalError::Refused(Refusal::UpdateRequired));
        }
        let request_id = intent.request_id.clone();
        let profile = intent.profile.clone();
        let size = intent.size;
        let control = match &intent.directory {
            Some(directory) => Client::OpenIn {
                request_id: request_id.clone(),
                profile: profile.clone(),
                size,
                directory: directory.clone(),
            },
            None => Client::Open {
                request_id: request_id.clone(),
                profile: profile.clone(),
                size,
            },
        };
        let message = encode(&control)?;
        intent.attempted = true;
        self.send(
            message,
            Pending::Open {
                request_id,
                profile,
                size,
            },
        )
        .await
    }

    pub async fn begin_attach(
        &mut self,
        handle: &TerminalHandle,
        output_offset: u64,
    ) -> Result<(), TerminalError> {
        self.require_unattached()?;
        if !handle.is_valid() || handle.epoch == u64::MAX {
            return Err(TerminalError::Invalid);
        }
        self.control(
            Client::Attach {
                handle: handle.clone(),
                output_offset,
            },
            Pending::Attach {
                handle: handle.clone(),
                output_offset,
            },
        )
        .await
    }

    pub async fn begin_resize(&mut self, size: TerminalSize) -> Result<(), TerminalError> {
        self.attachment()?;
        size.validate().map_err(|_| TerminalError::Invalid)?;
        self.control(Client::Resize { size }, Pending::Resize(size))
            .await
    }

    /// Since v2 a resize can sit behind input already sent on this writer. Leave
    /// room for a following keystroke and allow at most one pending resize.
    #[must_use]
    pub fn can_send_immediate_resize(&self) -> bool {
        self.version.at_least(TerminalVersion::V2)
            && self.socket.is_some()
            && self.attached.is_some()
            && !self.pending.is_empty()
            && self.pending.len() < MAX_IN_FLIGHT_INPUT - 1
            && self.pending.iter().all(|(item, _)| {
                matches!(item,
                    Pending::Input { start, end } if end - start <= IMMEDIATE_INPUT_BYTES as u64
                )
            })
    }

    /// Sends one resize behind outstanding short input on the same socket, since v2.
    pub async fn send_immediate_resize(&mut self, size: TerminalSize) -> Result<(), TerminalError> {
        if !self.can_send_immediate_resize() {
            return Err(TerminalError::Pending);
        }
        size.validate().map_err(|_| TerminalError::Invalid)?;
        self.send(encode(&Client::Resize { size })?, Pending::Resize(size))
            .await
    }

    pub async fn begin_detach(&mut self) -> Result<(), TerminalError> {
        let handle = self.attachment()?.handle.clone();
        self.control(Client::Detach, Pending::Detach(handle)).await
    }

    /// Closes an exact handle on an administrative socket with no attachment.
    pub async fn begin_close(&mut self, handle: &TerminalHandle) -> Result<(), TerminalError> {
        self.require_unattached()?;
        if !handle.is_valid() {
            return Err(TerminalError::Invalid);
        }
        self.control(
            Client::Close {
                handle: handle.clone(),
            },
            Pending::Close(handle.clone()),
        )
        .await
    }

    /// Looks up a handle on an administrative socket, also accepting an old epoch.
    pub async fn begin_status(&mut self, handle: &TerminalHandle) -> Result<(), TerminalError> {
        self.require_unattached()?;
        if !handle.is_valid() {
            return Err(TerminalError::Invalid);
        }
        self.control(
            Client::Status {
                handle: handle.clone(),
            },
            Pending::Status(handle.clone()),
        )
        .await
    }

    /// Submits one new input block. The peer's event reports the consumed prefix.
    /// The socket never retains a block for retransmission.
    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<(), TerminalError> {
        self.require_idle()?;
        let start = self.attachment()?.input;
        self.send_input_at(start, bytes).await
    }

    /// Whether short keystrokes can follow earlier input or, since v2,
    /// a resize without waiting for its reply.
    #[must_use]
    pub fn can_send_immediate_input(&self, len: usize) -> bool {
        len > 0
            && len <= IMMEDIATE_INPUT_BYTES
            && len <= self.limits.max_block_bytes as usize
            && self.pending.len() < MAX_IN_FLIGHT_INPUT
            && self.socket.is_some()
            && self.attached.is_some()
            && match self.pending.back() {
                None => true,
                Some((Pending::Input { start, end }, _)) => {
                    self.version.at_least(TerminalVersion::V2)
                        && end - start <= IMMEDIATE_INPUT_BYTES as u64
                }
                // Since v2 the resize result is exact. A resize cannot change the
                // consumed input offset, and the listener replies in order.
                Some((Pending::Resize(_), _)) => self.version.at_least(TerminalVersion::V2),
                _ => false,
            }
    }

    /// Sends short input without waiting for the previous receipt. The host
    /// rejects subsequent offsets if an earlier block was accepted only in part.
    /// A discontinuity closes this connection, and input is never retransmitted.
    pub async fn send_immediate_input(&mut self, bytes: &[u8]) -> Result<(), TerminalError> {
        if !self.can_send_immediate_input(bytes.len()) {
            return Err(TerminalError::Pending);
        }
        let start = self
            .pending
            .iter()
            .rev()
            .find_map(|(item, _)| match item {
                Pending::Input { end, .. } => Some(*end),
                _ => None,
            })
            .unwrap_or(self.attachment()?.input);
        self.send_input_at(start, bytes).await
    }

    async fn send_input_at(&mut self, start: u64, bytes: &[u8]) -> Result<(), TerminalError> {
        if bytes.len() > self.limits.max_block_bytes as usize {
            return Err(TerminalError::Invalid);
        }
        let end =
            next_block_offset(start, start, bytes.len()).map_err(|_| TerminalError::Invalid)?;
        let payload = TerminalBlock {
            offset: start,
            bytes: bytes.to_vec(),
        }
        .encode()
        .map_err(|_| TerminalError::Invalid)?;
        self.send(
            Message::Binary(payload.into()),
            Pending::Input { start, end },
        )
        .await
    }

    /// Reads the next reply, output block, or state transition. The read can be
    /// cancelled while waiting, including by a local keyboard/resize event.
    /// A closed socket with a pending operation always reports an unknown outcome.
    pub async fn next_event(&mut self) -> Result<TerminalEvent, TerminalError> {
        if let Some(event) = self.held.pop_front() {
            return Ok(event);
        }
        self.receive().await
    }

    /// Reads from the socket only. It never sends, so it stays cancel-safe.
    async fn receive(&mut self) -> Result<TerminalEvent, TerminalError> {
        let budget = Arc::clone(&self.budget);
        let limited = self.limited;
        loop {
            #[cfg(feature = "onion")]
            if self.route_retired() {
                return Err(self.end(Disconnect::Unavailable));
            }
            let Some(socket) = self.socket.as_mut() else {
                return Err(self.end(self.disconnect_reason));
            };
            let deadline = self.pending.front().map(|(_, deadline)| *deadline);
            let read = tokio::select! {
                biased;
                () = async {
                    if limited {
                        budget.expired().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => Err(Disconnect::Renewal),
                read = async {
                    match deadline {
                        Some(deadline) => timeout_at(deadline, socket.next())
                            .await
                            .map_err(|_| Disconnect::Timeout),
                        None => Ok(socket.next().await),
                    }
                } => read,
            };
            let message = match read {
                Ok(message) => message,
                Err(reason) => return Err(self.end(reason)),
            };
            if let Some(Ok(message)) = &message {
                budget.record(application_bytes(message));
            }
            #[cfg(feature = "onion")]
            if self.route_retired() {
                return Err(self.end(Disconnect::Unavailable));
            }
            let event = match message {
                Some(Ok(Message::Text(text))) => match Server::decode(text.as_bytes()) {
                    Ok(control) => self.on_control(control),
                    Err(_) => Err(Disconnect::Protocol),
                },
                Some(Ok(Message::Binary(bytes))) => self.on_output(&bytes),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(Some(frame))))
                    if u16::from(frame.code)
                        == harw_session_ws::codec::CloseReason::Revoked.code() =>
                {
                    Err(Disconnect::Denied)
                }
                Some(Ok(Message::Frame(_))) => Err(Disconnect::Protocol),
                _ => Err(Disconnect::Transport),
            };
            return event.map_err(|reason| self.end(reason));
        }
    }

    fn require_idle(&self) -> Result<(), TerminalError> {
        if !self.pending.is_empty() {
            return Err(TerminalError::Pending);
        }
        if self.socket.is_none() {
            return Err(TerminalError::Disconnected(self.disconnect_reason));
        }
        Ok(())
    }

    fn require_unattached(&self) -> Result<(), TerminalError> {
        if self.attached.is_some() {
            return Err(TerminalError::Attachment);
        }
        Ok(())
    }

    fn attachment(&self) -> Result<&Attachment, TerminalError> {
        self.attached.as_ref().ok_or(TerminalError::Attachment)
    }

    fn end(&mut self, reason: Disconnect) -> TerminalError {
        self.socket = None;
        self.disconnect_reason = reason;
        self.attached = None;
        if !std::mem::take(&mut self.pending).is_empty() {
            TerminalError::OutcomeUnknown(reason)
        } else {
            TerminalError::Disconnected(reason)
        }
    }

    async fn control(&mut self, value: Client, pending: Pending) -> Result<(), TerminalError> {
        self.require_idle()?;
        self.send(encode(&value)?, pending).await
    }

    async fn send(&mut self, message: Message, pending: Pending) -> Result<(), TerminalError> {
        #[cfg(feature = "onion")]
        if self.route_retired() {
            return Err(self.end(Disconnect::Unavailable));
        }
        // This message was not sent. Only earlier pending work is unknown.
        if self.limited && self.budget.expired().now_or_never().is_some() {
            return Err(self.end(Disconnect::Renewal));
        }
        let mut socket = self
            .socket
            .take()
            .ok_or(TerminalError::Disconnected(self.disconnect_reason))?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let write_deadline = self.pending.front().map_or(deadline, |(_, oldest)| *oldest);
        self.budget.record(application_bytes(&message));
        self.pending.push_back((pending, deadline));
        // If a caller drops this future after the send starts, its socket is
        // dropped too. Reusing the sink could flush an ambiguous buffered frame.
        let result = timeout_at(write_deadline, socket.send(message)).await;
        #[cfg(feature = "onion")]
        if self.route_retired() {
            return Err(self.end(Disconnect::Unavailable));
        }
        match result {
            Ok(Ok(())) => {
                self.socket = Some(socket);
                Ok(())
            }
            Ok(Err(_)) => Err(self.end(Disconnect::Transport)),
            Err(_) => Err(self.end(Disconnect::Timeout)),
        }
    }

    fn on_output(&mut self, bytes: &[u8]) -> Result<TerminalEvent, Disconnect> {
        let attachment = self.attached.as_mut().ok_or(Disconnect::Protocol)?;
        let block = TerminalBlock::decode(bytes).map_err(|_| Disconnect::Protocol)?;
        if attachment.output < attachment.output_floor
            || block.bytes.len() > self.limits.max_block_bytes as usize
        {
            return Err(Disconnect::Protocol);
        }
        attachment.output = next_block_offset(attachment.output, block.offset, block.bytes.len())
            .map_err(|_| Disconnect::Protocol)?;
        Ok(TerminalEvent::Output(block))
    }

    fn on_control(&mut self, control: Server) -> Result<TerminalEvent, Disconnect> {
        match control {
            Server::OutputGap { from, to } => {
                let attachment = self.attached.as_mut().ok_or(Disconnect::Protocol)?;
                if to < attachment.output_floor {
                    return Err(Disconnect::Protocol);
                }
                attachment.output =
                    cursor::gap(attachment.output, from, to).map_err(|_| Disconnect::Protocol)?;
                return Ok(TerminalEvent::OutputGap { from, to });
            }
            Server::Status { ref session } if self.attached.is_some() => {
                let attachment = self.attached.as_ref().ok_or(Disconnect::Protocol)?;
                if !valid_snapshot(session)
                    || !attachment.owns(session)
                    || !is_final(session.state)
                    || session.output_end != attachment.output
                {
                    return Err(Disconnect::Protocol);
                }
                self.attached = None;
                return Ok(TerminalEvent::State(session.clone()));
            }
            Server::Error {
                code: Refusal::Denied,
            } => return Err(Disconnect::Denied),
            _ => {}
        }
        let (pending, _) = self.pending.front().ok_or(Disconnect::Protocol)?;
        let later_input = self
            .pending
            .iter()
            .skip(1)
            .any(|(item, _)| matches!(item, Pending::Input { .. }));
        let event = match (pending, control) {
            (Pending::List, Server::Listed { sessions }) if valid_list(&sessions) => {
                TerminalEvent::Listed(sessions)
            }
            (
                Pending::Open {
                    request_id,
                    profile,
                    size,
                },
                Server::Opened { session },
            ) if valid_snapshot(&session)
                && &session.open_request_id == request_id
                && &session.profile == profile
                && session.size == *size
                && session.handle.epoch == 1
                && session.input_offset == 0
                && session.state == TerminalState::Attached =>
            {
                self.attached = Some(Attachment::new(&session, 0));
                TerminalEvent::Opened(session)
            }
            (
                Pending::Open {
                    request_id,
                    profile,
                    ..
                },
                Server::Status { session },
            ) if valid_snapshot(&session)
                && &session.open_request_id == request_id
                && &session.profile == profile =>
            {
                TerminalEvent::OpenReceipt(session)
            }
            (
                Pending::Attach {
                    handle,
                    output_offset,
                },
                Server::Attached { session },
            ) if valid_snapshot(&session)
                && session.handle.id == handle.id
                && session.handle.epoch == handle.epoch + 1
                && session.state == TerminalState::Attached
                && *output_offset <= session.output_end =>
            {
                self.attached = Some(Attachment::new(&session, *output_offset));
                TerminalEvent::Attached(session)
            }
            (Pending::Resize(requested), Server::Resized { size }) if *requested == size => {
                self.attached.as_mut().ok_or(Disconnect::Protocol)?.size = size;
                TerminalEvent::Resized(size)
            }
            (
                Pending::Resize(expected),
                Server::ResizeRefused {
                    requested,
                    unchanged,
                },
            ) if self.version.at_least(TerminalVersion::V2)
                && *expected == requested
                && self
                    .attached
                    .as_ref()
                    .is_some_and(|attached| attached.size == unchanged) =>
            {
                TerminalEvent::ResizeRefused(requested)
            }
            (Pending::Detach(handle), Server::Detached { session })
                if valid_snapshot(&session)
                    && &session.handle == handle
                    && session.state != TerminalState::Attached =>
            {
                self.attached = None;
                TerminalEvent::Detached(session)
            }
            (Pending::Close(handle), Server::Status { session })
                if valid_snapshot(&session)
                    && &session.handle == handle
                    && (session.state == TerminalState::Closing || is_final(session.state)) =>
            {
                TerminalEvent::Status(session)
            }
            (Pending::Status(handle), Server::Status { session })
                if valid_snapshot(&session)
                    && session.handle.id == handle.id
                    && session.handle.epoch >= handle.epoch =>
            {
                TerminalEvent::Status(session)
            }
            (Pending::Input { start, end }, Server::InputConsumed { offset }) => {
                let bytes =
                    cursor::consumed(*start, *end, offset).map_err(|_| Disconnect::Protocol)?;
                let attachment = self.attached.as_mut().ok_or(Disconnect::Protocol)?;
                attachment.input = offset;
                if offset != *end && later_input {
                    self.partial_input_receipt = Some(PartialInputReceipt {
                        offset,
                        consumed_bytes: bytes,
                        requested_bytes: usize::try_from(end - start)
                            .map_err(|_| Disconnect::Protocol)?,
                    });
                    return Err(Disconnect::Unavailable);
                }
                TerminalEvent::InputConsumed { offset, bytes }
            }
            (
                Pending::Open { .. } | Pending::Close(_),
                Server::Error {
                    code: Refusal::Unavailable,
                },
            ) => {
                return Err(Disconnect::Unavailable);
            }
            // Generic failures are also sent asynchronously by the route or
            // output loop. They do not prove that the resize was refused.
            (Pending::Resize(_), Server::Error { .. }) => return Err(Disconnect::Unavailable),
            (
                Pending::Input { .. },
                Server::Error {
                    code: Refusal::Backpressure,
                },
            ) if !later_input => TerminalEvent::Refused(Refusal::Backpressure),
            // The wire has no response ID. An asynchronous failure could
            // have arrived before the server processed this input block.
            (Pending::Input { .. }, Server::Error { .. }) => {
                return Err(Disconnect::Unavailable);
            }
            (_, Server::Error { code }) if code != Refusal::Backpressure => {
                TerminalEvent::Refused(code)
            }
            _ => return Err(Disconnect::Protocol),
        };
        self.pending.pop_front();
        Ok(event)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> TerminalConnection<S> {
    /// Makes the caller the owner of this attachment's renewal and applies the
    /// hard limit from now on. `dial` opens a fresh connection to the same
    /// pinned host with the ordinary authentication and grant checks. After an
    /// attach to another terminal, call this again for the new attachment.
    ///
    /// # Errors
    /// Nothing is attached, or the attached profile was not offered here.
    pub fn renew_with<F, Fut, E>(&mut self, dial: F) -> Result<TerminalRenewal<S>, TerminalError>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<TerminalConnection<S>, E>> + Send + 'static,
        E: 'static,
    {
        let attachment = self.attachment()?;
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == attachment.profile)
            .ok_or(TerminalError::Invalid)?;
        let writer = renewal::Writer {
            node: self.authenticated_node.clone(),
            version: self.version,
            max_block_bytes: self.limits.max_block_bytes,
            profile: profile.clone(),
            handle: attachment.handle.clone(),
            request_id: attachment.request_id.clone(),
        };
        self.limited = true;
        Ok(TerminalRenewal::new(dial, Arc::clone(&self.budget), writer))
    }

    /// Moves the attachment to the prepared successor. `Some` is the new
    /// generation, and this value then drives the new socket. `None` means that
    /// nothing moved: keep driving as before, because an operation is pending,
    /// no successor is ready, or the terminal ended and `next_event` reports it.
    /// Drop this connection after such a final `State` event, because the answer
    /// to its detach may still be outstanding.
    ///
    /// Await it to its end, outside `select!`. Dropping it midway leaves the
    /// outcome of the detach unknown. Hold new input until it returns; input,
    /// resize, open and close are never repeated here. Output received during
    /// the handover comes first from `next_event`, so none is lost or repeated.
    ///
    /// # Errors
    /// This connection has ended. The terminal normally stays detached on its
    /// host for its grace period, but the client has not confirmed that. Look
    /// up its status on a fresh connection before attaching again.
    pub async fn hand_over(
        &mut self,
        renewal: &mut TerminalRenewal<S>,
    ) -> Result<Option<TerminalSnapshot>, TerminalError> {
        let Some(attachment) = &self.attached else {
            return Ok(None);
        };
        if !self.pending.is_empty() || self.socket.is_none() {
            return Ok(None);
        }
        let mut offset = attachment.output;
        let same_writer = attachment.handle == renewal.writer.handle;
        let Some(mut next) = renewal.next.take() else {
            return Ok(None);
        };
        // An idle successor has nothing to report. Anything it returns now
        // means that its socket or route ended since the check.
        if !same_writer || next.receive().now_or_never().is_some() {
            renewal.budget.failed();
            return Ok(None);
        }

        self.begin_detach().await?;
        let mut held = 0_usize;
        let detached = loop {
            let event = self.receive().await?;
            match event {
                TerminalEvent::Output(ref block) => {
                    held = held.saturating_add(block.bytes.len());
                    offset = block.offset.saturating_add(block.bytes.len() as u64);
                }
                TerminalEvent::OutputGap { to, .. } => offset = to,
                TerminalEvent::State(_) => {
                    self.held.push_back(event);
                    return Ok(None);
                }
                TerminalEvent::Detached(snapshot) => break snapshot,
                // The host may already have released the writer.
                TerminalEvent::Refused(_) => return Err(self.end(Disconnect::Unavailable)),
                _ => return Err(self.end(Disconnect::Protocol)),
            }
            held = held.saturating_add(std::mem::size_of::<TerminalEvent>());
            if held > MAX_HELD_OUTPUT {
                return Err(self.end(Disconnect::Protocol));
            }
            self.held.push_back(event);
        };
        if is_final(detached.state) {
            // The program ended before the detach. The host has then already
            // discarded any output that was not sent.
            if detached.output_end > offset {
                self.held.push_back(TerminalEvent::OutputGap {
                    from: offset,
                    to: detached.output_end,
                });
            }
            self.held.push_back(TerminalEvent::State(detached));
            return Ok(None);
        }

        // Exactly one attempt. A lost reply leaves the new generation unknown.
        let attached = match next.begin_attach(&detached.handle, offset).await {
            Ok(()) => next.next_event().await,
            Err(error) => Err(error),
        };
        let error = match attached {
            Ok(TerminalEvent::Attached(snapshot)) if renewal.writer.opened(&snapshot) => {
                next.limited = true;
                next.held = std::mem::take(&mut self.held);
                renewal.budget = Arc::clone(&next.budget);
                renewal.writer.handle = snapshot.handle.clone();
                renewal.writer.version = next.version;
                // Only now the old socket is dropped.
                *self = next;
                return Ok(Some(snapshot));
            }
            Ok(TerminalEvent::Refused(code)) => {
                self.end(Disconnect::Unavailable);
                return Err(TerminalError::Refused(code));
            }
            Ok(_) => TerminalError::Disconnected(Disconnect::Protocol),
            Err(error) => error,
        };
        self.end(match error {
            TerminalError::Disconnected(reason) | TerminalError::OutcomeUnknown(reason) => reason,
            _ => Disconnect::Protocol,
        });
        Err(error)
    }
}

fn encode(control: &Client) -> Result<Message, TerminalError> {
    let encoded = serde_json::to_string(control).map_err(|_| TerminalError::Invalid)?;
    if encoded.len() > MAX_TERMINAL_CONTROL_BYTES {
        return Err(TerminalError::Invalid);
    }
    Ok(Message::Text(encoded.into()))
}

fn valid_ready(profiles: &[TerminalProfileInfo], limits: TerminalLimits) -> bool {
    (1..=MAX_TERMINAL_BLOCK_BYTES as u32).contains(&limits.max_block_bytes)
        && limits.output_buffer_bytes > 0
        && !profiles.is_empty()
        && profiles.iter().enumerate().all(|(index, profile)| {
            valid_label(&profile.id)
                && valid_label(&profile.account)
                && !profiles[..index]
                    .iter()
                    .any(|previous| previous.id == profile.id)
        })
}

fn valid_label(label: &str) -> bool {
    (1..=64).contains(&label.len())
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_list(sessions: &[TerminalSnapshot]) -> bool {
    sessions.iter().enumerate().all(|(index, session)| {
        valid_snapshot(session)
            && !sessions[..index].iter().any(|previous| {
                previous.handle.id == session.handle.id
                    || previous.open_request_id == session.open_request_id
            })
    })
}

fn valid_snapshot(snapshot: &TerminalSnapshot) -> bool {
    snapshot.handle.is_valid()
        && valid_id(&snapshot.open_request_id)
        && valid_label(&snapshot.profile)
        && snapshot.size.validate().is_ok()
        && snapshot.output_start <= snapshot.output_end
}

fn is_final(state: TerminalState) -> bool {
    matches!(
        state,
        TerminalState::Exited | TerminalState::Revoked | TerminalState::Lost
    )
}

#[cfg(test)]
mod tests;
