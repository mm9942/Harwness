//! One exact assigned read. The job owns the terminal observation. The plan
//! acknowledges it by digest. Neither operation closes the parent goal.
use crate::job_bridge::{artifact_spec, opened_artifact_base, read_pinned_artifact};
use harw_authority::{Permission, SandboxSpec};
use harw_core::child_controller::assigned_receipt::AssignedChildReceipt;
use harw_job_core::{Budget, Job, JobClaim, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, StoredJob};
use harw_plan::{EvidenceKind, EvidenceRef, GoalStatus, GoalStore, Plan, PlanApproval,
    PlanMeta, PlanNode, PlanNodeStatus, PlanStore, TaskId, actions::PlanAction,
    parent_progress::snapshot_digest};
use harw_session_store::{ClaimRequest, CompleteRequest, JobStore};
use harw_tool_fsread::scope::Scope;
use harw_types::{ContentDigest, SessionId, ToolCallId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use std::{sync::Arc, time::Instant};

mod publication;
pub use publication::Recovery;

const ACTOR: &str = "runtime:assigned-read";
const TTL: SignedDuration = SignedDuration::from_secs(60);

/// Only a single literal artifact can be counter-checked by this owner.
pub fn criterion(node: &PlanNode) -> Option<(&str, ContentDigest)> {
    if !node.dependencies.is_empty() || !node.invalidation_conditions.is_empty() { return None; }
    let (path, digest) = artifact_spec(node)?;
    (!path.contains(['*', '?', '[', ']', '\u{005c}'])
        && path.split('/').all(|c| !matches!(c, "" | "." | ".."))).then_some((path, digest))
}

/// The confirmed assignment must name this exact job. Never derive it from
/// the session, a worker role, the task name, or a previous attempt.
pub fn assigned_job(node: &PlanNode) -> Option<WorkId> {
    let a = node.assignment.as_ref()?;
    let id = a.job.as_deref()?;
    let suffix = id.strip_prefix("assigned-read-")?;
    if suffix.is_empty() || suffix.len() > 64 || a.attempt == 0
        || !suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    WorkId::try_from_str(id).ok()
}

fn budget() -> Budget {
    Budget { max_tokens: Some(0), max_tool_calls: Some(2), max_wall: Some(TTL) }
}

fn hash(value: impl serde::Serialize) -> Option<ContentDigest> {
    serde_json::to_vec(&("harw.assigned-read.v1", value)).ok().map(|b| ContentDigest::of(&b))
}

fn unique<'a>(plan: &'a Plan, id: &WorkId) -> Option<&'a PlanNode> {
    let mut tasks = plan.nodes.iter().filter(|n|
        n.assignment.as_ref().and_then(|a| a.job.as_deref()) == Some(id.as_str()));
    let node = tasks.next()?;
    (tasks.next().is_none() && plan.nodes.iter().filter(|n| n.id == node.id).count() == 1
        && assigned_job(node).as_ref() == Some(id)).then_some(node)
}

fn pinned(plan: &Plan, meta: PlanMeta, r: &AssignedChildReceipt) -> Option<()> {
    let pin = r.assignment();
    let node = unique(plan, pin.job.as_ref()?)?;
    let a = node.assignment.as_ref()?;
    let (path, digest) = criterion(node)?;
    (plan.tenant.as_ref() == Some(r.route().workspace.tenant()) && !meta.archived
        && meta.approval == PlanApproval::Confirmed && plan.id.as_str() == pin.plan
        && plan.revision.value() == pin.revision && plan.goal_id.as_deref() == Some(pin.goal.as_str())
        && node.id.as_str() == pin.task && node.status == PlanNodeStatus::InProgress
        && node.evidence.is_empty() && path == pin.path && pin.criterion == Some(digest)
        && a.attempt.to_string() == pin.attempt && a.worker == r.route().worker).then_some(())
}

fn planned_id(scope: &JobScope, id: &harw_plan::PlanId, node: &PlanNode,
    revision: harw_plan::RevisionId, goal: &str) -> Option<WorkId> {
    let (path, expected) = criterion(node)?;
    let pin = hash((scope, id, &node.id, revision, goal, path, expected, &node.acceptance_criteria))?;
    WorkId::try_from_str(format!("assigned-read-{pin}")).ok()
}

