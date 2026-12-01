//! Public entry point for human fixed-profile commands on a pinned Onion node.

use std::fmt;
use std::sync::Arc;

use harw_session_remote::{ConnectCancellation, operator_command as remote};

use crate::{ConnectionProfile, NodeContext, RemoteConnectError};

/// One pinned node and enrolled human identity for independently granted commands.
#[derive(Clone)]
pub struct OperatorCommandClient {
    context: NodeContext,
    profile: ConnectionProfile,
    scope: Arc<()>,
}

impl OperatorCommandClient {
    pub(crate) fn new(context: NodeContext, profile: ConnectionProfile) -> Self {
        Self {
            context,
            profile,
            scope: Arc::new(()),
        }
    }

    /// The exact node selected for all commands through this client.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.profile.node_id()
    }

    /// Caller-provided display label of the selected connection profile.
    #[must_use]
    pub fn label(&self) -> &str {
        self.profile.label()
    }

    /// Connect to the independently granted command capability on a dedicated circuit.
    /// A connection performs one submit, status, or cancel operation.
    pub async fn connect(&self) -> crate::Result<OperatorCommandConnection> {
        let connector = self.context.onion_connector().await?;
        let cancellation = ConnectCancellation::new();
        let connection =
            Box::pin(connector.connect_operator_command(&self.profile.0, &cancellation))
                .await
                .map_err(RemoteConnectError::from_remote)?;
        let profiles = connection
            .profiles()
            .iter()
            .cloned()
            .map(OperatorCommandProfile::from_remote)
            .collect();
        Ok(OperatorCommandConnection {
            connection,
            profiles,
            scope: Arc::clone(&self.scope),
        })
    }

    /// Create a single-use command intent. Save its receipt before submitting.
    /// The configured selector and exact full argument vector must match a granted profile.
    pub fn prepare(
        &self,
        profile: &str,
        cwd: &str,
        argv: Vec<String>,
    ) -> Result<OperatorCommandIntent, OperatorCommandError> {
        let intent = remote::Intent::new(
            self.profile.0.node_id().clone(),
            profile.into(),
            cwd.into(),
            argv,
        )
        .map_err(OperatorCommandError::from_remote)?;
        Ok(OperatorCommandIntent {
            intent,
            scope: Arc::clone(&self.scope),
        })
    }
}

/// A currently available execution profile. The cwd value is a selector for
/// an isolated working directory at the destination.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct OperatorCommandProfile {
    pub id: String,
    pub account: String,
    pub cwd: String,
    pub argv: Vec<String>,
}

impl fmt::Debug for OperatorCommandProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandProfile")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("cwd", &self.cwd)
            .field("argc", &self.argv.len())
            .finish()
    }
}

impl OperatorCommandProfile {
    fn from_remote(info: remote::ProfileInfo) -> Self {
        Self {
            id: info.id,
            account: info.account,
            cwd: info.cwd,
            argv: info.argv,
        }
    }
}

/// One human intent. An attempted intent remains consumed after transport loss.
#[derive(Debug)]
pub struct OperatorCommandIntent {
    intent: remote::Intent,
    scope: Arc<()>,
}

impl OperatorCommandIntent {
    /// The request ID and digest for metadata reconciliation on this source.
    #[must_use]
    pub fn receipt(&self) -> OperatorCommandReceipt {
        OperatorCommandReceipt {
            wire: self.intent.receipt().clone(),
            scope: Some(Arc::clone(&self.scope)),
        }
    }
}

/// Opaque request reference. It does not grant access to results.
#[derive(Clone, Debug)]
pub struct OperatorCommandReceipt {
    wire: remote::Receipt,
    scope: Option<Arc<()>>,
}

impl OperatorCommandReceipt {
    /// Opaque text for an explicit later status or cancel request on the original node.
    #[must_use]
    pub fn token(&self) -> String {
        self.wire.token()
    }

    /// Restore a saved receipt. The application must select the original pinned node.
    pub fn parse(token: &str) -> Result<Self, OperatorCommandError> {
        Ok(Self {
            wire: remote::Receipt::parse(token).map_err(|_| OperatorCommandError::Invalid)?,
            scope: None,
        })
    }
}

