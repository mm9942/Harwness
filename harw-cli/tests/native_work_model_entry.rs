//! External consumer of the same claim host used by the embedded CLI.
#![cfg(feature = "native-work-advice")]
#![forbid(unsafe_code)]

use harw_cli::native_work_claim::{
    ClaimStatus, NativeWorkAdvice, NativeWorkClaim, NativeWorkFence, WorkRefusal,
};
use harw_cli::{CompiledWorkFactory, ErasedWorkEngine, HomeChoice};
use harw_native_model::{Cancellation, Engine, Error, NativeModel, PackagePin};
use harw_plan::goal::{Goal, GoalId, GoalReport, GoalStatus, evaluate_goal_with_evidence};
use harw_plan::testing::{base_node, base_plan};
use harw_plan::{Criterion, Plan, PlanNodeStatus, VerificationStep};
use harw_plan_bridge::native_work_state::{NativeWorkState, exact_work_source_receipt};
use harw_plan_bridge::work_driver::{
    BudgetUsageSnapshot, VerificationState, WorkDriveInput, WorkDriveLimits,
};
use harw_types::ContentDigest;
use time::OffsetDateTime;

struct Synthetic;

impl Engine for Synthetic {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;

    fn infer(&self, state: NativeWorkState, cancel: &Cancellation) -> Result<NativeWorkAdvice, Error> {
        assert!(!cancel.requested());
        assert_eq!(state.present, [true, false, false, false, false, false]);
        Ok(NativeWorkAdvice::ReviewCompletion)
    }
}

fn factory(scope: ContentDigest) -> Result<NativeModel<ErasedWorkEngine>, Error> {
    let interface = b"fixture work advice";
    let weights = b"synthetic constant";
    let pin = PackagePin {
        interface: ContentDigest::of(interface),
        weights: ContentDigest::of(weights),
    };
    let model = NativeModel::default();
    model.start(pin, interface, weights, scope, |_| Ok(ErasedWorkEngine::new(Synthetic)))?;
    Ok(model)
}

struct Fixture {
    goal: Goal,
    plan: Plan,
    report: GoalReport,
    verification: VerificationState,
}

impl Fixture {
    fn new() -> Self {
        let mut plan = base_plan();
        let mut node = base_node("fixture");
        let criterion = Criterion {
            description: "Synthetic artifact".into(),
            verification: vec![VerificationStep::Artifact { path: "src/fixture.rs".into() }],
        };
        node.status = PlanNodeStatus::Ready;
        node.acceptance_criteria.push(criterion.clone());
        plan.nodes.push(node);
        let mut goal = Goal::draft(GoalId::new("goal-test"), plan.goal_statement.clone(), None);
        goal.revision = 1;
        goal.status = GoalStatus::Active;
        goal.plan_id = Some(plan.id.clone());
        goal.plan_revision = Some(plan.revision);
        goal.acceptance_criteria.push(criterion);
        plan.goal_id = Some(goal.id.as_str().to_owned());
        let report = evaluate_goal_with_evidence(&goal, Some(&plan));
        Self { goal, plan, report, verification: VerificationState::NotRun }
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

    fn fence(&self, lease: &[u8]) -> Result<NativeWorkFence, &'static str> {
        Ok(NativeWorkFence {
            scope: ContentDigest::of(b"fixture owner"),
            lease: ContentDigest::of(lease),
            source: exact_work_source_receipt(&self.input(), &self.plan).map_err(|_| "source")?,
        })
    }
}

#[test]
fn linked_entry_and_separate_claims_use_the_same_factory_type() -> Result<(), &'static str> {
    let _: fn(&'static [u8], HomeChoice, CompiledWorkFactory) -> std::process::ExitCode =
        harw_cli::run_with_embedded_uia_and_work_model;
    let f = Fixture::new();
    let input = f.input();
    let a = NativeWorkClaim::new(factory);
    let b = NativeWorkClaim::new(factory);
    let first = f.fence(b"first lease")?;
    let second = f.fence(b"second lease")?;
    assert_eq!(a.status(), ClaimStatus::Idle);
    assert_eq!(a.review(&input, &f.plan, || Ok(first)), Ok(NativeWorkAdvice::ReviewCompletion));
    assert_eq!(a.status(), ClaimStatus::Ready);
    assert_eq!(a.review(&input, &f.plan, || Ok(second)), Err(WorkRefusal::Stale));
    assert_eq!(a.status(), ClaimStatus::Stopped);
    assert_eq!(b.review(&input, &f.plan, || Ok(second)), Ok(NativeWorkAdvice::ReviewCompletion));
    assert_eq!(b.stop(), Ok(()));
    assert_eq!(b.stop(), Ok(()));
    assert_eq!(b.status(), ClaimStatus::Stopped);
    assert_eq!(f.fence(b"first lease")?, first);
    assert_eq!(f.goal.status, GoalStatus::Active);
    Ok(())
}

#[test]
fn denied_before_loading_and_closed_before_reuse() {
    let f = Fixture::new();
    let claim = NativeWorkClaim::new(|_| unreachable!("denied factory"));
    assert_eq!(claim.review(&f.input(), &f.plan, || Err(WorkRefusal::Denied)),
        Err(WorkRefusal::Denied));
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    assert_eq!(claim.review(&f.input(), &f.plan, || unreachable!("closed admission")),
        Err(WorkRefusal::Model(Error::Cancelled)));
}

#[test]
fn interrupt_during_live_readback_discards_result_and_rejects_overlap() -> Result<(), &'static str> {
    let f = Fixture::new();
    let input = f.input();
    let claim = NativeWorkClaim::new(factory);
    let fence = f.fence(b"lease")?;
    let result = claim.review(&input, &f.plan, || {
        if claim.status() == ClaimStatus::Reviewing {
            assert_eq!(claim.review(&input, &f.plan, || Ok(fence)),
                Err(WorkRefusal::Model(Error::Busy)));
            claim.stop().map_err(WorkRefusal::Model)?;
            assert_eq!(claim.status(), ClaimStatus::Draining);
        }
        Ok(fence)
    });
    assert_eq!(result, Err(WorkRefusal::Model(Error::Cancelled)));
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    Ok(())
}