/// A UID-bound planning reference can only select a job. The runtime
/// still requires the separate human decisions and a live registered child.
pub fn selected_job(plan: &Plan, node: &PlanNode, scope: &JobScope) -> Option<WorkId> {
    let source = harw_plan::RevisionId::new(plan.revision.value().checked_sub(3)?);
    let id = planned_id(scope, &plan.id, node, source, plan.goal_id.as_deref()?)?;
    let assignment = node.assignment.as_ref()?;
    (assignment.worker == "assigned-reader" && assignment.attempt == 1
        && assigned_job(node).as_ref() == Some(&id)
        && unique(plan, &id)?.id == node.id).then_some(id)
}

/// Prepare a single confirmed local proposal. This does not claim the job,
/// approve a tool call, replace a goal or manufacture a child receipt.
/// Retrying the original request can finish a missing second publication.
pub fn assign_new_goal(
    plans: &dyn PlanStore, goals: &harw_plan::FileGoalStore, scope: &JobScope,
    id: &harw_plan::PlanId, task: &TaskId, revision: harw_plan::RevisionId, new_goal: &str,
) -> Result<(WorkId, harw_plan::RevisionId, String), String> {
    use harw_plan::{Goal, GoalAction, GoalId, NodePatch, PlanError};
    let harw_types::ApprovalActor::Operator { id: operator } = scope.submitter() else {
        return Err("Local operator required".into());
    };
    if operator.is_empty() || revision.value() == 0 || !task.as_str().starts_with("assigned-read-")
        || new_goal.is_empty() || new_goal.len() > 96
        || !new_goal.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !matches!(goals.current(), Err(PlanError::GoalNotFound))
    { return Err("Expected one explicit assigned read and an empty goal store".into()); }
    let actor = format!("cli:{operator}");
    let plan = plans.current().map_err(|_| "No current plan")?;
    let meta = plans.plan_meta(id).map_err(|_| "No plan decision")?;
    let [node] = plan.nodes.as_slice() else { return Err("Expected one task".into()) };
    let (path, expected) = criterion(node).ok_or("Unsupported read criterion")?;
    if plan.id != *id || node.id != *task || plan.tenant.as_ref() != Some(scope.tenant())
        || meta.archived || meta.approval != PlanApproval::Confirmed || !node.evidence.is_empty()
        || node.objective != format!("Verify exact bytes of {path} against {expected}")
        || plan.goal_statement != node.objective || node.objective.len() > 256
    { return Err("Expected the selected confirmed read proposal".into()); }
    let job = planned_id(scope, id, node, revision, new_goal).ok_or("Cannot bind assigned read")?;
    let assignment = harw_plan::Assignment {
        worker: "assigned-reader".into(), attempt: 1, job: Some(job.as_str().to_owned()),
    };
    let target_revision = revision.value().checked_add(3).ok_or("Revision overflow")?;
    if plan.revision == revision && node.status == PlanNodeStatus::Ready
        && plan.goal_id.is_none() && node.assignment.is_none()
    {
        let actions = vec![
            PlanAction::BindGoal { goal_id: new_goal.into() },
            // SetStatus writes the event actor into worker. Publish the exact
            // worker afterwards, within the same plan transaction.
            PlanAction::SetStatus { id: task.clone(), status: PlanNodeStatus::InProgress, reason: None },
            PlanAction::UpdateNode { id: task.clone(), patch: NodePatch {
                assignment: Some(Some(assignment.clone())), ..Default::default()
            }},
        ];
        plans.apply_snapshot_checked(id, actions, &actor, revision, &|view, state| {
            if state.archived || state.approval != PlanApproval::Confirmed
                || snapshot_digest(view)? != snapshot_digest(&plan)?
            { return Err(PlanError::StoreContended); }
            Ok(())
        }, &|| Ok(())).map_err(|_| "Cannot prepare read assignment")?;
    }
    let bound = plans.current().map_err(|_| "Plan changed after assignment")?;
    let state = plans.plan_meta(id).map_err(|_| "Missing plan metadata")?;
    let [next] = bound.nodes.as_slice() else { return Err("Task set changed".into()) };
    if bound.id != *id || bound.revision.value() != target_revision || bound.tenant != plan.tenant
        || bound.goal_id.as_deref() != Some(new_goal) || next.id != *task || next.objective != node.objective
        || next.status != PlanNodeStatus::InProgress || next.assignment.as_ref() != Some(&assignment)
        || state.archived || state.approval != PlanApproval::Confirmed || !next.evidence.is_empty()
        || criterion(next) != Some((path, expected)) || next.acceptance_criteria != node.acceptance_criteria
    { return Err("Assignment changed or plan requires renewed confirmation".into()); }
    let mut goal = Goal::draft(GoalId::new(new_goal), node.objective.clone(), bound.tenant.clone());
    goal.status = GoalStatus::Active;
    goal.acceptance_criteria = node.acceptance_criteria.clone();
    goal.plan_id = Some(id.clone());
    goal.plan_revision = Some(bound.revision);
    goals.apply_current_checked(GoalAction::Set { goal }, &actor,
        &|current, next| if current.is_none() && next == 1 { Ok(()) } else { Err(PlanError::StoreContended) },
        &|| Ok(())).map_err(|_| "Plan prepared, goal publication not confirmed. Inspect both stores")?;
    let current = plans.current().map_err(|_| "Cannot confirm current assignment")?;
    let selected = goals.current().map_err(|_| "Cannot confirm current goal")?;
    if snapshot_digest(&current).map_err(|_| "Plan unavailable")? != snapshot_digest(&bound).map_err(|_| "Plan unavailable")?
        || selected.id.as_str() != new_goal || selected.revision != 1 || selected.tenant != current.tenant
        || selected.plan_id.as_ref() != Some(id) || selected.plan_revision != Some(current.revision)
    { return Err("Owners changed. No read released".into()); }
    Ok((job, current.revision, node.objective.clone()))
}

