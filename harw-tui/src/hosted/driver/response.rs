//! A question is answered only with an exact response to the displayed
//! options. Neither an ordinary tool approval nor a stale projection accept it.

use super::{Action, ApprovalRequest, ApprovalRespondParams, AttachmentRef, ContentDigest};
use harw_types::ReviewDecision;

fn fingerprint(request: &ApprovalRequest) -> Option<ContentDigest> {
    let value = serde_json::to_value(request).ok()?;
    Some(ContentDigest::of(&serde_json::to_vec(&value).ok()?))
}

pub(super) fn allowed(
    request: &ApprovalRequest,
    params: &ApprovalRespondParams,
    observed: ContentDigest,
) -> bool {
    if request.id != params.request_id
        || request.is_expired(jiff::Timestamp::now())
        || !request.decisions.contains(&params.decision)
        || fingerprint(request) != Some(observed)
    {
        return false;
    }
    let Some(arguments) = request.kind.question_arguments() else {
        return true;
    };
    match (&params.decision, params.reason.as_deref()) {
        (ReviewDecision::Approved, Some(reply)) => {
            harw_tool_plan::ask_user::parse_hosted_answer(arguments, reply).is_ok()
        }
        (ReviewDecision::Rejected, None) => true,
        _ => false,
    }
}

impl Action {
    pub(crate) fn reviewed_response(
        target: AttachmentRef,
        request: &ApprovalRequest,
        params: ApprovalRespondParams,
    ) -> Option<Self> {
        let version = fingerprint(request)?;
        allowed(request, &params, version).then_some(Self::Approval(target, params, version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::ApprovalKind;
    use harw_types::{ApprovalId, RiskLevel, TurnId, WorkId};

    #[test]
    fn only_a_current_exact_answer_or_explicit_skip_can_be_dispatched()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = jiff::Timestamp::now();
        let mut request = ApprovalRequest {
            id: ApprovalId::new(),
            work_id: WorkId::new(),
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            risk: RiskLevel::Medium,
            summary: "Choose a label".into(),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: "ask_user".into(),
                arguments: serde_json::json!({"questions":[{"question":"Language","options":[{"label":"A"},{"label":"B"}]}]}),
            },
            decisions: vec![
                ReviewDecision::Approved,
                ReviewDecision::ApprovedOnce,
                ReviewDecision::Rejected,
            ],
        };
        let observed = fingerprint(&request).ok_or("fingerprint")?;
        let mut params = ApprovalRespondParams {
            request_id: request.id.clone(),
            decision: ReviewDecision::Approved,
            reason: None,
        };
        assert!(!allowed(&request, &params, observed));
        params.reason =
            Some(r#"{"answers":[{"question":"Language","selected":["other"]}]}"#.into());
        assert!(!allowed(&request, &params, observed));
        params.reason = Some(r#"{"answers":[{"question":"Language","selected":["B"]}]}"#.into());
        assert!(allowed(&request, &params, observed));
        params.decision = ReviewDecision::ApprovedOnce;
        assert!(!allowed(&request, &params, observed));
        params.decision = ReviewDecision::Rejected;
        assert!(!allowed(&request, &params, observed));
        params.reason = None;
        assert!(allowed(&request, &params, observed));
        request.work_id = WorkId::new();
        assert!(!allowed(&request, &params, observed));
        request.timeout_at = now;
        assert!(!allowed(
            &request,
            &params,
            fingerprint(&request).ok_or("new fingerprint")?
        ));
        Ok(())
    }
}