/// Observed command lifecycle. The outcome of an uncertain submission may be
/// reconciled by presenting its receipt on the original pinned node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OperatorCommandState {
    Pending,
    Running,
    Cancelling,
    Exited,
    Cancelled,
    Revoked,
    TimedOut,
    Refused,
    OutcomeUnknown,
}

impl OperatorCommandState {
    fn from_remote(state: remote::CommandState) -> Self {
        use remote::CommandState as R;
        match state {
            R::Pending => Self::Pending,
            R::Running => Self::Running,
            R::Cancelling => Self::Cancelling,
            R::Exited => Self::Exited,
            R::Cancelled => Self::Cancelled,
            R::Revoked => Self::Revoked,
            R::TimedOut => Self::TimedOut,
            R::Refused => Self::Refused,
            R::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

/// Command receipt and metadata. No command output is present in status replies.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OperatorCommandStatus {
    pub receipt: OperatorCommandReceipt,
    pub profile: String,
    pub cwd: String,
    pub state: OperatorCommandState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl OperatorCommandStatus {
    fn from_remote(status: remote::CommandStatus, scope: &Arc<()>) -> Self {
        Self {
            receipt: OperatorCommandReceipt {
                wire: status.receipt,
                scope: Some(Arc::clone(scope)),
            },
            profile: status.profile,
            cwd: status.cwd,
            state: OperatorCommandState::from_remote(status.state),
            exit_code: status.exit_code,
            signal: status.signal,
            stdout_bytes: status.stdout_bytes,
            stderr_bytes: status.stderr_bytes,
            stdout_truncated: status.stdout_truncated,
            stderr_truncated: status.stderr_truncated,
        }
    }
}

/// An independent output channel. Offsets start at zero on each channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperatorCommandChannel {
    Stdout,
    Stderr,
}

/// Raw bytes for an application-owned display or explicit share action.
#[non_exhaustive]
pub struct OperatorCommandOutput {
    pub channel: OperatorCommandChannel,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for OperatorCommandOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandOutput")
            .field("channel", &self.channel)
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Render at most 64 KiB of input bytes as plain text. Escapes control and
/// directional formatting characters so output can be printed as inert text.
/// Sharing or sending the returned text is an application decision.
#[must_use]
pub fn operator_command_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    for character in String::from_utf8_lossy(&bytes[..bytes.len().min(64 * 1024)]).chars() {
        match character {
            '\n' | '\t' => out.push(character),
            ch if ch.is_control()
                || matches!(ch,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
                '\u{2060}'..='\u{206f}' | '\u{feff}') =>
            {
                out.extend(ch.escape_unicode())
            }
            ch => out.push(ch),
        }
    }
    out
}

/// Stream events for one acknowledged command submission.
#[derive(Debug)]
#[non_exhaustive]
pub enum OperatorCommandEvent {
    Output(OperatorCommandOutput),
    Finished(OperatorCommandStatus),
}

/// A command operation or observation error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OperatorCommandError {
    Invalid,
    ForeignSource,
    Random,
    Denied,
    Unavailable,
    Conflict,
    Busy,
    NotFound,
    Transport,
    Timeout,
    Protocol,
    OutcomeUnknown,
}

impl fmt::Display for OperatorCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid or already attempted operator command operation",
            Self::ForeignSource => "operator command reference belongs to a different source",
            Self::Random => "operator command request ID unavailable",
            Self::Denied => "operator command grant refused",
            Self::Unavailable => "operator command service unavailable",
            Self::Conflict => "operator command receipt conflicts with the original request",
            Self::Busy => "operator command service at capacity",
            Self::NotFound => "operator command receipt was not found",
            Self::Transport => "operator command connection ended",
            Self::Timeout => "operator command reply exceeded its deadline",
            Self::Protocol => "invalid operator command reply",
            Self::OutcomeUnknown => {
                "operator command outcome is unknown. Use the original receipt on the same target."
            }
        })
    }
}

impl std::error::Error for OperatorCommandError {}

