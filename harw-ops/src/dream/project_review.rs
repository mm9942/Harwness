//! Two separate, local human actions. The published result is a bounded
//! historical projection. The approval store holds the commitment only.
//! A stored resolution, a job id or a command string cannot restore a grant.
use super::episode;
use crate::work_driver::observations::{Summary, learning_source};
use harw_authority::Permission;
use harw_memory::{PartId, PartState, ProjectPartStore};
use harw_operations::{OpContext, OpError, OpOutput};
use harw_session_store::{ApprovalRecord, ApprovalStore, JobStore, session_part};
use harw_types::{
    ApprovalActor, ContentDigest, DEFAULT_APPROVAL_TIMEOUT, IngressSurface, ItemId,
    PermissionTier, Principal, PrincipalKind, ReviewDecision, SystemClock, ToolCallId, WorkId,
};
use jiff::Timestamp;
use std::sync::{Arc, Mutex};

const PURPOSE: &str = "harw.dream.project-command-history.once/v1";

/// Mounted only in the authenticated local TUI command services. Pending
/// reviews die with this instance. Never expose the store as an operation.
pub struct ProjectReviewHost {
    store: Arc<ApprovalStore>,
    pending: Mutex<Option<Pending>>,
}

struct Pending {
    record: ApprovalRecord,
    work: WorkId,
    source: ContentDigest,
    challenge: ContentDigest,
    expires: Timestamp,
    payload: serde_json::Value,
}

fn human(principal: &Principal) -> bool {
    principal.kind() == PrincipalKind::Human
        && principal.surface() == IngressSurface::Tui
        && principal.tier() >= PermissionTier::Operator
        && principal.id().strip_prefix("uid:").is_some_and(|s| {
            s.parse::<u32>().is_ok_and(|uid| uid.to_string() == s)
        })
}

fn actor(principal: &Principal) -> ApprovalActor {
    // Match the exact authenticated requester, never the shared local-tui alias.
    ApprovalActor::Operator { id: principal.id().to_owned() }
}

impl ProjectReviewHost {
    /// The host supplies the actual session-routed approval store.
    #[must_use]
    pub fn new(store: Arc<ApprovalStore>) -> Self {
        Self { store, pending: Mutex::new(None) }
    }

    fn scope(&self, ctx: &OpContext) -> Option<ContentDigest> {
        let principal = crate::plan::require_principal(ctx).ok()?;
        let workspace = ctx.sandbox().workspace();
        if !human(principal)
            || ctx.cancel_token().is_some_and(|token| token.is_cancelled())
            || !ctx.sandbox().permissions().contains(Permission::ReadWorkspace)
            || workspace.tenant().as_str() != "tui" || workspace.workspace().as_str() != "project"
            || ctx.tenant().is_some_and(|tenant| tenant != workspace.tenant())
        {
            return None;
        }
        let scope = crate::project_memory::resolve_learnable(ctx).ok()??;
        let memory = &scope.home().memory;
        memory.recheck_pinned_policy().ok()?;
        let layout = scope.layout()?;
        let jobs = ctx.service::<Arc<JobStore>>()?;
        if !scope.is_isolated() || !scope.owns_ledger(jobs)
            || workspace.canonical_root() != memory.project_root()
        {
            return None;
        }
        let part = memory.part()?;
        let project = memory.project()?;
        let session = ctx.session_id();
        let base = self.store.root().parent()?;
        if session_part(base, session).ok()??.as_str() != part.as_str()
            || harw_session_store::TranscriptStore::new(base)
                .catalog_session_purpose(session).ok()?.is_some()
        {
            return None;
        }
        let parts = ProjectPartStore::new(layout.root.parent()?);
        let id = PartId::parse(part.as_str()).ok()?;
        let record = parts.load(&id).ok()??;
        if parts.part_dir(&id) != layout.root || record.part() != &id
            || record.state() != PartState::Active || record.project().as_str() != project.as_str()
            || !record.bound_sessions().contains(session.as_str())
        {
            return None;
        }
        let bytes = serde_json::to_vec(&(PURPOSE, principal, session, ctx.tenant(),
            workspace.tenant(), workspace.workspace(), workspace.canonical_root(),
            project.as_str(), memory.policy_revision()?, part.as_str(), record.revision(), base,
        )).ok()?;
        scope.ensure_learnable(session.as_str()).ok()?;
        if parts.load(&id).ok()?? != record { return None; }
        memory.recheck_pinned_policy().ok()?;
        Some(ContentDigest::of(&bytes))
    }

