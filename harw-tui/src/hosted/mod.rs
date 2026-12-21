//! Fullscreen client for a pinned, hosted session source.

use std::sync::Arc;

use harw_protocol::{PortError, PortFuture, SessionPort};

mod driver;
pub mod personal;
mod replay;

pub(crate) use driver::{Action, Attached, AttachmentRef, Driver, DriverEvent, SessionRef, Visit};

#[cfg(feature = "onion-dod")]
mod dod;
#[cfg(feature = "onion-dod")]
pub use dod::{DodFuture, HostedDodConnector, HostedDodSource};

#[cfg(feature = "onion-cloud-files")]
mod files;
#[cfg(feature = "onion-cloud-files")]
pub use files::{FilesFuture, HostedFilesSource, valid_cloud_download_name};

#[cfg(all(unix, feature = "onion-fleet"))]
mod fleet;
#[cfg(all(unix, feature = "onion-fleet"))]
pub use fleet::{
    FleetFuture, FleetPage, FleetPeerView, FleetPrepared, FleetReceiptRow, FleetWorkerView,
    HostedFleetSource, PreparedFleetAction,
};

/// Redial only the authenticated source selected by the caller. A permanent
/// identity or enrollment change is returned as `Denied` or `Revoked`.
pub trait HostedConnector: Send + Sync {
    /// User-facing names for this fixed connection scope.
    fn alias(&self) -> &str;
    fn node(&self) -> &str;

    /// Check that the selected source is still enrolled. A terminal refusal
    /// prevents further use of its existing connection as well as redial.
    fn verify(&self) -> Result<(), PortError>;

    /// List alternatives from the caller's current pinned enrollment.
    /// This operation performs no host RPC or attachment.
    fn workers(&self) -> Result<Vec<Arc<dyn HostedConnector>>, PortError>;

    /// Confirm the current enrolled caller key before a local recovery or mutation.
    fn verify_caller(&self) -> PortFuture<'_, ()>;

    /// Write a recovery record before issuing a mutation on this source.
    fn begin_mutation(
        &self,
        id: &str,
        operation: &str,
        session: Option<&str>,
    ) -> Result<Box<dyn HostedMutation>, PortError>;

    /// Display recovery records from the current local enrollment.
    fn receipts(&self) -> Result<Vec<String>, PortError>;

    /// Acknowledge a listed outcome after the operator has reviewed it.
    fn review(&self, id: &str) -> Result<(), PortError>;

    /// Select DoD independently on this already pinned source.
    #[cfg(feature = "onion-dod")]
    fn dod(self: Arc<Self>) -> DodFuture<'static, Arc<dyn HostedDodSource>> {
        Box::pin(async { Err("DoD is unavailable for this source.".into()) })
    }

    /// Select separate Cloud Files access through this exact pinned source.
    #[cfg(feature = "onion-cloud-files")]
    fn files(self: Arc<Self>) -> FilesFuture<'static, Arc<dyn HostedFilesSource>> {
        Box::pin(async { Err("Cloud Files is unavailable for this source.".into()) })
    }

    /// Select independently admitted Fleet controls for the local enrollment.
    #[cfg(all(unix, feature = "onion-fleet"))]
    fn fleet(self: Arc<Self>) -> FleetFuture<'static, Arc<dyn HostedFleetSource>> {
        Box::pin(async { Err("Fleet controls are unavailable for this source.".into()) })
    }

    /// Open a new connection to the same pinned source and complete hello.
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>>;
}

/// Held until a hosted mutation receives a definite response. Dropping the
/// guard after a timeout, disconnect or shutdown leaves the record intact.
pub trait HostedMutation: Send {
    /// Clear the pending record after a definite response.
    fn settled(self: Box<Self>) -> Result<(), PortError>;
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
