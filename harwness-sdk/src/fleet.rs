//! Fleet coordination through pinned Onion peers.
//!
//! The Hub reserves operations. The selected Worker independently grants and
//! owns hosted turns and fixed-profile processes on their respective channels.

use std::{fmt, num::NonZeroU64, sync::Arc};

use harw_cloud_gateway::fleet::{
    Control, FleetDialer, FleetError as WireError, HubBinding, PeerBinding, Role,
    wire::{CoordinatorStatus, FleetStatus, STATUS_PATH},
};
use harw_node_transport::{NodeIdentity, node_key_fingerprint};
use harw_onion::OnionLocator;
use harw_session_remote::rollover::MountedRollover;
use serde::{Serialize, de::DeserializeOwned};

use crate::{ConnectionProfile, NodeContext};

mod compile;
mod handover;
mod process;
mod turn;

pub use compile::{
    FleetCompile, FleetCompileArtifact, FleetCompileArtifactProblem, FleetCompileAttempt,
    FleetCompileOutcome, FleetCompileReceipt,
};
pub use handover::{
    FleetHandover, FleetHandoverOutcome, FleetHandoverReceipt, FleetLocalCandidate,
};
pub use process::FleetProcess;
pub use turn::{
    FleetHostedTurn, FleetPlacement, FleetTranscriptHead, FleetTurnOutcome, FleetTurnReceipt,
    MAX_HOSTED_TURN_TEXT_BYTES,
};

#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, FleetError>;
type Trust = Arc<dyn Fn(&ConnectionProfile) -> bool + Send + Sync>;

#[derive(Clone, Default)]
struct WorkerRoutes(Vec<(ConnectionProfile, Arc<MountedRollover>)>);

impl WorkerRoutes {
    fn enroll(
        &mut self,
        context: &NodeContext,
        profile: &ConnectionProfile,
        owner: Arc<MountedRollover>,
    ) -> Result<()> {
        context
            .require_fleet_pin(profile)
            .map_err(|_| FleetError::Denied)?;
        if !owner.matches_profile(&profile.0)
            || !owner.matches_recipient(context.rollover_identity())
        {
            return Err(FleetError::ForeignSource);
        }
        if let Some(existing) = self.get(profile) {
            return Arc::ptr_eq(existing, &owner)
                .then_some(())
                .ok_or(FleetError::Conflict);
        }
        if self.0.len() >= 64 {
            return Err(FleetError::Capacity);
        }
        self.0.push((profile.clone(), owner));
        Ok(())
    }

    fn get(&self, profile: &ConnectionProfile) -> Option<&Arc<MountedRollover>> {
        self.0
            .iter()
            .find_map(|(selected, owner)| (selected == profile).then_some(owner))
    }

    fn commands(
        &self,
        context: &NodeContext,
        profile: &ConnectionProfile,
    ) -> Result<crate::OperatorCommandClient> {
        let client = context
            .operator_commands(profile)
            .map_err(|_| FleetError::Denied)?;
        match self.get(profile) {
            Some(owner) => client
                .with_managed_rollover(owner.clone())
                .map_err(|_| FleetError::Denied),
            None => Ok(client),
        }
    }
}

/// A Fleet coordination or Worker admission failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FleetError {
    /// An input or descriptor failed validation.
    Invalid,
    /// The reference belongs to a different source or enrolled caller.
    ForeignSource,
    /// Current trust or authorization refused the request.
    Denied,
    /// No durable receipt was observed for this lookup.
    NotFound,
    /// The operation ID is already bound to different input.
    Conflict,
    /// Placement, role, or coordinator generation changed.
    Stale,
    /// A handover has closed the control plane to fresh operations.
    Frozen,
    /// The selected Worker has yet to confirm its required transition.
    AwaitingWorker,
    /// This operation has expired or its one-use handle has been consumed.
    Expired,
    /// A bounded queue or record limit was reached.
    Capacity,
    /// The selected service could not be contacted or verified.
    Unavailable,
    /// A mutation may have succeeded. Look up the original source-qualified receipt.
    OutcomeUnknown,
}