/// All handles originate in one active assembly. No caller-supplied path,
/// tenant, worker name or synthetic approval is accepted.
pub struct Owners<'a> {
    pub jobs: &'a Arc<JobStore>,
    pub plans: &'a dyn PlanStore,
    pub goals: &'a dyn GoalStore,
    pub sandbox: &'a SandboxSpec,
    pub spawner: &'a harw_core::ManagedAgentSpawner,
}

impl Owners<'_> {
    fn current(&self, r: &AssignedChildReceipt) -> Option<Plan> {
        let pin = r.assignment();
        let plan = self.plans.current().ok()?;
        pinned(&plan, self.plans.plan_meta(&plan.id).ok()?, r)?;
        let goal = self.goals.current().ok()?;
        (self.sandbox.workspace() == &r.route().workspace
            && self.sandbox.permissions().contains(Permission::ReadWorkspace)
            && self.sandbox.write_scope().allows_path(std::path::Path::new(&pin.path))
            && goal.tenant == plan.tenant && goal.status == GoalStatus::Active
            && goal.id.as_str() == pin.goal && goal.revision == pin.goal_revision
            && goal.plan_id.as_ref() == Some(&plan.id) && goal.plan_revision == Some(plan.revision)
            && self.spawner.assigned_child_current(r)).then_some(plan)
    }

    /// Called only from the actual admitted fs.read dispatch. A reused ID,
    /// even for the same task and authenticated operator, cannot run twice.
    pub fn begin(&self, r: &AssignedChildReceipt, call: &ToolCallId) -> Option<Claimed> {
        let plan = self.current(r)?;
        let pin = r.assignment();
        let route = r.route();
        let id = pin.job.as_ref()?;
        if call.as_str().trim().is_empty() || call.as_str() == route.handoff.as_str() { return None; }
        let node = unique(&plan, id)?;
        let (_, digest) = criterion(node)?;
        // The job submitter is the authenticated local uid used by the CLI and
        // ledger. The independent approval channel actor remains local-tui.
        if route.human.kind() != harw_types::PrincipalKind::Human
            || route.human.approval_actor().as_ref() != Some(&route.actor)
            || route.human.surface() != harw_types::IngressSurface::Tui
            || route.human.tier() < harw_types::PermissionTier::Operator
        { return None; }
        let scope = JobScope::new(route.workspace.tenant().clone(), route.workspace.workspace().clone(),
            harw_types::ApprovalActor::Operator { id: route.human.id().to_owned() });
        if selected_job(&plan, node, &scope)?.as_str() != id.as_str() {
            return None;
        }
        let root = crate::PlanJobBridge::artifact_base(route.workspace.canonical_root(), &scope,
            &pin.plan, &pin.task, pin.revision).ok()?;
        let goal = self.goals.current().ok()?;
        if !publication::current_goal(&plan, &goal, pin.goal_revision)
            || !self.spawner.assigned_child_current(r) || !r.grant_current() { return None; }
        let mut input = json!({
            "schema": "harw.assigned-read.job.v1", "job": id,
            "plan": plan.id, "revision": pin.revision, "snapshot": snapshot_digest(&plan).ok()?,
            "goal": pin.goal, "goal_revision": pin.goal_revision, "task": node.id,
            "assignment": node.assignment, "path": pin.path, "digest": digest,
            "criterion": hash(&node.acceptance_criteria)?, "root": root,
            "goal_snapshot": hash(&goal)?, "decisions": r.decision_receipts()?,
            "roles": [&route.issuer.role, &route.supervisor.role, &route.worker],
            "grant": r.grant_id(), "authority_epoch": pin.authority_epoch,
            "organization": [&pin.family, &pin.clan, &pin.cell],
            "uia": route.root, "actor": hash(&route.human)?, "approval_actor": route.actor,
            "issuer": route.issuer.session, "supervisor": route.supervisor.session,
            "handoffs": [&route.issuer.handoff, &route.supervisor.handoff, &route.handoff],
            "snapshots": [&route.root_snapshot, &route.issuer.snapshot,
                &route.supervisor.snapshot, &route.worker_snapshot],
            "child": r.child(), "admitted": r.admitted_at(), "expires": r.lease_expires_at(),
            "call": call,
        });
        let authority = publication::authorization(&input, &scope, &route.human)?;
        input["authorization"] = json!(authority);
        let now = Timestamp::now();
        let retry = RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO).ok()?;
        let mut job = Job::new(id.clone(), JobKind::Custom(JobKind::ASSIGNED_READ.into()), budget(), retry, now);
        job.state = JobState::Ready;
        let pending = StoredJob {
            job, scope, input, submitted_at: now, not_before: now, lease: None,
            lease_epoch: 0, completion: None, cancellation: None, revision: 0, trace: None,
        };
        self.jobs.admit(&pending).ok()?;
        let claim = self.jobs.claim_assigned_read_exact(&pending, &ClaimRequest {
            worker_id: r.child().as_str().to_owned(), lease_ttl: TTL, now: Timestamp::now(),
        }).ok()?;
        let attempt = Claimed { jobs: Arc::clone(self.jobs), r: r.clone(), pending, claim,
            call: call.clone(), started: Instant::now(), committed: false };
        attempt.charge(1)?;
        attempt.locked(self, 1, |_| Some(()))?;
        Some(attempt)
    }
}

