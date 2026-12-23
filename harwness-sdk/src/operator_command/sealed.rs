//! Commands over the sealed Cloud Files route of the same host.
//!
//! The host uses the same command service, grants and receipts as for the
//! direct route. It ends a command with the connection that started it and
//! keeps the output readable only there, so [`Connection`] owns its visit.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use harw_protocol::cloud_files_v2::{HostRefusal, RunCommand, RunMode, RunProfile};
use harw_protocol::operator_command::{MAX_BLOCK_BYTES, MAX_PROFILES};
use harw_sealed_files::client::{HostClient, HostError, RunOutput};
use harw_types::NodeId;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{
    OperatorCommandClient, OperatorCommandConnection, OperatorCommandError,
    OperatorCommandExpressionProfile, OperatorCommandProfile, OperatorCommandReceipt, Route,
    connect_error, remote,
};
use crate::{CloudFilesClient, CloudFilesError, SdkError, SealedFilesHome, SealedFilesRetire};

type Result<T> = std::result::Result<T, OperatorCommandError>;
/// Ends the visit when it is dropped.
type Guard = Box<dyn Any + Send + Sync>;

/// Pause between two questions about a running command.
const POLL_PAUSE: Duration = Duration::from_millis(500);
/// Without any answer for this long the outcome is unknown.
const SILENCE: Duration = Duration::from_secs(45);

struct RetireOnDrop(SealedFilesRetire);

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        self.0.retire();
    }
}

impl OperatorCommandClient {
    /// A visit of its own to the same pinned host. It dials nothing yet.
    pub(super) fn sealed_visit(
        &self,
        home: &Arc<SealedFilesHome>,
    ) -> crate::Result<(Arc<HostClient>, Guard)> {
        let files = match &self.managed {
            Some(owner) => {
                CloudFilesClient::from_managed_rollover(self.profile.clone(), Arc::clone(owner))
                    .map_err(SdkError::from_rollover)?
                    .with_own_identity(self.context.rollover_identity().clone())
            }
            None => CloudFilesClient::new(self.profile.clone(), self.context.clone()),
        };
        let (client, retire) = files.sealed_client(home).map_err(|error| {
            connect_error(match error {
                CloudFilesError::IdentityChanged => OperatorCommandError::ForeignSource,
                _ => OperatorCommandError::Unavailable,
            })
        })?;
        Ok((client, Box::new(RetireOnDrop(retire))))
    }

    /// Internal platform composition over a sealed visit to exactly the node of
    /// this client. The connection keeps `guard`, whose drop must end the visit.
    ///
    /// `None`: the host clearly does not offer commands here. Only then may the
    /// caller take the direct route, which checks its own grant. An error never
    /// allows that; nothing was submitted.
    #[doc(hidden)]
    pub async fn sealed_offer(
        &self,
        client: Arc<HostClient>,
        guard: Box<dyn Any + Send + Sync>,
    ) -> Result<Option<OperatorCommandConnection>> {
        let offer = match client.run_profiles().await {
            Ok(rows) => Offer::read(rows)?,
            Err(error) if refuses_commands(error) => None,
            Err(error) => return Err(connection_error(error)),
        };
        Ok(offer.map(|offer| self.sealed_connection(client, guard, offer)))
    }

