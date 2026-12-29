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

// Show the extra purpose and immutable release pins in the human-facing
// summary. Never interpolate unchecked strings supplied by a tool call.
pub(super) fn history_notice(arguments: &serde_json::Value) -> Option<String> {
    let v = arguments.get("hosted_review")?;
    let asset: harw_types::ContentDigest = serde_json::from_value(v["asset"].clone()).ok()?;
    let release: harw_types::ContentDigest = serde_json::from_value(v["release"].clone()).ok()?;
    let through = v["through_revision"].as_u64()?;
    if v["purpose"] != "review_command_history_v1" || !(2..=129).contains(&through)
        || asset.as_bytes() == &[0; 32] || release.as_bytes() == &[0; 32] { return None; }
    Some(format!("Also allow one model review of command history in this turn, job revisions 2 through {through}. Agent {asset}, model release {release}. No learning or additional actions. "))
}

pub(super) fn approved(
    store: &ApprovalStore,
    session: &SessionId,
    turn: &TurnId,
    pending: &PendingApproval,
) -> Option<ApprovalResolutionRecord> {
    let id = &pending.request;
    let decision = store.resolution(session, id).ok()??;
    let payload = store.payload(session, id).ok()??;
    if pending.call.arguments.get("hosted_review").is_some()
        && !store.witnessed_history_review(&decision, &payload, &harw_types::SystemClock)
    {
        return None;
    }
    let wire: ApprovalRequest = serde_json::from_value(payload).ok()?;
    if pending.call.arguments.get("hosted_review").is_some()
        && !wire.summary.starts_with(history_notice(&pending.call.arguments)?.as_str())
    { return None; }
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
