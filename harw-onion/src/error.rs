//! Fallible Onion operations and stable diagnostic stages.

use std::time::Duration;

/// Stage at which an Onion-specific failure occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnionStage {
    /// Parse the endpoint or configure Tor.
    Configuration,
    /// Create the process runtime and Tor client.
    Runtime,
    /// Obtain enough Tor network information to proceed.
    Bootstrap,
    /// The running Tor implementation is no longer supported by the network.
    Compatibility,
    /// Load or verify a pre-existing Onion service key.
    Identity,
    /// Initialize the persistent Onion service.
    Service,
    /// Establish an outbound Onion stream.
    Dial,
}

/// Classification of a Tor operation's failure for connection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnionFailureKind {
    Configuration,
    AuthorityDenied,
    Protocol,
    Unavailable,
    Timeout,
}

/// Errors of the onion transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OnionError {
    /// An Arti operation failed, with its typed source retained.
    #[cfg(feature = "client")]
    #[error("tor {stage:?}: {source}")]
    Arti {
        stage: OnionStage,
        #[source]
        source: arti_client::Error,
    },
    /// The locator text is not a valid v3 onion locator.
    #[error("invalid onion locator: {0}")]
    InvalidLocator(&'static str),
    /// The Tor client configuration could not be built.
    #[error("tor configuration: {0}")]
    Config(String),
    /// No rustls crypto provider is available for Tor.
    #[error("no rustls crypto provider is available for Tor")]
    CryptoProvider,
    /// The Tor runtime or client could not be created.
    #[error("tor runtime: {0}")]
    Runtime(String),
    /// Tor bootstrap failed.
    #[error("tor bootstrap failed: {0}")]
    Bootstrap(String),
    /// Tor bootstrap did not finish in time.
    #[error("tor bootstrap did not finish within {0:?}")]
    BootstrapTimeout(Duration),
    /// This build's Tor is too old for the current Tor network.
    #[error("this build's Tor (arti 0.48) is too old for the current Tor network; update harw")]
    Outdated,
    /// The configured persistent Onion identity is missing or mismatched.
    #[error("onion identity: {0}")]
    Identity(&'static str),
    /// The operator withdrew the service before publication.
    #[error("onion service launch cancelled")]
    ServiceCancelled,
    /// The platform has no verified protected/bound relay network.
    #[error("no protected Onion relay network is available")]
    RelayNetworkUnavailable,
    /// The exact protection and physical binding route was retired.
    #[error("the protected Onion relay network changed")]
    RelayNetworkRetired,
    /// The role retired admission, but its publisher cleanup could not be verified.
    #[error("Onion publisher teardown unconfirmed")]
    TeardownUnconfirmed,
    /// The onion service failed.
    #[error("onion service: {0}")]
    Service(String),
    /// Connecting to an onion service failed.
    #[error("onion connect failed: {0}")]
    Connect(String),
    /// Connecting to an onion service did not finish in time.
    #[error("onion connect did not finish within {0:?}")]
    ConnectTimeout(Duration),
}

impl OnionError {
    /// Classifies failures without inspecting implementation-specific error text.
    #[must_use]
    pub const fn stage(&self) -> OnionStage {
        match self {
            #[cfg(feature = "client")]
            Self::Arti { stage, .. } => *stage,
            Self::InvalidLocator(_) | Self::Config(_) => OnionStage::Configuration,
            Self::CryptoProvider
            | Self::Runtime(_)
            | Self::RelayNetworkRetired
            | Self::RelayNetworkUnavailable => OnionStage::Runtime,
            Self::Bootstrap(_) | Self::BootstrapTimeout(_) => OnionStage::Bootstrap,
            Self::Outdated => OnionStage::Compatibility,
            Self::Identity(_) => OnionStage::Identity,
            Self::Service(_) | Self::ServiceCancelled | Self::TeardownUnconfirmed => {
                OnionStage::Service
            }
            Self::Connect(_) | Self::ConnectTimeout(_) => OnionStage::Dial,
        }
    }

    /// Only typed availability and timeout verdicts permit another attempt.
    #[must_use]
    pub fn failure_kind(&self) -> OnionFailureKind {
        match self {
            Self::BootstrapTimeout(_) | Self::ConnectTimeout(_) => OnionFailureKind::Timeout,
            Self::RelayNetworkRetired | Self::RelayNetworkUnavailable => {
                OnionFailureKind::Unavailable
            }
            #[cfg(feature = "client")]
            Self::Arti { source, .. } => {
                use arti_client::HasKind;
                classify_arti_failure(source.kind())
            }
            _ => OnionFailureKind::Configuration,
        }
    }
}

#[cfg(feature = "client")]
pub(crate) fn classify_arti_failure(kind: arti_client::ErrorKind) -> OnionFailureKind {
    use arti_client::ErrorKind;

    match kind {
        ErrorKind::OnionServiceMissingClientAuth | ErrorKind::OnionServiceWrongClientAuth => {
            OnionFailureKind::AuthorityDenied
        }
        ErrorKind::LocalProtocolViolation
        | ErrorKind::TorProtocolViolation
        | ErrorKind::RemoteProtocolViolation
        | ErrorKind::OnionServiceProtocolViolation
        | ErrorKind::TorDocumentRejected
        | ErrorKind::RelayIdMismatch => OnionFailureKind::Protocol,
        ErrorKind::TorNetworkTimeout | ErrorKind::RemoteNetworkTimeout | ErrorKind::ExitTimeout => {
            OnionFailureKind::Timeout
        }
        ErrorKind::TorAccessFailed
        | ErrorKind::BootstrapRequired
        | ErrorKind::DirectoryExpired
        | ErrorKind::LocalNetworkError
        | ErrorKind::CircuitCollapse
        | ErrorKind::CircuitRefused
        | ErrorKind::TorDirectoryError
        | ErrorKind::RemoteStreamClosed
        | ErrorKind::RemoteStreamReset
        | ErrorKind::RemoteConnectionRefused
        | ErrorKind::RemoteNetworkFailed
        | ErrorKind::OnionServiceNotFound
        | ErrorKind::OnionServiceNotRunning
        | ErrorKind::OnionServiceConnectionFailed
        | ErrorKind::RelayTooBusy
        | ErrorKind::TransientFailure => OnionFailureKind::Unavailable,
        _ => OnionFailureKind::Configuration,
    }
}
