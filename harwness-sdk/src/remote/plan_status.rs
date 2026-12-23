//! Typed, attachment-bound observations. The SDK never accepts a path,
//! selected board name or management command from the caller.

use harw_protocol::{Cursor, PortError, plan_status::PlanStatusRequest};

use super::RemoteSession;
use crate::{RemoteCallErrorKind, RemoteSessionRef, Result, SdkError, SessionCursorV1};

/// A separately released goal. The alias is local to this grant.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservedGoalV1 {
    /// Opaque alias for the selected goal.
    pub id: String,
    /// Goal store revision.
    pub revision: u64,
    /// Stable goal lifecycle label such as "active" or "blocked".
    pub status: String,
}

/// Counts over the selected plan at one exact revision.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservedPlanV1 {
    /// Opaque alias for the selected plan.
    pub id: String,
    /// Plan store revision.
    pub revision: u64,
    /// Number of nodes.
    pub total: u32,
    /// Number of completed nodes.
    pub completed: u32,
    /// Number of blocked nodes.
    pub blocked: u32,
}

/// Counts over one explicitly released board.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservedKanbanV1 {
    /// Opaque alias for the selected board.
    pub id: String,
    /// Opaque version of the board and any released job observations.
    pub revision: String,
    /// Number of cards on this board.
    pub total: u32,
    /// Completed cards, unknown when job state was unavailable.
    pub completed: Option<u32>,
    /// Blocked cards, unknown when job state was unavailable.
    pub blocked: Option<u32>,
}

/// Short-lived status on one exact session attachment. Hide on detach,
/// disconnect, expiry or any scope or head change. Missing objects are
/// unknown and do not imply absence from the host.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanStatusSnapshotV1 {
    /// Session and source connection.
    pub session: RemoteSessionRef,
    /// Attached stream position observed by the provider.
    pub head: SessionCursorV1,
    /// Provider check time, in Unix nanoseconds.
    pub checked_at_unix_ns: i128,
    /// Exclusive upper time bound for showing this result, in Unix nanoseconds.
    pub expires_at_unix_ns: i128,
    /// The released goal, if known.
    pub goal: Option<ObservedGoalV1>,
    /// The released plan, if known.
    pub plan: Option<ObservedPlanV1>,
    /// The released board, if known.
    pub kanban: Option<ObservedKanbanV1>,
}

fn read_error(error: PortError) -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::from_port(error))
}

impl RemoteSession {
    fn observation_head(&self) -> Result<Cursor> {
        if let Some(kind) = self.stream_end {
            return Err(SdkError::RemoteCall(kind));
        }
        self.source
            .as_ref()
            .and_then(|stream| stream.plan_status_head())
            .ok_or(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    }

    /// Bind and read an explicitly released snapshot for this ready attachment.
    /// No model or command runs. There is no automatic rebind or retry. Right
    /// after a renewed connection the new attachment may not be ready yet; that
    /// call fails closed and a later one succeeds.
    ///
    /// # Errors
    /// Requires [`crate::RemoteBuilder::with_plan_status`], a live attachment
    /// and a currently authorized provider. A changed head or grant fails closed.
    pub async fn plan_status_v1(&mut self) -> Result<PlanStatusSnapshotV1> {
        self.follow().await;
        let head = self.observation_head()?;
        let bind = PlanStatusRequest {
            session_id: self.wire_id.clone(),
            head,
            expected_binding: None,
        };
        let bound = self
            .port
            .plan_status(bind.clone())
            .await
            .map_err(read_error)?;
        let inspect = bound.inspection(&bind).map_err(read_error)?;
        if self.observation_head()? != head {
            return Err(read_error(PortError::Revoked));
        }
        let status = self
            .port
            .plan_status(inspect.clone())
            .await
            .map_err(read_error)?;
        bound.validate_for(&bind).map_err(read_error)?;
        status.validate_for(&inspect).map_err(read_error)?;
        if self.observation_head()? != head || status.checked_at < bound.checked_at {
            return Err(read_error(PortError::Revoked));
        }
        Ok(PlanStatusSnapshotV1 {
            session: self.session_ref(),
            head: SessionCursorV1 {
                generation: head.generation,
                durable: head.durable,
                live: head.live,
            },
            checked_at_unix_ns: status.checked_at.as_nanosecond(),
            expires_at_unix_ns: status.expires_at.min(bound.expires_at).as_nanosecond(),
            goal: status.goal.map(|row| ObservedGoalV1 {
                id: row.id,
                revision: row.revision,
                status: row.status.as_str().to_owned(),
            }),
            plan: status.plan.map(|row| ObservedPlanV1 {
                id: row.id,
                revision: row.revision,
                total: row.total,
                completed: row.completed,
                blocked: row.blocked,
            }),
            kanban: status.kanban.map(|row| ObservedKanbanV1 {
                id: row.id,
                revision: row.revision,
                total: row.total,
                completed: row.completed,
                blocked: row.blocked,
            }),
        })
    }
}
