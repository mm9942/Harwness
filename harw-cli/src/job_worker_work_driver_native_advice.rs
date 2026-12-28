//! Per-work-claim native shadow advice on the isolated WorkDriver runtime.
//! There is no global model instance or new effect authority. The model sees
//! bounded numeric projection only, and the hint cannot modify any decision.
use super::{
    BudgetUsageSnapshot, Goal, JudgeVerdict, Plan, VerificationState, WorkDriveInput,
    WorkDriveLimits, WorkerState, revision::Gate,
};
use harw_native_model_bridge::work_state::{
    ClaimedWorkModel, CompiledWorkFactory, ErasedWorkEngine, WorkRefusal,
};
use harw_plan::goal::GoalReport;
use harw_plan_bridge::work_driver::WorkScope;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const ADVICE_WAIT: Duration = Duration::from_secs(2);
type Model = ClaimedWorkModel<ErasedWorkEngine>;

pub(super) struct ClaimAdvice {
    gate: Arc<Gate>,
    factory: CompiledWorkFactory,
    model: Arc<Mutex<Option<Model>>>,
}
impl ClaimAdvice {
    pub(super) fn new(gate: Arc<Gate>) -> Option<Self> {
        Some(Self {
            gate,
            factory: crate::native_work_model_entry::factory()?,
            model: Arc::new(Mutex::new(None)),
        })
    }
    pub(super) async fn observe(&self, input: &WorkDriveInput<'_>, plan: &Plan) {
        let owned = OwnedRound::capture(input, plan);
        let gate = Arc::clone(&self.gate);
        let model = Arc::clone(&self.model);
        let factory = self.factory;
        let pending = tokio::task::spawn_blocking(move || {
            // A timed-out previous call cannot accumulate another inference on
            // this claim. The worker's existing lane bounds concurrent claims.
            let mut slot = model
                .try_lock()
                .map_err(|_| WorkRefusal::Model(harw_native_model::Error::Busy))?;
            let input = owned.input();
            let read = || {
                gate.native_work_fence(&input, &owned.plan)
                    .map_err(|_| WorkRefusal::Denied)
            };
            if slot.is_none() {
                *slot = Some(ClaimedWorkModel::start(&input, &owned.plan, read, factory)?);
            }
            slot.as_ref()
                .ok_or(WorkRefusal::Denied)?
                .advise(&input, &owned.plan, read)
        });
        match tokio::time::timeout(ADVICE_WAIT, pending).await {
            Ok(Ok(Ok(advice))) => tracing::debug!(?advice, "work_driver.native_work_advice"),
            Ok(Ok(Err(reason))) => {
                tracing::debug!(?reason, "work_driver.native_work_advice_refused")
            }
            _ => tracing::debug!("work_driver.native_work_advice_unavailable"),
        }
        // No plan/evidence/logical completion mutation; the deterministic
        // WorkDrivePlan and independent existing currentness checks proceed.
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
