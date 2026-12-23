//! One explicit read on the exact Chat attachment. Nothing enters a snapshot,
//! transcript, notification, command result, diagnostic or personal memory.
use std::sync::Arc;

use harw_protocol::plan_status::{PlanStatusReply, PlanStatusRequest, negotiated};
use harw_protocol::session_wire::Cursor;
use harw_types::SessionId;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{
    ConnectionPhase, Link, MobileCore, REQUEST_TIMEOUT, SessionCursor, Shared, parse_session_id,
};

#[derive(uniffi::Record)]
pub struct MobileBoardGoal {
    pub id: String,
    pub revision: u64,
    pub status: String,
}

#[derive(uniffi::Record)]
pub struct MobileBoardPlan {
    pub id: String,
    pub revision: u64,
    pub total: u32,
    pub completed: u32,
    pub blocked: u32,
}

#[derive(uniffi::Record)]
pub struct MobileBoardKanban {
    pub id: String,
    pub revision: String,
    pub total: u32,
    pub completed: Option<u32>,
    pub blocked: Option<u32>,
}

#[derive(uniffi::Record)]
pub struct MobileSessionBoard {
    pub checked_at_ms: i64,
    pub expires_at_ms: i64,
    pub goal: Option<MobileBoardGoal>,
    pub plan: Option<MobileBoardPlan>,
    pub kanban: Option<MobileBoardKanban>,
}

struct Visit {
    shared: Arc<Shared>,
    link: Arc<Link>,
    profile_epoch: u64,
    session: SessionId,
    head: Cursor,
    visit: String,
    attachment: Arc<CancellationToken>,
    worker: CancellationToken,
}

impl Visit {
    fn pin(
        core: &MobileCore,
        session: String,
        expected_link: String,
        visit: String,
        head: SessionCursor,
    ) -> Option<Self> {
        let session = parse_session_id(session).ok()?;
        let state = core.shared.state();
        let link = state.active().ok()?;
        if expected_link.is_empty() || link.overview_id != expected_link {
            return None;
        }
        let view = state.session(&session).ok()?;
        let pinned = Self {
            shared: core.shared.clone(),
            link,
            profile_epoch: state.profile_epoch,
            session,
            head: head.into(),
            visit,
            attachment: view.approval_visit().clone(),
            worker: view.worker.as_ref()?.stop.clone(),
        };
        drop(state);
        pinned.current().then_some(pinned)
    }

    fn current(&self) -> bool {
        let state = self.shared.state();
        state.phase == ConnectionPhase::Connected
            && state.profile_epoch == self.profile_epoch
            && state.same_link(&self.link)
            && !self.link.backend.peer_revoked()
            && negotiated(self.link.backend.ack())
            && !self.attachment.is_cancelled()
            && !self.worker.is_cancelled()
            && !state.detaching.contains(&self.session)
            && state.session(&self.session).is_ok_and(|view| {
                Arc::ptr_eq(view.approval_visit(), &self.attachment)
                    && view.plan_status_observer(
                        &self.session,
                        &self.visit,
                        self.head,
                        self.link.backend.host_epoch(),
                    )
            })
    }

    async fn request(&self, params: &PlanStatusRequest) -> Option<PlanStatusReply> {
        if !self.current() {
            return None;
        }
        params.validate().ok()?;
        // Keep failure details local. A refused projection must not affect Chat.
        let reply = self
            .link
            .backend
            .port()
            .plan_status(params.clone())
            .await
            .ok()?;
        reply.validate_at(params, jiff::Timestamp::now()).ok()?;
        self.current().then_some(reply)
    }

    async fn inspect(&self) -> Option<MobileSessionBoard> {
        let bind = PlanStatusRequest {
            session_id: self.session.clone(),
            head: self.head,
            expected_binding: None,
        };
        let scope = self.request(&bind).await?;
        let inspect = scope.inspection(&bind).ok()?;
        let status = self.request(&inspect).await?;
        project(&bind, &scope, &inspect, status, jiff::Timestamp::now())
    }

    async fn read(&self) -> Option<MobileSessionBoard> {
        let _slot = self
            .shared
            .session_board_active
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
            .try_acquire_owned()
            .ok()?;
        tokio::select! {
            biased;
            () = self.link.stop.cancelled() => None,
            () = self.attachment.cancelled() => None,
            () = self.worker.cancelled() => None,
            () = self.link.backend.wait_for_peer_revocation() => None,
            result = tokio::time::timeout(REQUEST_TIMEOUT, self.inspect()) => result.ok().flatten(),
        }
    }
}

