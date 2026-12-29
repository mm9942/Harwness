//! Replay only the acknowledgement of a past, already verified read. This
//! module never creates a child, spends a grant, opens an artifact or claims a job.
use super::*;
use harw_agent_dsl::executable::ReferencedSnapshotId;
use harw_plan::{Goal, PlanId, RevisionId};
use harw_types::{ApprovalActor, IngressSurface, PermissionTier, Principal, PrincipalKind};
use serde_json::Value;
use std::path::Path;

pub struct Recovery<'a> {
    pub scope: &'a JobScope,
    pub operator: &'a Principal,
    /// Expected historical TUI identity. Does not authorize a new tool call.
    pub historical_operator: &'a Principal,
    pub root: &'a Path,
    pub plan: &'a PlanId,
    pub task: &'a TaskId,
    pub source: RevisionId,
    pub job: &'a WorkId,
}

impl Recovery<'_> {
    /// Returns only the confirmed revision after both owners have been re-read.
    pub fn acknowledge(&self, plans: &dyn PlanStore, goals: &dyn GoalStore, jobs: &JobStore)
        -> Option<RevisionId>
    {
        if self.operator.surface() != IngressSurface::Cli
            || self.operator.kind() != PrincipalKind::Human
            || self.operator.tier() != PermissionTier::Operator
            || self.operator.id() != self.historical_operator.id()
            || self.scope.tenant().as_str() != "tui" || self.scope.workspace().as_str() != "project"
            || self.source.value() == 0 || !self.task.as_str().starts_with("assigned-read-")
            || !self.job.as_str().starts_with("assigned-read-")
        { return None; }
        let record = jobs.verified_assigned_read(self.job).ok()?;
        if record.job.id != *self.job || &record.scope != self.scope
            || record.input["plan"] != json!(self.plan) || record.input["task"] != json!(self.task)
            || record.input["revision"] != json!(self.source.value())
        { return None; }
        publish(plans, goals, jobs, &record, self.historical_operator, self.root, None)
    }
}

fn distinct(values: &[&str]) -> bool {
    values.iter().enumerate().all(|(i, v)| !v.is_empty() && v.trim() == *v
        && !v.chars().any(char::is_control) && !values[..i].contains(v))
}

