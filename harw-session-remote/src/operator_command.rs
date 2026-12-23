//! Single-attempt operator command connections. No session frames are used.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::UpgradedIo;
use harw_protocol::fleet_process::ProcessOffer;
use harw_protocol::operator_command::{
    Client, Hello, MAX_CONTROL_BYTES, MAX_PROFILES, Server, decode,
};
use harw_session_ws::{Message, WebSocketStream};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

pub use harw_protocol::operator_command::{
    Channel, CommandSpec, CommandState, CommandStatus, ExpressionProfile, ExpressionSpec,
    OutputBlock, ProfileInfo, Receipt, Refusal,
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
        Ok(Self {
            spec,
            receipt: fresh_receipt(digest)?,
            attempted: false,
        })
    }

    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }
}

/// One reviewed shell expression. Like `Intent` it consumes its only
/// submission attempt before sending. Its Debug never shows the text.
#[derive(Debug)]
pub struct ExpressionIntent {
    spec: ExpressionSpec,
    receipt: Receipt,
    attempted: bool,
}

impl ExpressionIntent {
    /// Bind the exact text and folder to the profile that the human reviewed.
    pub fn new(
        node: NodeId,
        profile: &ExpressionProfile,
        cwd: String,
        expression: String,
    ) -> Result<Self, CommandError> {
        let spec = profile
            .spec(node, cwd, expression)
            .map_err(|_| CommandError::Invalid)?;
        let digest = spec.digest().map_err(|_| CommandError::Invalid)?;
        Ok(Self {
            spec,
            receipt: fresh_receipt(digest)?,
            attempted: false,
        })
    }

    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }
}

fn fresh_receipt(digest: [u8; 32]) -> Result<Receipt, CommandError> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| CommandError::Random)?;
    Ok(Receipt {
        request_id: hex::encode(id),
        digest,
    })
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
    expressions: Vec<ExpressionProfile>,
    used: bool,
    process: Option<ProcessOffer>,
    tracking: Option<Tracking>,
    route: Option<crate::ChannelLiveness>,
    #[cfg(feature = "onion")]
    _rollover: Option<(
        std::sync::Arc<crate::rollover::MountedRollover>,
        std::sync::Arc<crate::rollover::RolloverMonitor>,
    )>,
}