impl fmt::Display for FleetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "invalid fleet input",
            Self::ForeignSource => "fleet reference belongs to another source",
            Self::Denied => "fleet access denied",
            Self::NotFound => "fleet receipt not found",
            Self::Conflict => "fleet operation ID conflicts with existing input",
            Self::Stale => "fleet placement or generation changed",
            Self::Frozen => "fleet coordination is closed during handover",
            Self::AwaitingWorker => "waiting for the selected Worker's durable transition",
            Self::Expired => "fleet operation handle expired or was consumed",
            Self::Capacity => "fleet capacity reached",
            Self::Unavailable => "fleet route unavailable",
            Self::OutcomeUnknown => "fleet outcome unknown. Query the original receipt.",
        })
    }
}

impl std::error::Error for FleetError {}

impl FleetError {
    fn from_wire(error: WireError, mutation: bool) -> Self {
        match error {
            WireError::Denied => Self::Denied,
            WireError::Conflict => Self::Conflict,
            WireError::Stale => Self::Stale,
            WireError::Frozen | WireError::Withdrawn => Self::Frozen,
            WireError::AwaitingWorkerFence | WireError::AwaitingWorkerAdoption => {
                Self::AwaitingWorker
            }
            WireError::Invalid | WireError::Unavailable | WireError::Capacity if mutation => {
                Self::OutcomeUnknown
            }
            WireError::Invalid => Self::Invalid,
            WireError::Unavailable => Self::Unavailable,
            WireError::Capacity => Self::Capacity,
            WireError::DurabilityUncertain => Self::OutcomeUnknown,
        }
    }
}

/// A stable caller-selected operation identifier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetOperationId(String);

impl FleetOperationId {
    /// Validates a coordinator operation ID of at most 64 ASCII bytes.
    pub fn new(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(FleetError::Invalid);
        }
        Ok(Self(id))
    }

    /// The original operation identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActorPin {
    node: String,
    fingerprint: [u8; 32],
}

impl ActorPin {
    fn from_context(context: &NodeContext) -> Result<Self> {
        let local = context.fleet_caller();
        Ok(Self {
            node: local.node_id().as_str().to_owned(),
            fingerprint: fingerprint(&local.identity.public_key)?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    fleet: String,
    hub: PeerBinding,
    actor: ActorPin,
}

impl Scope {
    fn require(&self, other: &Self) -> Result<()> {
        (self == other)
            .then_some(())
            .ok_or(FleetError::ForeignSource)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "check every independent part of the proof"
    )]
    fn verify_reservation(
        &self,
        found: &Control,
        hub: &HubBinding,
        worker: &PeerBinding,
        epoch: NonZeroU64,
        tenant: &str,
        id: &str,
        digest: [u8; 32],
    ) -> Result<()> {
        if found.fleet != self.fleet
            || &found.hub != hub
            || &found.worker != worker
            || found.worker_epoch != epoch
            || found.actor.tenant != tenant
            || !found.actor.valid()
            || found.actor.node != self.actor.node
            || found.actor.fingerprint != self.actor.fingerprint
            || found.id != id
            || found.digest != digest
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(())
    }
}

/// The logical identity, key pin and locator of one selected Fleet endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FleetPeer<'a>(&'a PeerBinding);

impl FleetPeer<'_> {
    /// Logical node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.0.node
    }

    /// Digest of the authenticated peer key.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.0.fingerprint
    }

    /// Canonical Onion locator.
    #[must_use]
    pub fn onion_address(&self) -> &str {
        &self.0.onion
    }
}

/// Profile of the exact selected Worker and its separate Fleet control endpoint.
///
/// A profile names a potential destination. The receiving Worker checks current
/// admission for every hosted session and every fixed command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetWorkerProfile {
    service: ConnectionProfile,
    control: PeerBinding,
}

impl FleetWorkerProfile {
    /// Binds the Worker service profile to its canonical control Onion locator.
    pub fn new(service: ConnectionProfile, control_onion: &str) -> Result<Self> {
        let control = canonical_onion(control_onion)?;
        let endpoint = service.0.onion().ok_or(FleetError::Invalid)?;
        if endpoint.host() == control.host() {
            return Err(FleetError::Invalid);
        }
        let control = bind(&service, &control)?;
        Ok(Self { service, control })
    }

    /// The pinned Worker node named by the profile.
    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.control.node
    }
}

