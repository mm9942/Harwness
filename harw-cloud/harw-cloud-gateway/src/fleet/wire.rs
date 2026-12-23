//! Versioned mobile and desktop coordination messages. A decoded request is
//! data only. Callers and service roles come from the accepting transport.

use serde::{Deserialize, Serialize};

use super::{
    Digest, HubBinding, Member, Membership, MembershipChange, PeerBinding, PreparedCandidate,
    Result, Role, RoleGrant,
};
#[cfg(feature = "hub-fleet-onion")]
use super::{WorkerEnrollment, WorkerObligation};

pub const STATUS_PATH: &str = "/v1/fleet/status";
pub const MEMBERSHIP_PATH: &str = "/v1/fleet/membership";
pub const BEGIN_PATH: &str = "/v1/fleet/handover/begin";
pub const ADVANCE_PATH: &str = "/v1/fleet/handover/advance";
pub const OUTCOME_PATH: &str = "/v1/fleet/handover/outcome";
pub(super) const CANDIDATE_AUTHORITY_PATH: &str = "/v1/fleet/candidate-authority";
pub const HOSTED_TURN_PLACEMENT_PATH: &str = "/v1/fleet/placement/hosted-turn";
pub const HOSTED_TURN_RESERVE_PATH: &str = "/v1/fleet/workload/hosted-turn/reserve";
pub const PROCESS_RESERVE_PATH: &str = "/v1/fleet/workload/fixed-process/reserve";
pub const COMPILE_START_PATH: &str = "/v1/fleet/workload/compile/start";
pub const COMPILE_LOOKUP_PATH: &str = "/v1/fleet/workload/compile/lookup";
#[cfg(feature = "hub-fleet-compile")]
pub(super) const COMPILE_ADMIT_PATH: &str = "/v1/fleet/service/compile/admit";
#[cfg(feature = "hub-fleet-compile")]
pub(super) const COMPILE_CONFIRM_PATH: &str = "/v1/fleet/service/compile/confirm";
#[cfg(feature = "hub-fleet-hosted-turns")]
pub(super) const PROCESS_OFFER_PATH: &str = "/v1/fleet/service/fixed-process/offer";
#[cfg(feature = "hub-fleet-hosted-turns")]
pub(super) const PROCESS_LOOKUP_PATH: &str = "/v1/fleet/service/fixed-process/lookup";

#[cfg(feature = "hub-fleet-onion")]
pub(super) const PROBE_PATH: &str = "/v1/fleet/service/probe";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const PREPARE_PATH: &str = "/v1/fleet/service/prepare";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const FENCE_PATH: &str = "/v1/fleet/service/fence";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const STAGE_PATH: &str = "/v1/fleet/service/stage";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const COMMIT_PATH: &str = "/v1/fleet/service/commit";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const ADOPT_PATH: &str = "/v1/fleet/service/adopt";
#[cfg(feature = "hub-fleet-onion")]
pub(super) const ASSIGNMENT_PATH: &str = "/v1/fleet/service/assignment";
#[cfg(feature = "hub-fleet-hosted-turns")]
pub(super) const HOSTED_TURN_OBSERVE_PATH: &str = "/v1/fleet/service/hosted-turn/observe";
#[cfg(feature = "hub-fleet-hosted-turns")]
pub(super) const HOSTED_TURN_LOOKUP_PATH: &str = "/v1/fleet/service/hosted-turn/lookup";

/// One preexisting worker-local approval. The wire surface supplies no
/// checkout path, artifact name, process command, options or local principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileSelector {
    pub fleet: String,
    pub worker: PeerBinding,
    pub worker_epoch: std::num::NonZeroU64,
    pub registration: String,
    pub approval: Digest,
}

