//! Host-only adapters for the existing hosted-turn and durable job contracts.
//! No issuer, queue, transport, launch, store writes or approval resolution.
use super::{Diagnostic, Effect, Frozen, ToolExecutionContext};
use harw_job_core::{Budget, JobClaim, JobKind, JobScope, JobState, SandboxReport, SandboxRequirement, StoredJob};
use harw_protocol::{ApprovalKind, ApprovalRequest};
use harw_session_store::ApprovalStore;
use harw_types::{ApprovalActor, Clock, ContentDigest, ItemId, ReviewDecision, ToolCallId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

/// Supplied only by the shared admission owner. The tool cannot select a kind,
/// change scope, or assign itself work. This ID is the durable WorkId.
pub struct Route {
    /// Authenticated executing model and compiled assignment from the host.
    pub actor: harw_types::Principal,
    pub reviewer_principal: harw_types::Principal,
    pub agent_revision: ContentDigest,
    pub work: WorkId,
    pub scope: JobScope,
    pub kind: JobKind,
    pub budget: Budget,
    pub deadline: Timestamp,
    pub channel_policy: ContentDigest,
}

impl Route {
    /// Compare the actual reviewer principal to the scoped submitter. The
    /// surface alias cannot substitute for a saved hosted human witness.
    pub(crate) fn independent_reviewer(&self) -> bool {
        let human = &self.reviewer_principal;
        human.kind() == harw_types::PrincipalKind::Human
            && human.tier() >= harw_types::PermissionTier::Operator
            && matches!(self.scope.submitter(), ApprovalActor::Operator { id }
                if !id.is_empty() && id.trim() == id && !id.chars().any(char::is_control)
                    && id == human.id() && id != self.actor.id())
    }
}

/// Construct once from the exact reviewed step. Retain the server's copy.
/// This value is neither an approval nor a capability.
pub struct Binding<'a> {
    ctx: &'a ToolExecutionContext,
    call: &'a ToolCallId,
    frozen: &'a Frozen,
    route: &'a Route,
    digest: ContentDigest,
}

impl<'a> Binding<'a> {
    pub fn new(ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        frozen: &'a Frozen, route: &'a Route) -> Result<Self, Diagnostic>
    {
        if !matches!(frozen.descriptor().effect,
            Effect::Compile | Effect::Derive | Effect::Render | Effect::Diff)
            || route.kind.review_route() != harw_job_core::job::ReviewRoute::FrontendProjection
            || route.actor.kind() != harw_types::PrincipalKind::Model
            || route.actor.approval_actor().is_some() || route.actor.id().trim().is_empty()
            || !route.independent_reviewer()
            || ctx.sandbox().workspace().tenant() != route.scope.tenant()
            || ctx.sandbox().workspace().workspace() != route.scope.workspace()
            || route.budget.max_tokens != Some(0)
            || route.budget.max_tool_calls != Some(0)
            || !route.budget.max_wall.is_some_and(|d|
                d > SignedDuration::ZERO && d <= SignedDuration::from_secs(30))
        {
            return Err(Diagnostic::UnsupportedFeature);
        }
        let data = serde_json::to_vec(&("harw.frontend.job/v2", &route.actor, &route.reviewer_principal, route.agent_revision,
            ctx.session_id(), ctx.turn_id(), call, frozen.effect_digest()?,
            &route.work, &route.scope, &route.kind, &route.budget,
            route.deadline, route.channel_policy))
            .map_err(|_| Diagnostic::Unavailable)?;
        Ok(Self { ctx, call, frozen, route, digest: ContentDigest::of(&data) })
    }

    /// For the existing approval host to embed before it presents the request.
    /// The host must also render a faithful summary, scope and resource costs.
    pub fn approval_kind(&self) -> ApprovalKind {
        ApprovalKind::DynamicTool {
            turn_id: self.ctx.turn_id().clone(),
            tool_name: self.frozen.descriptor().name.to_owned(),
            arguments: json!({
                "frontend_v2": self.digest,
                "actor": &self.route.actor,
                "call": self.call, "session": self.ctx.session_id(),
                "scope": &self.route.scope, "job": &self.route.work,
                "reviewer": &self.route.reviewer_principal,
                "agent_revision": self.route.agent_revision,
                "operation": self.frozen.draft(),
                "target": self.frozen.binding().target,
                "budget": &self.route.budget,
                "deadline": self.route.deadline,
            }),
        }
    }