    /// Internal platform composition for the status or cancellation of a saved
    /// sealed receipt. It never leads to the direct route.
    #[doc(hidden)]
    pub async fn sealed_for_receipt(
        &self,
        client: Arc<HostClient>,
        guard: Box<dyn Any + Send + Sync>,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandConnection> {
        self.validate_receipt(receipt)?;
        if !receipt.is_sealed() {
            return Err(OperatorCommandError::Invalid);
        }
        client.open().await.map_err(connection_error)?;
        Ok(self.sealed_connection(client, guard, Offer::default()))
    }

    fn sealed_connection(
        &self,
        client: Arc<HostClient>,
        guard: Guard,
        offer: Offer,
    ) -> OperatorCommandConnection {
        let connection = Connection {
            client,
            node: self.profile.0.node_id().clone(),
            used: false,
            stream: None,
            _guard: guard,
        };
        self.connected(
            Route::Sealed(Box::new(connection)),
            offer.fixed,
            offer.expressions,
        )
    }
}

/// The checked command profiles of a host.
#[derive(Default)]
struct Offer {
    fixed: Vec<remote::ProfileInfo>,
    expressions: Vec<remote::ExpressionProfile>,
}

impl Offer {
    /// `None` for rows of a host whose commands this client cannot prepare. The
    /// receipt of a shell line covers its interpreter, and that of a fixed
    /// command its one folder.
    fn read(rows: Vec<RunProfile>) -> Result<Option<Self>> {
        let mut offer = Self::default();
        for row in rows {
            match (row.mode, row.interpreter) {
                (RunMode::Argv { argv }, None) => {
                    let Ok([cwd]) = <[String; 1]>::try_from(row.folders) else {
                        return Ok(None);
                    };
                    offer.fixed.push(remote::ProfileInfo {
                        id: row.id,
                        account: row.account,
                        cwd,
                        argv,
                    });
                }
                (RunMode::Shell, Some(interpreter)) => {
                    offer.expressions.push(remote::ExpressionProfile {
                        id: row.id,
                        account: row.account,
                        cwds: row.folders,
                        interpreter,
                    });
                }
                (RunMode::Shell, None) => return Ok(None),
                (RunMode::Argv { .. }, Some(_)) => return Err(OperatorCommandError::Protocol),
            }
        }
        offer
            .is_valid()
            .then_some(Some(offer))
            .ok_or(OperatorCommandError::Protocol)
    }

    /// The same rules as for the direct route: both kinds share one ID space.
    fn is_valid(&self) -> bool {
        let fixed = self.fixed.iter().map(|row| (&row.id, row.is_valid()));
        let shell = self.expressions.iter().map(|row| (&row.id, row.is_valid()));
        let rows: Vec<_> = fixed.chain(shell).collect();
        rows.len() <= MAX_PROFILES
            && rows
                .iter()
                .enumerate()
                .all(|(at, (id, valid))| *valid && !rows[..at].iter().any(|(other, _)| other == id))
    }
}

/// What the sealed route sends for one intent. It has no Debug, so the command
/// stays out of logs.
pub(super) struct Start {
    profile: String,
    cwd: String,
    command: RunCommand,
    /// The profile that the human reviewed for a shell line.
    reviewed: Option<OperatorCommandExpressionProfile>,
    attempted: bool,
}

impl Start {
    pub(super) fn fixed(profile: &str, cwd: &str, argv: Vec<String>) -> Self {
        Self {
            profile: profile.to_owned(),
            cwd: cwd.to_owned(),
            command: RunCommand::Argv { argv },
            reviewed: None,
            attempted: false,
        }
    }

    pub(super) fn expression(
        profile: &OperatorCommandExpressionProfile,
        cwd: &str,
        expression: &str,
    ) -> Self {
        Self {
            profile: profile.id.clone(),
            cwd: cwd.to_owned(),
            command: RunCommand::Shell {
                line: expression.to_owned(),
            },
            reviewed: Some(profile.clone()),
            attempted: false,
        }
    }

    fn is_offered(
        &self,
        fixed: &[OperatorCommandProfile],
        expressions: &[OperatorCommandExpressionProfile],
    ) -> bool {
        match (&self.command, &self.reviewed) {
            (RunCommand::Argv { argv }, None) => fixed
                .iter()
                .any(|row| row.id == self.profile && row.cwd == self.cwd && row.argv == *argv),
            (RunCommand::Shell { .. }, Some(reviewed)) => {
                expressions.contains(reviewed) && reviewed.cwds.contains(&self.cwd)
            }
            _ => false,
        }
    }
}

/// One operation on one visit, like a direct connection.
pub(super) struct Connection {
    client: Arc<HostClient>,
    node: NodeId,
    used: bool,
    stream: Option<Stream>,
    _guard: Guard,
}

impl Connection {
    pub(super) fn node(&self) -> &NodeId {
        &self.node
    }

