//! Local Workbench co-approval. Not a command, model tool, device grant or
//! reusable resolution lookup. The gateway must independently consume its
//! enrolled owner decision for this same binding before publishing anything.
use crate::knowledge_common::knowledge_store;
use harw_knowledge::{KnowledgeStore, workbench::{WorkbenchScope, read_context_snapshot, with_session_revision}};
use harw_operations::OpContext;
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::{
    ContentDigest, IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind,
    ReviewDecision, SessionId, SystemClock, TenantId, ToolCallId, WorkspaceId,
};
use jiff::Timestamp;
use std::{path::Path, sync::Arc};

/// The commitment includes the exact reviewed installation, stage, rights,
/// allocation and first/restore intent plus a fresh local review nonce.
pub struct Scope {
    pub binding: [u8; 32],
    pub tenant: TenantId,
    pub workspace: WorkspaceId,
    pub session: SessionId,
    pub revision: ContentDigest,
    pub expires: Timestamp,
}

/// Never clone, deserialize, or recreate from a stored resolution.
#[must_use]
pub struct Review {
    scope: Scope,
    owner: Principal,
    record: ApprovalRecord,
    payload: serde_json::Value,
    approvals: Arc<ApprovalStore>,
    knowledge: Arc<KnowledgeStore>,
}

fn operator(ctx: &OpContext, scope: &Scope) -> Option<Principal> {
    let p = ctx.service::<Principal>()?;
    let workspace = ctx.sandbox().workspace();
    (p.kind() == PrincipalKind::Human && p.tier() == PermissionTier::Owner
        && matches!(p.surface(), IngressSurface::Cli | IngressSurface::Tui)
        && !p.id().trim().is_empty() && ctx.tenant() == Some(&scope.tenant)
        && workspace.tenant() == &scope.tenant && workspace.workspace() == &scope.workspace
        && ctx.session_id() == &scope.session && !ctx.cancel_token().is_some_and(|c| c.is_cancelled())
        && scope.binding != [0; 32] && Timestamp::now() < scope.expires).then(|| p.clone())
}

/// A one-use proof handed directly to the local executor. No public constructor.
pub struct Approved([u8; 32]);

impl Approved {
    /// Consumes the proof even on a mismatch.
    #[must_use]
    pub fn matches(self, binding: [u8; 32]) -> bool { self.0 == binding }
}

impl Review {
    /// Called by the trusted local presenter holding the immutable review.
    /// Only the opaque commitment goes in the private approval store.
    pub fn begin(ctx: &OpContext, scope: Scope, expected_root: &Path) -> Option<Self> {
        let owner = operator(ctx, &scope)?;
        let approvals = ctx.service::<Arc<ApprovalStore>>()?.clone();
        let knowledge = knowledge_store(ctx).ok()?;
        let session = WorkbenchScope::Session(scope.session.as_str().to_owned());
        if knowledge.root() != expected_root
            || read_context_snapshot(&knowledge, &session).ok()?.revision() != scope.revision
        {
            return None;
        }
        let record = ApprovalRecord {
            request: ItemId::new(), call_id: ToolCallId::new(), actor: owner.approval_actor()?,
            tenant: Some(scope.tenant.clone()), session: scope.session.clone(),
            issued_at: Timestamp::now(),
        };
        let payload = serde_json::json!({
            "kind": "workbench.paired-installation.v1", "binding": scope.binding,
            "revision": scope.revision, "workspace": scope.workspace, "timeout_at": scope.expires,
        });
        approvals.issue_with_payload(&record, &payload).ok()?;
        Some(Self { scope, owner, record, payload, approvals, knowledge })
    }

    /// The presenter must echo this exact request with its explicit answer.
    #[must_use]
    pub fn request(&self) -> &ItemId { &self.record.request }