    /// Public digest only. The approval request ID, payload, actual tool call
    /// and durable job are bound without conflating their identifiers.
    pub fn job_input(&self, wire: &ApprovalRequest) -> Result<Value, Diagnostic> {
        let actual = serde_json::to_value(&wire.kind).map_err(|_| Diagnostic::Unavailable)?;
        let expected = serde_json::to_value(self.approval_kind())
            .map_err(|_| Diagnostic::Unavailable)?;
        if actual != expected || wire.decisions.len() != 2 ||
            !wire.decisions.contains(&ReviewDecision::Rejected) || wire.requested_at >= wire.timeout_at ||
            wire.timeout_at > self.route.deadline ||
            !wire.decisions.contains(&ReviewDecision::ApprovedOnce) ||
            wire.decisions.contains(&ReviewDecision::Approved)
        {
            return Err(Diagnostic::Unavailable);
        }
        let bytes = serde_json::to_vec(&("harw.frontend.review/v1", self.digest, wire))
            .map_err(|_| Diagnostic::Unavailable)?;
        Ok(json!({ "frontend_review_v1": ContentDigest::of(&bytes) }))
    }

    /// Read back the host's saved request and decision for the current session.
    /// Only call inside the owner's live reviewed-effect boundary. This lookup
    /// does not consume the grant or authorize a subsequent unlocked action.
    pub fn check_review(&self, store: &ApprovalStore, wire: &ApprovalRequest,
        reviewer: &ApprovalActor, clock: &dyn Clock) -> Result<(), Diagnostic>
    {
        let reject = Diagnostic::Unavailable;
        self.job_input(wire)?;
        let id = ItemId::try_from_str(wire.id.as_str()).map_err(|_| reject)?;
        let session = self.ctx.session_id();
        let saved = store.payload(session, &id).map_err(|_| reject)?.ok_or(reject)?;
        store.verify_hosted_job(&harw_session_store::approval::HostedJobReview {
            session, call: self.call, request: &id, payload: &saved,
            scope: &self.route.scope, actor: &self.route.actor, reviewer,
            reviewer_principal: &self.route.reviewer_principal,
        }, clock).map_err(|_| reject)?;
        let record = store.pending(session, &id).map_err(|_| reject)?;
        let done = store.resolution(session, &id).map_err(|_| reject)?.ok_or(reject)?;
        let now = clock.now();
        if !store.is_hosted_turn(session, &id).map_err(|_| reject)? ||
            saved != serde_json::to_value(wire).map_err(|_| reject)? ||
            record.request != id || &record.session != session || &record.call_id != self.call ||
            record.tenant.as_ref() != Some(self.route.scope.tenant()) ||
            &record.actor != reviewer || record.issued_at != wire.requested_at ||
            record.issued_at > done.resolved_at || done.request != id ||
            &done.session != session || &done.call_id != self.call ||
            done.tenant != record.tenant || &done.actor != reviewer ||
            done.decision != ReviewDecision::ApprovedOnce ||
            done.resolved_at < wire.requested_at || done.resolved_at > now ||
            now >= wire.timeout_at
        {
            return Err(reject);
        }
        Ok(())
    }

