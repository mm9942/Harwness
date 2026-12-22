//! RFC for the optional plan_status_v1 session read.
//!
//! The client offers the feature on the regular Session carrier at minor 5.
//! A host may acknowledge it only for an installed source and an eligible
//! observer. A generic observe grant, a project page, a tenant or a separate
//! Assistant grant alone never authorizes a read.
//!
//! 1. Bind with the attached session ID and its exact head, omitting
//!    expected_binding. The host checks the session owner, creator, enrollment,
//!    owner epoch, pinned project and independently released source revisions.
//!    It returns an opaque digest and a short validity window without counts.
//! 2. Inspect once with the same session, head and returned binding. The host
//!    resolves the same explicit selection again under current authorization.
//!    The digest must cover the active attachment and every scope and revision
//!    above. No request names a path, board, goal, plan, principal or device.
//! 3. Check currency again at delivery and discard on any scope or head
//!    change, disconnect, revocation or expiry. Never replay a stale request.
//!    Missing fields mean unknown. They cannot establish zero items, success,
//!    job visibility, approval authority or access to other objects.
//!
//! No prompts, commands, titles, card text, file paths or raw store IDs cross
//! this boundary. Providers produce per-grant aliases, using independent
//! domains for each kind of object. A binding is no substitute for admission.

use crate::{
    Cursor, PortError,
    session_wire::{HelloAck, SESSION_WIRE_MINOR, features::PLAN_STATUS_V1},
};
use harw_types::SessionId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

pub const PLAN_STATUS_WIRE_MINOR: u32 = 5;
pub const PLAN_STATUS_MAX_SECONDS: i64 = 60;

/// Check the peer's acknowledgement in addition to the local opt-in.
#[must_use]
pub fn negotiated(ack: &HelloAck) -> bool {
    // The setup-only minor is never offered on the ordinary Session route.
    // Matching zero epochs on hello and attach cannot establish a live grant.
    ack.host_epoch != 0
        && (PLAN_STATUS_WIRE_MINOR..=SESSION_WIRE_MINOR).contains(&ack.wire_minor)
        && ack.granted.observe
        && ack
            .features
            .iter()
            .filter(|name| name.as_str() == PLAN_STATUS_V1)
            .count()
            == 1
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// A session-bound read. An absent binding asks for the first, content-free response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStatusRequest {
    pub session_id: SessionId,
    pub head: Cursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_binding: Option<String>,
}

impl PlanStatusRequest {
    pub fn validate(&self) -> Result<(), PortError> {
        // Same identifier grammar as a durable hosted-session record.
        let session = self.session_id.as_str();
        if !(1..=128).contains(&session.len())
            || session.starts_with('.')
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || self
                .expected_binding
                .as_ref()
                .is_some_and(|binding| !hex(binding, 64))
        {
            return Err(PortError::Protocol("invalid plan status request".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPhaseV1 {
    Draft,
    Active,
    Blocked,
    Achieved,
    Abandoned,
    Superseded,
}

impl GoalPhaseV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
            Self::Blocked => "blocked",
            Self::Achieved => "achieved",
            Self::Abandoned => "abandoned",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalStatusV1 {
    pub id: String,
    pub revision: u64,
    pub status: GoalPhaseV1,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStatusV1 {
    pub id: String,
    pub revision: u64,
    pub total: u32,
    pub completed: u32,
    pub blocked: u32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KanbanStatusV1 {
    pub id: String,
    /// Opaque version digest of the explicitly selected board and its released data.
    pub revision: String,
    pub total: u32,
    /// Both counts stay unknown without an independently admitted job ledger.
    pub completed: Option<u32>,
    pub blocked: Option<u32>,
}

fn possible_counts(total: u32, completed: u32, blocked: u32) -> bool {
    completed
        .checked_add(blocked)
        .is_some_and(|count| count <= total)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStatusReply {
    pub session_id: SessionId,
    pub head: Cursor,
    pub binding: String,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalStatusV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanStatusV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kanban: Option<KanbanStatusV1>,
}

impl PlanStatusReply {
    pub fn validate_for(&self, request: &PlanStatusRequest) -> Result<(), PortError> {
        self.validate_at(request, Timestamp::now())
    }

    pub fn validate_at(
        &self,
        request: &PlanStatusRequest,
        now: Timestamp,
    ) -> Result<(), PortError> {
        request.validate()?;
        let has_content = self.goal.is_some() || self.plan.is_some() || self.kanban.is_some();
        if self.session_id != request.session_id
            || self.head != request.head
            || !hex(&self.binding, 64)
            || has_content != request.expected_binding.is_some()
            || request
                .expected_binding
                .as_ref()
                .is_some_and(|value| value != &self.binding)
            || self.checked_at > now
            || self.expires_at <= now
            || self.expires_at.as_nanosecond() - self.checked_at.as_nanosecond()
                > i128::from(PLAN_STATUS_MAX_SECONDS) * 1_000_000_000
        {
            return Err(PortError::Revoked);
        }
        let goal_ok = self
            .goal
            .as_ref()
            .is_none_or(|row| hex(&row.id, 16) && row.revision > 0);
        let plan_ok = self.plan.as_ref().is_none_or(|row| {
            hex(&row.id, 16)
                && row.revision > 0
                && possible_counts(row.total, row.completed, row.blocked)
        });
        let board_ok = self.kanban.as_ref().is_none_or(|row| {
            hex(&row.id, 16)
                && hex(&row.revision, 64)
                && match (row.completed, row.blocked) {
                    (None, None) => true,
                    (Some(done), Some(blocked)) => possible_counts(row.total, done, blocked),
                    _ => false,
                }
        });
        if !goal_ok || !plan_ok || !board_ok {
            return Err(PortError::Protocol("invalid plan status response".into()));
        }
        Ok(())
    }

    /// Build the second request only from a valid unexpired content-free bind.
    pub fn inspection(&self, bind: &PlanStatusRequest) -> Result<PlanStatusRequest, PortError> {
        if bind.expected_binding.is_some() {
            return Err(PortError::Revoked);
        }
        self.validate_for(bind)?;
        Ok(PlanStatusRequest {
            expected_binding: Some(self.binding.clone()),
            ..bind.clone()
        })
    }
}

#[cfg(test)]
mod tests;