    fn read(&self, ctx: &OpContext, work: &WorkId) -> Option<(ContentDigest, Summary)> {
        let scope = self.scope(ctx)?;
        let verified = learning_source(ctx, work)?;
        let source = verified.commitment()?;
        let summary = verified.into_summary();
        if self.scope(ctx)? != scope || summary.revision.is_none() || summary.checks.is_empty()
            || summary.checks.len() > 512 || summary.unknown == summary.checks.len()
        {
            return None;
        }
        let bytes = serde_json::to_vec(&(PURPOSE, scope, work, source, &summary)).ok()?;
        Some((ContentDigest::of(&bytes), summary))
    }

    fn offer(&self, ctx: &OpContext, work: WorkId) -> Option<OpOutput> {
        let (source, summary) = self.read(ctx, &work)?;
        let mut slot = self.pending.lock().ok()?;
        let issued_at = Timestamp::now();
        if slot.as_ref().is_some_and(|p| issued_at < p.expires) {
            return None;
        }
        let record = ApprovalRecord {
            request: ItemId::new(), session: ctx.session_id().clone(), call_id: ToolCallId::new(),
            actor: actor(crate::plan::require_principal(ctx).ok()?),
            tenant: Some(ctx.sandbox().workspace().tenant().clone()), issued_at,
        };
        let expires = issued_at.checked_add(self.store.ttl().min(DEFAULT_APPROVAL_TIMEOUT)).ok()?;
        let pending = Pending::new(record, work, source, expires)?;
        if self.read(ctx, &pending.work)?.0 != source || Timestamp::now() >= expires {
            return None;
        }
        self.store.issue_with_payload(&pending.record, &pending.payload).ok()?;
        if !pending.intact(&self.store) || self.read(ctx, &pending.work)?.0 != source
            || Timestamp::now() >= expires
        {
            return None;
        }
        let text = format!(
            "Einmalige lokale Dream-Auswertung für {} (Planrevision {}, {} Prüfpunkte). \
             Nur die Anzahl erfüllter, verletzter, widersprüchlicher und unbekannter Erwartungen \
             wird angezeigt. Keine Modellweitergabe und kein Eintrag ins Wissen. \
             Die Entscheidung wird im privaten Projektteil protokolliert. Gültig bis {}.\n\
             /dream learn approve-once {} {}\n/dream learn reject {} {}",
            pending.work, summary.revision?, summary.checks.len(), expires,
            pending.record.request, pending.challenge, pending.record.request, pending.challenge,
        );
        *slot = Some(pending);
        Some(OpOutput::from(text))
    }

    fn answer(&self, ctx: &OpContext, request: &str, challenge: &str, decision: ReviewDecision)
        -> Option<OpOutput>
    {
        let principal = crate::plan::require_principal(ctx).ok()?;
        let pending = {
            let mut slot = self.pending.lock().ok()?;
            let pending = slot.as_ref()?;
            if !pending.addressed_to(ctx, principal, request, challenge) { return None; }
            // No retry after an uncertain decision, even if the store failed.
            slot.take()?
        };
        if self.read(ctx, &pending.work)?.0 != pending.source { return None; }
        pending.decide(&self.store, decision)?;
        if decision == ReviewDecision::Rejected {
            return Some(OpOutput::from("Lokale Dream-Auswertung abgelehnt.".to_owned()));
        }
        let (fresh, summary) = self.read(ctx, &pending.work)?;
        if fresh != pending.source || Timestamp::now() >= pending.expires { return None; }
        episode::consolidate(&summary).map(OpOutput::from)
    }
}

impl Pending {
    fn new(record: ApprovalRecord, work: WorkId, source: ContentDigest, expires: Timestamp)
        -> Option<Self>
    {
        if record.issued_at >= expires { return None; }
        let bytes = serde_json::to_vec(&(PURPOSE, &record, &work, source, expires)).ok()?;
        let challenge = ContentDigest::of(&bytes);
        let payload = serde_json::json!({
            "kind": PURPOSE, "binding": challenge, "timeout_at": expires,
        });
        Some(Self { record, work, source, challenge, expires, payload })
    }

