//! Read through the existing control and execution tables. The host and
//! runtime are weak references so an old control cannot retain its authority.
use super::*;
use harw_core::session::{PendingApproval, TurnHandle};
use harw_core::turn_loop::work_turn::{WorkTurn,HostedWorkVisitor};
use harw_types::PermissionTier;

impl CoreTurnDriver {
    /// Local host composition only. No visitor in the default driver.
    /// Use weak references to the driver/runtime to avoid keeping old
    /// controls or permissions alive through a reference cycle.
    #[must_use]
    pub fn with_hosted_work_visitor(mut self,visitor:Arc<HostedWorkVisitor>)->Self {
        self.hosted_work_visitor=Some(visitor);
        self
    }
    /// Compose an explicitly chosen in-process host from this exact driver.
    /// The callback receives only the original live driver/session/turn and
    /// the revalidated source, borrowed for the synchronous visit. A weak
    /// back-reference avoids a driver → visitor → driver ownership cycle.
    /// The callback must not re-enter the session slot or wait for a claim.
    /// Missing or retired control is an ordinary omission, not admission.
    #[must_use]
    pub fn into_scoped_hosted_work_driver(
        self,
        visit:impl for<'a> Fn(&'a CoreTurnDriver,&'a AgentSession,&'a TurnHandle,&'a WorkTurn)
            +Send+Sync+'static,
    )->Arc<Self> {
        Arc::new_cyclic(|owner:&std::sync::Weak<Self>| {
            let weak=owner.clone();
            self.with_hosted_work_visitor(Arc::new(move |session,handle| {
                let Some(driver)=weak.upgrade() else {return;};
                let Some(work)=driver.current_work(session,handle) else {return;};
                visit(driver.as_ref(),session,handle,work.as_ref());
            }))
        })
    }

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
        ).with_visitor(self.hosted_work_visitor.clone())))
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

// Show the exact extra purpose and immutable release pins in the
// human-facing summary. Both approval and readback use the same validated
// wire vocabulary, not independently interpolated arbitrary fields.
pub(super) fn history_notice(arguments: &serde_json::Value) -> Option<String> {
    harw_types::hosted_work_review::HostedReview::from_arguments(arguments)?.notice()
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
    let review_notice = if pending.call.arguments.get("hosted_review").is_some() {
        use harw_types::hosted_work_review::{HostedReview,ReviewPurpose};
        let review=HostedReview::from_arguments(&pending.call.arguments)?;
        let witnessed=match review.purpose {
            ReviewPurpose::ReviewCommandHistoryV1 =>
                store.witnessed_history_review(&decision,&payload,&harw_types::SystemClock),
            ReviewPurpose::EncodeCommandEvidenceV1 =>
                store.witnessed_command_evidence(&decision,&payload,&harw_types::SystemClock),
            ReviewPurpose::EncodeGoalHistoryV1 =>
                store.witnessed_goal_history(&decision,&payload,&harw_types::SystemClock),
            ReviewPurpose::EncodePlanHistoryV1 =>
                store.witnessed_plan_history(&decision,&payload,&harw_types::SystemClock),
        };
        if !witnessed { return None; }
        Some(review.notice()?)
    } else { None };
    let wire: ApprovalRequest = serde_json::from_value(payload).ok()?;
    if review_notice.as_ref().is_some_and(|notice| !wire.summary.starts_with(notice.as_str())) {
        return None;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_hosted_visitor_refuses_unmounted_turn_and_does_not_retain_driver()
        ->Result<(),Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize,Ordering};
        let temp=tempfile::tempdir()?;
        let original=CoreTurnDriver::new(CoreDriverConfig::new(temp.path().to_owned()))?;
        assert!(original.hosted_work_visitor.is_none());
        let visits=Arc::new(AtomicUsize::new(0));
        let shared=original.into_scoped_hosted_work_driver({
            let visits=visits.clone();
            move |_,_,_,_| {visits.fetch_add(1,Ordering::AcqRel);}
        });
        let retained=shared.hosted_work_visitor.clone().ok_or("visitor")?;
        let weak=Arc::downgrade(&shared);
        let (events,_receiver)=tokio::sync::mpsc::unbounded_channel();
        let mut session=harw_core::session::AgentSession::new(harw_types::AgentRole::Assistant,
            None,harw_extension_api::ExtensionRegistryBuilder::default().build(),events);
        let handle=session.try_start_turn().map_err(|_|"fixture turn")?;
        // A public session with the right shape is not the driver's actual
        // admitted control. Direct invocation must not reach host code.
        retained(&session,&handle);
        assert_eq!(visits.load(Ordering::Acquire),0);
        drop(shared);
        assert!(weak.upgrade().is_none());
        // Holding the installed callback does not preserve old authority.
        retained(&session,&handle);
        assert_eq!(visits.load(Ordering::Acquire),0);
        Ok(())
    }

    #[test]
    fn approval_notice_discloses_only_valid_specific_purpose_and_partition() {
        let asset=harw_types::ContentDigest::of(b"asset");
        let release=harw_types::ContentDigest::of(b"release");
        let partition=harw_types::ContentDigest::of(b"partition");
        let mut args=serde_json::json!({"hosted_review":{"purpose":"encode_command_evidence_v1",
            "asset":asset,"release":release,"through_revision":3}});
        assert!(history_notice(&args).is_none());
        args["hosted_review"]["partition"]=serde_json::json!(partition);
        let notice=history_notice(&args).unwrap();
        assert!(notice.contains("one local model encoding"));
        assert!(notice.contains(&partition.to_string()));
        args["hosted_review"]["purpose"]=serde_json::json!("encode_goal_history_v1");
        assert!(history_notice(&args).unwrap().contains("sealed history"));
        args["hosted_review"]["purpose"]=serde_json::json!("encode_plan_history_v1");
        assert!(history_notice(&args).unwrap().contains("strategy epoch"));
        args["hosted_review"]["purpose"]=serde_json::json!("review_command_history_v1");
        assert!(history_notice(&args).is_none());
        args["hosted_review"].as_object_mut().unwrap().remove("partition");
        assert_eq!(history_notice(&args).unwrap(),format!(
            "Also allow one model review of command history in this turn, job revisions 2 through 3. Agent {asset}, model release {release}. No learning or additional actions. "));
    }
}