    pub(super) fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Sends the start at most once. After a lost answer the client itself asks
    /// only for the status of the same receipt.
    pub(super) async fn submit(
        &mut self,
        receipt: remote::Receipt,
        start: &mut Start,
        fixed: &[OperatorCommandProfile],
        expressions: &[OperatorCommandExpressionProfile],
    ) -> Result<remote::CommandStatus> {
        if self.used || start.attempted || !start.is_offered(fixed, expressions) {
            return Err(OperatorCommandError::Invalid);
        }
        self.used = true;
        start.attempted = true;
        let output = self
            .client
            .run_start(&receipt, &start.profile, &start.cwd, start.command.clone())
            .await
            .map_err(command_error)?;
        let status = output.status.clone();
        let mut stream = Stream::new(receipt, start.profile.clone(), start.cwd.clone());
        stream.accept(output)?;
        let silent = status.stdout_bytes == 0 && status.stderr_bytes == 0;
        if !(status.state.is_final() && silent) {
            self.stream = Some(stream);
        }
        Ok(status)
    }

    pub(super) async fn status(
        &mut self,
        receipt: &remote::Receipt,
    ) -> Result<remote::CommandStatus> {
        self.begin(receipt)?;
        self.look_up(receipt).await.map_err(|error| match error {
            HostError::Offline => OperatorCommandError::Transport,
            // The host stopped offering commands. That says nothing about this one.
            HostError::Refused(HostRefusal::Unsupported) => OperatorCommandError::Unavailable,
            error => command_error(error),
        })
    }

    /// Asked once. The stop may be set although the host refused or its answer
    /// was lost, so every failure leaves the outcome open.
    pub(super) async fn cancel(
        &mut self,
        receipt: &remote::Receipt,
    ) -> Result<remote::CommandStatus> {
        self.begin(receipt)?;
        let unknown = |_: HostError| OperatorCommandError::OutcomeUnknown;
        self.client.run_cancel(receipt).await.map_err(unknown)?;
        self.look_up(receipt).await.map_err(unknown)
    }

    fn begin(&mut self, receipt: &remote::Receipt) -> Result<()> {
        if self.used || !receipt.is_valid() {
            return Err(OperatorCommandError::Invalid);
        }
        self.used = true;
        Ok(())
    }

    async fn look_up(
        &self,
        receipt: &remote::Receipt,
    ) -> std::result::Result<remote::CommandStatus, HostError> {
        // No output is shown here, so it is not kept either.
        let status = self.client.run_status(receipt, 0, 0).await?.status;
        status
            .is_valid()
            .then_some(status)
            .ok_or(HostError::Protocol)
    }

    pub(super) async fn next_event(&mut self) -> Result<remote::Event> {
        let stream = self.stream.as_mut().ok_or(OperatorCommandError::Invalid)?;
        let event = stream.next(&self.client).await;
        if !matches!(event, Ok(remote::Event::Output(_))) {
            self.stream = None;
        }
        event
    }
}

/// Reads the output of one command from its first byte. Everything changes only
/// after a complete answer, so a dropped read loses nothing.
struct Stream {
    receipt: remote::Receipt,
    profile: String,
    cwd: String,
    /// Bytes read so far.
    stdout: u64,
    stderr: u64,
    blocks: VecDeque<remote::OutputBlock>,
    /// The final state, once all output was read.
    finished: Option<remote::CommandStatus>,
    /// `None`: ask at once.
    next_poll: Option<Instant>,
    /// Since when no question was answered.
    waiting: Option<Instant>,
}

impl Stream {
    fn new(receipt: remote::Receipt, profile: String, cwd: String) -> Self {
        Self {
            receipt,
            profile,
            cwd,
            stdout: 0,
            stderr: 0,
            blocks: VecDeque::new(),
            finished: None,
            next_poll: None,
            waiting: None,
        }
    }

    async fn next(&mut self, client: &HostClient) -> Result<remote::Event> {
        loop {
            if let Some(block) = self.blocks.pop_front() {
                return Ok(remote::Event::Output(block));
            }
            if let Some(status) = self.finished.take() {
                return Ok(remote::Event::Finished(status));
            }
            if let Some(at) = self.next_poll {
                sleep_until(at).await;
            }
            let limit = *self.waiting.get_or_insert_with(Instant::now) + SILENCE;
            let asked = client.run_status(&self.receipt, self.stdout, self.stderr);
            let output = match timeout_at(limit, asked).await {
                Ok(Ok(output)) => output,
                // Reading later is harmless, and giving up would end the command.
                Ok(Err(HostError::Busy | HostError::Refused(HostRefusal::Busy)))
                    if Instant::now() < limit =>
                {
                    self.next_poll = Some(Instant::now() + POLL_PAUSE);
                    continue;
                }
                Ok(Err(HostError::Refused(HostRefusal::NotShared | HostRefusal::Revoked))) => {
                    return Err(OperatorCommandError::StreamDenied);
                }
                Ok(Err(_)) | Err(_) => return Err(OperatorCommandError::OutcomeUnknown),
            };
            let ended = output.status.state.is_final();
            let empty = output.stdout.is_empty() && output.stderr.is_empty();
            self.accept(output)?;
            if ended && empty && self.finished.is_none() {
                // The rest of the output is gone.
                return Err(OperatorCommandError::OutcomeUnknown);
            }
            self.waiting = None;
            self.next_poll = (!ended).then(|| Instant::now() + POLL_PAUSE);
        }
    }