    /// Use a fresh record under the job owner's lock. Renewal may extend the
    /// live expiry but cannot change the original holder, issue time or token.
    pub fn check_attempt(&self, wire: &ApprovalRequest, row: &StoredJob,
        claim: &JobClaim, clock: &dyn Clock) -> Result<(), Diagnostic>
    {
        let reject = Diagnostic::Unavailable;
        let input = self.job_input(wire)?;
        let current = row.lease.as_ref().ok_or(reject)?;
        let wall = self.route.budget.max_wall.ok_or(reject)?;
        let until = claim.lease.acquired_at.checked_add(wall).map_err(|_| reject)?;
        let now = clock.now();
        if now < claim.lease.acquired_at || now >= until || now >= self.route.deadline ||
            now >= wire.timeout_at || row.job.id != self.route.work ||
            row.scope != self.route.scope || row.job.kind != self.route.kind ||
            row.job.budget != self.route.budget || row.input != input ||
            row.lease_epoch != 1 || row.job.retry.max_attempts != 1 || row.job.attempts != 0 ||
            row.job.usage.tokens != 0 || row.job.usage.tool_calls != 0 ||
            row.job.usage.wall < SignedDuration::ZERO || row.job.usage.wall > wall ||
            claim.scope != row.scope || claim.job.id != row.job.id ||
            claim.job.kind != row.job.kind || claim.job.budget != row.job.budget ||
            claim.job.state != JobState::Running || claim.job.attempts != row.job.attempts ||
            claim.job.created_at != row.job.created_at || claim.job.retry != row.job.retry ||
            !claim.lease.matches_token(&claim.token) || !current.matches_token(&claim.token) ||
            current.holder != claim.lease.holder || current.acquired_at != claim.lease.acquired_at ||
            !row.admits_endpoint_attempt(1, claim.token.epoch,
                claim.token.endpoint_commitment(), now)
        {
            return Err(reject);
        }
        Ok(())
    }
}

/// Trusted result of peer authentication from the Job owner. No Deserialize.
/// Bind the exact attempt and the artifact manifest in the same transaction.
pub struct PeerEvidence<'a> {
    pub work: &'a WorkId,
    pub scope: &'a JobScope,
    pub attempt: u32,
    pub epoch: u64,
    pub lease_commitment: ContentDigest,
    pub channel_policy: ContentDigest,
    pub manifest: ContentDigest,
    pub sandbox: SandboxReport,
}

impl Binding<'_> {
    /// Invoke in the publication guard with a newly loaded row. The owner
    /// checks the reviewed effect and recipient again in the same guard.
    pub fn check_delivery(&self, wire: &ApprovalRequest, row: &StoredJob,
        claim: &JobClaim, clock: &dyn Clock, peer: &PeerEvidence<'_>,
        manifest: &[u8]) -> Result<(), Diagnostic>
    {
        if manifest.is_empty() || manifest.len() > 16_384 {
            return Err(Diagnostic::BudgetExceeded);
        }
        if !peer.sandbox.satisfies(SandboxRequirement::Required) {
            return Err(Diagnostic::SandboxUnavailable);
        }
        if peer.work != &self.route.work || peer.scope != &self.route.scope ||
            peer.attempt != 1 || peer.epoch != claim.token.epoch ||
            peer.channel_policy != self.route.channel_policy ||
            peer.lease_commitment != claim.token.endpoint_commitment() ||
            peer.manifest != ContentDigest::of(manifest)
        {
            return Err(Diagnostic::Unavailable);
        }
        self.check_attempt(wire, row, claim, clock)
    }
}

/// The transport owner authenticates the exact job peer before calling this
/// function. No payload supplied by the peer can establish its identity.
pub fn check_blob(expected: &super::Blob, bytes: &[u8], limit: usize) -> Result<(), Diagnostic> {
    if bytes.is_empty() || bytes.len() > limit.min(4_194_304) {
        return Err(Diagnostic::BudgetExceeded);
    }
    if expected.bytes != bytes.len() as u64 || expected.digest != ContentDigest::of(bytes) {
        return Err(Diagnostic::IncompatibleEvidence);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_size_replacement_is_rejected() {
        let expected = crate::Blob { digest: ContentDigest::of(b"one"), bytes: 3 };
        assert_eq!(check_blob(&expected, b"two", 3), Err(Diagnostic::IncompatibleEvidence));
        assert_eq!(check_blob(&expected, b"one", 2), Err(Diagnostic::BudgetExceeded));
        assert_eq!(check_blob(&expected, b"one", 3), Ok(()));
    }
}
