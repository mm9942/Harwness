use std::{future::Future, pin::Pin, sync::Arc};

use harwness_sdk::{OperatorCommandProfile, fleet::FleetCoordinator};

use super::HostedConnector;

/// An independently authenticated Fleet operation.
pub type FleetFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// Display metadata for a pinned coordinator or candidate.
pub struct FleetPeerView {
    /// Locally trusted alias.
    pub alias: String,
    /// Authenticated node ID.
    pub node: String,
    /// Full authority key pin.
    pub pin: String,
    /// Canonical control locator.
    pub onion: String,
}

/// Fleet membership without conflating adoption and mere reachability.
pub struct FleetWorkerView {
    /// Exact worker node observed by the coordinator.
    pub node: String,
    /// Full enrolled worker pin.
    pub pin: String,
    /// Authenticated Fleet control route.
    pub control: String,
    /// Local session alias, when independently configured and trusted.
    pub alias: Option<String>,
    /// Last generation the coordinator observed the worker adopting.
    pub adopted_generation: Option<u64>,
    /// Whether this membership is revoked.
    pub revoked: bool,
    /// Whether the SDK currently permits this exact worker selection.
    pub selectable: bool,
}

/// An authenticated Fleet read and its locally configured candidates.
pub struct FleetPage {
    /// Fleet ID observed on the pinned gateway.
    pub fleet: String,
    /// Current queried coordinator.
    pub hub: FleetPeerView,
    /// Verified coordinator state.
    pub coordinator: FleetCoordinator,
    /// Observed membership revision.
    pub revision: u64,
    /// Bounded worker rows.
    pub workers: Vec<FleetWorkerView>,
    /// Exact locally verified candidate, when its owner preparation is available.
    pub candidate: Option<FleetPeerView>,
    /// Useful reason/explicit prepare command when candidacy is unavailable.
    pub preparation: String,
}

/// One original pending or confirmed operation available for readback.
pub struct FleetReceiptRow {
    /// Stable local selector for exactly one original saved record.
    pub id: String,
    /// Source and operation shown to the operator.
    pub title: String,
}

/// An SDK-owned one-use action with the text that must be drawn for consent.
pub struct FleetPrepared {
    /// Exact human-readable review lines.
    pub confirmation: Vec<String>,
    /// The one-use action tied to those lines.
    pub action: Box<dyn PreparedFleetAction>,
}

/// A prepared SDK handover or fixed-profile process from the current visit.
pub trait PreparedFleetAction: Send {
    /// Commit only after explicit human confirmation. The adapter saves its receipt first.
    fn commit(self: Box<Self>) -> FleetFuture<'static, String>;
}

/// The authenticated Fleet console for this one UI visit.
pub trait HostedFleetSource: Send + Sync {
    /// Read the exact current selected coordinator.
    fn status(&self) -> FleetFuture<'_, FleetPage>;
    /// Select a verified pinned session source without creating or attaching a session.
    fn worker(&self, node: String) -> FleetFuture<'_, Arc<dyn HostedConnector>>;
    /// Recover a genuinely prepared local device candidate, without beginning transfer.
    fn prepare_handover(&self) -> FleetFuture<'_, FleetPrepared>;
    /// List this Worker's currently granted fixed C1 profiles.
    fn process_profiles(&self, worker: String) -> FleetFuture<'_, Vec<OperatorCommandProfile>>;
    /// Read and review one exact fixed C1 offer before dispatch.
    fn prepare_process(&self, worker: String, profile: String) -> FleetFuture<'_, FleetPrepared>;
    /// List local original-operation recovery records.
    fn receipts(&self) -> FleetFuture<'_, Vec<FleetReceiptRow>>;
    /// Read one exact original outcome without repeating its mutation.
    fn lookup(&self, selector: String) -> FleetFuture<'_, String>;
    /// Retire the view and fence future operations.
    fn retire(&self);
}
