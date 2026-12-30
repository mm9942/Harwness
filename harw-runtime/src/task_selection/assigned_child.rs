//! One local assignment. An ordinary child admission is display-only.
//! An explicit job assignment also requires the live endpoint handshake.
use super::{Goal, GoalStatus, Plan, PlanApproval, PlanMeta, PlanNodeStatus, TenantId};
use crate::RuntimeAssembly;
use harw_plan_bridge::assigned_read::{self, Claimed, Owners};
use harw_types::{ContentDigest, ToolCallId};
use harw_core::child_controller::assigned_read::Assignment;
pub use harw_core::child_controller::assigned_receipt::AssignedChildReceipt;

fn matches_assignment(
    pin: &Assignment, worker: &str, tenant: &TenantId, plan: &Plan, meta: PlanMeta, goal: &Goal,
) -> bool {
    if meta.archived || meta.approval != PlanApproval::Confirmed
        || plan.tenant.as_ref() != Some(tenant) || goal.tenant.as_ref() != Some(tenant)
        || goal.status != GoalStatus::Active || goal.id.as_str() != pin.goal
        || goal.revision != pin.goal_revision || goal.plan_id.as_ref() != Some(&plan.id)
        || goal.plan_revision != Some(plan.revision) || plan.goal_id.as_deref() != Some(goal.id.as_str())
        || plan.id.as_str() != pin.plan || plan.revision.value() != pin.revision
    {
        return false;
    }
    let mut tasks = plan.nodes.iter().filter(|n| n.id.as_str() == pin.task);
    let Some(node) = tasks.next() else { return false };
    tasks.next().is_none() && node.status == PlanNodeStatus::InProgress
        && node.write_scope.is_empty() && node.forbidden_scope.is_empty()
        && matches!(node.read_scope.as_slice(), [harw_plan::PathOrSymbol::Path(path)]
            if *path == pin.path && !path.is_empty() && path != "**")
        && node.assignment.as_ref().is_some_and(|a|
            a.worker == worker && a.job.as_deref() == pin.job.as_ref().map(|id| id.as_str())
                && (match (&pin.job, pin.criterion) {
                    (None, None) => true,
                    (Some(id), Some(digest)) => assigned_read::assigned_job(node).as_ref() == Some(id)
                        && assigned_read::criterion(node) == Some((pin.path.as_str(), digest)),
                    _ => false,
                })
                && a.attempt > 0 && a.attempt.to_string() == pin.attempt)
}

impl RuntimeAssembly {
    /// Background inspection of the active local plan. Re-read both owners
    /// after resolving the registration. This is a sample, never a commit.
    pub fn assigned_child_for_plan(&self, plan: &Plan) -> Option<AssignedChildReceipt> {
        let spawner = self.spawner()?;
        let services = self.plan_services()?;
        let tenant = self.sandbox().workspace().tenant();
        let mut candidates = spawner.assigned_children(self.root_session_id()).into_iter().peekable();
        candidates.peek()?;
        let meta = services.plan.plan_meta(&plan.id).ok()?;
        let goal = services.goal.current().ok()?;
        let mut matched = candidates.filter(|r| self.assigned_child_live(r)
            && matches_assignment(r.assignment(), &r.route().worker, tenant, plan, meta, &goal));
        let receipt = matched.next()?;
        // Never pick a child by incidental registry order for the same attempt.
        if matched.any(|other| other.assignment().task == receipt.assignment().task
            && other.assignment().attempt == receipt.assignment().attempt)
        {
            return None;
        }
        let current = services.plan.current().ok()?;
        let meta = services.plan.plan_meta(&current.id).ok()?;
        let goal = services.goal.current().ok()?;
        (matches_assignment(receipt.assignment(), &receipt.route().worker, tenant, &current, meta, &goal)
            && self.assigned_child_live(&receipt)).then_some(receipt)
    }

    /// Check the process-local owner again on presentation without reading
    /// a plan store on the UI thread.
    pub fn assigned_child_live(&self, receipt: &AssignedChildReceipt) -> bool {
        let route = receipt.route();
        &route.root == self.root_session_id() && &route.human == self.principal()
            && self.principal().approval_actor().as_ref() == Some(&route.actor)
            && &route.workspace == self.sandbox().workspace()
            && self.spawner().is_some_and(|s| s.assigned_child_current(receipt))
    }
}

fn owners<'a>(runtime: &'a RuntimeAssembly, r: &AssignedChildReceipt) -> Option<Owners<'a>> {
    let jobs = runtime.job_store()?;
    let services = runtime.plan_services()?;
    let home = runtime.home_context();
    let plan = services.plan.current().ok()?;
    let workspace = runtime.sandbox().workspace();
    if r.assignment().job.is_none() || !runtime.assigned_child_live(r)
        || home.project.root != workspace.canonical_root()
        || !crate::ledger_matches(home, jobs)
        || !matches_assignment(r.assignment(), &r.route().worker, workspace.tenant(),
            &plan, services.plan.plan_meta(&plan.id).ok()?, &services.goal.current().ok()?)
    {
        return None;
    }
    Some(Owners {
        jobs, plans: services.plan.as_ref(), goals: services.goal.as_ref(),
        sandbox: runtime.sandbox(), spawner: runtime.spawner()?.as_ref(),
    })
}