/// One submitted intent before the first receipt has been read. Dropping
/// this handle cannot retry the intent or release it for another submit.
#[must_use = "read the receipt or reconcile the original intent on a fresh connection"]
pub struct Submission<'a, S> {
    connection: &'a mut Connection<S>,
    intent: &'a Intent,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Submission<'_, S> {
    /// Read the acknowledgement without sending another request.
    pub async fn finish(self) -> Result<CommandStatus, CommandError> {
        self.connection
            .read_submitted(
                &self.intent.receipt,
                &self.intent.spec.profile,
                &self.intent.spec.cwd,
                CONTROL_TIMEOUT,
            )
            .await
    }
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
            expressions: Vec::new(),
            used: false,
            process: None,
            tracking: None,
            route: None,
            #[cfg(feature = "onion")]
            _rollover: None,
        };
        // An older service reads this as its plain hello and answers `Ready`.
        let hello = serde_json::to_string(&Hello::with_shell_expressions())
            .map_err(|_| CommandError::Protocol)?;
        conn.send_text(hello).await?;
        let (profiles, expressions) = match conn.control().await? {
            Server::Ready { profiles } => (profiles, Vec::new()),
            Server::ExpressionReadyV1 {
                profiles,
                expressions,
            } => (profiles, expressions),
            Server::Error { code } => return Err(CommandError::Refused(code)),
            _ => return Err(CommandError::Protocol),
        };
        // Fixed and expression profiles share one ID space.
        let fixed = profiles.iter().map(|row| (&row.id, row.is_valid()));
        let shell = expressions.iter().map(|row| (&row.id, row.is_valid()));
        let rows: Vec<_> = fixed.chain(shell).collect();
        if rows.len() > MAX_PROFILES
            || !rows
                .iter()
                .enumerate()
                .all(|(i, (id, valid))| *valid && !rows[..i].iter().any(|(other, _)| other == id))
        {
            return Err(CommandError::Protocol);
        }
        conn.profiles = profiles;
        conn.expressions = expressions;
        Ok(conn)
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }

    #[cfg(feature = "onion")]
    pub(crate) fn retain_route(&mut self, route: crate::ChannelLiveness) {
        self.route = Some(route);
    }

    #[cfg(feature = "onion")]
    pub(crate) fn monitor_rollover(
        &mut self,
        owner: std::sync::Arc<crate::rollover::MountedRollover>,
    ) {
        let monitor = owner.monitor_session();
        self._rollover = Some((owner, monitor));
    }

    /// A signed cutover must also discard already-buffered protocol events.
    #[must_use]
    pub fn route_retired(&self) -> bool {
        self.route
            .as_ref()
            .is_some_and(crate::ChannelLiveness::is_retired)
    }

    pub fn profiles(&self) -> &[ProfileInfo] {
        if self.route_retired() {
            &[]
        } else {
            &self.profiles
        }
    }

    /// Shell expression profiles, only where the operator enabled them.
    pub fn expression_profiles(&self) -> &[ExpressionProfile] {
        if self.route_retired() {
            &[]
        } else {
            &self.expressions
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.tracking.is_some()
    }

    pub async fn submit(&mut self, intent: &mut Intent) -> Result<CommandStatus, CommandError> {
        self.begin_submit(intent).await?.finish().await
    }

    /// Consume the unique local submission attempt and send the command.
    /// Save the intent's receipt before calling this method. After loss, use
    /// only status on a new visit bound to the same enrollment.
    pub async fn begin_submit<'a>(
        &'a mut self,
        intent: &'a mut Intent,
    ) -> Result<Submission<'a, S>, CommandError> {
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
        Ok(Submission {
            connection: self,
            intent,
        })
    }

    /// Submit one reviewed shell expression. The same rules as for `submit`
    /// apply: one attempt, and after loss only its receipt.
    pub async fn submit_expression(
        &mut self,
        intent: &mut ExpressionIntent,
    ) -> Result<CommandStatus, CommandError> {
        if self.used
            || intent.attempted
            || intent.spec.node != self.node
            || !self
                .expressions
                .iter()
                .any(|profile| profile.matches(&intent.spec))
        {
            return Err(CommandError::Invalid);
        }
        self.used = true;
        intent.attempted = true;
        self.send(Client::SubmitExpressionV1 {
            spec: intent.spec.clone(),
            receipt: intent.receipt.clone(),
        })
        .await
        .map_err(|_| CommandError::OutcomeUnknown)?;
        self.read_submitted(
            &intent.receipt,
            &intent.spec.profile,
            &intent.spec.cwd,
            CONTROL_TIMEOUT,
        )
        .await
    }

    /// Ask this exact authenticated channel for a fixed-profile fleet offer.
    /// The caller reserves it at the hub before committing on this channel.
    pub async fn prepare_fleet_process(
        &mut self,
        profile: &str,
        request_id: String,
    ) -> Result<ProcessOffer, CommandError> {
        if self.used {
            return Err(CommandError::Invalid);
        }
        let selected = self
            .profiles
            .iter()
            .find(|row| row.id == profile)
            .ok_or(CommandError::Invalid)?
            .clone();
        let spec = CommandSpec {
            node: self.node.clone(),
            profile: selected.id.clone(),
            cwd: selected.cwd.clone(),
            argv: selected.argv.clone(),
        };
        let receipt = Receipt {
            request_id,
            digest: spec.digest().map_err(CommandError::Refused)?,
        };
        if !receipt.is_valid() {
            return Err(CommandError::Invalid);
        }
        self.used = true;
        self.send(Client::FleetPrepareV1 {
            profile: selected.id.clone(),
            request_id: receipt.request_id.clone(),
        })
        .await?;
        match self.control().await? {
            Server::FleetOfferV1 { offer }
                if offer.placement.worker.node == self.node.as_str()
                    && offer.placement.profile == selected.id
                    && offer.placement.account == selected.account
                    && offer.placement.profile_fingerprint
                        == selected.fingerprint().map_err(CommandError::Refused)?
                    && offer.placement.receipt == receipt
                    && offer.placement.digest().is_ok()
                    && offer.nonce != [0; 32] =>
            {
                self.process = Some(offer.clone());
                Ok(offer)
            }
            Server::Error { code } => Err(CommandError::Refused(code)),
            _ => Err(CommandError::Protocol),
        }
    }

    /// Commit only the retained offer. A lost reply leaves the original
    /// C1 receipt as the sole lookup and forbids a second local commit.
    pub async fn commit_fleet_process(
        &mut self,
        offer: &ProcessOffer,
    ) -> Result<CommandStatus, CommandError> {
        let retained = self.process.take().ok_or(CommandError::Invalid)?;
        if retained != *offer {
            return Err(CommandError::Invalid);
        }
        let selected = self
            .profiles
            .iter()
            .find(|row| row.id == retained.placement.profile)
            .ok_or(CommandError::Invalid)?
            .clone();
        self.send(Client::FleetCommitV1 {
            nonce: retained.nonce,
        })
        .await
        .map_err(|_| CommandError::OutcomeUnknown)?;
        self.read_submitted(
            &retained.placement.receipt,
            &selected.id,
            &selected.cwd,
            Duration::from_secs(60),
        )
        .await
        .map_err(|error| match error {
            CommandError::Refused(Refusal::NotFound | Refusal::Unavailable) => {
                CommandError::OutcomeUnknown
            }
            error => error,
        })
    }

    async fn read_submitted(
        &mut self,
        receipt: &Receipt,
        profile: &str,
        cwd: &str,
        deadline: Duration,
    ) -> Result<CommandStatus, CommandError> {
        match self
            .control_until(deadline)
            .await
            .map_err(|_| CommandError::OutcomeUnknown)?
        {
            Server::Submitted { status, streaming }
                if status.is_valid()
                    && &status.receipt == receipt
                    && status.profile == profile
                    && status.cwd == cwd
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
        self.send_text(json).await
    }

    async fn send_text(&mut self, json: String) -> Result<(), CommandError> {
        if self.route_retired() {
            return Err(CommandError::Transport);
        }
        if json.len() > MAX_CONTROL_BYTES {
            return Err(CommandError::Invalid);
        }
        timeout(
            CONTROL_TIMEOUT,
            self.socket.send(Message::Text(json.into())),
        )
        .await
        .map_err(|_| CommandError::Timeout)?
        .map_err(|_| CommandError::Transport)?;
        if self.route_retired() {
            return Err(CommandError::Transport);
        }
        Ok(())
    }

    async fn control(&mut self) -> Result<Server, CommandError> {
        self.control_until(CONTROL_TIMEOUT).await
    }

    async fn control_until(&mut self, deadline: Duration) -> Result<Server, CommandError> {
        match self.receive(deadline).await? {
            Message::Text(text) => decode(text.as_bytes()).map_err(|_| CommandError::Protocol),
            _ => Err(CommandError::Protocol),
        }
    }

    async fn receive(&mut self, deadline: Duration) -> Result<Message, CommandError> {
        let Some(route) = self.route.clone() else {
            return self.receive_until(deadline).await;
        };
        tokio::select! {
            biased;
            () = route.retired() => Err(CommandError::Transport),
            result = self.receive_until(deadline) => {
                if route.is_retired() { Err(CommandError::Transport) } else { result }
            }
        }
    }

    async fn receive_until(&mut self, deadline: Duration) -> Result<Message, CommandError> {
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