/// Single-use, non-serializable. The lease nonce never leaves the owner.
pub struct Claimed {
    jobs: Arc<JobStore>,
    r: AssignedChildReceipt,
    pending: StoredJob,
    claim: JobClaim,
    call: ToolCallId,
    started: Instant,
    committed: bool,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if self.committed { return; }
        let _ = self.jobs.complete_assigned_read_checked(&self.claim.job.id, &CompleteRequest {
            token: self.claim.token.clone(), completed_at: Timestamp::now(),
            outcome: JobOutcome::Blocked { reason: "assigned read not verified".into() },
        }, |deadline| Timestamp::now() < deadline);
    }
}

impl Claimed {
    fn charge(&self, calls: u32) -> Option<()> {
        let mut usage = self.claim.job.usage.clone();
        let budget = budget();
        for _ in 0..calls { budget.charge_tool_call(&mut usage).ok()?; }
        budget.charge_wall(&mut usage, SignedDuration::try_from(self.started.elapsed()).ok()?).ok()?;
        (self.jobs.record_usage(&self.claim.job.id, &self.claim.token, &usage).ok()? == usage).then_some(())
    }

    fn locked<T>(&self, owners: &Owners<'_>, calls: u32, check: impl FnOnce(&Plan) -> Option<T>) -> Option<T> {
        if !Arc::ptr_eq(&self.jobs, owners.jobs) { return None; }
        let token = &self.claim.token;
        self.jobs.with_admitted_endpoint_attempt(&self.pending.job.id, 1, 1,
            token.endpoint_commitment(), |record| {
                let lease = record.lease.as_ref()?;
                if record.scope != self.pending.scope || record.input != self.pending.input
                    || record.job.kind != self.pending.job.kind || record.job.budget != budget()
                    || record.job.retry != self.pending.job.retry || record.job.usage.tool_calls != calls
                    || record.job.usage.tokens != 0 || record.job.budget.check(&record.job.usage).is_err()
                    || lease.token() != *token || lease.holder != self.r.child().as_str()
                    || lease.acquired_at > lease.heartbeat_at || lease.heartbeat_at > Timestamp::now()
                { return None; }
                let plan = owners.current(&self.r)?;
                if record.input["snapshot"] != json!(snapshot_digest(&plan).ok()?) { return None; }
                let observed = check(&plan)?;
                (!lease.is_expired(Timestamp::now()) && self.r.grant_current()).then_some(observed)
            }).ok()??
    }

