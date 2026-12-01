//! Versioned mobile and desktop coordination messages. A decoded request is
//! data only. Callers and service roles come from the accepting transport.

use serde::{Deserialize, Serialize};

use super::{
    HubBinding, Membership, MembershipChange, PeerBinding, Role, RoleGrant, WorkerEnrollment,
    WorkerObligation,
};

pub const STATUS_PATH: &str = "/v1/fleet/status";
pub const MEMBERSHIP_PATH: &str = "/v1/fleet/membership";
pub const BEGIN_PATH: &str = "/v1/fleet/handover/begin";
pub const ADVANCE_PATH: &str = "/v1/fleet/handover/advance";
pub const OUTCOME_PATH: &str = "/v1/fleet/handover/outcome";

pub(super) const PROBE_PATH: &str = "/v1/fleet/service/probe";
pub(super) const PREPARE_PATH: &str = "/v1/fleet/service/prepare";
pub(super) const FENCE_PATH: &str = "/v1/fleet/service/fence";
pub(super) const STAGE_PATH: &str = "/v1/fleet/service/stage";
pub(super) const COMMIT_PATH: &str = "/v1/fleet/service/commit";
pub(super) const SURRENDER_PATH: &str = "/v1/fleet/service/surrender";
pub(super) const ADOPT_PATH: &str = "/v1/fleet/service/adopt";
pub(super) const ASSIGNMENT_PATH: &str = "/v1/fleet/service/assignment";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipRequest {
    pub id: String,
    pub expected_revision: u64,
    pub change: MembershipChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginRequest {
    pub id: String,
    pub preparation_id: String,
    pub expected: HubBinding,
    pub local_candidate: PeerBinding,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeRequest {
    pub id: String,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    pub fleet: String,
    pub nonce: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbeReply {
    pub probe: Probe,
    pub endpoint: PeerBinding,
    pub role: Role,
    pub enrolled_hub: Option<WorkerEnrollment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PrepareRequest {
    pub id: String,
    pub previous: HubBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerAssignment {
    pub obligation: WorkerObligation,
    pub grant: Option<RoleGrant>,
}