    fn addressed_to(&self, ctx: &OpContext, principal: &Principal, request: &str, challenge: &str)
        -> bool
    {
        human(principal) && self.record.session == *ctx.session_id()
            && self.record.actor == actor(principal)
            && self.record.tenant.as_ref() == Some(ctx.sandbox().workspace().tenant())
            && self.record.request.as_str() == request && self.challenge.to_string() == challenge
    }

    fn intact(&self, store: &ApprovalStore) -> bool {
        let r = &self.record;
        store.pending(&r.session, &r.request).ok().as_ref() == Some(r)
            && store.payload(&r.session, &r.request).ok().flatten().as_ref() == Some(&self.payload)
    }

    fn decide(&self, store: &ApprovalStore, decision: ReviewDecision) -> Option<()> {
        let r = &self.record;
        if !matches!(decision, ReviewDecision::ApprovedOnce | ReviewDecision::Rejected)
            || Timestamp::now() < r.issued_at || Timestamp::now() >= self.expires
            || !self.intact(store)
        {
            return None;
        }
        let expected = harw_session_store::approval::HostedApprovalResponse {
            actor: &r.actor, payload: &self.payload,
        };
        let resolved = store.resolve_hosted_response(
            &r.session, &r.request, decision, None, expected, &SystemClock,
        ).ok()?;
        (resolved.actor == r.actor && resolved.request == r.request && resolved.tenant == r.tenant
            && resolved.call_id == r.call_id && resolved.session == r.session
            && resolved.decision == decision && resolved.resolved_at >= r.issued_at
            && resolved.resolved_at < self.expires && resolved.resolved_at <= Timestamp::now()
            && self.intact(store)
            && store.resolution(&r.session, &r.request).ok()?.as_ref() == Some(&resolved))
            .then_some(())
    }
}

