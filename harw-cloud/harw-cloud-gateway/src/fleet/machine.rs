//! Fleet coordination transitions. A caller must serialize each transition
//! with its durable write and obtain authentication from local trust owners.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroU64};

pub type Digest = [u8; 32];
pub(super) const SURRENDER_SIGNATURE_BYTES: usize = 4627;
pub type Result<T> = std::result::Result<T, FleetError>;

#[path = "hosted_turn.rs"]
mod hosted_turn;
#[path = "process_reservation.rs"]
mod process_reservation;
use hosted_turn::{HostedTurnRecord, HostedTurnResult};
pub use hosted_turn::{HostedTurnReservation, PlacementObservation};
use process_reservation::ProcessRecord;
pub use process_reservation::ProcessReservation;

const MAX_MEMBERSHIPS: usize = 256;
pub(super) const MAX_OUTCOMES: usize = 1024;
const MAX_PLACEMENTS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(rename_all = "snake_case"))]
pub enum FleetError {
    Denied,
    Invalid,
    Conflict,
    Stale,
    Frozen,
    AwaitingWorkerFence,
    AwaitingWorkerAdoption,
    Unavailable,
    Withdrawn,
    Capacity,
    DurabilityUncertain,
}

impl std::fmt::Display for FleetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Denied => "fleet authorization denied",
            Self::Invalid => "invalid fleet state or input",
            Self::Conflict => "operation identity already binds different input",
            Self::Stale => "stale fleet generation or membership revision",
            Self::Frozen => "fleet control frozen for handover",
            Self::AwaitingWorkerFence => "awaiting durable worker fences",
            Self::AwaitingWorkerAdoption => "awaiting durable worker adoption",
            Self::Unavailable => "fleet authority unavailable",
            Self::Withdrawn => "fleet authority surrendered",
            Self::Capacity => "fleet record limit reached",
            Self::DurabilityUncertain => "fleet record durability uncertain",
        })
    }
}

impl std::error::Error for FleetError {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct PeerBinding {
    pub node: String,
    pub fingerprint: Digest,
    pub onion: String,
}

impl PeerBinding {
    pub fn valid(&self) -> bool {
        valid_id(&self.node) && self.fingerprint != [0; 32] && valid_id(&self.onion)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.node == other.node
            || self.fingerprint == other.fingerprint
            || self.onion == other.onion
    }
}

/// Exact existing user/device enrollment, including its non-reusable revision.
/// The trusted application adapter resolves this from the live local registry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Member {
    pub tenant: String,
    pub user: String,
    pub device: String,
    pub node: String,
    pub fingerprint: Digest,
    pub issued_revision: u64,
}

impl Member {
    pub fn valid(&self) -> bool {
        [&self.tenant, &self.user, &self.device, &self.node]
            .into_iter()
            .all(|id| valid_id(id))
            && self.fingerprint != [0; 32]
            && self.issued_revision > 0
    }

    fn independent_of(&self, endpoint: &PeerBinding) -> bool {
        self.node != endpoint.node && self.fingerprint != endpoint.fingerprint
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(rename_all = "snake_case"))]
pub enum Role {
    Worker,
    HubCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct RoleGrant {
    pub role: Role,
    pub host: Member,
    pub endpoint: PeerBinding,
    pub worker_epoch: Option<NonZeroU64>,
}

impl RoleGrant {
    fn valid(&self, tenant: &str) -> bool {
        self.host.tenant == tenant
            && self.host.valid()
            && self.endpoint.valid()
            && self.host.independent_of(&self.endpoint)
            && (self.role == Role::Worker) == self.worker_epoch.is_some()
    }

