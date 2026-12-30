//! Opt-in observation boundary between a live, admitted WorkDriver state and a
//! statically linked model. The output is advisory only. No tool, job, plan
//! mutation, completion or authority operation is exposed here.
use harw_digest::ContentDigest;
use harw_native_model::{Engine, Error as ModelError, NativeModel};
use harw_plan::goal::GoalId;
use harw_plan::{Plan, PlanId, RevisionId};
use harw_plan_bridge::native_work_state::{
    HistoricalCheck, NativeWorkPlanMode, NativeWorkProjectionError, NativeWorkState,
    command_history_check, exact_work_source_receipt,
    project_native_work_state,
};
use harw_plan_bridge::work_driver::{VerificationState, WorkDriveInput};
mod claimed;
pub mod command_evidence_cpu;
pub mod command_cognition_cpu;
mod graph_cpu;
pub use graph_cpu::graph_cpu_v1_factory;
mod specialist;
pub use claimed::{ClaimedWorkModel, CompiledWorkFactory, ErasedWorkEngine, WorkActivation};

/// The nine learned labels request review, never execution or acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWorkAdvice {
    Abstain,
    ReviewDelegate,
    ReviewContinue,
    ReviewRespawn,
    ReviewVerification,
    ReviewJudge,
    ReviewCompletion,
    ReviewEscalation,
    ReviewGiveUp,
    WaitOrTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkRefusal {
    Denied,
    Stale,
    Projection(NativeWorkProjectionError),
    Model(ModelError),
}

/// A contradiction has no unambiguous representation in the V1 tensor.
/// In particular a current aggregate pass cannot stand in for a missing
/// command observation. Decide this before loading the optional engine.
pub fn history_allows_advice(
    input: &WorkDriveInput<'_>, plan: &Plan, checks: &[HistoricalCheck],
) -> Result<bool, WorkRefusal> {
    let history = command_history_check(input, plan, checks).map_err(WorkRefusal::Projection)?;
    Ok(permits_review(input, history))
}

// The claimed path already validated this expensive reduction while building
// the typed snapshot. Keep the final live read adjacent to dispatch.
fn permits_review(input: &WorkDriveInput<'_>, history: Option<HistoricalCheck>) -> bool {
    if !harw_plan_bridge::work_driver::WorkDriver::has_review_budget(input) {
        return false;
    }
    match history {
        Some(HistoricalCheck::Conflicting) => false,
        Some(HistoricalCheck::Violated | HistoricalCheck::Unknown) =>
            !matches!(input.verification, VerificationState::Passed),
        Some(HistoricalCheck::Met) | None => true,
    }
}

/// A historical command exit is never current evidence. At most retain a
/// hint the model actually returned. An unsupported completion hint becomes
/// abstention, never a new recommendation or a WorkDriver decision.
pub fn reconcile_history(
    input: &WorkDriveInput<'_>, plan: &Plan, checks: &[HistoricalCheck], advice: NativeWorkAdvice,
) -> Result<NativeWorkAdvice, WorkRefusal> {
    let history = command_history_check(input, plan, checks).map_err(WorkRefusal::Projection)?;
    Ok(reconcile_checked_history(input, history, advice))
}

// Both callers validate the report and every command position before this
// reduction. Only the claimed path also rechecks the live journal. Keep the
// reduction private so a caller cannot substitute its own aggregate pass.
fn reconcile_checked_history(
    input: &WorkDriveInput<'_>, history: Option<HistoricalCheck>, advice: NativeWorkAdvice,
) -> NativeWorkAdvice {
    if !permits_review(input, history) {
        return NativeWorkAdvice::Abstain;
    }
    // A report may count a completed plan node or a matching locator.
    // Command-backed completion review also needs the goal's own receipts
    // for every obligation. Only the store can establish their event tail.
    if history.is_some() && advice == NativeWorkAdvice::ReviewCompletion
        && (!matches!(input.verification, VerificationState::Passed)
            || !input.report.criteria_open.is_empty()
            || !input.report.invariants_violated.is_empty()
            || input.report.criteria_met.len() != input.goal.acceptance_criteria.len()
            || !harw_plan::goal::completion_supported(input.goal, &input.goal.evidence))
    {
        return NativeWorkAdvice::Abstain;
    }
    advice
}