/// Coordinator status reported by an authenticated Hub.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FleetCoordinator {
    /// The service coordinates the given generation.
    Active(u64),
    /// A handover is fencing Workers.
    Fencing,
    /// The service has surrendered its authority.
    Withdrawn,
    /// A candidate has yet to acquire authority.
    Standby,
}

/// Role and adoption state for a Worker as observed by the selected Hub.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct FleetWorkerStatus {
    /// Logical node ID reported by the Hub.
    pub node_id: String,
    /// Key digest for matching an independently trusted Worker profile.
    pub fingerprint: [u8; 32],
    /// Canonical address of the Worker's Fleet control endpoint.
    pub control_onion: String,
    /// Generation the Worker durably adopted, if known.
    pub adopted_generation: Option<u64>,
    /// Whether this role has been revoked.
    pub revoked: bool,
}

/// A status observation for a particular Hub, Fleet, and originating device.
#[derive(Clone, Debug)]
pub struct FleetSnapshot {
    scope: Scope,
    wire: FleetStatus,
}

impl FleetSnapshot {
    /// The observed Fleet identifier.
    #[must_use]
    pub fn fleet_id(&self) -> &str {
        &self.scope.fleet
    }

    /// The observed coordinator state.
    #[must_use]
    pub fn coordinator(&self) -> FleetCoordinator {
        match &self.wire.coordinator {
            CoordinatorStatus::Active(hub) => FleetCoordinator::Active(hub.generation),
            CoordinatorStatus::Fencing => FleetCoordinator::Fencing,
            CoordinatorStatus::Withdrawn => FleetCoordinator::Withdrawn,
            CoordinatorStatus::Standby => FleetCoordinator::Standby,
        }
    }

    /// The observed membership revision.
    #[must_use]
    pub fn membership_revision(&self) -> u64 {
        self.wire.membership_revision
    }

    /// Worker information to compare with independently trusted profiles.
    pub fn workers(&self) -> impl Iterator<Item = FleetWorkerStatus> + '_ {
        self.wire.workers.iter().map(|worker| {
            let endpoint = &worker.membership.grant.endpoint;
            FleetWorkerStatus {
                node_id: endpoint.node.clone(),
                fingerprint: endpoint.fingerprint,
                control_onion: endpoint.onion.clone(),
                adopted_generation: worker.adopted_generation,
                revoked: worker.membership.revoked.is_some(),
            }
        })
    }

    fn active(&self) -> Result<&HubBinding> {
        match &self.wire.coordinator {
            CoordinatorStatus::Active(hub) => Ok(hub),
            CoordinatorStatus::Fencing | CoordinatorStatus::Withdrawn => Err(FleetError::Frozen),
            CoordinatorStatus::Standby => Err(FleetError::Unavailable),
        }
    }
}

/// One exact Worker selected from an authenticated observation.
#[derive(Clone, Debug)]
pub struct FleetWorker {
    scope: Scope,
    profile: FleetWorkerProfile,
    hub: HubBinding,
    epoch: NonZeroU64,
}

impl FleetWorker {
    /// The exact Worker node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.profile.node_id()
    }

    /// The exact Fleet control identity of this Worker.
    #[must_use]
    pub fn control_peer(&self) -> FleetPeer<'_> {
        FleetPeer(&self.profile.control)
    }
}

/// Pinned Fleet coordinator using the caller and Onion client from a NodeContext.
#[derive(Clone)]
pub struct FleetClient {
    context: NodeContext,
    profile: ConnectionProfile,
    hub: PeerBinding,
    actor: ActorPin,
    expected_fleet: Option<String>,
    trust: Option<Trust>,
    worker_routes: WorkerRoutes,
}

/// Read-only access to the original Worker after a coordinator change.
#[derive(Clone)]
pub struct FleetReceiptReader {
    context: NodeContext,
    trust: Option<Trust>,
    worker_routes: WorkerRoutes,
}

