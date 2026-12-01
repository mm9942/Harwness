//! Fullscreen client for a pinned, hosted session source.

use std::sync::Arc;

use harw_protocol::{PortError, PortFuture, SessionPort};

mod driver;
mod replay;

pub(crate) use driver::{Action, Attached, AttachmentRef, Driver, DriverEvent, SessionRef};

/// Redial only the authenticated source selected by the caller. A permanent
/// identity or enrollment change is returned as `Denied` or `Revoked`.
pub trait HostedConnector: Send + Sync {
    /// User-facing names for this fixed connection scope.
    fn alias(&self) -> &str;
    fn node(&self) -> &str;

    /// Check that the selected source is still enrolled. A terminal refusal
    /// prevents further use of its existing connection as well as redial.
    fn verify(&self) -> Result<(), PortError>;

    /// Open a new connection to the same pinned source and complete hello.
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>>;
}

/// Run the normal fullscreen chat viewport against a pinned session host.
/// Selecting a host or listing its sessions does not create a session.
///
/// # Errors
/// Terminal setup and I/O errors are returned after restoring terminal modes.
pub async fn run_hosted_attach(
    source: Arc<dyn HostedConnector>,
    session: Option<String>,
    sources: crate::TuiClientSources,
) -> Result<(), crate::TuiError> {
    crate::app::hosted::run(source, session, sources).await
}