/// A nonserializable correlation fence for the exact trusted owner admission,
/// job lease, tenant, stored goal/plan revisions and WorkDriver round. These
/// fields are not credentials; a caller must independently verify current
/// owner/lease rights on every read. No private IDs enter the model or Debug.
#[derive(Clone, PartialEq, Eq)]
pub struct WorkAdmission {
    scope: ContentDigest,
    lease: ContentDigest,
    tenant: Option<String>,
    goal: GoalId,
    goal_revision: u64,
    plan: PlanId,
    plan_revision: RevisionId,
    iteration: u32,
}
impl WorkAdmission {
    pub fn new(
        scope: ContentDigest,
        lease: ContentDigest,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Option<Self> {
        let goal = input.goal;
        let binding = Self {
            scope,
            lease,
            tenant: goal.tenant.as_ref().map(ToString::to_string),
            goal: goal.id.clone(),
            goal_revision: goal.revision,
            plan: plan.id.clone(),
            plan_revision: plan.revision,
            iteration: input.iteration,
        };
        (scope.as_bytes() != &[0; 32]
            && lease.as_bytes() != &[0; 32]
            && scope != lease
            && goal.revision != 0
            && plan.revision.value() != 0
            && binding.matches(input, plan))
        .then_some(binding)
    }
    pub fn scope(&self) -> ContentDigest {
        self.scope
    }
    pub fn lease(&self) -> ContentDigest {
        self.lease
    }
    pub fn goal_id(&self) -> &GoalId {
        &self.goal
    }
    pub fn plan_id(&self) -> &PlanId {
        &self.plan
    }
    pub fn goal_revision(&self) -> u64 {
        self.goal_revision
    }
    pub fn plan_revision(&self) -> RevisionId {
        self.plan_revision
    }
    pub fn iteration(&self) -> u32 {
        self.iteration
    }

    fn matches(&self, input: &WorkDriveInput<'_>, plan: &Plan) -> bool {
        let goal = input.goal;
        goal.id == self.goal
            && goal.revision == self.goal_revision
            && input.iteration == self.iteration
            && goal.tenant.as_ref().map(ToString::to_string) == self.tenant
            && plan.tenant == goal.tenant
            && plan.id == self.plan
            && plan.revision == self.plan_revision
            && goal.plan_id.as_ref() == Some(&self.plan)
            && goal.plan_revision == Some(self.plan_revision)
            && plan.goal_id.as_deref() == Some(goal.id.as_str())
    }

    /// Project only a freshly read, owner-admitted WorkDriver snapshot. The
    /// host supplies an independent exact source/version receipt covering
    /// the observations, not a feature hash or a model-issued claim. This
    /// must include any relevant evidence/verification/worker-state changes
    /// even when the bounded features stay the same. The adapter additionally
    /// computes an independent exact digest of the supplied real typed input;
    /// equal features or a reused external stamp cannot mask a changed input.
    /// No locks, text or borrowed snapshots are retained in the observation.
    pub fn observe(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        source: ContentDigest,
    ) -> Result<WorkObservation, WorkRefusal> {
        if source.as_bytes() == &[0; 32] || !self.matches(input, plan) {
            return Err(WorkRefusal::Denied);
        }
        let state = project_native_work_state(input, plan, NativeWorkPlanMode::Bound, |_, _| {
            self.matches(input, plan)
        })
        .map_err(WorkRefusal::Projection)?;
        let exact = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        Ok(WorkObservation {
            binding: self.clone(),
            source,
            exact,
            state,
        })
    }
}

/// Opaque owned snapshot; the trusted host constructs this from a current
/// input while holding its existing read guard, then releases that guard.
#[derive(Clone, PartialEq)]
pub struct WorkObservation {
    binding: WorkAdmission,
    source: ContentDigest,
    exact: ContentDigest,
    state: NativeWorkState,
}

/// `read` is the current trusted host's authorization and snapshot reader: it
/// must deny a foreign/revoked/expired owner, session, job or lease, and must
/// derive the source receipt from the actual admitted state. It is called
/// three times: initial projection, pre-inference fence and after inference.
/// The already started model receives only bounded numeric state. Any changed
/// input, source receipt or lease denies publication. Call from the existing
/// isolated runtime worker; never hold a job/store lock during model inference.
/// Fresh advice is still not authority: the deterministic WorkDriver and its
/// independent evidence/approval gates must decide any subsequent effect.
pub fn infer_work_advice<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>(
    model: &NativeModel<E>,
    binding: &WorkAdmission,
    mut read: impl FnMut(&WorkAdmission) -> Result<WorkObservation, WorkRefusal>,
) -> Result<NativeWorkAdvice, WorkRefusal> {
    let mut current = || {
        let observed = read(binding)?;
        if observed.binding != *binding {
            return Err(WorkRefusal::Denied);
        }
        Ok(observed)
    };
    let first = current()?;
    if current()? != first {
        return Err(WorkRefusal::Stale);
    }
    let advice = model
        .infer(binding.scope, first.state.clone())
        .map_err(WorkRefusal::Model)?;
    if current()? != first {
        return Err(WorkRefusal::Stale);
    }
    Ok(advice)
}

#[cfg(test)]
mod tests;