    /// Compare the actual tool digest to the pinned criterion and a second,
    /// descriptor-relative read under the exact job lease. Publish the job
    /// first. A failed plan CAS leaves no synthetic plan success.
    pub fn finish(
        mut self, owners: &Owners<'_>, r: &AssignedChildReceipt,
        digest: ContentDigest, observed: &std::fs::Metadata,
    ) -> Option<()> {
        if &self.r != r || self.pending.input["digest"] != json!(digest) { return None; }
        self.charge(2)?;
        let bytes = self.locked(owners, 2, |plan| {
            let pin = r.assignment();
            let (path, expected) = criterion(unique(plan, &self.pending.job.id)?)?;
            let scope = Scope::new(owners.sandbox.workspace().canonical_root()).ok()?;
            let root = opened_artifact_base(&scope, &self.pending.scope, &pin.plan, &pin.task, pin.revision).ok()?;
            if self.pending.input["root"] != json!(root) || digest != expected { return None; }
            let (_, bytes) = read_pinned_artifact(&scope, path, expected, Some(observed)).ok()?;
            Some(bytes)
        })?;
        self.charge(2)?;
        let plan = owners.current(r)?;
        if self.pending.input["snapshot"] != json!(snapshot_digest(&plan).ok()?) { return None; }
        let result = json!({
            "schema": "harw.assigned-read.result.v1", "binding": binding(&self.pending)?,
            "child": r.child(), "call": self.call, "attempt": 1, "lease_epoch": 1,
            "lease": self.claim.token.endpoint_commitment(), "digest": digest, "bytes": bytes,
        });
        let job = &self.pending.job.id;
        self.jobs.complete_assigned_read_checked(job, &CompleteRequest {
            token: self.claim.token.clone(), completed_at: Timestamp::now(),
            outcome: JobOutcome::Succeeded { result },
        }, |deadline| Timestamp::now() < deadline && r.grant_current()).ok()?;
        self.committed = true;
        let terminal = self.jobs.verified_assigned_read(job).ok()?;
        if terminal.input != self.pending.input || terminal.scope != self.pending.scope
            || terminal_result(&terminal)?.lease != self.claim.token.endpoint_commitment()
        { return None; }
        // Retry only the acknowledgement of this immutable completion. An
        // earlier rename may have succeeded despite a reported sync error.
        acknowledge(owners, &terminal, r).or_else(|| acknowledge(owners, &terminal, r))
    }
}

fn binding(record: &StoredJob) -> Option<ContentDigest> {
    record.assigned_read_binding()
}

/// Historical, counter-checked read only. This is not a write receipt.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    schema: String,
    binding: ContentDigest,
    pub child: SessionId,
    pub call: ToolCallId,
    attempt: u32,
    pub lease_epoch: u64,
    lease: ContentDigest,
    pub digest: ContentDigest,
    pub bytes: usize,
    publication: serde_json::Value,
}