pub(crate) struct ReadAttempt(Claimed);

/// Invoked immediately before the registered tool opens its pinned file.
pub(crate) fn begin_read(
    runtime: &RuntimeAssembly, receipt: &AssignedChildReceipt, call: &ToolCallId,
) -> Option<ReadAttempt> {
    owners(runtime, receipt)?.begin(receipt, call).map(ReadAttempt)
}

impl ReadAttempt {
    /// The caller supplies the raw file digest from the same tool call.
    pub(crate) fn finish(
        self, runtime: &RuntimeAssembly, receipt: &AssignedChildReceipt, digest: ContentDigest,
        observed: &std::fs::Metadata,
    ) -> bool {
        let Some(owners) = owners(runtime, receipt) else { return false };
        self.0.finish(&owners, receipt, digest, observed).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_plan::{GoalId, testing::{base_node, base_plan}};

    #[test]
    fn child_admission_rejects_reassignment_foreign_goal_and_job_alias() {
        let tenant = TenantId::from_str("local");
        let mut plan = base_plan();
        plan.tenant = Some(tenant.clone());
        plan.goal_id = Some("goal".into());
        let mut node = base_node("inspect");
        node.status = PlanNodeStatus::InProgress;
        node.write_scope.clear();
        node.read_scope = vec![harw_plan::PathOrSymbol::Path("docs/readme.txt".into())];
        node.assignment = Some(harw_plan::Assignment { worker: "reader".into(), attempt: 2, job: None });
        plan.nodes.push(node.clone());
        let mut goal = Goal::draft(GoalId::new("goal"), "inspect".into(), Some(tenant.clone()));
        goal.status = GoalStatus::Active;
        goal.revision = 8;
        goal.plan_id = Some(plan.id.clone());
        goal.plan_revision = Some(plan.revision);
        let pin = Assignment {
            family: "coding".into(), clan: "reviews".into(), cell: "docs".into(),
            goal: "goal".into(), goal_revision: 8, plan: plan.id.as_str().into(),
            revision: plan.revision.value(), task: "inspect".into(), attempt: "2".into(), authority_epoch: 3,
            job: None, criterion: None, path: "docs/readme.txt".into(),
        };
        let meta = PlanMeta { approval: PlanApproval::Confirmed, archived: false };
        let valid = |plan: &Plan, goal: &Goal| matches_assignment(&pin, "reader", &tenant, plan, meta, goal);
        assert!(valid(&plan, &goal));
        assert!(!matches_assignment(&pin, "writer", &tenant, &plan, meta, &goal));
        assert!(!matches_assignment(&pin, "reader", &tenant, &plan, PlanMeta { archived: true, ..meta }, &goal));
        goal.tenant = Some(TenantId::from_str("other"));
        assert!(!valid(&plan, &goal));
        goal.tenant = Some(tenant.clone());
        goal.revision += 1;
        assert!(!valid(&plan, &goal));
        goal.revision -= 1;
        plan.nodes.push(node.clone());
        assert!(!valid(&plan, &goal));
        node.assignment = Some(harw_plan::Assignment { worker: "reader".into(), attempt: 3, job: None });
        plan.nodes = vec![node.clone()];
        assert!(!valid(&plan, &goal));
        node.assignment = Some(harw_plan::Assignment {
            worker: "reader".into(), attempt: 2, job: Some("reader".into()),
        });
        plan.nodes = vec![node.clone()];
        assert!(!valid(&plan, &goal));
        let digest = ContentDigest::of(b"verified");
        let mut job_pin = pin.clone();
        let job = harw_types::WorkId::from_str("assigned-read-proof");
        node.kind = harw_plan::PlanNodeKind::Verification;
        node.write_scope.clear();
        node.assignment = Some(harw_plan::Assignment {
            worker: "reader".into(), attempt: 2, job: Some(job.as_str().into()),
        });
        node.input_contracts = vec![harw_plan::ContractRef::new(format!(
            "harw.artifact.bytes.v1:{digest}"))];
        node.acceptance_criteria = vec![harw_plan::Criterion {
            description: "Exact bytes".into(),
            verification: vec![harw_plan::VerificationStep::Artifact { path: pin.path.clone() }],
        }];
        plan.nodes = vec![node];
        let accepts = |p: &Assignment| matches_assignment(p, "reader", &tenant, &plan, meta, &goal);
        job_pin.job = Some(job);
        assert!(!accepts(&job_pin));
        job_pin.criterion = Some(digest);
        assert!(accepts(&job_pin));
        job_pin.criterion = Some(ContentDigest::of(b"changed"));
        assert!(!accepts(&job_pin));
        job_pin.criterion = Some(digest);
        job_pin.path = "other.txt".into();
        assert!(!accepts(&job_pin));
    }
}
