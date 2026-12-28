use super::*;
use harw_native_model::{Cancellation, PackagePin};
use harw_plan::goal::{Goal, GoalId, GoalReport, GoalStatus, evaluate_goal_with_evidence};
use harw_plan::{
    Criterion, PathOrSymbol, Plan, PlanId, PlanNode, PlanNodeKind, PlanNodeStatus, RevisionId,
    TaskId, VerificationStep,
};
use harw_plan_bridge::native_work_state::{NativeWorkProjectionError, NativeWorkState};
use harw_plan_bridge::work_driver::{
    BudgetUsageSnapshot, VerificationState, WorkDriveInput, WorkDriveLimits,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use time::OffsetDateTime;

struct Fixture {
    goal: Goal,
    plan: Plan,
    report: GoalReport,
    verification: VerificationState,
}
impl Fixture {
    fn new() -> Self {
        let now = OffsetDateTime::UNIX_EPOCH;
        let mut goal = Goal::draft(GoalId::new("goal-fixture"), "Synthetic work".into(), None);
        goal.status = GoalStatus::Active;
        goal.revision = 1;
        goal.created_at = now;
        goal.updated_at = now;
        let path = "fixture/artifact.txt".to_owned();
        let criterion = Criterion {
            description: "Synthetic artifact".into(),
            verification: vec![VerificationStep::Artifact { path: path.clone() }],
        };
        goal.acceptance_criteria.push(criterion.clone());
        let plan_id = PlanId::new("plan-fixture");
        goal.plan_id = Some(plan_id.clone());
        goal.plan_revision = Some(RevisionId::new(1));
        let plan = Plan {
            id: plan_id,
            revision: RevisionId::new(1),
            parent_revision: None,
            goal_statement: goal.statement.clone(),
            goal_id: Some(goal.id.as_str().to_owned()),
            nodes: vec![PlanNode {
                id: TaskId::new("task-fixture"),
                objective: "Synthetic objective".into(),
                dependencies: vec![],
                input_contracts: vec![],
                output_contracts: vec![],
                read_scope: vec![],
                write_scope: vec![PathOrSymbol::new(path)],
                forbidden_scope: vec![],
                acceptance_criteria: vec![criterion],
                invalidation_conditions: vec![],
                status: PlanNodeStatus::Ready,
                evidence: vec![],
                kind: PlanNodeKind::Coding,
                wave: None,
                assignment: None,
                parent: None,
                created_at: now,
                updated_at: now,
            }],
            created_at: now,
            updated_at: now,
            tenant: None,
        };
        let report = evaluate_goal_with_evidence(&goal, Some(&plan));
        Self {
            goal,
            plan,
            report,
            verification: VerificationState::NotRun,
        }
    }
    fn input(&self) -> WorkDriveInput<'_> {
        let now = OffsetDateTime::UNIX_EPOCH;
        WorkDriveInput {
            goal: &self.goal,
            report: &self.report,
            iteration: 0,
            workers: &[],
            scope_hints: &[],
            usage: BudgetUsageSnapshot {
                tokens_used: 0,
                started_at: now,
                iterations_without_progress: 0,
            },
            limits: WorkDriveLimits::default(),
            verification: &self.verification,
            judge: None,
            worker_role: None,
            effective_parallel: None,
            now,
        }
    }
    fn admitted(&self) -> WorkAdmission {
        WorkAdmission::new(scope(), lease(), &self.input(), &self.plan).unwrap()
    }
}
fn scope() -> ContentDigest {
    ContentDigest::of(b"synthetic owner scope")
}
fn lease() -> ContentDigest {
    ContentDigest::of(b"synthetic admitted lease")
}
fn stamp() -> ContentDigest {
    ContentDigest::of(b"synthetic exact state revision")
}
struct FixtureEngine(Arc<AtomicUsize>);
impl Engine for FixtureEngine {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;
    fn infer(&self, x: NativeWorkState, _: &Cancellation) -> Result<NativeWorkAdvice, ModelError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(x.schema, "harw.work-state.advice-input/v1");
        assert_eq!(x.present, [true, false, false, false, false, false]);
        Ok(NativeWorkAdvice::ReviewCompletion)
    }
}
fn model(calls: Arc<AtomicUsize>) -> NativeModel<FixtureEngine> {
    let m = NativeModel::default();
    let i = b"synthetic work state ABI";
    let w = b"synthetic fixture only";
    m.start(
        PackagePin {
            weights: ContentDigest::of(w),
            interface: ContentDigest::of(i),
        },
        i,
        w,
        scope(),
        |_| Ok(FixtureEngine(calls)),
    )
    .unwrap();
    m
}