fn terminal_result(record: &StoredJob) -> Option<Observation> {
    if !record.verified_assigned_read_at(Timestamp::now()) { return None; }
    let c = record.completion.as_ref()?;
    let JobOutcome::Succeeded { result } = &c.outcome else { return None };
    let proof: Observation = serde_json::from_value(result.clone()).ok()?;
    (record.job.kind == JobKind::Custom(JobKind::ASSIGNED_READ.into())
        && record.job.state == JobState::Completed && record.job.updated_at == c.completed_at
        && record.submitted_at <= c.completed_at && c.completed_at <= Timestamp::now()
        && record.lease.is_none() && record.cancellation.is_none() && record.lease_epoch == 1
        && record.job.attempts == 0 && record.job.retry.max_attempts == 1 && record.job.budget == budget()
        && record.job.usage.tokens == 0 && record.job.usage.tool_calls == 2
        && record.job.budget.check(&record.job.usage).is_ok()
        && record.input["schema"] == "harw.assigned-read.job.v1"
        && record.input["job"] == json!(record.job.id)
        && proof.schema == "harw.assigned-read.result.v1" && proof.binding == binding(record)?
        && proof.attempt == 1 && proof.lease_epoch == 1 && proof.bytes > 0
        && proof.bytes <= crate::source_collection::MAX_FILE_BYTES
        && record.input["child"] == json!(proof.child) && record.input["call"] == json!(proof.call)
        && record.input["digest"] == json!(proof.digest)
        && serde_json::to_value(&proof).ok()? == *result).then_some(proof)
}

fn same_node(plan: &Plan, record: &StoredJob) -> Option<TaskId> {
    let node = unique(plan, &record.job.id)?;
    let (path, digest) = criterion(node)?;
    let input = &record.input;
    (plan.tenant.as_ref() == Some(record.scope.tenant()) && plan.goal_id.is_some()
        && input["goal"] == json!(plan.goal_id) && input["plan"] == json!(plan.id)
        && input["task"] == json!(node.id) && input["assignment"] == json!(node.assignment)
        && input["criterion"] == json!(hash(&node.acceptance_criteria)?)
        && input["path"] == path && input["digest"] == json!(digest)).then(|| node.id.clone())
}

/// Display only a committed job joined to the exact evidence recorded by the plan owner.
pub fn observation(plan: &Plan, record: &StoredJob) -> Option<Observation> {
    let proof = terminal_result(record)?;
    let node = unique(plan, &record.job.id)?;
    let [evidence] = node.evidence.as_slice() else { return None };
    (same_node(plan, record)? == node.id && node.status == PlanNodeStatus::Completed
        && record.input["revision"].as_u64()?.checked_add(2)? <= plan.revision.value()
        && evidence.kind == EvidenceKind::Job && evidence.actor == ACTOR
        && evidence.locator == record.job.id.as_str() && evidence.digest == Some(hash(record)?)
        && evidence.attached_at >= crate::offset_from_timestamp(record.completion.as_ref()?.completed_at)
        && evidence.attached_at <= node.updated_at).then_some(proof)
}