    pub fn matches_worker_epoch(&self, current: Option<NonZeroU64>) -> bool {
        self.role == Role::Worker && self.worker_epoch.is_some() && self.worker_epoch == current
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub enum MembershipChange {
    Grant(RoleGrant),
    Revoke(Role, PeerBinding),
    Rotate { old: PeerBinding, grant: RoleGrant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Membership {
    pub grant: RoleGrant,
    pub issued: u64,
    pub revoked: Option<u64>,
    pub retirement: Option<Transition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct HubBinding {
    pub endpoint: PeerBinding,
    pub generation: u64,
    pub revision: u64,
}

impl HubBinding {
    fn valid(&self) -> bool {
        self.endpoint.valid() && self.generation > 0 && self.revision > 0
    }

    fn continues(&self, previous: &Self) -> bool {
        self.endpoint == previous.endpoint
            && self.generation == previous.generation
            && self.revision >= previous.revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct PreparedCandidate {
    pub id: String,
    pub fleet: String,
    pub previous: HubBinding,
    pub endpoint: PeerBinding,
    pub actor: Member,
    pub nonce: Digest,
}

impl PreparedCandidate {
    fn valid(&self) -> bool {
        valid_operation(&self.id, self.nonce)
            && valid_id(&self.fleet)
            && self.actor.valid()
            && self.actor.independent_of(&self.endpoint)
            && self.previous.valid()
            && self.endpoint.valid()
            && !self.endpoint.overlaps(&self.previous.endpoint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct TransferRequest {
    pub id: String,
    pub digest: Digest,
    pub expected: HubBinding,
    pub preparation: PreparedCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct HandoverIntent {
    pub operation: String,
    pub digest: Digest,
    pub actor: Member,
    pub previous: HubBinding,
    pub preparation: PreparedCandidate,
    pub successor: u64,
    pub obligations: Vec<WorkerObligation>,
}

impl HandoverIntent {
    fn matches(&self, request: &TransferRequest) -> bool {
        self.operation == request.id
            && self.digest == request.digest
            && self.previous == request.expected
            && self.preparation == request.preparation
    }

    fn valid(&self) -> bool {
        valid_operation(&self.operation, self.digest)
            && self.actor == self.preparation.actor
            && self.preparation.valid()
            && self.previous == self.preparation.previous
            && self.previous.generation.checked_add(1) == Some(self.successor)
            && self.obligations.len() <= MAX_MEMBERSHIPS
            && self
                .obligations
                .iter()
                .all(|worker| worker.endpoint.valid())
            && self
                .obligations
                .windows(2)
                .all(|pair| pair[0].endpoint < pair[1].endpoint)
    }
}

/// The precise worker activation that could still accept predecessor control.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct WorkerObligation {
    pub endpoint: PeerBinding,
    pub epoch: NonZeroU64,
    pub retire: bool,
}

impl HandoverIntent {
    fn obligation(&self, endpoint: &PeerBinding) -> Option<&WorkerObligation> {
        let idx = self
            .obligations
            .binary_search_by(|row| row.endpoint.cmp(endpoint))
            .ok()?;
        self.obligations.get(idx)
    }
}

/// Small transition reference used by both workers and the staging candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Transition {
    pub fleet: String,
    pub operation: String,
    pub digest: Digest,
    pub successor: u64,
}

impl From<&HandoverIntent> for Transition {
    fn from(intent: &HandoverIntent) -> Self {
        Self {
            fleet: intent.preparation.fleet.clone(),
            operation: intent.operation.clone(),
            digest: intent.digest,
            successor: intent.successor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct FenceAck {
    pub worker: WorkerObligation,
    pub transition: Transition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Checkpoint {
    pub intent: HandoverIntent,
    pub snapshot: FleetSnapshot,
    pub fences: Vec<FenceAck>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct StageAck {
    pub transition: Transition,
    pub checkpoint_digest: Digest,
    pub worker_obligations_digest: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct SurrenderDecision {
    pub stage: StageAck,
    pub previous: HubBinding,
    pub candidate: PeerBinding,
    pub tenant: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct SurrenderProof {
    pub key_version: NonZeroU32,
    pub signature: Vec<u8>,
}

impl SurrenderProof {
    fn valid(&self) -> bool {
        self.signature.len() == SURRENDER_SIGNATURE_BYTES
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct SurrenderArtifact {
    pub decision: SurrenderDecision,
    pub proof: SurrenderProof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct CommitReceipt {
    pub surrender: SurrenderArtifact,
    pub current: HubBinding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct AdoptionAck {
    pub worker: WorkerObligation,
    pub stage: StageAck,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct WorkerEnrollment {
    pub hub: HubBinding,
    pub tenant: String,
    pub epoch: NonZeroU64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(rename_all = "snake_case"))]
pub enum TransferOutcome {
    Unknown,
    Pending(Transition),
    Surrendered(SurrenderDecision),
    Committed(CommitReceipt),
}

/// The exact command identity and scope that the coordinator may reserve.
/// The effect owner still validates its own permissions and workload input.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Control {
    pub fleet: String,
    pub actor: Member,
    pub worker: PeerBinding,
    pub worker_epoch: NonZeroU64,
    pub id: String,
    pub digest: Digest,
    pub hub: HubBinding,
}

impl Control {
    fn valid(&self, fleet: &str, tenant: &str) -> bool {
        self.fleet == fleet
            && self.actor.tenant == tenant
            && self.actor.valid()
            && self.worker.valid()
            && valid_operation(&self.id, self.digest)
            && self.hub.valid()
    }

    fn same_operation(&self, other: &Self) -> bool {
        self.actor == other.actor && self.id == other.id
    }

    fn same_input(&self, other: &Self) -> bool {
        self.same_operation(other)
            && self.digest == other.digest
            && self.worker == other.worker
            && self.worker_epoch == other.worker_epoch
            && self.fleet == other.fleet
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    New,
    Existing,
}

/// Owner-scoped reference. Owner epoch and placement generation outlive the
/// coordinator and serve different admission checks from HubBinding.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct Placement {
    pub worker: PeerBinding,
    pub session: String,
    pub instance: String,
    pub owner_epoch: u64,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hosted_turn: Option<(NonZeroU64, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
struct MembershipReceipt {
    id: String,
    digest: Digest,
    change: MembershipChange,
    revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
struct TransferRecord {
    request: TransferRequest,
    outcome: TransferOutcome,
    proof: Option<SurrenderProof>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct FleetSnapshot {
    pub fleet: String,
    pub manager: Member,
    pub revision: u64,
    pub grants: Vec<Membership>,
    pub placements: Vec<Placement>,
    membership_operations: Vec<MembershipReceipt>,
    controls: Vec<Control>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hosted_turns: Vec<HostedTurnRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    processes: Vec<ProcessRecord>,
    handovers: Vec<TransferRecord>,
}

impl FleetSnapshot {
    fn grant(&self, role: Role, endpoint: &PeerBinding) -> Option<&RoleGrant> {
        self.grants
            .iter()
            .find(|row| {
                row.revoked.is_none() && row.grant.role == role && &row.grant.endpoint == endpoint
            })
            .map(|row| &row.grant)
    }

    fn obligations(&self) -> Vec<WorkerObligation> {
        let mut obligations: Vec<_> = self
            .grants
            .iter()
            .filter(|row| row.retirement.is_none())
            .filter_map(|row| {
                Some(WorkerObligation {
                    endpoint: row.grant.endpoint.clone(),
                    epoch: row.grant.worker_epoch?,
                    retire: row.revoked.is_some(),
                })
            })
            .collect();
        obligations.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        obligations
    }

    fn retire_worker(&mut self, binding: &WorkerObligation, transition: &Transition) -> Result<()> {
        let row = self
            .grants
            .iter_mut()
            .find(|row| {
                row.grant.endpoint == binding.endpoint
                    && row.grant.worker_epoch == Some(binding.epoch)
                    && row.revoked.is_some()
            })
            .ok_or(FleetError::Stale)?;
        if row
            .retirement
            .as_ref()
            .is_some_and(|existing| existing != transition)
        {
            return Err(FleetError::Conflict);
        }
        row.retirement = Some(transition.clone());
        Ok(())
    }

    fn valid(&self) -> bool {
        valid_id(&self.fleet)
            && self.manager.valid()
            && self.revision > 0
            && self.grants.len() <= MAX_MEMBERSHIPS
            && self.membership_operations.len() <= MAX_OUTCOMES
            && self.controls.len() <= MAX_OUTCOMES
            && self.hosted_turns_valid()
            && self.processes_valid()
            && self.handovers.len() <= MAX_OUTCOMES
            && self.placements.len() <= MAX_PLACEMENTS
            && self.grants.iter().all(|row| {
                row.grant.valid(&self.manager.tenant)
                    && row.issued > 0
                    && row.issued <= self.revision
                    && row
                        .revoked
                        .is_none_or(|revoked| row.issued < revoked && revoked <= self.revision)
                    && row.retirement.as_ref().is_none_or(|retirement| {
                        row.grant.role == Role::Worker && row.revoked.is_some()
                            && self.handovers.iter().any(|history| matches!(&history.outcome,
                                TransferOutcome::Committed(receipt) if &receipt.surrender.decision.stage.transition == retirement))
                    })
            })
            && !duplicate(
                self.grants
                    .iter()
                    .map(|row| (&row.grant.endpoint, row.grant.worker_epoch)),
            )
            && !duplicate(
                self.grants
                    .iter()
                    .filter(|row| row.retirement.is_none())
                    .map(|row| &row.grant.endpoint),
            )
            && !duplicate(self.membership_operations.iter().map(|receipt| &receipt.id))
            && !duplicate(
                self.controls
                    .iter()
                    .map(|control| (&control.actor, &control.id)),
            )
            && !duplicate(self.handovers.iter().map(|record| &record.request.id))
            && self.handovers.iter().all(|record| {
                record.proof.as_ref().is_none_or(|proof| {
                    proof.valid() && matches!(record.outcome, TransferOutcome::Surrendered(_))
                }) && match &record.outcome {
                    TransferOutcome::Committed(receipt) => receipt.valid(),
                    _ => true,
                }
            })
            && !duplicate(
                self.placements
                    .iter()
                    .map(|row| (&row.worker, &row.session)),
            )
            && self.membership_operations.iter().all(|receipt| {
                valid_operation(&receipt.id, receipt.digest)
                    && receipt.revision > 1
                    && receipt.revision <= self.revision
            })
            && self
                .controls
                .iter()
                .all(|control| control.valid(&self.fleet, &self.manager.tenant))
            && self.placements.iter().all(|row| {
                row.worker.valid()
                    && valid_id(&row.session)
                    && valid_id(&row.instance)
                    && row.owner_epoch > 0
                    && row.generation > 0
                    && self.grants.iter().any(|grant| {
                        grant.grant.role == Role::Worker && grant.grant.endpoint == row.worker
                    })
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
enum HubPhase {
    Standby {
        preparation: Option<PreparedCandidate>,
    },
    Active {
        binding: HubBinding,
        adopted: BTreeSet<PeerBinding>,
        awaiting: BTreeSet<PeerBinding>,
    },
    Fencing {
        intent: HandoverIntent,
        fences: Vec<FenceAck>,
    },
    Staged {
        checkpoint: Box<Checkpoint>,
        stage: StageAck,
    },
    Surrendered {
        decision: SurrenderDecision,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct HubJournal {
    fleet: String,
    local: PeerBinding,
    high_water: u64,
    state: Option<FleetSnapshot>,
    phase: HubPhase,
}

impl HubJournal {
    pub fn genesis(fleet: String, local: PeerBinding, manager: Member) -> Result<Self> {
        if !manager.valid() || !manager.independent_of(&local) {
            return Err(FleetError::Invalid);
        }
        let mut journal = Self::candidate(fleet.clone(), local.clone())?;
        journal.high_water = 1;
        journal.state = Some(FleetSnapshot {
            fleet,
            manager: manager.clone(),
            revision: 1,
            grants: vec![Membership {
                grant: RoleGrant {
                    role: Role::HubCandidate,
                    host: manager,
                    endpoint: local.clone(),
                    worker_epoch: None,
                },
                issued: 1,
                revoked: None,
                retirement: None,
            }],
            placements: Vec::new(),
            membership_operations: Vec::new(),
            controls: Vec::new(),
            hosted_turns: Vec::new(),
            processes: Vec::new(),
            handovers: Vec::new(),
        });
        journal.phase = HubPhase::Active {
            binding: HubBinding {
                endpoint: local,
                generation: 1,
                revision: 1,
            },
            adopted: BTreeSet::new(),
            awaiting: BTreeSet::new(),
        };
        Ok(journal)
    }

    pub fn candidate(fleet: String, local: PeerBinding) -> Result<Self> {
        if !valid_id(&fleet) || !local.valid() {
            return Err(FleetError::Invalid);
        }
        Ok(Self {
            fleet,
            local,
            high_water: 0,
            state: None,
            phase: HubPhase::Standby { preparation: None },
        })
    }

    pub fn local(&self) -> &PeerBinding {
        &self.local
    }

    pub fn fleet(&self) -> &str {
        &self.fleet
    }

    pub fn active(&self) -> Result<&HubBinding> {
        match &self.phase {
            HubPhase::Active { binding, .. } => Ok(binding),
            HubPhase::Fencing { .. } => Err(FleetError::Frozen),
            HubPhase::Surrendered { .. } => Err(FleetError::Withdrawn),
            _ => Err(FleetError::Unavailable),
        }
    }

    #[cfg(feature = "hub-fleet-onion")]
    pub(super) fn candidate_authority_origin(
        &self,
        candidate: &PeerBinding,
    ) -> Result<&HubBinding> {
        match &self.phase {
            HubPhase::Active { binding, .. } => Ok(binding),
            HubPhase::Fencing { intent, .. } if &intent.preparation.endpoint == candidate => {
                Ok(&intent.previous)
            }
            HubPhase::Surrendered { decision } if &decision.candidate == candidate => {
                Ok(&decision.previous)
            }
            _ => Err(FleetError::Denied),
        }
    }

    pub fn snapshot(&self, actor: &Member) -> Result<&FleetSnapshot> {
        let state = self.state.as_ref().ok_or(FleetError::Denied)?;
        if &state.manager != actor {
            return Err(FleetError::Denied);
        }
        Ok(state)
    }

    pub fn current_role(&self, role: Role, endpoint: &PeerBinding) -> Option<&RoleGrant> {
        self.state.as_ref()?.grant(role, endpoint)
    }

    pub fn membership_retry(
        &self,
        actor: &Member,
        id: &str,
        digest: Digest,
    ) -> Result<Option<u64>> {
        let state = self.snapshot(actor)?;
        let Some(record) = state.membership_operations.iter().find(|row| row.id == id) else {
            return Ok(None);
        };
        if record.digest != digest {
            return Err(FleetError::Conflict);
        }
        Ok(Some(record.revision))
    }

    pub fn apply_membership(
        &mut self,
        actor: &Member,
        expected: u64,
        id: &str,
        digest: Digest,
        change: MembershipChange,
    ) -> Result<u64> {
        let state = self.snapshot(actor)?;
        if !valid_operation(id, digest) {
            return Err(FleetError::Invalid);
        }
        if let Some(record) = state
            .membership_operations
            .iter()
            .find(|record| record.id == id)
        {
            return if record.digest == digest && record.change == change {
                Ok(record.revision)
            } else {
                Err(FleetError::Conflict)
            };
        }
        let active = self.active()?.clone();
        if state.revision != expected {
            return Err(FleetError::Stale);
        }
        if state.membership_operations.len() == MAX_OUTCOMES {
            return Err(FleetError::Capacity);
        }
        let revision = next(expected)?;
        let (retire, enroll) = match &change {
            MembershipChange::Grant(grant) => (None, Some(grant)),
            MembershipChange::Revoke(role, endpoint) => (Some((*role, endpoint)), None),
            MembershipChange::Rotate { old, grant } => (Some((grant.role, old)), Some(grant)),
        };
        let replaced = if let Some((role, retired)) = retire {
            if retired == &active.endpoint {
                return Err(FleetError::Denied);
            }
            Some(
                state
                    .grants
                    .iter()
                    .position(|row| {
                        row.revoked.is_none()
                            && row.grant.role == role
                            && &row.grant.endpoint == retired
                    })
                    .ok_or(FleetError::Stale)?,
            )
        } else {
            None
        };
        if let Some(enroll) = enroll {
            if state.grants.len() == MAX_MEMBERSHIPS {
                return Err(FleetError::Capacity);
            }
            if !enroll.valid(&state.manager.tenant)
                || !state.manager.independent_of(&enroll.endpoint)
            {
                return Err(FleetError::Denied);
            }
            for (index, row) in state.grants.iter().enumerate() {
                let fresh_activation = row.retirement.is_some()
                    && row.grant.endpoint == enroll.endpoint
                    && row.grant.worker_epoch < enroll.worker_epoch;
                if !fresh_activation
                    && (row.grant.endpoint.fingerprint == enroll.endpoint.fingerprint
                        || (row.grant.endpoint.overlaps(&enroll.endpoint)
                            && (row.retirement.is_none() && row.grant.role == Role::Worker
                                || Some(index) != replaced && row.revoked.is_none()))
                        || row.grant.endpoint == enroll.endpoint)
                {
                    return Err(FleetError::Conflict);
                }
            }
        }
        let state = self.state.as_mut().ok_or(FleetError::Invalid)?;
        if let Some(index) = replaced {
            state.grants[index].revoked = Some(revision);
        }
        if let Some(grant) = enroll {
            state.grants.push(Membership {
                grant: grant.clone(),
                issued: revision,
                revoked: None,
                retirement: None,
            });
        }
        state.revision = revision;
        state.membership_operations.push(MembershipReceipt {
            id: id.into(),
            digest,
            change,
            revision,
        });
        if let HubPhase::Active {
            binding, adopted, ..
        } = &mut self.phase
        {
            binding.revision = revision;
            if let Some(index) = replaced {
                adopted.remove(&state.grants[index].grant.endpoint);
            }
        }
        Ok(revision)
    }

    /// Persist local candidate preparation for one exact predecessor. It
    /// grants no authority and must be paired with a live service probe.
    pub fn prepare_local(
        &mut self,
        previous: &HubBinding,
        actor: &Member,
        id: &str,
        nonce: Digest,
    ) -> Result<PreparedCandidate> {
        let preparation = PreparedCandidate {
            id: id.into(),
            fleet: self.fleet.clone(),
            previous: previous.clone(),
            endpoint: self.local.clone(),
            actor: actor.clone(),
            nonce,
        };
        if !preparation.valid() {
            return Err(FleetError::Invalid);
        }
        if previous.generation < self.high_water {
            return Err(FleetError::Stale);
        }
        match &self.phase {
            HubPhase::Standby {
                preparation: Some(current),
            } if current.id == id && &current.actor == actor && &current.previous == previous => {
                return Ok(current.clone());
            }
            HubPhase::Standby {
                preparation: Some(current),
            } if current.id == id
                || !previous.continues(&current.previous)
                || previous.revision <= current.previous.revision =>
            {
                return Err(FleetError::Conflict);
            }
            HubPhase::Standby { .. } => {}
            HubPhase::Surrendered { decision }
                if previous.generation >= decision.stage.transition.successor => {}
            _ => return Err(FleetError::Frozen),
        }
        self.phase = HubPhase::Standby {
            preparation: Some(preparation.clone()),
        };
        Ok(preparation)
    }

    /// Confirm only a preparation already written by this host's local device.
    /// A remote call may read it after proving that it knows the exact nonce.
    pub fn confirm_preparation(&self, claimed: &PreparedCandidate) -> Result<PreparedCandidate> {
        let local = match &self.phase {
            HubPhase::Standby {
                preparation: Some(local),
            } => local,
            HubPhase::Staged { checkpoint, .. } => &checkpoint.intent.preparation,
            _ => return Err(FleetError::Denied),
        };
        if claimed != local {
            return Err(FleetError::Denied);
        }
        Ok(local.clone())
    }

    /// Read an already persisted local preparation for the exact originally
    /// enrolled caller. The live candidate probe still verifies this value.
    pub fn local_preparation(
        &self,
        id: &str,
        previous: &HubBinding,
        caller: &str,
        fingerprint: Digest,
    ) -> Result<PreparedCandidate> {
        let candidate = match &self.phase {
            HubPhase::Standby {
                preparation: Some(row),
            } => row,
            HubPhase::Staged { checkpoint, .. } => &checkpoint.intent.preparation,
            _ => return Err(FleetError::Denied),
        };
        if candidate.id != id
            || &candidate.previous != previous
            || candidate.actor.node != caller
            || candidate.actor.fingerprint != fingerprint
        {
            return Err(FleetError::Denied);
        }
        Ok(candidate.clone())
    }

    pub fn reserve(&mut self, actor: &Member, request: TransferRequest) -> Result<HandoverIntent> {
        let state = self.snapshot(actor)?;
        if let Some(record) = state
            .handovers
            .iter()
            .find(|record| record.request.id == request.id)
        {
            if record.request != request {
                return Err(FleetError::Conflict);
            }
            return match &self.phase {
                HubPhase::Fencing { intent, .. } if intent.matches(&request) => Ok(intent.clone()),
                _ => Err(FleetError::Stale),
            };
        }
        let previous = self.active()?.clone();
        if matches!(&self.phase, HubPhase::Active { awaiting, .. } if !awaiting.is_empty()) {
            return Err(FleetError::AwaitingWorkerAdoption);
        }
        if previous != request.expected || request.preparation.previous != previous {
            return Err(FleetError::Stale);
        }
        if !request.preparation.valid()
            || request.preparation.fleet != self.fleet
            || !valid_operation(&request.id, request.digest)
        {
            return Err(FleetError::Invalid);
        }
        if state.handovers.len() == MAX_OUTCOMES {
            return Err(FleetError::Capacity);
        }
        if &request.preparation.actor != actor
            || state
                .grant(Role::HubCandidate, &request.preparation.endpoint)
                .is_none_or(|grant| &grant.host != actor)
        {
            return Err(FleetError::Denied);
        }
        let intent = HandoverIntent {
            operation: request.id.clone(),
            digest: request.digest,
            actor: actor.clone(),
            successor: next(previous.generation)?,
            previous,
            preparation: request.preparation.clone(),
            obligations: state.obligations(),
        };
        let state = self.state.as_mut().ok_or(FleetError::Invalid)?;
        state.handovers.push(TransferRecord {
            request,
            outcome: TransferOutcome::Pending((&intent).into()),
            proof: None,
        });
        self.phase = HubPhase::Fencing {
            intent: intent.clone(),
            fences: Vec::new(),
        };
        Ok(intent)
    }

    pub fn transfer_retry(
        &self,
        actor: &Member,
        id: &str,
        digest: Digest,
    ) -> Result<Option<TransferOutcome>> {
        let state = self.snapshot(actor)?;
        let Some(record) = state.handovers.iter().find(|row| row.request.id == id) else {
            return Ok(None);
        };
        if record.request.digest != digest {
            return Err(FleetError::Conflict);
        }
        Ok(Some(record.outcome.clone()))
    }

    pub fn next_fence(
        &self,
        actor: &Member,
        id: &str,
    ) -> Result<Option<(PeerBinding, HandoverIntent)>> {
        self.snapshot(actor)?;
        let HubPhase::Fencing { intent, fences } = &self.phase else {
            return Err(FleetError::Stale);
        };
        if intent.operation != id {
            return Err(FleetError::Stale);
        }
        Ok(intent
            .obligations
            .iter()
            .find(|worker| !fences.iter().any(|ack| &ack.worker == *worker))
            .map(|worker| (worker.endpoint.clone(), intent.clone())))
    }

    /// Return only evidence already released by this local retiring hub.
    pub fn surrender_artifact(
        &self,
        actor: &Member,
        id: &str,
    ) -> Result<Option<SurrenderArtifact>> {
        let state = self.snapshot(actor)?;
        let record = state
            .handovers
            .iter()
            .find(|row| row.request.id == id)
            .ok_or(FleetError::Stale)?;
        match &record.outcome {
            TransferOutcome::Surrendered(decision) if decision.previous.endpoint == self.local => {
                Ok(record.proof.as_ref().map(|proof| SurrenderArtifact {
                    decision: decision.clone(),
                    proof: proof.clone(),
                }))
            }
            TransferOutcome::Committed(receipt)
                if receipt.surrender.decision.previous.endpoint == self.local =>
            {
                Ok(Some(receipt.surrender.clone()))
            }
            _ => Err(FleetError::Stale),
        }
    }

    /// Persist the independently verified signature of the exact irrevocable
    /// decision before any caller is allowed to deliver it to the successor.
    pub fn record_surrender_proof(
        &mut self,
        actor: &Member,
        decision: &SurrenderDecision,
        proof: SurrenderProof,
    ) -> Result<SurrenderArtifact> {
        let operation = &decision.stage.transition.operation;
        if let Some(artifact) = self.surrender_artifact(actor, operation)? {
            return if &artifact.decision == decision {
                Ok(artifact)
            } else {
                Err(FleetError::Conflict)
            };
        }
        if !proof.valid() || decision.previous.endpoint != self.local {
            return Err(FleetError::Invalid);
        }
        let row = self
            .state
            .as_mut()
            .and_then(|state| {
                state
                    .handovers
                    .iter_mut()
                    .find(|row| &row.request.id == operation)
            })
            .ok_or(FleetError::Stale)?;
        if !matches!(&row.outcome, TransferOutcome::Surrendered(current) if current == decision) {
            return Err(FleetError::Conflict);
        }
        row.proof = Some(proof.clone());
        Ok(SurrenderArtifact {
            decision: decision.clone(),
            proof,
        })
    }

    pub fn next_adoption(
        &self,
        actor: &Member,
        receipt: &CommitReceipt,
    ) -> Result<Option<PeerBinding>> {
        self.snapshot(actor)?;
        if !self.receipt_is_current(receipt) {
            return Err(FleetError::Stale);
        }
        let HubPhase::Active { awaiting, .. } = &self.phase else {
            return Err(FleetError::Frozen);
        };
        Ok(awaiting.first().cloned())
    }

    pub fn record_fence(&mut self, sender: &PeerBinding, ack: FenceAck) -> Result<()> {
        if sender != &ack.worker.endpoint {
            return Err(FleetError::Denied);
        }
        let HubPhase::Fencing { intent, fences } = &mut self.phase else {
            return Err(FleetError::Stale);
        };
        if ack.transition != Transition::from(&*intent)
            || intent.obligation(sender) != Some(&ack.worker)
        {
            return Err(FleetError::Stale);
        }
        match fences.binary_search_by(|row| row.worker.endpoint.cmp(sender)) {
            Ok(_) => Ok(()),
            Err(index) => {
                fences.insert(index, ack);
                Ok(())
            }
        }
    }

    pub fn checkpoint(&self) -> Result<Checkpoint> {
        let HubPhase::Fencing { intent, fences } = &self.phase else {
            return Err(FleetError::Stale);
        };
        if intent.obligations.len() != fences.len() {
            return Err(FleetError::AwaitingWorkerFence);
        }
        let snapshot = self.state.clone().ok_or(FleetError::Invalid)?;
        Ok(Checkpoint {
            intent: intent.clone(),
            snapshot,
            fences: fences.clone(),
        })
    }

    pub fn stage(
        &mut self,
        sender: &PeerBinding,
        checkpoint: Checkpoint,
        digest: Digest,
        worker_obligations_digest: Digest,
    ) -> Result<StageAck> {
        let intent = &checkpoint.intent;
        if sender != &intent.previous.endpoint
            || self.local != intent.preparation.endpoint
            || self.fleet != intent.preparation.fleet
        {
            return Err(FleetError::Denied);
        }
        let stage = StageAck {
            transition: intent.into(),
            checkpoint_digest: digest,
            worker_obligations_digest,
        };
        if let HubPhase::Staged {
            checkpoint: current,
            stage: staged,
        } = &self.phase
        {
            return if staged == &stage && current.as_ref() == &checkpoint {
                Ok(staged.clone())
            } else {
                Err(FleetError::Conflict)
            };
        }
        let HubPhase::Standby {
            preparation: Some(local),
        } = &self.phase
        else {
            return Err(FleetError::Stale);
        };
        if local != &intent.preparation || intent.successor <= self.high_water {
            return Err(FleetError::Stale);
        }
        if digest == [0; 32] || worker_obligations_digest == [0; 32] || !checkpoint.valid() {
            return Err(FleetError::Invalid);
        }
        self.phase = HubPhase::Staged {
            checkpoint: Box::new(checkpoint),
            stage: stage.clone(),
        };
        Ok(stage)
    }

    pub fn surrender(
        &mut self,
        sender: &PeerBinding,
        stage: StageAck,
        checkpoint_digest: Digest,
        worker_obligations_digest: Digest,
    ) -> Result<SurrenderDecision> {
        if let HubPhase::Surrendered { decision } = &self.phase {
            return if sender == &decision.candidate
                && decision.stage == stage
                && checkpoint_digest == stage.checkpoint_digest
                && worker_obligations_digest == stage.worker_obligations_digest
            {
                Ok(decision.clone())
            } else {
                Err(FleetError::Conflict)
            };
        }
        let checkpoint = self.checkpoint()?;
        let intent = checkpoint.intent;
        if sender != &intent.preparation.endpoint {
            return Err(FleetError::Denied);
        }
        if stage.transition != Transition::from(&intent)
            || stage.checkpoint_digest != checkpoint_digest
            || stage.worker_obligations_digest != worker_obligations_digest
            || checkpoint_digest == [0; 32]
            || worker_obligations_digest == [0; 32]
        {
            return Err(FleetError::Conflict);
        }
        let decision = SurrenderDecision {
            stage,
            previous: intent.previous,
            candidate: sender.clone(),
            tenant: checkpoint.snapshot.manager.tenant,
        };
        self.record_outcome(
            &intent.operation,
            TransferOutcome::Surrendered(decision.clone()),
        )?;
        self.phase = HubPhase::Surrendered {
            decision: decision.clone(),
        };
        Ok(decision)
    }

    /// Return an exact historical receipt before consulting policy for a new
    /// import. The caller verifies the artifact and predecessor channel.
    pub fn commit(
        &mut self,
        sender: &PeerBinding,
        artifact: &SurrenderArtifact,
        validate_import: impl FnOnce(&FleetSnapshot) -> Result<()>,
    ) -> Result<CommitReceipt> {
        let decision = &artifact.decision;
        if !artifact.proof.valid()
            || sender != &decision.previous.endpoint
            || self.local != decision.candidate
            || self.fleet != decision.stage.transition.fleet
        {
            return Err(FleetError::Denied);
        }
        if let Some(record) = self.state.as_ref().and_then(|state| {
            state
                .handovers
                .iter()
                .find(|row| row.request.id == decision.stage.transition.operation)
        }) {
            if let TransferOutcome::Committed(receipt) = &record.outcome {
                return if &receipt.surrender == artifact {
                    Ok(receipt.clone())
                } else {
                    Err(FleetError::Conflict)
                };
            }
        }
        let HubPhase::Staged { checkpoint, stage } = &self.phase else {
            return Err(FleetError::Stale);
        };
        let intent = &checkpoint.intent;
        if &decision.stage != stage
            || decision.previous != intent.previous
            || decision.tenant != checkpoint.snapshot.manager.tenant
            || intent.successor <= self.high_water
        {
            return Err(FleetError::Conflict);
        }
        validate_import(&checkpoint.snapshot)?;
        let mut state = checkpoint.snapshot.clone();
        let current = HubBinding {
            endpoint: self.local.clone(),
            generation: intent.successor,
            revision: state.revision,
        };
        let receipt = CommitReceipt {
            surrender: artifact.clone(),
            current: current.clone(),
        };
        let record = state
            .handovers
            .iter_mut()
            .find(|row| row.request.id == intent.operation)
            .ok_or(FleetError::Invalid)?;
        record.outcome = TransferOutcome::Committed(receipt.clone());
        let mut awaiting = BTreeSet::new();
        for obligation in &intent.obligations {
            if obligation.retire {
                state.retire_worker(obligation, &decision.stage.transition)?;
            } else {
                awaiting.insert(obligation.endpoint.clone());
            }
        }
        self.high_water = current.generation;
        self.phase = HubPhase::Active {
            binding: current,
            adopted: BTreeSet::new(),
            awaiting,
        };
        self.state = Some(state);
        Ok(receipt)
    }

    pub fn record_commit(
        &mut self,
        actor: &Member,
        sender: &PeerBinding,
        receipt: CommitReceipt,
    ) -> Result<()> {
        let decision = &receipt.surrender.decision;
        let operation = decision.stage.transition.operation.clone();
        let stored = self
            .surrender_artifact(actor, &operation)?
            .ok_or(FleetError::Stale)?;
        if sender != &decision.candidate || stored != receipt.surrender || !receipt.valid() {
            return Err(FleetError::Denied);
        }
        self.record_outcome(&operation, TransferOutcome::Committed(receipt))
    }

    fn record_outcome(&mut self, operation: &str, outcome: TransferOutcome) -> Result<()> {
        let record = self
            .state
            .as_mut()
            .and_then(|state| {
                state
                    .handovers
                    .iter_mut()
                    .find(|row| row.request.id == operation)
            })
            .ok_or(FleetError::Invalid)?;
        record.outcome = outcome;
        record.proof = None;
        Ok(())
    }

    pub fn outcome(&self, actor: &Member, id: &str) -> Result<TransferOutcome> {
        if let HubPhase::Staged { checkpoint, stage } = &self.phase {
            if &checkpoint.snapshot.manager != actor {
                return Err(FleetError::Denied);
            }
            if stage.transition.operation == id {
                return Ok(TransferOutcome::Pending(stage.transition.clone()));
            }
        }
        Ok(self
            .snapshot(actor)?
            .handovers
            .iter()
            .find(|record| record.request.id == id)
            .map_or(TransferOutcome::Unknown, |row| row.outcome.clone()))
    }

    pub fn receipt_is_current(&self, expected: &CommitReceipt) -> bool {
        self.active()
            .is_ok_and(|current| current.continues(&expected.current))
            && self.state.as_ref().is_some_and(|state| {
                state.handovers.iter().any(|row|
                matches!(&row.outcome, TransferOutcome::Committed(receipt) if receipt == expected))
            })
    }

    pub fn worker_adopted(&self, worker: &PeerBinding) -> bool {
        matches!(&self.phase, HubPhase::Active { adopted, .. } if adopted.contains(worker))
            && self.current_role(Role::Worker, worker).is_some()
    }

    /// Durable global readiness for the adopted generation. Revoked workers
    /// already fenced at surrender are represented by retirement, not adoption.
    pub fn all_worker_adoptions_recorded(&self) -> bool {
        matches!(&self.phase, HubPhase::Active { awaiting, .. } if awaiting.is_empty())
    }

    pub fn record_enrollment(
        &mut self,
        worker: &PeerBinding,
        enrolled: &WorkerEnrollment,
    ) -> Result<()> {
        let state = self.state.as_ref().ok_or(FleetError::Unavailable)?;
        if enrolled.tenant != state.manager.tenant
            || !state.grant(Role::Worker, worker).is_some_and(|grant| {
                grant.host.tenant == enrolled.tenant
                    && grant.matches_worker_epoch(Some(enrolled.epoch))
            })
        {
            return Err(FleetError::Denied);
        }
        let HubPhase::Active {
            binding,
            adopted,
            awaiting,
        } = &mut self.phase
        else {
            return Err(FleetError::Frozen);
        };
        if !binding.continues(&enrolled.hub) || awaiting.contains(worker) {
            return Err(FleetError::Stale);
        }
        adopted.insert(worker.clone());
        Ok(())
    }

    pub fn adoption_assignment(
        &self,
        worker: &PeerBinding,
        receipt: &CommitReceipt,
    ) -> Result<(WorkerObligation, Option<RoleGrant>)> {
        if !self.receipt_is_current(receipt) {
            return Err(FleetError::Stale);
        }
        let state = self.state.as_ref().ok_or(FleetError::Unavailable)?;
        let HubPhase::Active { awaiting, .. } = &self.phase else {
            return Err(FleetError::Frozen);
        };
        if !awaiting.contains(worker) {
            return Err(FleetError::Denied);
        }
        let obligation = state
            .obligations()
            .into_iter()
            .find(|row| &row.endpoint == worker)
            .ok_or(FleetError::Denied)?;
        let grant = state.grant(Role::Worker, worker).cloned();
        Ok((obligation, grant))
    }

    pub fn record_adoption(&mut self, sender: &PeerBinding, ack: &AdoptionAck) -> Result<()> {
        if sender != &ack.worker.endpoint {
            return Err(FleetError::Denied);
        }
        let state = self.state.as_mut().ok_or(FleetError::Unavailable)?;
        let HubPhase::Active {
            binding,
            adopted,
            awaiting,
        } = &mut self.phase
        else {
            return Err(FleetError::Frozen);
        };
        if !state.handovers.iter().any(|row| matches!(&row.outcome, TransferOutcome::Committed(receipt)
            if receipt.current.generation == binding.generation && receipt.surrender.decision.stage == ack.stage)) {
            return Err(FleetError::Stale);
        }
        let current = state.grant(Role::Worker, sender);
        if ack.worker.retire {
            if current.is_some()
                || !state.grants.iter().any(|row| {
                    &row.grant.endpoint == sender
                        && row.grant.worker_epoch == Some(ack.worker.epoch)
                        && row.revoked.is_some()
                })
            {
                return Err(FleetError::Denied);
            }
            state.retire_worker(&ack.worker, &ack.stage.transition)?;
        } else {
            if !current.is_some_and(|grant| grant.matches_worker_epoch(Some(ack.worker.epoch))) {
                return Err(FleetError::Denied);
            }
            adopted.insert(sender.clone());
        }
        awaiting.remove(sender);
        Ok(())
    }

    pub fn reserve_control(&mut self, actor: &Member, operation: Control) -> Result<Admission> {
        let state = self.snapshot(actor)?;
        if &operation.actor != actor || !operation.valid(&self.fleet, &actor.tenant) {
            return Err(FleetError::Denied);
        }
        if let Some(existing) = state
            .controls
            .iter()
            .find(|row| row.same_operation(&operation))
        {
            return if existing.same_input(&operation) {
                Ok(Admission::Existing)
            } else {
                Err(FleetError::Conflict)
            };
        }
        if self.active()? != &operation.hub {
            return Err(FleetError::Stale);
        }
        if !self
            .current_role(Role::Worker, &operation.worker)
            .is_some_and(|grant| grant.matches_worker_epoch(Some(operation.worker_epoch)))
        {
            return Err(FleetError::Denied);
        }
        if !self.worker_adopted(&operation.worker) {
            return Err(FleetError::AwaitingWorkerAdoption);
        }
        if state.controls.len() == MAX_OUTCOMES {
            return Err(FleetError::Capacity);
        }
        self.state
            .as_mut()
            .ok_or(FleetError::Invalid)?
            .controls
            .push(operation);
        Ok(Admission::New)
    }

    pub fn valid(&self) -> bool {
        if !valid_id(&self.fleet)
            || !self.local.valid()
            || self.state.as_ref().is_some_and(|state| {
                !state.valid()
                    || state.fleet != self.fleet
                    || !state.manager.independent_of(&self.local)
            })
        {
            return false;
        }
        let binding_valid = |binding: &HubBinding| {
            binding.valid()
                && binding.endpoint == self.local
                && binding.generation == self.high_water
                && self.state.as_ref().is_some_and(|state| {
                    state.revision == binding.revision
                        && state.grant(Role::HubCandidate, &self.local).is_some()
                })
        };
        match &self.phase {
            HubPhase::Active {
                binding,
                adopted,
                awaiting,
            } => {
                binding_valid(binding)
                    && adopted.is_disjoint(awaiting)
                    && self.state.as_ref().is_some_and(|state| {
                        let obligations = state.obligations();
                        awaiting
                            .iter()
                            .all(|peer| obligations.iter().any(|row| &row.endpoint == peer))
                    })
                    && adopted
                        .iter()
                        .all(|worker| self.current_role(Role::Worker, worker).is_some())
            }
            HubPhase::Fencing { intent, fences } => {
                binding_valid(&intent.previous)
                    && intent.valid()
                    && self.state.as_ref().is_some_and(|state| {
                        intent.actor == state.manager
                            && intent.obligations == state.obligations()
                            && intent.preparation.fleet == self.fleet
                            && state
                                .grant(Role::HubCandidate, &intent.preparation.endpoint)
                                .is_some()
                    })
                    && fences_valid(intent, fences)
            }
            HubPhase::Staged { checkpoint, stage } => {
                checkpoint.valid()
                    && checkpoint.intent.preparation.endpoint == self.local
                    && checkpoint.intent.preparation.fleet == self.fleet
                    && checkpoint.intent.successor > self.high_water
                    && stage.transition == Transition::from(&checkpoint.intent)
                    && stage.checkpoint_digest != [0; 32]
                    && stage.worker_obligations_digest != [0; 32]
            }
            HubPhase::Standby { preparation } => preparation.as_ref().is_none_or(|ready| {
                ready.valid()
                    && ready.fleet == self.fleet
                    && ready.endpoint == self.local
                    && ready.previous.generation >= self.high_water
            }),
            HubPhase::Surrendered { decision } => {
                binding_valid(&decision.previous)
                    && decision.stage.transition.fleet == self.fleet
                    && decision.previous.generation.checked_add(1)
                        == Some(decision.stage.transition.successor)
                    && decision.stage.checkpoint_digest != [0; 32]
                    && decision.stage.worker_obligations_digest != [0; 32]
                    && self.state.as_ref().is_some_and(|state| {
                        state.manager.tenant == decision.tenant
                            && state
                                .grant(Role::HubCandidate, &decision.candidate)
                                .is_some()
                    })
            }
        }
    }
}

impl Checkpoint {
    fn valid(&self) -> bool {
        let intent = &self.intent;
        intent.valid()
            && self.snapshot.valid()
            && intent.actor == self.snapshot.manager
            && self.snapshot.fleet == intent.preparation.fleet
            && self.snapshot.revision == intent.previous.revision
            && self
                .snapshot
                .grant(Role::HubCandidate, &intent.previous.endpoint)
                .is_some()
            && self
                .snapshot
                .grant(Role::HubCandidate, &intent.preparation.endpoint)
                .is_some()
            && self.snapshot.obligations() == intent.obligations
            && self.fences.len() == intent.obligations.len()
            && fences_valid(intent, &self.fences)
            && self.snapshot.handovers.iter().any(|record| {
                intent.matches(&record.request)
                    && record.outcome == TransferOutcome::Pending(intent.into())
            })
    }
}

impl CommitReceipt {
    fn valid(&self) -> bool {
        let stage = &self.surrender.decision.stage;
        self.current.valid()
            && self.surrender.proof.valid()
            && self.surrender.decision.previous.valid()
            && stage.checkpoint_digest != [0; 32]
            && stage.worker_obligations_digest != [0; 32]
            && valid_id(&self.surrender.decision.tenant)
            && self.current.endpoint == self.surrender.decision.candidate
            && self.current.revision == self.surrender.decision.previous.revision
            && self.current.generation == stage.transition.successor
            && self.surrender.decision.previous.generation.checked_add(1)
                == Some(self.current.generation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "hub-fleet", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "hub-fleet", serde(deny_unknown_fields))]
pub struct WorkerJournal {
    fleet: String,
    tenant: String,
    local: PeerBinding,
    hub: HubBinding,
    epoch: NonZeroU64,
    retired: bool,
    fenced: Option<HandoverIntent>,
    adoption: Option<CommitReceipt>,
    accepted: Vec<Control>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hosted_turns: Vec<HostedTurnResult>,
}

impl WorkerJournal {
    pub fn enrolled(
        fleet: String,
        tenant: String,
        local: PeerBinding,
        hub: HubBinding,
        epoch: NonZeroU64,
    ) -> Result<Self> {
        let journal = Self {
            fleet,
            tenant,
            local,
            hub,
            epoch,
            retired: false,
            fenced: None,
            adoption: None,
            accepted: Vec::new(),
            hosted_turns: Vec::new(),
        };
        if !journal.valid() {
            return Err(FleetError::Invalid);
        }
        Ok(journal)
    }

    pub fn local(&self) -> &PeerBinding {
        &self.local
    }

    pub fn fleet(&self) -> &str {
        &self.fleet
    }

    pub fn active_hub(&self) -> Result<&HubBinding> {
        if self.retired {
            return Err(FleetError::Withdrawn);
        }
        if self.fenced.is_some() {
            return Err(FleetError::Frozen);
        }
        Ok(&self.hub)
    }

    pub fn epoch(&self) -> NonZeroU64 {
        self.epoch
    }

    #[cfg(any(feature = "hub-fleet-hosted-turns", feature = "hub-fleet-compile"))]
    pub(super) fn tenant(&self) -> &str {
        &self.tenant
    }

    #[cfg(feature = "hub-fleet-compile")]
    pub(super) fn compile_role_current(&self) -> bool {
        !self.retired
    }

    pub fn enrollment(&self) -> Result<WorkerEnrollment> {
        Ok(WorkerEnrollment {
            hub: self.active_hub()?.clone(),
            tenant: self.tenant.clone(),
            epoch: self.epoch,
        })
    }

    pub fn pre_fence(&mut self, sender: &PeerBinding, intent: &HandoverIntent) -> Result<FenceAck> {
        if sender != &intent.previous.endpoint
            || intent.preparation.fleet != self.fleet
            || intent.actor.tenant != self.tenant
        {
            return Err(FleetError::Denied);
        }
        let obligation = intent
            .obligation(&self.local)
            .filter(|row| row.epoch == self.epoch)
            .ok_or(FleetError::Denied)?;
        if !intent.valid() || !intent.previous.continues(&self.hub) {
            return Err(FleetError::Stale);
        }
        if let Some(current) = &self.fenced {
            if current != intent {
                return Err(FleetError::Conflict);
            }
        } else {
            if self.retired {
                return Err(FleetError::Withdrawn);
            }
            self.fenced = Some(intent.clone());
            self.retired = obligation.retire;
        }
        Ok(FenceAck {
            worker: obligation.clone(),
            transition: intent.into(),
        })
    }

    pub fn adopt(
        &mut self,
        candidate: &PeerBinding,
        receipt: &CommitReceipt,
        assignment: &WorkerObligation,
        obligations_digest: impl FnOnce(&[WorkerObligation]) -> Result<Digest>,
    ) -> Result<AdoptionAck> {
        let surrender = &receipt.surrender.decision;
        if assignment.endpoint != self.local
            || assignment.epoch != self.epoch
            || candidate != &surrender.candidate
            || surrender.tenant != self.tenant
            || !receipt.valid()
        {
            return Err(FleetError::Denied);
        }
        let ack = AdoptionAck {
            worker: assignment.clone(),
            stage: surrender.stage.clone(),
        };
        if self.adoption.as_ref() == Some(receipt) && self.fenced.is_none() {
            if self.retired && !assignment.retire {
                return Err(FleetError::Withdrawn);
            }
            self.retired = assignment.retire;
            return Ok(ack);
        }
        if self.retired {
            return Err(FleetError::Withdrawn);
        }
        let intent = self.fenced.as_ref().ok_or(FleetError::Stale)?;
        if surrender.stage.transition != Transition::from(intent)
            || intent.previous != surrender.previous
            || &intent.preparation.endpoint != candidate
            || obligations_digest(&intent.obligations)? != surrender.stage.worker_obligations_digest
        {
            return Err(FleetError::Stale);
        }
        self.hub = receipt.current.clone();
        self.adoption = Some(receipt.clone());
        self.fenced = None;
        self.retired = assignment.retire;
        Ok(ack)
    }

    /// Record the one-use reservation before handing work to the existing
    /// effect owner. Existing reservations are readback, never a new launch.
    pub fn accept(
        &mut self,
        sender: &PeerBinding,
        control: &Control,
        currently_allowed: bool,
    ) -> Result<Admission> {
        if !currently_allowed
            || sender != &control.hub.endpoint
            || control.worker != self.local
            || control.worker_epoch != self.epoch
            || !control.valid(&self.fleet, &self.tenant)
        {
            return Err(FleetError::Denied);
        }
        if self.retired {
            return Err(FleetError::Withdrawn);
        }
        if !control.hub.continues(&self.hub) {
            return Err(FleetError::Stale);
        }
        if let Some(existing) = self.accepted.iter().find(|row| row.same_operation(control)) {
            return if existing.same_input(control) {
                Ok(Admission::Existing)
            } else {
                Err(FleetError::Conflict)
            };
        }
        if self.fenced.is_some() {
            return Err(FleetError::Frozen);
        }
        if self.accepted.len() == MAX_OUTCOMES {
            return Err(FleetError::Capacity);
        }
        self.hub.revision = control.hub.revision;
        self.accepted.push(control.clone());
        Ok(Admission::New)
    }

    pub fn accepted(&self, actor: &Member, id: &str) -> Option<&Control> {
        self.accepted
            .iter()
            .find(|row| row.actor == *actor && row.id == id)
    }

    pub fn valid(&self) -> bool {
        valid_id(&self.fleet)
            && valid_id(&self.tenant)
            && self.local.valid()
            && self.hub.valid()
            && !self.local.overlaps(&self.hub.endpoint)
            && self.fenced.as_ref().is_none_or(|intent| {
                intent.valid()
                    && intent.preparation.fleet == self.fleet
                    && intent.actor.tenant == self.tenant
                    && intent.previous.continues(&self.hub)
                    && intent.obligation(&self.local).is_some_and(|worker| {
                        worker.epoch == self.epoch && worker.retire == self.retired
                    })
            })
            && match &self.adoption {
                Some(receipt) => {
                    receipt.valid()
                        && self.hub.continues(&receipt.current)
                        && receipt.surrender.decision.stage.transition.fleet == self.fleet
                        && receipt.surrender.decision.tenant == self.tenant
                }
                None => !self.retired || self.fenced.is_some(),
            }
            && self.accepted.len() <= MAX_OUTCOMES
            && self.hosted_turns_valid()
            && self.accepted.iter().all(|row| {
                row.valid(&self.fleet, &self.tenant)
                    && row.worker == self.local
                    && row.worker_epoch == self.epoch
                    && row.hub.generation <= self.hub.generation
            })
            && !duplicate(self.accepted.iter().map(|row| (&row.actor, &row.id)))
    }
}

fn next(value: u64) -> Result<u64> {
    value.checked_add(1).ok_or(FleetError::Capacity)
}

pub(super) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn valid_operation(id: &str, digest: Digest) -> bool {
    valid_id(id) && digest != [0; 32]
}

fn duplicate<T: Ord>(items: impl Iterator<Item = T>) -> bool {
    let mut seen = BTreeSet::new();
    items.into_iter().any(|item| !seen.insert(item))
}

fn fences_valid(intent: &HandoverIntent, fences: &[FenceAck]) -> bool {
    let transition = Transition::from(intent);
    fences
        .windows(2)
        .all(|pair| pair[0].worker.endpoint < pair[1].worker.endpoint)
        && fences.iter().all(|ack| {
            ack.transition == transition
                && intent.obligation(&ack.worker.endpoint) == Some(&ack.worker)
        })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