    /// Revalidate the same authenticated local caller. A prior generic
    /// resolution cannot activate an effect. A stale or ambiguous write
    /// consumes the review without returning a retry capability.
    pub fn decide<T>(
        self, ctx: &OpContext, request: &ItemId, binding: [u8; 32],
        decision: ReviewDecision, publish: impl FnOnce(Approved) -> T,
    ) -> Option<T> {
        let r = &self.record;
        let s = &self.scope;
        if request != &r.request || binding != s.binding || operator(ctx, s)? != self.owner
            || !Arc::ptr_eq(ctx.service::<Arc<ApprovalStore>>()?, &self.approvals)
            || knowledge_store(ctx).ok()?.root() != self.knowledge.root()
            || self.approvals.payload(&r.session, request).ok()?.as_ref() != Some(&self.payload)
            || !matches!(decision, ReviewDecision::ApprovedOnce | ReviewDecision::Rejected)
        {
            return None;
        }
        let resolution = self.approvals.resolve(
            &r.session, request, decision, None, &r.actor, &SystemClock,
        ).ok()?;
        if resolution.decision != ReviewDecision::ApprovedOnce
            || resolution.actor != r.actor || resolution.tenant != r.tenant
            || resolution.session != r.session || resolution.call_id != r.call_id
            || resolution.request != r.request || resolution.resolved_at < r.issued_at
            || resolution.resolved_at >= s.expires
        {
            return None;
        }
        with_session_revision(&self.knowledge, s.session.as_str(), s.revision, || {
            if operator(ctx, s)? != self.owner || Timestamp::now() < resolution.resolved_at {
                return None;
            }
            Some(publish(Approved(binding)))
        }).ok()??
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_test_support::{op_context, temporary_store};
    use crate::test_support::{TestError, TestResult, ctx as map};
    use harw_operations::context::ServiceMap;

    fn fixture(kind: PrincipalKind, tier: PermissionTier) -> TestResult<(OpContext, Scope, Arc<KnowledgeStore>)> {
        let store = Arc::new(temporary_store("paired-effect")?);
        let mut services = ServiceMap::new();
        services.insert(store.clone());
        services.insert(Arc::new(ApprovalStore::new(store.root())));
        services.insert(Principal::trusted_ingress(kind, "operator", IngressSurface::Tui, tier));
        let tenant = TenantId::from_str("test-tenant");
        let ctx = op_context(services)?.with_tenant(tenant.clone());
        let session = ctx.session_id().clone();
        let scope = WorkbenchScope::Session(session.as_str().to_owned());
        let revision = read_context_snapshot(&store, &scope).map_err(map("revision"))?.revision();
        let expires = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(90))
            .map_err(map("deadline"))?;
        Ok((ctx, Scope {
            session, tenant, workspace: WorkspaceId::from_str("ws"),
            revision, expires, binding: [7; 32],
        }, store))
    }

    #[test]
    fn paired_effect_requires_human_owner_and_exact_tenant() -> TestResult {
        for (kind, tier) in [
            (PrincipalKind::Model, PermissionTier::Owner),
            (PrincipalKind::Human, PermissionTier::Maintainer),
        ] {
            let (ctx, scope, store) = fixture(kind, tier)?;
            assert!(Review::begin(&ctx, scope, store.root()).is_none());
        }
        let (ctx, mut scope, store) = fixture(PrincipalKind::Human, PermissionTier::Owner)?;
        scope.tenant = TenantId::from_str("other");
        assert!(Review::begin(&ctx, scope, store.root()).is_none());
        Ok(())
    }

    #[test]
    fn paired_effect_rejects_swaps_replays_and_generic_approval() -> TestResult {
        for case in ["swapped", "generic", "already", "denied", "stale", "once"] {
            let (ctx, scope, store) = fixture(PrincipalKind::Human, PermissionTier::Owner)?;
            let session = scope.session.clone();
            let review = Review::begin(&ctx, scope, store.root()).ok_or(TestError::Missing("review"))?;
            let request = review.request().clone();
            if case == "already" {
                review.approvals.resolve(&session, &request, ReviewDecision::ApprovedOnce,
                    None, &review.record.actor, &SystemClock).map_err(map("prior approval"))?;
            }
            if case == "stale" {
                harw_knowledge::workbench::add_hypothesis(&store,
                    &WorkbenchScope::Session(session.as_str().to_owned()),
                    &harw_knowledge::AgentId::new("operator"), "change", Timestamp::now())
                    .map_err(map("update workbench"))?;
            }
            let decision = match case {
                "generic" => ReviewDecision::Approved,
                "denied" => ReviewDecision::Rejected,
                _ => ReviewDecision::ApprovedOnce,
            };
            let binding = if case == "swapped" { [8; 32] } else { [7; 32] };
            let mut ran = false;
            let result = review.decide(&ctx, &request, binding, decision, |proof| ran = proof.matches(binding));
            assert_eq!(ran, case == "once");
            assert_eq!(result.is_some(), ran);
        }
        Ok(())
    }
}
