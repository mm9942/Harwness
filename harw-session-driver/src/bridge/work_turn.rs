//! Read through the existing control and execution tables. The host and
//! runtime are weak references so an old control cannot retain its authority.
use super::*;
use harw_core::session::{PendingApproval, TurnHandle};
use harw_core::turn_loop::work_turn::WorkTurn;
use harw_types::PermissionTier;

impl CoreTurnDriver {
    pub(super) fn work_origin(
        &self,
        input: &TurnInput,
        sink: &dyn EventSink,
    ) -> Option<Arc<WorkTurn>> {
        let session = input.session_id.clone();
        let origin = sink.work_origin(input)?;
        let execution = self.runtime.work_execution(&session)?;
        let runtime = Arc::downgrade(&self.runtime);
        let approvals = self.approvals.clone();
        Some(Arc::new(WorkTurn::new(
            execution.0,
            Box::new(move |pending, turn, principal| {
                let admission = &execution.1;
                if admission.approval_actor() != &pending.actor
                    || principal.tier() < PermissionTier::Operator
                    || admission.principal_with_ceiling(principal.tier()) != *principal
                {
                    return None;
                }
                let decision = approved(&approvals, &session, turn, pending)?;
                if !origin.admits(&session, turn, decision.tenant.as_ref()?, admission)
                    || runtime.upgrade()?.work_execution(&session).as_ref() != Some(&execution)
                {
                    return None;
                }
                Some(decision)
            }),
        )))
    }

    /// Re-read on every use. No store reads while holding the control table.
    #[must_use]
    pub fn current_work(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
    ) -> Option<Arc<WorkTurn>> {
        let control = self
            .controls
            .try_lock()
            .ok()?
            .get(session.id())?
            .control
            .clone();
        control.current_work(session, handle)
    }
}

pub(super) fn approved(
    store: &ApprovalStore,
    session: &SessionId,
    turn: &TurnId,
    pending: &PendingApproval,
) -> Option<ApprovalResolutionRecord> {
    let id = &pending.request;
    let decision = store.resolution(session, id).ok()??;
    let wire: ApprovalRequest = serde_json::from_value(store.payload(session, id).ok()??).ok()?;
    if !store.is_hosted_turn(session, id).ok()?
        || decision.session != *session
        || decision.tenant.is_none()
        || decision.request != *id
        || decision.call_id != pending.call.id
        || decision.actor != pending.actor
        || decision.decision != ReviewDecision::Approved
        || decision.resolved_at < pending.requested_at
        || decision.resolved_at >= pending.timeout_at
        || wire.id.as_str() != id.as_str()
        || wire.requested_at != pending.requested_at
        || wire.timeout_at != pending.timeout_at
        || !wire.decisions.contains(&ReviewDecision::Approved)
        || !matches!(&wire.kind, ApprovalKind::DynamicTool {turn_id, tool_name, arguments}
            if turn_id == turn && tool_name == "work_driver.enqueue"
                && tool_name == pending.call.name.as_str() && arguments == &pending.call.arguments)
    {
        return None;
    }
    Some(decision)
}