impl NodeContext {
    /// Selects one pinned Hub. Supply the expected Fleet ID when it is already known.
    /// Without it, the first authenticated snapshot identifies the Fleet, and each
    /// subsequent Worker or operation handle retains that exact identity.
    pub fn fleet(
        &self,
        hub: &ConnectionProfile,
        expected_fleet: Option<&str>,
    ) -> Result<FleetClient> {
        self.require_fleet_pin(hub)
            .map_err(|_| FleetError::Denied)?;
        let binding = bind(hub, hub.0.onion().ok_or(FleetError::Invalid)?)?;
        let actor = ActorPin::from_context(self)?;
        if actor.node == binding.node
            || actor.fingerprint == binding.fingerprint
            || expected_fleet.is_some_and(|id| !valid_label(id))
        {
            return Err(FleetError::Invalid);
        }
        Ok(FleetClient {
            context: self.clone(),
            profile: hub.clone(),
            hub: binding,
            actor,
            expected_fleet: expected_fleet.map(str::to_owned),
            trust: None,
            worker_routes: WorkerRoutes::default(),
        })
    }

    /// Opens a read-only receipt adapter without consulting a coordinator.
    #[must_use]
    pub fn fleet_receipts(&self) -> FleetReceiptReader {
        FleetReceiptReader {
            context: self.clone(),
            trust: None,
            worker_routes: WorkerRoutes::default(),
        }
    }
}

impl FleetClient {
    /// Use a managed transport for this exact Worker application route.
    #[doc(hidden)]
    pub fn with_managed_worker(
        mut self,
        profile: &ConnectionProfile,
        owner: Arc<MountedRollover>,
    ) -> Result<Self> {
        self.worker_routes.enroll(&self.context, profile, owner)?;
        Ok(self)
    }

    /// Adds an application trust check such as re-reading its active profile
    /// and approved peer pins. This check can only narrow the context trust.
    #[must_use]
    pub fn with_current_trust(
        mut self,
        current: impl Fn(&ConnectionProfile) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.trust = Some(Arc::new(current));
        self
    }

    /// Authenticates the pinned Hub and reads its current coordination status.
    pub async fn snapshot(&self) -> Result<FleetSnapshot> {
        let wire: FleetStatus = self.call(STATUS_PATH, &(), false).await?;
        if wire.local_service != self.hub
            || !valid_label(&wire.fleet)
            || self
                .expected_fleet
                .as_ref()
                .is_some_and(|id| id != &wire.fleet)
            || matches!(&wire.coordinator, CoordinatorStatus::Active(hub)
                if hub.endpoint != self.hub || hub.generation == 0 || hub.revision != wire.membership_revision)
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(FleetSnapshot {
            scope: Scope {
                fleet: wire.fleet.clone(),
                hub: self.hub.clone(),
                actor: self.actor.clone(),
            },
            wire,
        })
    }

    /// Selects a current, adopted Worker that matches the exact trusted profile.
    pub fn select_worker(
        &self,
        snapshot: &FleetSnapshot,
        profile: &FleetWorkerProfile,
    ) -> Result<FleetWorker> {
        self.require_scope(&snapshot.scope)?;
        self.require_worker_profile(profile)?;
        let hub = snapshot.active()?;
        let worker = snapshot
            .wire
            .workers
            .iter()
            .find(|row| row.membership.grant.endpoint == profile.control)
            .ok_or(FleetError::Denied)?;
        let grant = &worker.membership.grant;
        if grant.role != Role::Worker || worker.membership.revoked.is_some() {
            return Err(FleetError::Denied);
        }
        if worker.adopted_generation != Some(hub.generation) {
            return Err(FleetError::AwaitingWorker);
        }
        Ok(FleetWorker {
            scope: snapshot.scope.clone(),
            profile: profile.clone(),
            hub: hub.clone(),
            epoch: grant.worker_epoch.ok_or(FleetError::ForeignSource)?,
        })
    }

    /// A read-only adapter with this client's current trust checks.
    #[must_use]
    pub fn receipts(&self) -> FleetReceiptReader {
        FleetReceiptReader {
            context: self.context.clone(),
            trust: self.trust.clone(),
            worker_routes: self.worker_routes.clone(),
        }
    }

    fn require_scope(&self, scope: &Scope) -> Result<()> {
        scope.require(&Scope {
            fleet: self.expected_fleet.as_ref().unwrap_or(&scope.fleet).clone(),
            hub: self.hub.clone(),
            actor: self.actor.clone(),
        })?;
        require_pin(&self.context, &self.trust, &self.profile)
    }

