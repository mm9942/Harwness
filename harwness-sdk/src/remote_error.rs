use std::fmt;

use harw_protocol::PortError;
use harw_session_remote as remote;

use crate::{RemoteSource, SdkError};

/// Stage at which an authenticated remote connection attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteConnectStage {
    /// Local settings, including the selected route or signing setup.
    Configuration,
    /// Expected peer and configured trust pins.
    Trust,
    /// Tor bootstrap.
    TorBootstrap,
    /// Transport dial.
    Dial,
    /// Mutually authenticated node handshake.
    NodeHandshake,
    /// HTTP upgrade to the session protocol.
    Upgrade,
    /// Session hello and admission.
    SessionHello,
    /// Terminal hello and independent grant admission.
    TerminalHello,
    /// Independently authenticated internal service probe.
    InternalProbe,
    /// Authenticated probe or reconciliation of an opted-in Onion rollover.
    RolloverProbe,
    /// Human operator command hello and independent admission.
    OperatorCommandHello,
    /// An implementation stage outside this SDK's vocabulary.
    Unknown,
}

/// Classification of an authenticated remote connection failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteConnectErrorKind {
    /// Local settings or signer operation failed.
    Configuration,
    /// The selected connector cannot use the chosen route.
    UnsupportedRoute,
    /// The descriptor has no locator for the selected route.
    MissingRoute,
    /// The SDK context has no embedded Tor storage configured.
    MissingOnionStorage,
    /// The expected node has no trusted pin.
    UnknownPeer,
    /// A configured pin or the authenticated peer did not match.
    PinMismatch,
    /// The host explicitly refused entry.
    AuthorityDenied,
    /// The host explicitly revoked access.
    AuthorityRevoked,
    /// The peer exchanged invalid protocol data.
    Protocol,
    /// A transport or peer was temporarily unavailable.
    Unavailable,
    /// A stage deadline expired.
    Timeout,
    /// The connection attempt was cancelled.
    Cancelled,
    /// A failure outside this SDK's vocabulary.
    Unknown,
}

/// An authenticated connection attempt did not finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteConnectError {
    stage: RemoteConnectStage,
    kind: RemoteConnectErrorKind,
    retryable: bool,
}

impl RemoteConnectError {
    pub(crate) const fn new(stage: RemoteConnectStage, kind: RemoteConnectErrorKind) -> Self {
        Self {
            stage,
            kind,
            retryable: false,
        }
    }

    /// Stage at which the attempt stopped.
    #[must_use]
    pub const fn stage(&self) -> RemoteConnectStage {
        self.stage
    }

    /// Reason class returned by the connector.
    #[must_use]
    pub const fn kind(&self) -> RemoteConnectErrorKind {
        self.kind
    }

    /// Whether the connector permits a new attempt to the same pinned source.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.retryable
    }
}

impl fmt::Display for RemoteConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {:?}", self.stage, self.kind)
    }
}

impl std::error::Error for RemoteConnectError {}

impl RemoteConnectError {
    pub(crate) fn from_remote(error: remote::ConnectFailure) -> SdkError {
        SdkError::RemoteConnect(Self::from_failure(error))
    }

    pub(crate) fn from_failure(error: remote::ConnectFailure) -> Self {
        let stage = match error.stage() {
            remote::ConnectStage::Configuration => RemoteConnectStage::Configuration,
            remote::ConnectStage::Trust => RemoteConnectStage::Trust,
            remote::ConnectStage::TorBootstrap => RemoteConnectStage::TorBootstrap,
            remote::ConnectStage::Dial => RemoteConnectStage::Dial,
            remote::ConnectStage::NodeHandshake => RemoteConnectStage::NodeHandshake,
            remote::ConnectStage::Upgrade => RemoteConnectStage::Upgrade,
            remote::ConnectStage::SessionHello => RemoteConnectStage::SessionHello,
            remote::ConnectStage::TerminalHello => RemoteConnectStage::TerminalHello,
            remote::ConnectStage::InternalProbe => RemoteConnectStage::InternalProbe,
            remote::ConnectStage::RolloverProbe => RemoteConnectStage::RolloverProbe,
            remote::ConnectStage::OperatorCommandHello => RemoteConnectStage::OperatorCommandHello,
            _ => RemoteConnectStage::Unknown,
        };
        let kind = match error.kind() {
            remote::ConnectFailureKind::Configuration => RemoteConnectErrorKind::Configuration,
            remote::ConnectFailureKind::UnsupportedRoute => {
                RemoteConnectErrorKind::UnsupportedRoute
            }
            remote::ConnectFailureKind::MissingRoute => RemoteConnectErrorKind::MissingRoute,
            remote::ConnectFailureKind::UnknownPeer => RemoteConnectErrorKind::UnknownPeer,
            remote::ConnectFailureKind::PinMismatch => RemoteConnectErrorKind::PinMismatch,
            remote::ConnectFailureKind::AuthorityDenied => RemoteConnectErrorKind::AuthorityDenied,
            remote::ConnectFailureKind::AuthorityRevoked => {
                RemoteConnectErrorKind::AuthorityRevoked
            }
            remote::ConnectFailureKind::Protocol => RemoteConnectErrorKind::Protocol,
            remote::ConnectFailureKind::Unavailable => RemoteConnectErrorKind::Unavailable,
            remote::ConnectFailureKind::Timeout => RemoteConnectErrorKind::Timeout,
            remote::ConnectFailureKind::Cancelled => RemoteConnectErrorKind::Cancelled,
            _ => RemoteConnectErrorKind::Unknown,
        };
        Self {
            stage,
            kind,
            retryable: error.is_retryable(),
        }
    }
}

/// Why a remote session operation or stream failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteCallErrorKind {
    /// The transport failed. A pending operation may have run if its reply
    /// was lost. This classification does not confirm the operation's outcome.
    Transport,
    /// The host explicitly refused the operation.
    AuthorityDenied,
    /// The host explicitly revoked access.
    AuthorityRevoked,
    /// The selected Assistant's authenticated coordinator epoch has changed.
    AssistantCoordinatorChanged,
    /// Fetch a fresh presentation and explicitly select the renamed Assistant.
    AssistantNameChanged,
    /// The host did not find the requested session or approval.
    NotFound,
    /// The session or service was busy.
    Busy,
    /// The host refused a tool call before running it.
    ToolRefused,
    /// Invalid protocol data.
    Protocol,
}

impl RemoteCallErrorKind {
    pub(crate) fn from_port(error: PortError) -> Self {
        match error {
            PortError::Transport(_) => Self::Transport,
            PortError::Denied(_) => Self::AuthorityDenied,
            PortError::Revoked => Self::AuthorityRevoked,
            PortError::NotFound => Self::NotFound,
            PortError::Busy(_) => Self::Busy,
            PortError::ToolRefused { .. } => Self::ToolRefused,
            PortError::Protocol(_) => Self::Protocol,
        }
    }
}

pub(crate) fn call_error(
    source: &RemoteSource,
    error: PortError,
    local_error: impl FnOnce(PortError) -> SdkError,
) -> SdkError {
    if source.is_local() {
        return local_error(error);
    }
    SdkError::RemoteCall(RemoteCallErrorKind::from_port(error))
}
