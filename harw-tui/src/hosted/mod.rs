//! Fullscreen client for a pinned, hosted session source.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use harw_protocol::{PortError, PortFuture, SessionPort};

mod driver;
pub mod local;
pub mod personal;
mod replay;

pub(crate) use driver::{
    Action, Attached, AttachmentRef, Driver, DriverEvent, PlanSnapshot, SessionRef, Visit,
};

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

/// Session features requested by the shared fullscreen client. Network
/// transports negotiate these during dial and local ports in the driver.
#[must_use]
pub fn chat_features() -> Vec<String> {
    use harw_protocol::session_wire::features;
    [
        features::HISTORY,
        features::BACKGROUND_RESULTS_V1,
        features::CHILD_FRAMES,
        features::JOB_FRAMES,
        features::OVERVIEW,
        features::AGENT_GRAPH_V1,
        features::MANAGE,
        features::EXACT_TURN_INTERRUPT_V1,
        features::PROJECT_MEMORY_V1,
        harw_protocol::channel::PROJECT_MEMORY_VISITS_V1,
        harw_protocol::device_access::FEATURE,
    ]
    .into_iter()
    .chain(harw_session_client::attachment_features())
    .map(str::to_owned)
    .collect()
}

/// Wait for the renewal of one connection.
pub type RenewalWait<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Lifetime of one open connection that a fresh handshake replaces in time.
pub trait ConnectionRenewal: Send + Sync {
    /// Identifies the underlying connection while it is alive. A shared
    /// channel can hand out the same one again.
    fn connection(&self) -> usize;

    /// Resolves when a successor should be opened; pending without a policy.
    /// Must be cancel-safe.
    fn due(&self) -> RenewalWait<'_>;

    /// The successor failed: postpone the next attempt.
    fn failed(&self);
}

/// One open connection and its renewal schedule, if it has one.
pub struct HostedConnection {
    pub port: Arc<dyn SessionPort>,
    pub renewal: Option<Arc<dyn ConnectionRenewal>>,
}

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

    /// True only for a local owner connector with an explicitly mounted
    /// session grant. The host still checks every read and display.
    fn supports_plan_status(&self) -> bool {
        false
    }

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

    /// Open the pinned connection. The driver calls hello once. A transport
    /// that already negotiated hello must return its cached result.
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>>;

    /// The same pinned path as [`Self::connect`], plus the renewal schedule of
    /// the opened connection. Local ports have none.
    fn connect_renewable(&self) -> PortFuture<'_, HostedConnection> {
        Box::pin(async move {
            Ok(HostedConnection {
                port: self.connect().await?,
                renewal: None,
            })
        })
    }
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