impl CompileSelector {
    pub fn valid(&self) -> bool {
        super::machine::valid_id(&self.fleet)
            && self.worker.valid()
            && super::machine::valid_id(&self.registration)
            && self.approval != [0; 32]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileStartRequest {
    pub selector: CompileSelector,
    pub hub: HubBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileAttempt {
    pub work: String,
    pub attempt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileArtifactSummary {
    pub original: CompileAttempt,
    pub source: Digest,
    pub toolchain: Digest,
    pub dependencies: Option<Digest>,
    pub sha256: Digest,
    pub bytes: u64,
    pub target: String,
    pub binary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileOutcome {
    Pending(CompileAttempt),
    Artifact(CompileArtifactSummary),
    Failed(CompileAttempt),
    ArtifactUnverified {
        original: CompileAttempt,
        problem: CompileArtifactProblem,
    },
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileArtifactProblem {
    SandboxProofMissing,
    InputVerificationFailed,
    ExpectedExecutableMissingOrUnsafe,
    ArtifactPublicationFailed,
    ReceiptUnavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTurnPlacementRequest {
    pub worker: PeerBinding,
    pub session: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTurnReserveRequest {
    pub route: harw_protocol::fleet_turn::FleetTurnRoute,
    pub id: String,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipRequest {
    pub id: String,
    pub expected_revision: u64,
    pub change: MembershipChange,
}

impl MembershipRequest {
    pub fn digest(&self) -> Result<Digest> {
        super::transport::hash(b"membership", self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginRequest {
    pub id: String,
    pub preparation: PreparedCandidate,
}

impl BeginRequest {
    /// Canonical operation digest shared with the accepting coordinator.
    pub fn digest(&self) -> Result<Digest> {
        super::transport::hash(b"handover", self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeRequest {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvanceRequest {
    pub id: String,
    pub digest: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorStatus {
    Active(HubBinding),
    Fencing,
    Withdrawn,
    Standby,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerStatus {
    pub membership: Membership,
    pub adopted_generation: Option<u64>,
    pub contact_age_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetStatus {
    pub fleet: String,
    pub local_service: PeerBinding,
    pub coordinator: CoordinatorStatus,
    pub membership_revision: u64,
    pub candidates: Vec<Membership>,
    pub workers: Vec<WorkerStatus>,
}

/// A lookup on the original independently pinned coordinator. The receiving
/// service derives the Owner from the current authenticated transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateAuthorityRequest {
    pub fleet: String,
    pub predecessor: PeerBinding,
    pub generation: u64,
    pub candidate: PeerBinding,
    pub nonce: Digest,
    pub enrollment_receipt: Option<MembershipRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateGrant {
    AwaitingExternalGrant,
    Current(RoleGrant),
    Revoked,
}

/// Current public verification material, obtained from the predecessor's
/// configured service trust. No caller-supplied key is elevated to a proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateServiceProof {
    pub endpoint: PeerBinding,
    pub role: Role,
    pub public_key: Vec<u8>,
    pub worker_epoch: Option<std::num::NonZeroU64>,
    pub surrender: Option<CandidateSurrenderPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateSurrenderPin {
    pub version: std::num::NonZeroU32,
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateAuthorityView {
    pub request: CandidateAuthorityRequest,
    pub owner: Member,
    pub original: HubBinding,
    pub status: FleetStatus,
    pub grant: CandidateGrant,
    pub can_request_candidate_grant: bool,
    pub enrollment_recorded_revision: Option<u64>,
    pub current_members: Vec<Member>,
    pub services: Vec<CandidateServiceProof>,
}

#[cfg(feature = "hub-fleet-onion")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    pub fleet: String,
    pub tenant: String,
    pub nonce: [u8; 32],
}

#[cfg(feature = "hub-fleet-onion")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbeReply {
    pub probe: Probe,
    pub endpoint: PeerBinding,
    pub role: Role,
    pub enrolled_hub: Option<WorkerEnrollment>,
}

#[cfg(feature = "hub-fleet-onion")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerAssignment {
    pub obligation: WorkerObligation,
    pub grant: Option<RoleGrant>,
}
