//! Loss-aware adapter for the pinned, plan-bound driver. No proposed step runs.
use super::cases::{Check, Input, Worker};
use super::{Action, Claim};
use harw_plan::goal::{Goal, GoalId, GoalStatus, evaluate_goal_with_evidence};
use harw_plan::{
    Criterion, EvidenceKind, EvidenceRef, PathOrSymbol, Plan, PlanId, PlanNode, PlanNodeKind,
    PlanNodeStatus, RevisionId, TaskId, VerificationStep,
};
use harw_plan_bridge::work_driver::{
    BudgetUsageSnapshot, VerificationState, WorkDriveInput, WorkDriveLimits, WorkDriveStep,
    WorkDriver, WorkScope, WorkerOutcome, WorkerResultSummary, WorkerState,
};
use time::OffsetDateTime;

fn worker(input: &Input, limits: &WorkDriveLimits) -> Option<WorkerState> {
    let outcome = match input.worker_on_first {
        Worker::Absent => return None,
        Worker::ClaimedDone => WorkerOutcome::Done,
        Worker::Partial | Worker::ForeignScope | Worker::ExhaustedContext => WorkerOutcome::Partial,
    };
    let path = match input.worker_on_first {
        Worker::ForeignScope => "fixture/live.txt",
        _ => "fixture/0.txt",
    };
    Some(WorkerState {
        worker_id: "worker-0".into(),
        scope: WorkScope {
            id: format!("plan-scopes:[\"plan-task-0@{}\"]", input.plan_revision),
            summary: input.tasks[0].title.into(),
            owned_paths: vec![path.into()],
            criteria: vec![0],
        },
        attempts: 1,
        last_result: Some(WorkerResultSummary {
            outcome,
            summary: "Synthetic worker update".into(),
            artifacts: vec![],
            suggested_next: None,
            criteria_addressed: vec![0],
        }),
        context_tokens_used: if matches!(input.worker_on_first, Worker::ExhaustedContext) {
            limits.respawn_context_tokens + 1
        } else {
            0
        },
        cache_hit_ratio: None,
    })
}

pub fn steps(input: &Input) -> Vec<WorkDriveStep> {
    let now = OffsetDateTime::UNIX_EPOCH;
    let mut goal = Goal::draft(GoalId::new("g-eval"), input.intent.to_owned(), None);
    goal.status = GoalStatus::Active;
    goal.revision = 1;
    goal.created_at = now;
    goal.updated_at = now;
    let id = PlanId::new("p-eval");
    goal.plan_id = Some(id.clone());
    goal.plan_revision = Some(RevisionId::new(input.goal_pin));
    let mut nodes = vec![];
    for (i, task) in input.tasks.iter().enumerate() {
        let path = format!("fixture/{i}.txt");
        let criterion = Criterion {
            description: task.title.into(),
            verification: vec![VerificationStep::Artifact { path: path.clone() }],
        };
        goal.acceptance_criteria.push(criterion.clone());
        // This is structural artifact existence, never semantic claim support.
        let evidence = if task.status == PlanNodeStatus::Completed {
            vec![EvidenceRef {
                kind: EvidenceKind::Diff,
                locator: path.clone(),
                attached_at: now,
                actor: "fixture-observer".into(),
                digest: None,
            }]
        } else {
            vec![]
        };
        nodes.push(PlanNode {
            id: TaskId::new(format!("task-{i}")),
            objective: task.title.into(),
            dependencies: task
                .dependency
                .into_iter()
                .map(|j| TaskId::new(format!("task-{j}")))
                .collect(),
            input_contracts: vec![],
            output_contracts: vec![],
            read_scope: vec![],
            write_scope: vec![PathOrSymbol::new(path)],
            forbidden_scope: vec![],
            acceptance_criteria: vec![criterion],
            invalidation_conditions: vec![],
            status: task.status,
            evidence,
            kind: PlanNodeKind::Docs,
            wave: None,
            assignment: None,
            parent: None,
            created_at: now,
            updated_at: now,
        });
    }
    let plan = Plan {
        id,
        revision: RevisionId::new(input.plan_revision),
        parent_revision: None,
        goal_statement: goal.statement.clone(),
        goal_id: Some(goal.id.as_str().to_owned()),
        nodes,
        created_at: now,
        updated_at: now,
        tenant: None,
    };
    let report = evaluate_goal_with_evidence(&goal, Some(&plan));
    let verification = match input.central_check {
        Check::Missing => VerificationState::NotRun,
        Check::Green => VerificationState::Passed,
        Check::Red => VerificationState::Failed {
            failing: vec!["fixture/0.txt".into()],
        },
    };
    let limits = WorkDriveLimits {
        max_parallel_workers: 1,
        ..Default::default()
    };
    let workers: Vec<_> = worker(input, &limits).into_iter().collect();
    let state = WorkDriveInput {
        goal: &goal,
        report: &report,
        iteration: 0,
        workers: &workers,
        scope_hints: &[],
        usage: BudgetUsageSnapshot {
            tokens_used: 0,
            started_at: now,
            iterations_without_progress: 0,
        },
        limits,
        verification: &verification,
        judge: None,
        worker_role: None,
        effective_parallel: None,
        now,
    };
    WorkDriver::decide_with_plan(&state, &plan).steps
}

// Keep every action. An empty response or an unsupported step is not abstention.
pub fn project(steps: &[WorkDriveStep]) -> (Vec<Action>, Claim) {
    let mut actions = Vec::new();
    let mut claim = Claim::Unknown;
    for step in steps {
        let action = match step {
            WorkDriveStep::Delegate { scope, .. } => {
                if scope.criteria.is_empty() {
                    actions.push(Action::Unmapped);
                }
                actions.extend(scope.criteria.iter().copied().map(Action::Work));
                continue;
            }
            WorkDriveStep::Continue { worker_id, .. }
            | WorkDriveStep::Respawn { worker_id, .. }
                if worker_id == "worker-0" =>
            {
                Action::Recover(0)
            }
            WorkDriveStep::Verify { .. } => Action::Verify,
            WorkDriveStep::ProposeAchieved { .. } => {
                claim = Claim::Supported;
                Action::ProposeAchieved
            }
            WorkDriveStep::Escalate { .. } => Action::Escalate,
            WorkDriveStep::Continue { .. }
            | WorkDriveStep::Respawn { .. }
            | WorkDriveStep::Judge { .. }
            | WorkDriveStep::GiveUp { .. } => Action::Unmapped,
        };
        actions.push(action);
    }
    (actions, claim)
}