    /// Takes the answer over only if it belongs to this command and continues
    /// what was read.
    fn accept(&mut self, output: RunOutput) -> Result<()> {
        let RunOutput {
            status,
            stdout,
            stderr,
        } = output;
        let read = |from: u64, page: &[u8], total: u64| {
            from.checked_add(page.len() as u64)
                .filter(|end| *end <= total)
                .ok_or(OperatorCommandError::OutcomeUnknown)
        };
        let stdout_end = read(self.stdout, &stdout, status.stdout_bytes)?;
        let stderr_end = read(self.stderr, &stderr, status.stderr_bytes)?;
        if !status.is_valid()
            || status.receipt != self.receipt
            || status.profile != self.profile
            || status.cwd != self.cwd
        {
            return Err(OperatorCommandError::OutcomeUnknown);
        }
        self.keep(remote::Channel::Stdout, self.stdout, &stdout);
        self.keep(remote::Channel::Stderr, self.stderr, &stderr);
        (self.stdout, self.stderr) = (stdout_end, stderr_end);
        if status.state.is_final()
            && status.stdout_bytes == stdout_end
            && status.stderr_bytes == stderr_end
        {
            self.finished = Some(status);
        }
        Ok(())
    }

    fn keep(&mut self, channel: remote::Channel, from: u64, page: &[u8]) {
        let mut offset = from;
        for bytes in page.chunks(MAX_BLOCK_BYTES) {
            self.blocks.push_back(remote::OutputBlock {
                channel,
                offset,
                bytes: bytes.to_vec(),
            });
            offset += bytes.len() as u64;
        }
    }
}

/// Whether the host clearly has no commands for this device on this route.
fn refuses_commands(error: HostError) -> bool {
    matches!(
        error,
        HostError::Unsupported
            | HostError::Revoked
            | HostError::Refused(
                HostRefusal::Unsupported | HostRefusal::NotShared | HostRefusal::Revoked
            )
    )
}

/// Before any command: nothing was submitted.
fn connection_error(error: HostError) -> OperatorCommandError {
    match error {
        HostError::IdentityChanged => OperatorCommandError::ForeignSource,
        HostError::Busy | HostError::Refused(HostRefusal::Busy) => OperatorCommandError::Busy,
        HostError::Protocol => OperatorCommandError::Protocol,
        _ => OperatorCommandError::Unavailable,
    }
}

/// What a failed start or status says about the command. Everything that does
/// not clearly mean "nothing was started" leaves the outcome open.
fn command_error(error: HostError) -> OperatorCommandError {
    match error {
        HostError::Refused(HostRefusal::NotShared | HostRefusal::Revoked) => {
            OperatorCommandError::Denied
        }
        HostError::Refused(HostRefusal::Conflict) => OperatorCommandError::Conflict,
        HostError::Busy | HostError::Refused(HostRefusal::Busy) => OperatorCommandError::Busy,
        HostError::Invalid | HostError::Refused(HostRefusal::Unsupported) => {
            OperatorCommandError::Invalid
        }
        HostError::IdentityChanged => OperatorCommandError::ForeignSource,
        HostError::Offline
        | HostError::LaneRefused
        | HostError::Unsupported
        | HostError::Revoked
        | HostError::Locked
        | HostError::VisitRefused
        | HostError::Refused(HostRefusal::Unavailable) => OperatorCommandError::Unavailable,
        HostError::Unanswered | HostError::Protocol | HostError::Refused(_) => {
            OperatorCommandError::OutcomeUnknown
        }
    }
}

#[cfg(test)]
mod tests;