fn acknowledge(owners: &Owners<'_>, record: &StoredJob, r: &AssignedChildReceipt) -> Option<()> {
    let pin = r.assignment();
    if &terminal_result(record)?.child != r.child()
        || record.input["grant"] != r.grant_id()
        || record.input["decisions"] != json!(r.decision_receipts()?)
        || pin.job.as_ref() != Some(&record.job.id)
    { return None; }
    publication::publish(owners.plans, owners.goals, owners.jobs, record,
        &r.route().human, r.route().workspace.canonical_root(), Some(r)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::{TestResult, ctx}, testing::{coding_node, plan_with}};
    use harw_plan::{Assignment, ContractRef, Criterion, PathOrSymbol, PlanNodeKind, VerificationStep};

    fn task() -> PlanNode {
        let mut node = coding_node("verify", PlanNodeStatus::InProgress);
        node.kind = PlanNodeKind::Verification;
        node.read_scope = vec![PathOrSymbol::Path("proof.txt".into())];
        node.write_scope.clear();
        node.input_contracts = vec![ContractRef::new(format!(
            "harw.artifact.bytes.v1:{}", ContentDigest::of(b"proof")))];
        node.acceptance_criteria = vec![Criterion {
            description: "Exact bytes".into(),
            verification: vec![VerificationStep::Artifact { path: "proof.txt".into() }],
        }];
        node.assignment = Some(Assignment {
            worker: "reader".into(), attempt: 2, job: Some("assigned-read-proof".into()),
        });
        node
    }

    #[test]
    fn assigned_read_requires_confirmed_plan_and_never_replaces_a_goal() -> TestResult {
        use crate::testing::{admission_template, plan_id};
        let scope = admission_template()?.scope;
        let plans = harw_plan::InMemoryPlanStore::new();
        let dir = tempfile::tempdir().map_err(ctx("goals"))?;
        let goals = harw_plan::FileGoalStore::new(dir.path()).map_err(ctx("goal store"))?;
        let id = plan_id("assigned-proof")?;
        let task = TaskId::new("assigned-read-proof");
        let revision = crate::PlanJobBridge::propose_artifact(
            &plans, &scope, &id, &task, "proof.txt", ContentDigest::of(b"proof"),
        ).map_err(ctx("proposal"))?;
        let assign = || assign_new_goal(&plans, &goals, &scope, &id, &task, revision, "proof");
        assert!(assign().is_err());
        assert!(matches!(goals.current(), Err(harw_plan::PlanError::GoalNotFound)));
        plans.set_approval(&id, PlanApproval::Confirmed, "human:operator-1").map_err(ctx("confirm"))?;
        let (job, bound, _) = assign().map_err(ctx("assign"))?;
        let plan = plans.current().map_err(ctx("bound"))?;
        let node = unique(&plan, &job).ok_or(crate::test_support::TestError::Missing("assigned node"))?;
        assert_eq!(node.assignment.as_ref().map(|a| a.worker.as_str()), Some("assigned-reader"));
        assert_eq!(planned_id(&scope, &id, node, revision, "proof"), Some(job.clone()));
        assert_eq!(selected_job(&plan, node, &scope), Some(job.clone()));
        let other = JobScope::new(scope.tenant().clone(), scope.workspace().clone(),
            harw_types::ApprovalActor::Operator { id: "another-uid".into() });
        assert!(selected_job(&plan, node, &other).is_none());
        assert_ne!(planned_id(&scope, &id, node, revision, "foreign"), Some(job));
        assert_eq!(goals.current().map_err(ctx("selected"))?.plan_revision, Some(bound));
        assert!(assign().is_err());
        assert_eq!(goals.revision(), 1);
        Ok(())
    }

    #[test]
    fn assignment_is_explicit_unique_and_cannot_widen_the_file() -> TestResult {
        let mut node = task();
        let id = WorkId::from_str("assigned-read-proof");
        assert_eq!(assigned_job(&node).as_ref(), Some(&id));
        assert_eq!(criterion(&node), Some(("proof.txt", ContentDigest::of(b"proof"))));
        let mut plan = plan_with(vec![node.clone()])?;
        assert!(unique(&plan, &id).is_some());
        node.id = TaskId::new("other");
        plan.nodes.push(node.clone());
        assert!(unique(&plan, &id).is_none());
        for job in [None, Some("reader"), Some("assigned-read-"), Some("assigned-read-../file")] {
            node.assignment = Some(Assignment {
                worker: "reader".into(), attempt: 2, job: job.map(str::to_owned),
            });
            assert!(assigned_job(&node).is_none());
        }
        for path in ["**", ".env", "other.txt", "a/../proof.txt"] {
            node.read_scope = vec![PathOrSymbol::Path(path.into())];
            assert!(criterion(&node).is_none());
        }
        Ok(())
    }

    #[test]
    fn terminal_read_requires_exact_ledger_and_plan_acknowledgement() -> TestResult {
        use crate::testing::{admission_template, temp_job_store};
        let (jobs, _dir) = temp_job_store()?;
        let mut node = task();
        let mut plan = plan_with(vec![node.clone()])?;
        let t = admission_template()?;
        plan.tenant = Some(t.scope.tenant().clone());
        plan.goal_id = Some("goal".into());
        let id = WorkId::from_str("assigned-read-proof");
        let digest = ContentDigest::of(b"proof");
        let now = Timestamp::now();
        let mut job = Job::new(id.clone(), JobKind::Custom(JobKind::ASSIGNED_READ.into()),
            budget(), t.retry, now);
        job.state = JobState::Ready;
        let pending = StoredJob {
            job, scope: t.scope, submitted_at: now, not_before: now,
            lease: None, lease_epoch: 0, cancellation: None, completion: None, trace: None, revision: 0,
            input: json!({
                "schema": "harw.assigned-read.job.v1", "job": id, "child": "actual-child",
                "plan": plan.id, "revision": 1, "goal": plan.goal_id, "task": node.id,
                "assignment": node.assignment, "path": "proof.txt", "digest": digest,
                "criterion": hash(&node.acceptance_criteria), "call": "read-call",
                "snapshot": hash(&plan), "actor": hash("operator"),
                "decisions": [hash("appoint"), hash("release")], "authorization": hash("synthetic"),
            }),
        };
        jobs.admit(&pending).map_err(ctx("admit"))?;
        assert!(jobs.claim_assigned_read_exact(&pending, &ClaimRequest {
            worker_id: "job-root".into(), lease_ttl: TTL, now: Timestamp::now(),
        }).is_err());
        let claim = jobs.claim_assigned_read_exact(&pending, &ClaimRequest {
            worker_id: "actual-child".into(), lease_ttl: TTL, now: Timestamp::now(),
        }).map_err(ctx("claim"))?;
        let mut usage = claim.job.usage.clone();
        usage.tool_calls = 2;
        jobs.record_usage(&id, &claim.token, &usage).map_err(ctx("usage"))?;
        let completed_at = Timestamp::now();
        let result = json!({
            "schema": "harw.assigned-read.result.v1", "binding": binding(&pending),
            "child": "actual-child", "call": "read-call", "attempt": 1, "lease_epoch": 1,
            "lease": claim.token.endpoint_commitment(), "digest": digest, "bytes": 5,
        });
        for key in ["schema", "binding", "child", "call", "attempt", "lease_epoch", "lease", "digest", "bytes"] {
            let mut altered = result.clone();
            altered[key] = json!(null);
            assert!(jobs.complete_assigned_read_checked(&id, &CompleteRequest {
                token: claim.token.clone(), completed_at, outcome: JobOutcome::Succeeded { result: altered },
            }, |_| true).is_err());
        }
        assert!(jobs.complete_assigned_read_checked(&id, &CompleteRequest {
            token: claim.token.clone(), completed_at, outcome: JobOutcome::Succeeded { result: result.clone() },
        }, |_| false).is_err());
        jobs.complete_assigned_read_checked(&id, &CompleteRequest {
            token: claim.token, completed_at, outcome: JobOutcome::Succeeded { result },
        }, |deadline| Timestamp::now() < deadline).map_err(ctx("complete"))?;
        let mut record = jobs.get(&id).map_err(ctx("terminal"))?;
        assert!(observation(&plan, &record).is_none());
        assert!(jobs.admit(&pending).is_err());
        node.status = PlanNodeStatus::Completed;
        node.updated_at = crate::offset_from_timestamp(completed_at);
        node.evidence.push(EvidenceRef {
            kind: EvidenceKind::Job, locator: id.as_str().into(), actor: ACTOR.into(),
            digest: hash(&record), attached_at: node.updated_at,
        });
        plan.revision = harw_plan::RevisionId::new(3);
        plan.nodes = vec![node.clone()];
        assert!(observation(&plan, &record).is_some());
        node.evidence.clear();
        plan.nodes = vec![node];
        assert!(observation(&plan, &record).is_none());
        record.input["child"] = json!("foreign-child");
        assert!(terminal_result(&record).is_none());
        record.input["child"] = json!("actual-child");
        record.input["assignment"]["attempt"] = json!(7);
        assert!(terminal_result(&record).is_none());
        Ok(())
    }

    #[test]
    fn readback_requires_the_same_open_file_even_when_bytes_match() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("workspace"))?;
        let root = dir.path().canonicalize().map_err(ctx("canonical root"))?;
        let path = root.join("proof.txt");
        std::fs::write(&path, b"proof").map_err(ctx("write"))?;
        let scope = Scope::new(&root).map_err(ctx("open root"))?;
        let digest = ContentDigest::of(b"proof");
        let file = std::fs::File::open(&path).map_err(ctx("tool file"))?;
        let observed = file.metadata().map_err(ctx("tool metadata"))?;
        let read = |expected| read_pinned_artifact(&scope, "proof.txt", expected, Some(&observed));
        assert_eq!(read(digest), Ok((digest, 5)));
        assert!(read(ContentDigest::of(b"other")).is_err());
        let next = root.join("other.txt");
        std::fs::write(&next, b"proof").map_err(ctx("second file"))?;
        std::fs::rename(next, &path).map_err(ctx("swap"))?;
        assert!(read(digest).is_err());
        Ok(())
    }
}