impl OperatorCommandError {
    fn from_remote(error: remote::CommandError) -> Self {
        use remote::{CommandError as E, Refusal as R};
        match error {
            E::Invalid | E::Refused(R::Invalid) => Self::Invalid,
            E::Random => Self::Random,
            E::Refused(R::Denied) => Self::Denied,
            E::Refused(R::Unavailable) => Self::Unavailable,
            E::Refused(R::Conflict) => Self::Conflict,
            E::Refused(R::Busy) => Self::Busy,
            E::Refused(R::NotFound) => Self::NotFound,
            E::Transport => Self::Transport,
            E::Timeout => Self::Timeout,
            E::OutcomeUnknown => Self::OutcomeUnknown,
            _ => Self::Protocol,
        }
    }
}

/// One dedicated command socket. Acknowledged stream output is scoped to it.
pub struct OperatorCommandConnection {
    connection: remote::Connection,
    profiles: Vec<OperatorCommandProfile>,
    scope: Arc<()>,
}

impl OperatorCommandConnection {
    /// The authenticated node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.connection.node().as_str()
    }

    /// The fixed profiles that were granted and ready during negotiation.
    #[must_use]
    pub fn profiles(&self) -> &[OperatorCommandProfile] {
        &self.profiles
    }

    /// Whether this socket is receiving output for a newly submitted command.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.connection.is_streaming()
    }

    /// Submit the intent once. OutcomeUnknown can be reconciled via status.
    pub async fn submit(
        &mut self,
        intent: &mut OperatorCommandIntent,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        self.require_scope(&intent.scope)?;
        let status = self
            .connection
            .submit(&mut intent.intent)
            .await
            .map_err(OperatorCommandError::from_remote)?;
        Ok(OperatorCommandStatus::from_remote(status, &self.scope))
    }

    /// Look up the durable receipt on a fresh socket. An absent record leaves
    /// an uncertain submission unresolved.
    pub async fn status(
        &mut self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        if let Some(scope) = &receipt.scope {
            self.require_scope(scope)?;
        }
        let status = self
            .connection
            .status(&receipt.wire)
            .await
            .map_err(OperatorCommandError::from_remote)?;
        Ok(OperatorCommandStatus::from_remote(status, &self.scope))
    }

    /// Request cancellation on a fresh socket. Query status for the final outcome.
    pub async fn cancel(
        &mut self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        if let Some(scope) = &receipt.scope {
            self.require_scope(scope)?;
        }
        let status = self
            .connection
            .cancel(&receipt.wire)
            .await
            .map_err(OperatorCommandError::from_remote)?;
        Ok(OperatorCommandStatus::from_remote(status, &self.scope))
    }

    /// Read the next event. A pending read can be cancelled by the caller.
    pub async fn next_event(&mut self) -> Result<OperatorCommandEvent, OperatorCommandError> {
        match self
            .connection
            .next_event()
            .await
            .map_err(OperatorCommandError::from_remote)?
        {
            remote::Event::Output(block) => {
                Ok(OperatorCommandEvent::Output(OperatorCommandOutput {
                    channel: match block.channel {
                        remote::Channel::Stdout => OperatorCommandChannel::Stdout,
                        remote::Channel::Stderr => OperatorCommandChannel::Stderr,
                    },
                    offset: block.offset,
                    bytes: block.bytes,
                }))
            }
            remote::Event::Finished(status) => Ok(OperatorCommandEvent::Finished(
                OperatorCommandStatus::from_remote(status, &self.scope),
            )),
            _ => Err(OperatorCommandError::OutcomeUnknown),
        }
    }

    fn require_scope(&self, scope: &Arc<()>) -> Result<(), OperatorCommandError> {
        Arc::ptr_eq(scope, &self.scope)
            .then_some(())
            .ok_or(OperatorCommandError::ForeignSource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_escapes_terminal_and_bidi_commands() {
        let raw = b"safe\x1b]52;c;payload\x07\r\n\xe2\x80\xaeend";
        let text = operator_command_text(raw);
        assert_eq!(text, "safe\\u{1b}]52;c;payload\\u{7}\\u{d}\n\\u{202e}end");
        assert!(!text.contains('\x1b'));
        assert_eq!(
            operator_command_text(&vec![b'a'; 128 * 1024]).len(),
            64 * 1024
        );
    }
}