fn project(
    bind: &PlanStatusRequest,
    scope: &PlanStatusReply,
    inspect: &PlanStatusRequest,
    status: PlanStatusReply,
    now: jiff::Timestamp,
) -> Option<MobileSessionBoard> {
    scope.validate_at(bind, now).ok()?;
    status.validate_at(inspect, now).ok()?;
    if bind.expected_binding.is_some()
        || inspect.expected_binding.as_ref() != Some(&scope.binding)
        || scope.session_id != status.session_id
        || scope.head != status.head
        || status.checked_at < scope.checked_at
    {
        return None;
    }
    let expires = scope.expires_at.min(status.expires_at);
    Some(MobileSessionBoard {
        checked_at_ms: status.checked_at.as_millisecond(),
        expires_at_ms: expires.as_millisecond(),
        goal: status.goal.map(|goal| MobileBoardGoal {
            id: goal.id,
            revision: goal.revision,
            status: goal.status.as_str().to_owned(),
        }),
        plan: status.plan.map(|plan| MobileBoardPlan {
            id: plan.id,
            revision: plan.revision,
            total: plan.total,
            completed: plan.completed,
            blocked: plan.blocked,
        }),
        kanban: status.kanban.map(|board| MobileBoardKanban {
            id: board.id,
            revision: board.revision,
            total: board.total,
            completed: board.completed,
            blocked: board.blocked,
        }),
    })
}

#[uniffi::export]
impl MobileCore {
    /// Local ACK and observer checks only. Opening Chat settings sends no request.
    pub fn can_read_session_board(
        &self,
        session_id: String,
        expected_link: String,
        visit: String,
        head: SessionCursor,
    ) -> bool {
        Visit::pin(self, session_id, expected_link, visit, head).is_some()
    }

    /// The peer alone derives its explicitly released store and object scope.
    pub async fn read_session_board(
        &self,
        session_id: String,
        expected_link: String,
        visit: String,
        head: SessionCursor,
    ) -> Option<MobileSessionBoard> {
        let target = Arc::new(Visit::pin(self, session_id, expected_link, visit, head)?);
        let source = target.clone();
        let work = self
            .runtime
            .as_ref()?
            .spawn(async move { source.read().await });
        let result = AbortOnDropHandle::new(work).await.ok()??;
        (target.current() && result.expires_at_ms > jiff::Timestamp::now().as_millisecond())
            .then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::plan_status::KanbanStatusV1;
    use jiff::Timestamp;

    #[test]
    fn only_a_current_bound_inspection_can_release_counts() -> Result<(), Box<dyn std::error::Error>>
    {
        let bind = PlanStatusRequest {
            session_id: SessionId::from_str("session-a"),
            head: Cursor::start(1),
            expected_binding: None,
        };
        let scope = PlanStatusReply {
            session_id: bind.session_id.clone(),
            head: bind.head,
            binding: "a".repeat(64),
            checked_at: Timestamp::from_second(100)?,
            expires_at: Timestamp::from_second(120)?,
            goal: None,
            plan: None,
            kanban: None,
        };
        let inspect = PlanStatusRequest {
            expected_binding: Some(scope.binding.clone()),
            ..bind.clone()
        };
        let status = PlanStatusReply {
            expires_at: Timestamp::from_second(130)?,
            kanban: Some(KanbanStatusV1 {
                id: "c".repeat(16),
                revision: "d".repeat(64),
                total: 7,
                completed: None,
                blocked: None,
            }),
            ..scope.clone()
        };
        let now = Timestamp::from_second(110)?;
        let result =
            project(&bind, &scope, &inspect, status.clone(), now).ok_or("missing release")?;
        assert_eq!(result.expires_at_ms, 120_000);
        assert!(result.goal.is_none() && result.plan.is_none());
        let board = result.kanban.ok_or("missing board")?;
        assert_eq!(board.total, 7);
        assert_eq!(board.revision, "d".repeat(64));
        assert!(board.completed.is_none() && board.blocked.is_none());
        assert!(project(&bind, &scope, &inspect, status.clone(), scope.expires_at).is_none());
        let mut stale = status.clone();
        stale.checked_at = Timestamp::from_second(99)?;
        assert!(project(&bind, &scope, &inspect, stale, now).is_none());
        let mut foreign = status.clone();
        foreign.head.live = 1;
        assert!(project(&bind, &scope, &inspect, foreign, now).is_none());
        let mut other = status.clone();
        other.binding = "e".repeat(64);
        assert!(project(&bind, &scope, &inspect, other, now).is_none());
        assert!(project(&bind, &status, &inspect, status.clone(), now).is_none());
        Ok(())
    }
}