pub(super) fn dispatch(ctx: &OpContext, args: &[String]) -> Result<OpOutput, OpError> {
    let unavailable = || OpError::NotAvailable(
        "Keine aktuelle lokale Lernfreigabe für diese Sitzung und Projektquelle.".into(),
    );
    let host = ctx.service::<Arc<ProjectReviewHost>>().ok_or_else(unavailable)?;
    match args {
        [work] if work.len() <= 128
            && work.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
        {
            host.offer(ctx, WorkId::try_from_str(work.as_str()).map_err(|_| unavailable())?)
        }
        [verb, request, binding] if verb == "approve-once" => {
            host.answer(ctx, request, binding, ReviewDecision::ApprovedOnce)
        }
        [verb, request, binding] if verb == "reject" => {
            host.answer(ctx, request, binding, ReviewDecision::Rejected)
        }
        _ => return Err(OpError::InvalidArguments(
            "/dream learn <work-id> oder /dream learn approve-once|reject <anfrage> <bindung>".into(),
        )),
    }.ok_or_else(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_types::{SessionId, TenantId};

    #[test]
    fn only_a_local_tui_human_operator_can_answer() {
        for (kind, surface, tier, id, allowed) in [
            (PrincipalKind::Human, IngressSurface::Tui, PermissionTier::Operator, "uid:13", true),
            (PrincipalKind::Model, IngressSurface::Tui, PermissionTier::Owner, "uid:13", false),
            (PrincipalKind::Human, IngressSurface::Web, PermissionTier::Owner, "uid:13", false),
            (PrincipalKind::Human, IngressSurface::Tui, PermissionTier::Observer, "uid:13", false),
            (PrincipalKind::Human, IngressSurface::Tui, PermissionTier::Owner, "uid:013", false),
            (PrincipalKind::Human, IngressSurface::Tui, PermissionTier::Operator, "local-tui", false),
        ] {
            assert_eq!(human(&Principal::trusted_ingress(kind, id, surface, tier)), allowed);
        }
    }

    #[test]
    fn project_learning_needs_both_session_bindings_and_the_exact_ledger() -> TestResult {
        use crate::project_memory::fixture::{IsolatedProject, Reads};
        use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
        use harw_types::{TurnId, WorkspaceId};
        let project = IsolatedProject::new(Reads::default())?;
        let root = project.profile_dir().join("sessions");
        let host = Arc::new(ProjectReviewHost::new(Arc::new(ApprovalStore::new(&root))));
        let session = SessionId::new();
        let tenant = TenantId::from_str("tui");
        let workspace = WorkspaceId::from_str("project");
        let registry = WorkspaceRegistry::build(&project.folder, [WorkspaceRegistration {
            tenant: tenant.clone(), workspace: workspace.clone(), root: ".".into(),
        }]).map_err(ctx("workspace"))?;
        let sandbox = SandboxSpec::from_resolved(
            registry.resolve(&tenant, &workspace).map_err(ctx("binding"))?,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let make = |jobs_root: &std::path::Path| {
            let mut services = project.services();
            services.insert(host.clone());
            services.insert(Arc::new(JobStore::new(jobs_root)));
            services.insert(Principal::trusted_ingress(
                PrincipalKind::Human, "uid:13", IngressSurface::Tui, PermissionTier::Operator,
            ));
            OpContext::new(session.clone(), TurnId::new(), sandbox.clone(), services)
        };
        let op = make(&project.layout()?.root);
        let part = project.part()?;
        project.parts().create(&part, &project.project()?).map_err(ctx("create"))?;
        assert!(host.scope(&op).is_none());
        let route = harw_session_store::PartId::parse(part.as_str()).map_err(ctx("part"))?;
        harw_session_store::bind_session(&root, &session, &route).map_err(ctx("route"))?;
        assert!(host.scope(&op).is_none());
        project.parts().bind_session(&part, session.as_str()).map_err(ctx("owner"))?;
        assert!(host.scope(&op).is_some());
        assert!(host.scope(&make(&project.profile_dir())).is_none());
        assert!(dispatch(&op, &["missing-job".into()]).is_err());
        assert!(host.pending.lock().map_err(|_| TestError::Missing("pending"))?.is_none());
        Ok(())
    }

    #[test]
    fn purpose_approval_binds_source_session_and_rejects_reuse_or_generic_answers() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("approval root"))?;
        let store = ApprovalStore::new(root.path());
        let session = SessionId::new();
        let part = harw_session_store::PartId::parse(&"a".repeat(64)).map_err(ctx("part"))?;
        harw_session_store::bind_session(root.path(), &session, &part).map_err(ctx("session"))?;
        for case in ["once", "generic", "rejected", "other-purpose"] {
            let at = Timestamp::now();
            let expires = at.checked_add(DEFAULT_APPROVAL_TIMEOUT).map_err(ctx("expiry"))?;
            let record = ApprovalRecord {
                request: ItemId::new(), session: session.clone(), call_id: ToolCallId::new(),
                tenant: Some(TenantId::from_str("tui")), issued_at: at,
                actor: ApprovalActor::Operator { id: "uid:9".into() },
            };
            let make = |source| Pending::new(
                record.clone(), WorkId::from_str("test"), source, expires,
            ).ok_or(TestError::Missing("pending"));
            let pending = make(ContentDigest::of(b"journal"))?;
            assert_ne!(pending.challenge, make(ContentDigest::of(b"other"))?.challenge);
            let mut payload = pending.payload.clone();
            if case == "other-purpose" { payload["kind"] = "elsewhere".into(); }
            store.issue_with_payload(&record, &payload).map_err(ctx("approval"))?;
            if case == "generic" {
                store.resolve(&session, &record.request, ReviewDecision::ApprovedOnce,
                    None, &record.actor, &SystemClock).map_err(ctx("prior resolution"))?;
            }
            assert!(pending.decide(&store, ReviewDecision::Approved).is_none());
            if case == "rejected" {
                assert!(pending.decide(&store, ReviewDecision::Rejected).is_some());
            }
            assert_eq!(pending.decide(&store, ReviewDecision::ApprovedOnce).is_some(), case == "once");
            assert!(pending.decide(&store, ReviewDecision::ApprovedOnce).is_none());
        }
        Ok(())
    }
}