#[test]
fn exact_live_snapshot_only_yields_typed_advice() {
    let f = Fixture::new();
    let b = f.admitted();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            admitted.observe(&f.input(), &f.plan, stamp())
        }),
        Ok(NativeWorkAdvice::ReviewCompletion)
    );
    assert_eq!(reads, 3);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[test]
fn stale_admission_foreign_binding_and_unsupported_never_dispatch() {
    let f = Fixture::new();
    let b = f.admitted();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    assert_eq!(
        infer_work_advice(&m, &b, |_| Err(WorkRefusal::Denied)),
        Err(WorkRefusal::Denied)
    );
    let foreign = WorkAdmission::new(
        ContentDigest::of(b"other owner"),
        lease(),
        &f.input(),
        &f.plan,
    )
    .unwrap();
    assert_eq!(
        infer_work_advice(&m, &b, |_| foreign.observe(&f.input(), &f.plan, stamp())),
        Err(WorkRefusal::Denied)
    );
    let mut stale = f.plan.clone();
    stale.revision = RevisionId::new(2);
    assert!(WorkAdmission::new(scope(), lease(), &f.input(), &stale).is_none());
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| admitted.observe(
            &f.input(),
            &stale,
            stamp()
        )),
        Err(WorkRefusal::Denied)
    );
    let mut unsupported = f.plan.clone();
    unsupported.nodes[0].acceptance_criteria.clear();
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| admitted.observe(
            &f.input(),
            &unsupported,
            stamp()
        )),
        Err(WorkRefusal::Projection(
            NativeWorkProjectionError::Unsupported
        ))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
#[test]
fn changed_source_stamp_even_when_same_features_never_publishes_advice() {
    let f = Fixture::new();
    let b = f.admitted();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            admitted.observe(
                &f.input(),
                &f.plan,
                if reads == 3 {
                    ContentDigest::of(b"replaced evidence receipt")
                } else {
                    stamp()
                },
            )
        }),
        Err(WorkRefusal::Stale)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            admitted.observe(
                &f.input(),
                &f.plan,
                if reads == 2 {
                    ContentDigest::of(b"changed before dispatch")
                } else {
                    stamp()
                },
            )
        }),
        Err(WorkRefusal::Stale)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[test]
