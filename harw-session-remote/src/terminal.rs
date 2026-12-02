//! The terminal v1 client. No terminal data crosses the session port.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::UpgradedIo;
use harw_protocol::terminal::{
    MAX_TERMINAL_BLOCK_BYTES, MAX_TERMINAL_CONTROL_BYTES, TERMINAL_FEATURE, TerminalBlock,
    TerminalClientControl as Client, TerminalServerControl as Server, next_block_offset,
};
use harw_session_ws::{Message, WebSocketStream};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, timeout_at};

pub use harw_protocol::terminal::{
    TerminalErrorCode as Refusal, TerminalHandle, TerminalLimits, TerminalProfileInfo,
    TerminalSize, TerminalSnapshot, TerminalState,
};

mod cursor;

const IMMEDIATE_INPUT_BYTES: usize = 512;
const MAX_IN_FLIGHT_INPUT: usize = 16;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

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
            attempted: false,
        })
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
    Detached(TerminalSnapshot),
    Status(TerminalSnapshot),
    State(TerminalSnapshot),
    Output(TerminalBlock),
    OutputGap { from: u64, to: u64 },
    InputConsumed { offset: u64, bytes: usize },
    Refused(Refusal),
}

struct Attachment {
    handle: TerminalHandle,
    profile: String,
    request_id: String,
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
    authenticated_node: NodeId,
    profiles: Vec<TerminalProfileInfo>,
    limits: TerminalLimits,
    attached: Option<Attachment>,
    pending: VecDeque<(Pending, Instant)>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TerminalConnection<S> {
    pub(crate) async fn negotiate(
        mut socket: WebSocketStream<S>,
        authenticated_node: NodeId,
    ) -> Result<Self, TerminalError> {
        let message = encode(&Client::Hello {
            feature: TERMINAL_FEATURE.into(),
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
                    }) if feature == TERMINAL_FEATURE && valid_ready(&profiles, limits) => {
                        return Ok(Self {
                            socket: Some(socket),
                            authenticated_node,
                            profiles,
                            limits,
                            attached: None,
                            pending: VecDeque::new(),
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

    /// The next received output offset. Resume only from what you rendered.
    #[must_use]
    pub fn output_offset(&self) -> Option<u64> {
        self.attached.as_ref().map(|attachment| attachment.output)
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub async fn begin_list(&mut self) -> Result<(), TerminalError> {
        self.control(Client::List, Pending::List).await
    }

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
        let request_id = intent.request_id.clone();
        let profile = intent.profile.clone();
        let size = intent.size;
        let control = Client::Open {
            request_id: request_id.clone(),
            profile: profile.clone(),
            size,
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

    /// Whether short keystrokes can be sent while earlier input is in flight.
    pub fn can_send_immediate_input(&self, len: usize) -> bool {
        len > 0
            && len <= IMMEDIATE_INPUT_BYTES
            && self.pending.len() < MAX_IN_FLIGHT_INPUT
            && self.socket.is_some()
            && self.attached.is_some()
            && match self.pending.back() {
                None => true,
                Some((Pending::Input { start, end }, _)) => {
                    end - start <= IMMEDIATE_INPUT_BYTES as u64
                }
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
        let start = match self.pending.back() {
            Some((Pending::Input { end, .. }, _)) => *end,
            _ => self.attachment()?.input,
        };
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
        loop {
            let Some(socket) = self.socket.as_mut() else {
                return Err(self.end(Disconnect::Transport));
            };
            let message = if let Some((_, deadline)) = self.pending.front() {
                match timeout_at(*deadline, socket.next()).await {
                    Ok(message) => message,
                    Err(_) => return Err(self.end(Disconnect::Timeout)),
                }
            } else {
                socket.next().await
            };
            let event = match message {
                Some(Ok(Message::Text(text))) => match Server::decode(text.as_bytes()) {
                    Ok(control) => self.on_control(control),
                    Err(_) => Err(Disconnect::Protocol),
                },
                Some(Ok(Message::Binary(bytes))) => self.on_output(&bytes),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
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
            return Err(TerminalError::Disconnected(Disconnect::Transport));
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
        let mut socket = self
            .socket
            .take()
            .ok_or(TerminalError::Disconnected(Disconnect::Transport))?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let write_deadline = self.pending.front().map_or(deadline, |(_, oldest)| *oldest);
        self.pending.push_back((pending, deadline));
        // If a caller drops this future after the send starts, its socket is
        // dropped too. Reusing the sink could flush an ambiguous buffered frame.
        match timeout_at(write_deadline, socket.send(message)).await {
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
                TerminalEvent::Resized(size)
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
                if offset != *end && self.pending.len() > 1 {
                    return Err(Disconnect::Unavailable);
                }
                let attachment = self.attached.as_mut().ok_or(Disconnect::Protocol)?;
                attachment.input = offset;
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
            (
                Pending::Input { .. },
                Server::Error {
                    code: Refusal::Backpressure,
                },
            ) if self.pending.len() == 1 => TerminalEvent::Refused(Refusal::Backpressure),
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
