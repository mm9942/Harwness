use super::*;
use crate::work_driver::JudgeVerdict;
use harw_plan::goal::{GoalId, Invariant, evaluate_goal_with_evidence};
use harw_plan::{Assignment, Criterion, PlanId, TaskId};
use harw_types::ContentDigest;
use time::OffsetDateTime;

const NOW: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const HISTORY: [HistoricalCheck; 3] = [
    HistoricalCheck::Unknown,
    HistoricalCheck::Violated,
    HistoricalCheck::Met,
];

fn reference(kind: EvidenceKind) -> EvidenceRef {
    EvidenceRef {
        kind,
        locator: "private".into(),
        actor: "fixture".into(),
        digest: None,
        attached_at: NOW,
    }
}

fn command(name: &str) -> VerificationStep {
    VerificationStep::Command { cmd: name.into(), expect_exit: 0 }
}

fn fixture() -> (Goal, Plan) {
    let mut goal = Goal::draft(GoalId::new("example"), "fixture".into(), None);
    goal.created_at = NOW;
    goal.updated_at = NOW;
    goal.status = GoalStatus::Active;
    goal.revision = 8;
    goal.plan_id = Some(PlanId::new("plan"));
    goal.plan_revision = Some(RevisionId::new(4));
    goal.evidence = vec![reference(EvidenceKind::Job), reference(EvidenceKind::Other)];
    goal.evidence[0].digest = Some(ContentDigest::of(b"opaque"));
    goal.invariants.push(Invariant {
        id: "invariant".into(),
        statement: "fixture".into(),
        verification: vec![command("invariant")],
    });
    let mut nodes = Vec::new();
    for name in ["first", "second"] {
        let criterion = Criterion {
            description: name.into(),
            verification: vec![VerificationStep::Manual { note: name.into() }, command(name)],
        };
        goal.acceptance_criteria.push(criterion.clone());
        nodes.push(PlanNode {
            id: TaskId::new(name), objective: name.into(),
            dependencies: vec![], input_contracts: vec![], output_contracts: vec![],
            read_scope: vec![], write_scope: vec![], forbidden_scope: vec![],
            acceptance_criteria: vec![criterion], invalidation_conditions: vec![],
            status: PlanNodeStatus::Ready, evidence: vec![], kind: PlanNodeKind::Coding,
            wave: None, assignment: None, parent: None, created_at: NOW, updated_at: NOW,
        });
    }
    nodes[1].dependencies.push(TaskId::new("first"));
    nodes[1].evidence.push(reference(EvidenceKind::VerifiedCommand));
    nodes[1].wave = Some(0);
    nodes[1].assignment = Some(Assignment { worker: "fixture".into(), attempt: 0, job: None });
    let plan = Plan {
        id: goal.plan_id.clone().unwrap(),
        revision: goal.plan_revision.unwrap(),
        parent_revision: None,
        goal_statement: goal.statement.clone(),
        goal_id: Some(goal.id.as_str().into()),
        nodes,
        created_at: NOW, updated_at: NOW, tenant: None,
    };
    (goal, plan)
}