fn live_denial_or_changed_projection_after_inference_is_not_returned() {
    let f = Fixture::new();
    let b = f.admitted();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            if reads == 3 {
                Err(WorkRefusal::Denied)
            } else {
                admitted.observe(&f.input(), &f.plan, stamp())
            }
        }),
        Err(WorkRefusal::Denied)
    );
    let mut reads = 0;
    let mut different = f.plan.clone();
    different.nodes[0].status = PlanNodeStatus::InProgress;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            admitted.observe(
                &f.input(),
                if reads == 3 { &different } else { &f.plan },
                stamp(),
            )
        }),
        Err(WorkRefusal::Stale)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn model_scope_mismatch_and_cancelled_inference_cannot_publish() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    let foreign = WorkAdmission::new(
        ContentDigest::of(b"different owner"),
        lease(),
        &f.input(),
        &f.plan,
    )
    .unwrap();
    assert_eq!(
        infer_work_advice(&m, &foreign, |b| b.observe(&f.input(), &f.plan, stamp())),
        Err(WorkRefusal::Model(ModelError::ScopeMismatch))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    struct WaitingEngine {
        entered: std::sync::mpsc::SyncSender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl Engine for WaitingEngine {
        type Request = NativeWorkState;
        type Response = NativeWorkAdvice;
        fn infer(
            &self,
            _: NativeWorkState,
            cancel: &Cancellation,
        ) -> Result<NativeWorkAdvice, ModelError> {
            self.entered.send(()).map_err(|_| ModelError::Unavailable)?;
            self.release
                .lock()
                .map_err(|_| ModelError::Unavailable)?
                .recv_timeout(std::time::Duration::from_secs(3))
                .map_err(|_| ModelError::Unavailable)?;
            assert!(cancel.requested());
            // Even an engine returning positive advice after stop cannot publish it.
            Ok(NativeWorkAdvice::ReviewCompletion)
        }
    }
    let (enter_tx, enter_rx) = std::sync::mpsc::sync_channel(0);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
    let waiting = NativeModel::default();
    let interface = b"synthetic cancel ABI";
    let weights = b"synthetic cancel fixture";
    waiting
        .start(
            PackagePin {
                weights: ContentDigest::of(weights),
                interface: ContentDigest::of(interface),
            },
            interface,
            weights,
            scope(),
            |_| {
                Ok(WaitingEngine {
                    entered: enter_tx,
                    release: std::sync::Mutex::new(release_rx),
                })
            },
        )
        .unwrap();
    let admission = f.admitted();
    std::thread::scope(|s| {
        let pending = s.spawn(|| {
            infer_work_advice(&waiting, &admission, |b| {
                b.observe(&f.input(), &f.plan, stamp())
            })
        });
        enter_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        waiting.stop().unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(
            pending.join().unwrap(),
            Err(WorkRefusal::Model(ModelError::Cancelled))
        );
    });
    assert_eq!(waiting.status(), harw_native_model::Status::Stopped);
}

#[test]
fn exact_evidence_and_worker_revision_change_even_when_features_and_owner_stamp_equal() {
    use harw_plan::{EvidenceKind, EvidenceRef};
    use harw_plan_bridge::native_work_state::{NativeWorkPlanMode, project_native_work_state};
    use harw_plan_bridge::work_driver::{
        WorkScope, WorkerOutcome, WorkerResultSummary, WorkerState,
    };
    let f = Fixture::new();
    let b = f.admitted();
    let calls = Arc::new(AtomicUsize::new(0));
    let m = model(calls.clone());
    let mut before = f.plan.clone();
    before.nodes[0].evidence.push(EvidenceRef {
        kind: EvidenceKind::Diff,
        locator: "fixture/artifact.txt".into(),
        attached_at: OffsetDateTime::UNIX_EPOCH,
        actor: "synthetic".into(),
        digest: Some(ContentDigest::of(b"evidence version one")),
    });
    let mut after = before.clone();
    after.nodes[0].evidence[0].digest = Some(ContentDigest::of(b"evidence version two"));
    let before_report = evaluate_goal_with_evidence(&f.goal, Some(&before));
    let after_report = evaluate_goal_with_evidence(&f.goal, Some(&after));
    let original = WorkDriveInput {
        report: &before_report,
        ..f.input()
    };
    let changed = WorkDriveInput {
        report: &after_report,
        ..f.input()
    };
    assert_eq!(
        project_native_work_state(&original, &before, NativeWorkPlanMode::Bound, |_, _| true),
        project_native_work_state(&changed, &after, NativeWorkPlanMode::Bound, |_, _| true)
    );
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            if reads == 3 {
                admitted.observe(&changed, &after, stamp())
            } else {
                admitted.observe(&original, &before, stamp())
            }
        }),
        Err(WorkRefusal::Stale)
    );
    let worker = WorkerState {
        worker_id: "synthetic-worker".into(),
        scope: WorkScope {
            id: "scope-one".into(),
            summary: "synthetic task".into(),
            owned_paths: vec!["fixture/artifact.txt".into()],
            criteria: vec![0],
        },
        attempts: 1,
        last_result: Some(WorkerResultSummary {
            outcome: WorkerOutcome::Failed {
                reason: "first error".into(),
            },
            summary: "synthetic report".into(),
            artifacts: vec![],
            suggested_next: None,
            criteria_addressed: vec![0],
        }),
        context_tokens_used: 12,
        cache_hit_ratio: None,
    };
    let first = [worker.clone()];
    let mut second = [worker];
    second[0].last_result.as_mut().unwrap().outcome = WorkerOutcome::Failed {
        reason: "different error".into(),
    };
    let initial = WorkDriveInput {
        workers: &first,
        ..f.input()
    };
    let changed = WorkDriveInput {
        workers: &second,
        ..f.input()
    };
    assert_eq!(
        project_native_work_state(&initial, &f.plan, NativeWorkPlanMode::Bound, |_, _| true),
        project_native_work_state(&changed, &f.plan, NativeWorkPlanMode::Bound, |_, _| true)
    );
    let mut reads = 0;
    assert_eq!(
        infer_work_advice(&m, &b, |admitted| {
            reads += 1;
            admitted.observe(
                if reads == 2 { &changed } else { &initial },
                &f.plan,
                stamp(),
            )
        }),
        Err(WorkRefusal::Stale)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn claimed_model_load_and_each_round_are_tied_to_the_exact_live_lease() {
    use harw_plan_bridge::native_work_state::{NativeWorkFence, exact_work_source_receipt};
    let f = Fixture::new();
    let input = f.input();
    let fence = NativeWorkFence {
        scope: scope(),
        lease: lease(),
        source: exact_work_source_receipt(&input, &f.plan).unwrap(),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let mut loads = 0;
    let session = ClaimedWorkModel::start(
        &input,
        &f.plan,
        || Ok(fence),
        |owner| {
            loads += 1;
            assert_eq!(owner, scope());
            Ok(model(calls.clone()))
        },
    )
    .unwrap();
    assert_eq!(loads, 1);
    assert_eq!(
        session.advise(&input, &f.plan, || Ok(fence)),
        Ok(NativeWorkAdvice::ReviewCompletion)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut next = f.input();
    next.iteration += 1;
    let next_fence = NativeWorkFence {
        source: exact_work_source_receipt(&next, &f.plan).unwrap(),
        ..fence
    };
    assert_eq!(
        session.advise(&next, &f.plan, || Ok(next_fence)),
        Ok(NativeWorkAdvice::ReviewCompletion)
    );
    let new_lease = NativeWorkFence {
        lease: ContentDigest::of(b"replacement lease"),
        ..fence
    };
    assert_eq!(
        session.advise(&input, &f.plan, || Ok(new_lease)),
        Err(WorkRefusal::Stale)
    );
    assert_eq!(
        session.advise(&input, &f.plan, || Ok(next_fence)),
        Err(WorkRefusal::Stale)
    );
    let mut reads = 0;
    assert_eq!(
        session.advise(&input, &f.plan, || {
            reads += 1;
            if reads == 4 {
                Err(WorkRefusal::Denied)
            } else {
                Ok(fence)
            }
        }),
        Err(WorkRefusal::Denied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn claimed_model_never_loads_unsupported_or_stale_state_and_discards_replaced_start() {
    use harw_plan_bridge::native_work_state::{NativeWorkFence, exact_work_source_receipt};
    let f = Fixture::new();
    let input = f.input();
    let fence = NativeWorkFence {
        scope: scope(),
        lease: lease(),
        source: exact_work_source_receipt(&input, &f.plan).unwrap(),
    };
    let wrong = NativeWorkFence {
        source: stamp(),
        ..fence
    };
    let calls = Arc::new(AtomicUsize::new(0));
    assert!(matches!(
        ClaimedWorkModel::<FixtureEngine>::start(
            &input,
            &f.plan,
            || Ok(wrong),
            |_| panic!("stale must not load")
        ),
        Err(WorkRefusal::Stale)
    ));
    assert!(matches!(
        ClaimedWorkModel::<FixtureEngine>::start(
            &input,
            &f.plan,
            || Err(WorkRefusal::Denied),
            |_| panic!("denied must not load")
        ),
        Err(WorkRefusal::Denied)
    ));
    let mut reads = 0;
    assert!(matches!(
        ClaimedWorkModel::start(
            &input,
            &f.plan,
            || {
                reads += 1;
                Ok(if reads == 2 { wrong } else { fence })
            },
            |_| Ok(model(calls.clone()))
        ),
        Err(WorkRefusal::Stale)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

mod rounds;
