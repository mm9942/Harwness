//! Per-work-claim native shadow advice on the isolated WorkDriver runtime.
//! There is no global model instance or new effect authority. The model sees
//! bounded numeric projection only, and the hint cannot modify any decision.
use super::{
    BudgetUsageSnapshot, Goal, JudgeVerdict, Plan, VerificationState, WorkDriveInput,
    WorkDriveLimits, WorkerState, revision::Gate,
};
use crate::native_work_claim::{ClaimStatus, NativeWorkClaim, WorkRefusal};
use harw_plan::goal::GoalReport;
use harw_plan_bridge::work_driver::WorkScope;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const ADVICE_WAIT: Duration = Duration::from_secs(2);

pub(super) struct ClaimAdvice {
    gate: Arc<Gate>,
    cancellation: watch::Receiver<bool>,
    claim: Arc<NativeWorkClaim>,
}

impl ClaimAdvice {
    pub(super) fn new(
        gate: Arc<Gate>,
        cancellation: watch::Receiver<bool>,
        factory: crate::CompiledWorkFactory,
    ) -> Self {
        Self {
            gate,
            cancellation,
            claim: Arc::new(NativeWorkClaim::new(factory)),
        }
    }

    pub(super) async fn observe(&self, input: &WorkDriveInput<'_>, plan: &Plan) {
        if *self.cancellation.borrow() {
            self.claim.interrupt();
            return;
        }
        if !matches!(self.claim.status(), ClaimStatus::Idle | ClaimStatus::Ready) {
            return;
        }

        let owned = OwnedRound::capture(input, plan);
        let gate = Arc::clone(&self.gate);
        let claim = Arc::clone(&self.claim);
        let mut interrupt = InterruptOnDrop(Some(&self.claim));
        let pending = tokio::task::spawn_blocking(move || {
            let input = owned.input();
            claim.review(&input, &owned.plan, || {
                gate.native_work_fence(&input, &owned.plan)
                    .map_err(|_| WorkRefusal::Denied)
            })
        });
        let result = tokio::select! {
            biased;
            () = super::cancellation_requested(self.cancellation.clone()) => return,
            result = tokio::time::timeout(ADVICE_WAIT, pending) => result,
        };
        match result {
            Ok(Ok(Ok(advice))) if !*self.cancellation.borrow() => {
                interrupt.0 = None;
                tracing::debug!(?advice, "work_driver.native_work_advice");
            }
            Ok(Ok(Err(reason))) => {
                tracing::debug!(?reason, "work_driver.native_work_advice_refused");
            }
            _ => tracing::debug!("work_driver.native_work_advice_unavailable"),
        }
    }
}

impl Drop for ClaimAdvice {
    fn drop(&mut self) {
        self.claim.interrupt();
    }
}

// Dropping a blocking JoinHandle alone leaves its inference running.
struct InterruptOnDrop<'a>(Option<&'a Arc<NativeWorkClaim>>);

impl Drop for InterruptOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(claim) = self.0 {
            claim.interrupt();
        }
    }
}

/// The blocking worker owns an immutable snapshot. The model only receives
/// the typed numeric projection, not the cloned goal/plan/worker text.
struct OwnedRound {
    goal: Goal,
    report: GoalReport,
    plan: Plan,
    iteration: u32,
    workers: Vec<WorkerState>,
    hints: Vec<WorkScope>,
    usage: BudgetUsageSnapshot,
    limits: WorkDriveLimits,
    verification: VerificationState,
    judge: Option<JudgeVerdict>,
    worker_role: Option<String>,
    effective_parallel: Option<core::num::NonZeroUsize>,
    now: time::OffsetDateTime,
}
impl OwnedRound {
    fn capture(input: &WorkDriveInput<'_>, plan: &Plan) -> Self {
        Self {
            goal: input.goal.clone(),
            report: input.report.clone(),
            plan: plan.clone(),
            iteration: input.iteration,
            workers: input.workers.to_vec(),
            hints: input.scope_hints.to_vec(),
            usage: input.usage,
            limits: input.limits,
            verification: input.verification.clone(),
            judge: input.judge.cloned(),
            worker_role: input.worker_role.map(str::to_owned),
            effective_parallel: input.effective_parallel,
            now: input.now,
        }
    }
    fn input(&self) -> WorkDriveInput<'_> {
        WorkDriveInput {
            goal: &self.goal,
            report: &self.report,
            iteration: self.iteration,
            workers: &self.workers,
            scope_hints: &self.hints,
            usage: self.usage,
            limits: self.limits,
            verification: &self.verification,
            judge: self.judge.as_ref(),
            worker_role: self.worker_role.as_deref(),
            effective_parallel: self.effective_parallel,
            now: self.now,
        }
    }
}