    fn require_worker(&self, worker: &FleetWorker) -> Result<()> {
        self.require_scope(&worker.scope)?;
        self.require_worker_profile(&worker.profile)
    }

    fn require_worker_profile(&self, profile: &FleetWorkerProfile) -> Result<()> {
        require_pin(&self.context, &self.trust, &profile.service)?;
        let control = canonical_onion(&profile.control.onion)?;
        let hub = canonical_onion(&self.hub.onion)?;
        let service = profile.service.0.onion().ok_or(FleetError::Invalid)?;
        if profile.control.node == self.hub.node
            || profile.control.fingerprint == self.hub.fingerprint
            || profile.control.node == self.actor.node
            || profile.control.fingerprint == self.actor.fingerprint
            || control.host() == hub.host()
            || service.host() == hub.host()
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(())
    }

    async fn call<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        path: &'static str,
        request: &I,
        mutation: bool,
    ) -> Result<O> {
        self.call_checked(path, request, mutation, || true).await
    }

    async fn call_checked<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        path: &'static str,
        request: &I,
        mutation: bool,
        current: impl Fn() -> bool,
    ) -> Result<O> {
        require_pin(&self.context, &self.trust, &self.profile)?;
        let connector = self
            .context
            .onion_connector()
            .await
            .map_err(|_| FleetError::Unavailable)?;
        require_pin(&self.context, &self.trust, &self.profile)?;
        let dialer = FleetDialer::new(
            self.context.fleet_caller().clone(),
            connector.onion_client_owner(),
        );
        let target = NodeIdentity {
            node_id: self.profile.0.node_id().clone(),
            public_key: self.profile.public_key().to_vec(),
            key_ref: String::new(),
        };
        let response = dialer
            .call_while(&self.hub, &target, path, request, || {
                current() && require_pin(&self.context, &self.trust, &self.profile).is_ok()
            })
            .await
            .map_err(|error| FleetError::from_wire(error, mutation))?;
        require_pin(&self.context, &self.trust, &self.profile)
            .and_then(|()| current().then_some(()).ok_or(FleetError::Denied))
            .map_err(|error| {
                if mutation {
                    FleetError::OutcomeUnknown
                } else {
                    error
                }
            })?;
        Ok(response)
    }
}

impl FleetReceiptReader {
    /// Use this managed Worker route to read original application receipts.
    #[doc(hidden)]
    pub fn with_managed_worker(
        mut self,
        profile: &ConnectionProfile,
        owner: Arc<MountedRollover>,
    ) -> Result<Self> {
        self.worker_routes.enroll(&self.context, profile, owner)?;
        Ok(self)
    }

    /// Adds an application trust check that can only narrow the context's pin.
    #[must_use]
    pub fn with_current_trust(
        mut self,
        current: impl Fn(&ConnectionProfile) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.trust = Some(Arc::new(current));
        self
    }
}

fn require_pin(
    context: &NodeContext,
    trust: &Option<Trust>,
    profile: &ConnectionProfile,
) -> Result<()> {
    context
        .require_fleet_pin(profile)
        .map_err(|_| FleetError::Denied)?;
    if trust.as_ref().is_some_and(|check| !check(profile)) {
        return Err(FleetError::Denied);
    }
    Ok(())
}

fn bind(profile: &ConnectionProfile, locator: &OnionLocator) -> Result<PeerBinding> {
    let binding = PeerBinding {
        node: profile.node_id().to_owned(),
        fingerprint: fingerprint(profile.public_key())?,
        onion: locator.to_string(),
    };
    binding
        .valid()
        .then_some(binding)
        .ok_or(FleetError::Invalid)
}

fn canonical_onion(address: &str) -> Result<OnionLocator> {
    let locator: OnionLocator = address.parse().map_err(|_| FleetError::Invalid)?;
    (locator.to_string() == address)
        .then_some(locator)
        .ok_or(FleetError::Invalid)
}

fn fingerprint(public: &[u8]) -> Result<[u8; 32]> {
    node_key_fingerprint(public).ok_or(FleetError::Invalid)
}

fn valid_label(id: &str) -> bool {
    !id.is_empty() && id.len() <= 255 && !id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}
