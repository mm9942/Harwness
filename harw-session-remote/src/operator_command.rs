//! Single-attempt operator command connections. No session frames are used.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::UpgradedIo;
use harw_protocol::operator_command::{Client, MAX_CONTROL_BYTES, MAX_PROFILES, Server, decode};
use harw_session_ws::{Message, WebSocketStream};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

pub use harw_protocol::operator_command::{
    Channel, CommandSpec, CommandState, CommandStatus, OutputBlock, ProfileInfo, Receipt, Refusal,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(8);
const STREAM_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CommandError {
    #[error("invalid or already attempted operator command operation")]
    Invalid,
    #[error("could not generate an operator command request ID")]
    Random,
    #[error("operator command server refused the operation: {0:?}")]
    Refused(Refusal),
    #[error("operator command connection ended")]
    Transport,
    #[error("operator command reply exceeded its deadline")]
    Timeout,
    #[error("invalid operator command reply")]
    Protocol,
    #[error(
        "operator command stream access withdrawn; inspect the original receipt for the outcome"
    )]
    StreamDenied,
    #[error("operator command outcome is unknown; inspect the original receipt on the same target")]
    OutcomeUnknown,
}

/// A prepared intent consumes its only submission attempt before sending.
#[derive(Debug)]
pub struct Intent {
    spec: CommandSpec,
    receipt: Receipt,
    attempted: bool,
}

impl Intent {
    pub fn new(
        node: NodeId,
        profile: String,
        cwd: String,
        argv: Vec<String>,
    ) -> Result<Self, CommandError> {
        let spec = CommandSpec {
            node,
            profile,
            cwd,
            argv,
        };
        let digest = spec.digest().map_err(|_| CommandError::Invalid)?;
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| CommandError::Random)?;
        Ok(Self {
            spec,
            receipt: Receipt {
                request_id: hex::encode(id),
                digest,
            },
            attempted: false,
        })
    }

    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
    Output(OutputBlock),
    Finished(CommandStatus),
}

struct Tracking {
    status: CommandStatus,
    stdout: u64,
    stderr: u64,
}

pub struct Connection<S = UpgradedIo> {
    socket: WebSocketStream<S>,
    node: NodeId,
    profiles: Vec<ProfileInfo>,
    used: bool,
    tracking: Option<Tracking>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub(crate) async fn negotiate(
        socket: WebSocketStream<S>,
        node: NodeId,
    ) -> Result<Self, CommandError> {
        let mut conn = Self {
            socket,
            node,
            profiles: Vec::new(),
            used: false,
            tracking: None,
        };
        conn.send(Client::Hello).await?;
        match conn.control().await? {
            Server::Ready { profiles }
                if profiles.len() <= MAX_PROFILES
                    && profiles.iter().enumerate().all(|(i, profile)| {
                        profile.is_valid()
                            && !profiles[..i].iter().any(|other| other.id == profile.id)
                    }) =>
            {
                conn.profiles = profiles;
                Ok(conn)
            }
            Server::Error { code } => Err(CommandError::Refused(code)),
            _ => Err(CommandError::Protocol),
        }
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }

    pub fn profiles(&self) -> &[ProfileInfo] {
        &self.profiles
    }

    pub fn is_streaming(&self) -> bool {
        self.tracking.is_some()
    }

    pub async fn submit(&mut self, intent: &mut Intent) -> Result<CommandStatus, CommandError> {
        if self.used
            || intent.attempted
            || intent.spec.node != self.node
            || !self
                .profiles
                .iter()
                .any(|profile| profile.matches(&intent.spec))
        {
            return Err(CommandError::Invalid);
        }
        self.used = true;
        intent.attempted = true;
        self.send(Client::Submit {
            spec: intent.spec.clone(),
            receipt: intent.receipt.clone(),
        })
        .await
        .map_err(|_| CommandError::OutcomeUnknown)?;
        match self
            .control()
            .await
            .map_err(|_| CommandError::OutcomeUnknown)?
        {
            Server::Submitted { status, streaming }
                if status.is_valid()
                    && status.receipt == intent.receipt
                    && status.profile == intent.spec.profile
                    && status.cwd == intent.spec.cwd
                    && (!streaming
                        || (status.state == CommandState::Pending
                            && status.stdout_bytes == 0
                            && status.stderr_bytes == 0)) =>
            {
                if streaming {
                    self.tracking = Some(Tracking {
                        status: status.clone(),
                        stdout: 0,
                        stderr: 0,
                    });
                }
                Ok(status)
            }
            Server::Error { code } => Err(CommandError::Refused(code)),
            _ => Err(CommandError::OutcomeUnknown),
        }
    }