fn snapshot(goal: &Goal, plan: &Plan, test: impl FnOnce(WorkDriveInput<'_>, NativeWorkFence)) {
    let report = evaluate_goal_with_evidence(goal, Some(plan));
    let input = WorkDriveInput {
        goal, report: &report, iteration: 0, workers: &[], scope_hints: &[],
        usage: BudgetUsageSnapshot {
            tokens_used: 0, started_at: NOW, iterations_without_progress: 0,
        },
        limits: WorkDriveLimits::default(), verification: &VerificationState::NotRun,
        judge: None, worker_role: None, effective_parallel: None, now: NOW,
    };
    test(input, NativeWorkFence {
        scope: ContentDigest::of(b"owner"),
        lease: ContentDigest::of(b"lease"),
        source: exact_work_source_receipt(&input, plan).unwrap(),
    });
}

#[test]
fn live_masks_preserve_unknown_legacy_attempt_and_known_zero_without_padding() {
    let (goal, plan) = fixture();
    snapshot(&goal, &plan, |input, fence| {
        let view = project_specialist_input(&input, &plan, fence, &HISTORY, |_, _| true).unwrap();
        let work = view.work_view().unwrap();
        assert_eq!(work.resources().known_mask(), 0b0111);
        assert_eq!(work.resources().fields(), [Some(0), Some(input.limits.token_budget), Some(4), None]);
        assert_eq!(work.nodes().len(), 2);
        assert_eq!(work.nodes()[0].known_mask(), 0b0001111);
        assert_eq!(work.nodes()[1].fields(), [Some(1), Some(0), Some(0), Some(0), Some(0), None, Some(0)]);
        assert_eq!(work.nodes()[1].known_mask(), 0b1011111);
        let judge = view.judge_view().unwrap();
        assert_eq!(judge.evidence().fields(), [Some(2), Some(1), None]);
        assert_eq!(judge.evidence().known_mask(), 0b011);
        assert_eq!(view.fence, fence);
        assert_eq!((view.goal_revision, view.plan_revision), (8, RevisionId::new(4)));
        assert_eq!(view.node_known[2], [false; 24]);
        assert!(!view.node_known[0][21]);
        assert!(view.node_known[0][23]);
        assert!(!view.global_known[10]);
        assert_eq!(view.verification, None);
        assert_eq!(view.nodes[1].evidence, vec![EvidenceKind::VerifiedCommand]);
        assert!(!view.nodes[1].criterion_met);
        assert_eq!(view.checks[view.nodes[0].commands.clone()], [HistoricalCheck::Unknown]);
        assert_eq!(view.checks[view.nodes[1].commands.clone()], [HistoricalCheck::Violated]);
        assert_eq!(view.checks[view.invariant_commands[0].clone()], [HistoricalCheck::Met]);
        assert_eq!(view.command_history, Some(HistoricalCheck::Violated));
        assert_eq!(view.state, project_native_work_state(
            &input, &plan, NativeWorkPlanMode::Bound, |_, _| true
        ).unwrap());
    });
}

#[test]
fn no_judge_or_worker_output_in_views_and_verdict_closes_both_views() {
    let (mut goal, mut plan) = fixture();
    goal.evidence[1].kind = EvidenceKind::VerifiedCommand;
    plan.nodes[1].evidence.push(reference(EvidenceKind::Other));
    let assignment = plan.nodes[1].assignment.as_mut().unwrap();
    assignment.attempt = 1;
    assignment.job = Some("private".into());
    snapshot(&goal, &plan, |input, mut fence| {
        let view = project_specialist_input(&input, &plan, fence, &HISTORY, |_, _| true).unwrap();
        assert_eq!(view.judge_view().unwrap().evidence().fields(), [Some(2), Some(1), Some(1)]);
        assert!(!view.node_known[1][12] && !view.node_known[1][13]);
        let capped = WorkDriveInput { effective_parallel: NonZeroUsize::new(4), ..input };
        let cap = NativeWorkFence { source: exact_work_source_receipt(&capped, &plan).unwrap(), ..fence };
        let second = project_specialist_input(&capped, &plan, cap, &HISTORY, |_, _| true).unwrap();
        assert_eq!(second.work_view().unwrap().resources().fields()[3], Some(4));
        assert_eq!(second.work_view().unwrap().resources().known_mask(), 0b1111);
        assert_eq!(view.work_view().unwrap().nodes()[1].known_mask(), 0b1111111);
        let judge = JudgeVerdict { passed: false, comment: "private".into(), missing: vec![] };
        let decided = WorkDriveInput { judge: Some(&judge), ..input };
        fence.source = exact_work_source_receipt(&decided, &plan).unwrap();
        let view = project_specialist_input(&decided, &plan, fence, &HISTORY, |_, _| true).unwrap();
        assert!(view.work_view().is_none() && view.judge_view().is_none());
        assert_eq!(view.judge, Some(false));
        assert_eq!(view.state.global[14], 1.);
    });
}

#[test]
fn changed_source_unmatched_history_and_revoked_final_read_are_denied() {
    let (goal, plan) = fixture();
    snapshot(&goal, &plan, |input, fence| {
        let mut changed = plan.clone();
        changed.nodes[1].evidence[0].locator.push('!');
        assert!(matches!(project_specialist_input(&input, &changed, fence, &HISTORY, |_, _| true),
            Err(NativeWorkProjectionError::Denied)));
        assert!(matches!(project_specialist_input(&input, &plan, fence, &HISTORY[..2], |_, _| true),
            Err(NativeWorkProjectionError::Inconsistent)));
        let mut reads = 0;
        assert!(matches!(project_specialist_input(&input, &plan, fence, &HISTORY, |_, _| {
            reads += 1;
            reads < 3
        }), Err(NativeWorkProjectionError::Denied)));
        assert_eq!(reads, 3);
        let mut invalid = input;
        invalid.limits.max_iterations = WorkDriverSpec::MAX_ITERATIONS + 1;
        let bad = NativeWorkFence { source: exact_work_source_receipt(&invalid, &plan).unwrap(), ..fence };
        assert!(matches!(project_specialist_input(&invalid, &plan, bad, &HISTORY, |_, _| true),
            Err(NativeWorkProjectionError::Unsupported)));
    });
}

#[test]
fn future_goal_or_node_evidence_is_denied_even_with_matching_source() {
    for node in [false, true] {
        let (mut goal, mut plan) = fixture();
        let evidence = if node { &mut plan.nodes[1].evidence } else { &mut goal.evidence };
        evidence[0].attached_at = NOW + time::Duration::SECOND;
        snapshot(&goal, &plan, |input, fence| {
            assert!(matches!(project_specialist_input(&input, &plan, fence, &HISTORY, |_, _| true),
                Err(NativeWorkProjectionError::Denied)));
        });
    }
}