/// The live controller supplies both decision receipts. Commit the entire
/// assignment and chain to the job input. This digest is not a signature:
/// the authoritative record is obtained from the dedicated completion owner.
pub(super) fn authorization(input: &Value, scope: &JobScope, human: &Principal) -> Option<ContentDigest> {
    let decisions: [ContentDigest; 2] = serde_json::from_value(input["decisions"].clone()).ok()?;
    let [a, b, c] = input["handoffs"].as_array()?.as_slice() else { return None };
    let grant = input["grant"].as_str()?;
    if decisions[0] == decisions[1] || human.kind() != PrincipalKind::Human
        || human.tier() != PermissionTier::Operator || human.surface() != IngressSurface::Tui
        || human.id().is_empty() || input["actor"] != json!(hash(human)?)
        || input["approval_actor"] != json!(human.approval_actor()?)
        || !matches!(scope.submitter(), ApprovalActor::Operator { id } if id == human.id())
        || input["authority_epoch"].as_u64()? == 0 || input["goal_revision"].as_u64()? == 0
        || input["roles"] != json!(["root-orchestrator", "assigned-read-supervisor", "assigned-reader"])
        || input["organization"] != json!(["harwness.family.assigned-read@1", "assigned-read", "assigned-read-wave"])
        || !distinct(&[input["uia"].as_str()?, input["issuer"].as_str()?,
            input["supervisor"].as_str()?, input["child"].as_str()?])
        || !distinct(&[a.as_str()?, b.as_str()?, c.as_str()?, input["call"].as_str()?])
        || grant.len() != 36 || grant == "00000000-0000-0000-0000-000000000000"
        || !grant.bytes().enumerate().all(|(i, byte)| if matches!(i, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else { byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase() })
    { return None; }
    // Historical references only. Never load a worker or revive an IR from these.
    let snapshots = input["snapshots"].as_array()?;
    if snapshots.len() != 4 { return None; }
    for value in snapshots {
        let reference = ReferencedSnapshotId::parse(value["domain"].as_str()?, value["digest"].as_str()?).ok()?;
        if !reference.is_current_domain() || json!(reference) != *value { return None; }
    }
    hash(("assigned_read.appoint_once", "assigned_read.release_once", scope, input))
}

pub(super) fn current_goal(plan: &Plan, goal: &Goal, revision: u64) -> bool {
    let [node] = plan.nodes.as_slice() else { return false };
    Some(goal.id.as_str()) == plan.goal_id.as_deref() && !goal.id.as_str().is_empty()
        && goal.revision == revision && goal.tenant == plan.tenant && goal.status == GoalStatus::Active
        && goal.plan_id.as_ref() == Some(&plan.id) && goal.plan_revision == Some(plan.revision)
        && goal.statement == node.objective && goal.acceptance_criteria == node.acceptance_criteria
        && goal.open_questions.is_empty() && goal.constraints.is_empty()
}

fn source_matches(plan: &Plan, meta: PlanMeta, record: &StoredJob) -> Option<()> {
    let node = unique(plan, &record.job.id)?;
    (!meta.archived && meta.approval == PlanApproval::Confirmed && plan.nodes.len() == 1
        && node.status == PlanNodeStatus::InProgress && node.evidence.is_empty()
        && selected_job(plan, node, &record.scope)? == record.job.id
        && same_node(plan, record)? == node.id && plan.revision.value() == record.input["revision"].as_u64()?
        && record.input["snapshot"] == json!(snapshot_digest(plan).ok()?)).then_some(())
}

fn actions(record: &StoredJob, id: TaskId) -> Option<Vec<PlanAction>> {
    Some(vec![
        PlanAction::AttachEvidence {
            id: id.clone(), evidence: EvidenceRef { kind: EvidenceKind::Job,
                locator: record.job.id.as_str().into(), actor: ACTOR.into(),
                digest: Some(hash(record)?),
                attached_at: crate::offset_from_timestamp(record.completion.as_ref()?.completed_at) },
        },
        PlanAction::SetStatus { id, status: PlanNodeStatus::Completed,
            reason: Some("registered child read independently matched the pinned artifact".into()) },
    ])
}

/// For an idempotent retry, reconstruct the one immutable source snapshot
/// from the original assignment event. Compare both exact transition events
/// and the materialized evidence, including the owner-stamped time.
fn verified_plan(plans: &dyn PlanStore, goals: &dyn GoalStore, record: &StoredJob,
    operator: &str, source: RevisionId, expected: &[PlanAction]) -> Option<RevisionId>
{
    let mut plan = plans.current().ok()?;
    observation(&plan, record)?;
    let target = plan.revision;
    let observed_digest = snapshot_digest(&plan).ok()?;
    let history = plans.history(Some(source)).ok()?;
    let [assigned, attach, complete] = history.as_slice() else { return None };
    let [first, second] = expected else { return None };
    let [node] = plan.nodes.as_mut_slice() else { return None };
    let [receipt] = node.evidence.as_slice() else { return None };
    if assigned.revision != source || assigned.actor != format!("cli:{operator}")
        || !matches!(&assigned.action, PlanAction::UpdateNode { id, patch }
            if id == &node.id && patch.assignment.as_ref() == Some(&node.assignment))
        || attach.revision.value() != source.value().checked_add(1)?
        || complete.revision.value() != source.value().checked_add(2)? || complete.revision != target
        || (attach.actor != ACTOR && attach.actor != format!("cli:{operator}:acknowledge-read"))
        || complete.actor != attach.actor || json!(attach.action) != json!(first)
        || json!(complete.action) != json!(second)
        || attach.applied_at != receipt.attached_at || complete.applied_at != node.updated_at
        || plan.updated_at != complete.applied_at
    { return None; }
    node.status = PlanNodeStatus::InProgress;
    node.evidence.clear();
    node.updated_at = assigned.applied_at;
    plan.updated_at = assigned.applied_at;
    plan.revision = source;
    source_matches(&plan, plans.plan_meta(&plan.id).ok()?, record)?;
    let goal = goals.current().ok()?;
    if !current_goal(&plan, &goal, record.input["goal_revision"].as_u64()?)
        || record.input["goal_snapshot"] != json!(hash(&goal)?)
    { return None; }
    // A concurrent plan switch or decision change during history inspection
    // must not return success for the wrong active plan. Empty CAS emits no event.
    plans.apply_snapshot_checked(&plan.id, Vec::new(), ACTOR, target, &|view, meta| {
        if meta.archived || meta.approval != PlanApproval::Confirmed
            || snapshot_digest(view)? != observed_digest
        { return Err(harw_plan::PlanError::StoreContended); }
        Ok(())
    }, &|| Ok(())).ok()?;
    Some(target)
}

pub(super) fn publish(plans: &dyn PlanStore, goals: &dyn GoalStore, jobs: &JobStore,
    record: &StoredJob, human: &Principal, root: &Path, live: Option<&AssignedChildReceipt>)
    -> Option<RevisionId>
{
    terminal_result(record)?;
    let mut input = record.input.clone();
    let proof = input.as_object_mut()?.remove("authorization")?;
    let source = RevisionId::new(input["revision"].as_u64()?);
    let admitted: Timestamp = serde_json::from_value(input["admitted"].clone()).ok()?;
    let expires: Timestamp = serde_json::from_value(input["expires"].clone()).ok()?;
    let base = crate::PlanJobBridge::artifact_base(root, &record.scope,
        input["plan"].as_str()?, input["task"].as_str()?, source.value()).ok()?;
    if input["root"] != json!(base) || proof != json!(authorization(&input, &record.scope, human)?)
        || admitted > record.submitted_at || record.completion.as_ref()?.completed_at >= expires
        || jobs.verified_assigned_read(&record.job.id).ok()? != *record
    { return None; }
    let current = plans.current().ok()?;
    let task = same_node(&current, record)?;
    let expected = actions(record, task)?;
    if current.revision == source {
        source_matches(&current, plans.plan_meta(&current.id).ok()?, record)?;
        let history = plans.history(Some(source)).ok()?;
        let [assigned] = history.as_slice() else { return None };
        let [node] = current.nodes.as_slice() else { return None };
        if assigned.revision != source || assigned.actor != format!("cli:{}", human.id())
            || assigned.applied_at != current.updated_at || node.updated_at != current.updated_at
            || !matches!(&assigned.action, PlanAction::UpdateNode { id, patch }
                if id == &node.id && patch.assignment.as_ref() == Some(&node.assignment))
        { return None; }
        let goal = goals.current().ok()?;
        if !current_goal(&current, &goal, input["goal_revision"].as_u64()?)
            || input["goal_snapshot"] != json!(hash(&goal)?)
        { return None; }
        let actor = match live {
            Some(_) => ACTOR.to_owned(),
            None => format!("cli:{}:acknowledge-read", human.id()),
        };
        // Goal and job have separate durable owners. Do not re-enter either
        // inside the plan CAS. A concurrent change can force abstention.
        let refuse = || harw_plan::PlanError::StoreContended;
        let _commit = plans.apply_snapshot_checked(&current.id, expected.clone(), &actor, source,
            &|plan, meta| {
                source_matches(plan, meta, record).ok_or_else(refuse)?;
                if let Some(r) = live { pinned(plan, meta, r).ok_or_else(refuse)?; }
                Ok(())
            },
            &|| if live.is_none_or(|r| r.grant_current()) { Ok(()) } else { Err(refuse()) });
    }
    // Even an ambiguous sync result needs the same durable readback. A later
    // restart may acknowledge precisely this transition without repeating it.
    let confirmed = verified_plan(plans, goals, record, human.id(), source, &expected)?;
    (jobs.verified_assigned_read(&record.job.id).ok()? == *record).then_some(confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::{TestError, TestResult, ctx}, testing::{admission_template, plan_id}};
    use harw_plan::{FileGoalStore, FilePlanStore, PlanToolConfig};
    use harw_types::{TenantId, WorkspaceId};

    #[test]
    fn reopened_owners_publish_only_the_original_completed_read_once() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("workspace"))?;
        let root = dir.path().canonicalize().map_err(ctx("root"))?;
        let plans_dir = root.join("plans");
        let goals_dir = root.join("goals");
        let ledger = root.join("jobs");
        let plans = FilePlanStore::new(&plans_dir).map_err(ctx("plans"))?;
        let goals = FileGoalStore::new(&goals_dir).map_err(ctx("goals"))?;
        let jobs = JobStore::new(&ledger);
        let principal = |surface| Principal::trusted_ingress(PrincipalKind::Human, "uid:7",
            surface, PermissionTier::Operator);
        let tui = principal(IngressSurface::Tui);
        let cli = principal(IngressSurface::Cli);
        let scope = JobScope::new(TenantId::from_str("tui"), WorkspaceId::from_str("project"),
            ApprovalActor::Operator { id: tui.id().into() });
        let id = plan_id("assigned-proof")?;
        let task = TaskId::new("assigned-read-proof");
        let digest = ContentDigest::of(b"proof");
        let revision = crate::PlanJobBridge::propose_artifact(
            &plans, &scope, &id, &task, "proof.txt", digest,
        ).map_err(ctx("proposal"))?;
        plans.set_approval(&id, PlanApproval::Confirmed, "human:uid:7").map_err(ctx("confirm"))?;
        let (work, source, _) = assign_new_goal(&plans, &goals, &scope, &id, &task, revision, "proof")
            .map_err(ctx("assign"))?;
        let plan = plans.current().map_err(ctx("bound"))?;
        let goal = goals.current().map_err(ctx("selected"))?;
        let node = unique(&plan, &work).ok_or(TestError::Missing("assigned node"))?;
        let base = crate::PlanJobBridge::artifact_base(&root, &scope, id.as_str(),
            task.as_str(), source.value()).map_err(ctx("base"))?;
        // Simulate only the already finished read. No file exists for a new read.
        let now = Timestamp::now();
        let expires = now.checked_add(TTL).map_err(ctx("expires"))?;
        let snapshots = ["a","b","c","d"].map(|v| json!({
            "domain": "harwness.executable-ir.snapshot/v6", "digest": v.repeat(64)
        }));
        let mut input = json!({
            "schema": "harw.assigned-read.job.v1", "job": work, "child": "actual-child",
            "plan": id, "revision": source.value(), "goal": plan.goal_id, "task": task,
            "assignment": node.assignment, "path": "proof.txt", "digest": digest,
            "criterion": hash(&node.acceptance_criteria), "call": "read-call",
            "snapshot": snapshot_digest(&plan).map_err(ctx("snapshot"))?, "actor": hash(&tui),
            "approval_actor": tui.approval_actor(), "goal_snapshot": hash(&goal),
            "goal_revision": goal.revision, "authority_epoch": 1, "root": base,
            "grant": "b9c9b175-c42d-4004-b9ce-0dfd91927006",
            "roles": ["root-orchestrator", "assigned-read-supervisor", "assigned-reader"],
            "organization": ["harwness.family.assigned-read@1", "assigned-read", "assigned-read-wave"],
            "uia": "uia", "issuer": "issuer", "supervisor": "supervisor",
            "handoffs": ["hand1", "hand2", "hand3"], "snapshots": snapshots,
            "decisions": [hash("appoint"), hash("execute")], "admitted": now, "expires": expires,
        });
        let auth = authorization(&input, &scope, &tui).ok_or(TestError::Missing("authority"))?;
        for (key, wrong) in [
            ("actor", hash("other").map_or(Value::Null, |v| json!(v))),
            ("decisions", json!([hash("appoint"), hash("appoint")])),
            ("handoffs", json!(["a","a","b"])), ("child", json!("supervisor")),
            ("authority_epoch", json!(0)), ("approval_actor", json!(cli.approval_actor())),
        ] {
            let mut changed = input.clone();
            changed[key] = wrong;
            assert!(authorization(&changed, &scope, &tui).is_none());
        }
        input["authorization"] = json!(auth);
        let mut job = Job::new(work.clone(), JobKind::Custom(JobKind::ASSIGNED_READ.into()),
            budget(), admission_template()?.retry, now);
        job.state = JobState::Ready;
        let pending = StoredJob {
            job, scope: scope.clone(), input, submitted_at: now, not_before: now,
            lease: None, lease_epoch: 0, cancellation: None, completion: None, trace: None, revision: 0,
        };
        let operator = Recovery { scope: &scope, operator: &cli, historical_operator: &tui,
            root: &root, plan: &id, task: &task, source, job: &work };
        jobs.admit(&pending).map_err(ctx("admit"))?;
        let claim = jobs.claim_assigned_read_exact(&pending, &ClaimRequest {
            worker_id: "actual-child".into(), lease_ttl: TTL, now: Timestamp::now(),
        }).map_err(ctx("claim"))?;
        assert!(operator.acknowledge(&plans, &goals, &jobs).is_none());
        let mut usage = claim.job.usage.clone();
        usage.tool_calls = 2;
        jobs.record_usage(&work, &claim.token, &usage).map_err(ctx("usage"))?;
        let result = json!({
            "schema": "harw.assigned-read.result.v1", "binding": binding(&pending),
            "child": "actual-child", "call": "read-call", "attempt": 1, "lease_epoch": 1,
            "lease": claim.token.endpoint_commitment(), "digest": digest, "bytes": 5,
        });
        jobs.complete_assigned_read_checked(&work, &CompleteRequest {
            token: claim.token, completed_at: Timestamp::now(), outcome: JobOutcome::Succeeded { result },
        }, |deadline| Timestamp::now() < deadline).map_err(ctx("complete"))?;
        drop((jobs, plans, goals));
        for pass in 0..2 {
            let plans = FilePlanStore::open_existing(&plans_dir, PlanToolConfig::enabled_defaults())
                .map_err(ctx("reopen plan"))?;
            let goals = FileGoalStore::open_existing(&goals_dir).map_err(ctx("reopen goal"))?.with_live_reads();
            let jobs = JobStore::new(&ledger);
            let record = jobs.verified_assigned_read(&work).map_err(ctx("readback"))?;
            let mut altered = record.clone();
            if let Some(harw_job_core::JobCompletion { outcome: JobOutcome::Succeeded { result }, .. })
                = &mut altered.completion
            {
                result["publication"]["owner"]["holder"] = json!("foreign-child");
            }
            assert!(terminal_result(&altered).is_none());
            let previous = plans.current().map_err(ctx("prior"))?;
            assert_eq!(observation(&previous, &record).is_some(), pass == 1);
            let other = Principal::trusted_ingress(PrincipalKind::Human, "uid:8",
                IngressSurface::Cli, PermissionTier::Operator);
            for wrong in [
                Recovery { source: revision, ..operator },
                Recovery { operator: &other, ..operator },
                Recovery { root: &plans_dir, ..operator },
                Recovery { operator: &tui, ..operator },
            ] {
                assert!(wrong.acknowledge(&plans, &goals, &jobs).is_none());
            }
            assert_eq!(plans.current().map_err(ctx("unchanged"))?.revision, previous.revision);
            plans.set_approval(&id, PlanApproval::Proposed, "human:uid:7").map_err(ctx("revoke"))?;
            assert!(operator.acknowledge(&plans, &goals, &jobs).is_none());
            plans.set_approval(&id, PlanApproval::Confirmed, "human:uid:7").map_err(ctx("confirm again"))?;
            let verified = operator.acknowledge(&plans, &goals, &jobs);
            assert_eq!(verified, Some(RevisionId::new(source.value() + 2)));
            assert_eq!(plans.history(Some(source)).map_err(ctx("events"))?.len(), 3);
            assert_eq!(jobs.get(&work).map_err(ctx("same job"))?, record);
            assert_eq!(goals.current().map_err(ctx("active"))?.status, GoalStatus::Active);
        }
        Ok(())
    }
}