    pub async fn status(&mut self, receipt: &Receipt) -> Result<CommandStatus, CommandError> {
        self.receipt_operation(receipt, false).await
    }

    pub async fn cancel(&mut self, receipt: &Receipt) -> Result<CommandStatus, CommandError> {
        self.receipt_operation(receipt, true).await
    }

    async fn receipt_operation(
        &mut self,
        receipt: &Receipt,
        cancel: bool,
    ) -> Result<CommandStatus, CommandError> {
        if self.used || !receipt.is_valid() {
            return Err(CommandError::Invalid);
        }
        self.used = true;
        let request = if cancel {
            Client::Cancel {
                receipt: receipt.clone(),
            }
        } else {
            Client::Status {
                receipt: receipt.clone(),
            }
        };
        let ambiguous = |error| {
            if cancel {
                CommandError::OutcomeUnknown
            } else {
                error
            }
        };
        self.send(request).await.map_err(ambiguous)?;
        match self.control().await.map_err(ambiguous)? {
            Server::Status { status } if status.is_valid() && &status.receipt == receipt => {
                Ok(status)
            }
            // The broker can set its live cancellation flag before a later
            // journal write fails. A generic refusal cannot establish that
            // a submitted cancellation had no effect.
            Server::Error { code } => Err(ambiguous(CommandError::Refused(code))),
            _ => Err(ambiguous(CommandError::Protocol)),
        }
    }

    pub async fn next_event(&mut self) -> Result<Event, CommandError> {
        if self.tracking.is_none() {
            return Err(CommandError::Invalid);
        }
        let input = self
            .receive(STREAM_TIMEOUT)
            .await
            .map_err(|_| CommandError::OutcomeUnknown);
        let result = input.and_then(|message| self.event(message));
        if result.is_err() || matches!(result, Ok(Event::Finished(_))) {
            self.tracking = None;
        }
        result
    }

    fn event(&mut self, message: Message) -> Result<Event, CommandError> {
        let track = self.tracking.as_mut().ok_or(CommandError::Invalid)?;
        let unknown = CommandError::OutcomeUnknown;
        match message {
            Message::Binary(bytes) => {
                let output = OutputBlock::decode(&bytes).map_err(|_| unknown)?;
                let offset = match output.channel {
                    Channel::Stdout => &mut track.stdout,
                    Channel::Stderr => &mut track.stderr,
                };
                if output.offset != *offset {
                    return Err(unknown);
                }
                *offset = output.end().ok_or(unknown)?;
                Ok(Event::Output(output))
            }
            Message::Text(text) => match decode(text.as_bytes()).map_err(|_| unknown)? {
                Server::Error {
                    code: Refusal::Denied,
                } => Err(CommandError::StreamDenied),
                Server::Finished { status }
                    if status.is_valid()
                        && status.receipt == track.status.receipt
                        && status.profile == track.status.profile
                        && status.cwd == track.status.cwd
                        && status.state.is_final()
                        && status.stdout_bytes == track.stdout
                        && status.stderr_bytes == track.stderr =>
                {
                    Ok(Event::Finished(status))
                }
                _ => Err(unknown),
            },
            _ => Err(unknown),
        }
    }

    async fn send(&mut self, request: Client) -> Result<(), CommandError> {
        let json = serde_json::to_string(&request).map_err(|_| CommandError::Protocol)?;
        if json.len() > MAX_CONTROL_BYTES {
            return Err(CommandError::Invalid);
        }
        timeout(
            CONTROL_TIMEOUT,
            self.socket.send(Message::Text(json.into())),
        )
        .await
        .map_err(|_| CommandError::Timeout)?
        .map_err(|_| CommandError::Transport)
    }

    async fn control(&mut self) -> Result<Server, CommandError> {
        match self.receive(CONTROL_TIMEOUT).await? {
            Message::Text(text) => decode(text.as_bytes()).map_err(|_| CommandError::Protocol),
            _ => Err(CommandError::Protocol),
        }
    }

    async fn receive(&mut self, deadline: Duration) -> Result<Message, CommandError> {
        timeout(deadline, async {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        self.socket
                            .flush()
                            .await
                            .map_err(|_| CommandError::Transport)?;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        return Err(CommandError::Transport);
                    }
                    Some(Ok(message)) => return Ok(message),
                }
            }
        })
        .await
        .map_err(|_| CommandError::Timeout)?
    }
}

#[cfg(test)]
mod tests;
