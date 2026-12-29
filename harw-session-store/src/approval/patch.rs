//! Only a live continuation may complete a hosted patch. A pending row alone
//! cannot be turned into a human decision through the generic response API.
use super::*;

pub(super) fn is_patch(payload: &serde_json::Value) -> bool {
    payload["kind"]["tool_name"] == "coding.publish-reviewed.v1"
}

/// One in-process continuation tied to the exact durable request.
pub struct PendingPatch {
    base: PathBuf,
    record: ApprovalRecord,
    payload: serde_json::Value,
    principal: Principal,
}

impl PendingPatch {
    pub(super) fn matches(&self, store: &ApprovalStore, record: &ApprovalRecord,
        payload: &serde_json::Value) -> bool {
        self.base == store.base && self.record == *record && &self.payload == payload
    }

    /// The session owner separately checks connection, attachment, active
    /// turn and the authenticated response channel under its approval gate.
    pub fn resolve(&self, store: &ApprovalStore, human: &Principal, tenant: &TenantId,
        decision: ReviewDecision, comment: Option<String>, clock: &dyn Clock)
        -> SessionStoreResult<ApprovalResolutionRecord>
    {
        let r = &self.record;
        if human != &self.principal || r.tenant.as_ref() != Some(tenant)
            || !matches!(decision, ReviewDecision::ApprovedOnce | ReviewDecision::Rejected) {
            return Err(SessionStoreError::ApprovalActorMismatch { request: r.request.clone() });
        }
        let deadline = serde_json::from_value(self.payload["timeout_at"].clone())?;
        let expected = HostedApprovalResponse { actor: &r.actor, payload: &self.payload };
        store.resolve_inner(&r.session, &r.request, decision, comment, clock,
            ResolutionCheck::HostedResponse { deadline, expected,
                human: Some((human, tenant)), patch: Some(self) })
    }
}

impl ApprovalStore {
    /// Called by the host after it has authenticated the reviewer and frozen
    /// the request for this turn. No continuation can be restored from disk.
    pub fn issue_hosted_patch(&self, review: &HostedJobReview<'_>) -> SessionStoreResult<PendingPatch> {
        let wire = review.payload;
        let args = &wire["kind"]["arguments"];
        let denied = || SessionStoreError::ApprovalActorMismatch { request: review.request.clone() };
        let ApprovalActor::Operator { id } = review.reviewer else { return Err(denied()) };
        let principal = review.reviewer_principal;
        if !is_patch(wire) || wire["kind"]["kind"] != "dynamic_tool"
            || wire["id"] != review.request.as_str() || args["call"] != review.call.as_str()
            || args["session"] != review.session.as_str() || args["job"] != wire["work_id"]
            || args["reviewer"] != serde_json::to_value(principal)?
            || args["scope"] != serde_json::to_value(review.scope)?
            || args["actor"] != serde_json::to_value(review.actor)?
            || review.scope.submitter() != review.reviewer || id.trim().is_empty()
            || principal.kind() != PrincipalKind::Human || principal.id() != id
            || principal.tier() < harw_types::PermissionTier::Operator
            || review.actor.kind() != PrincipalKind::Model || review.actor.id() == id
            || review.actor.id().trim().is_empty() || review.actor.approval_actor().is_some()
        { return Err(denied()); }
        let record = ApprovalRecord {
            request: review.request.clone(), call_id: review.call.clone(),
            session: review.session.clone(), tenant: Some(review.scope.tenant().clone()),
            actor: review.reviewer.clone(), issued_at: serde_json::from_value(wire["requested_at"].clone())?,
        };
        self.issue_with_payload(&record, wire)?;
        self.mark_hosted_turn(&record.session, &record.request)?;
        Ok(PendingPatch { base: self.base.clone(), record, payload: wire.clone(), principal: principal.clone() })
    }

    /// Reserve exactly one attempt before the checkout intent. Even an
    /// interrupted reservation blocks retry. Verifying the original decision
    /// remains possible for the other checks within that one attempt.
    pub fn spend_hosted_patch(&self, review: &HostedJobReview<'_>, expected: ContentDigest,
        clock: &dyn Clock) -> SessionStoreResult<()>
    {
        let _lock = self.lock_session(review.session)?;
        if !is_patch(review.payload) || self.verify_hosted_job_locked(review, clock)? != expected {
            return Err(SessionStoreError::ApprovalActorMismatch { request: review.request.clone() });
        }
        let path = self.pending_path(review.session, review.request)?.with_extension("spent");
        let parent = path.parent().ok_or_else(|| SessionStoreError::UnsafeApprovalPath(shown_path(&path).to_string()))?;
        let mut file = OpenOptions::new().create_new(true).write(true).open(&path)?;
        serde_json::to_writer(&mut file, &("harw.patch.spent/v1", review.session,
            review.request, review.call, expected, clock.now()))?;
        file.sync_all()?;
        sync_parent_directory(parent)?;
        Ok(())
    }
}
