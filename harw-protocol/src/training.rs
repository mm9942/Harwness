//! Closed owner-local training event metadata. Not a wire protocol or an approval.
//! The Shape itself is intentionally not serializable: its IDs stay in owner custody.
use harw_types::{ContentDigest, SessionId, ToolCallId, TurnId};
use serde::Serialize;
use std::num::NonZeroU64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClass {
    Read,
    Search,
    Edit,
    Test,
    Plan,
    Delegate,
    Other,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Host,
    Sandbox,
    Gateway,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Completed,
    Failed,
    Aborted,
}

/// Private owner-side metadata. Never serialize the raw IDs into a training
/// example. A durable owner reconciles turn/call IDs to authenticated receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    Started {
        turn: TurnId,
    },
    UserMessage {
        turn: TurnId,
    },
    AssistantMessage {
        turn: TurnId,
    },
    Requested {
        turn: TurnId,
        call: ToolCallId,
        class: ToolClass,
    },
    Completed {
        turn: TurnId,
        call: ToolCallId,
        success: bool,
        placement: Placement,
    },
    Terminal {
        turn: TurnId,
        state: Terminal,
    },
}

/// Owner-local selection. The session revision is the exclusive committed
/// transcript cursor at the end of this turn. Plan and goal keys are opaque
/// owner commitments to the respective identities. Revisions may start at zero.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionRevision {
    pub session: SessionId,
    pub committed_end: NonZeroU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PlanRevision {
    pub plan: ContentDigest,
    pub revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GoalRevision {
    pub goal: ContentDigest,
    pub revision: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub struct TrajectorySelection {
    pub session: SessionRevision,
    pub turn: TurnId,
    pub plan: Option<PlanRevision>,
    pub goal: Option<GoalRevision>,
    /// Owner-issued commitment to the approved source and its rights.
    pub source: ContentDigest,
}

/// The executor's return or a verified pre-dispatch refusal. Neither
/// model-visible output nor an approval alone establishes an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDisposition {
    Succeeded,
    Failed,
    Refused,
}

/// Task-level assessment is orthogonal to the executor's return status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgment {
    Helpful,
    Unhelpful,
    Inconclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Correction {
    Keep,
    Prefer(ToolClass),
    Abstain,
}

/// Request-order position and closed categories only. All receipt and
/// principal identifiers remain in the owner's separate provenance index.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ToolLabel {
    pub ordinal: u16,
    pub class: ToolClass,
    pub disposition: ToolDisposition,
    pub placement: Placement,
    pub judgment: Judgment,
    pub correction: Correction,
}
