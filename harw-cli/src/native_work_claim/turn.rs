//! Combined entry for an in-process CLI owner on its isolated work runtime.
//! Use this *instead of* pre-planning a round. The detached job worker lacks
//! the originating session grant and must never manufacture one from a job,
//! a chat alias, a worker turn or the presence of the linked factory.

use super::{
    ClaimStatus, Error, LinkedWorkProduct, NativeWorkAdvice, NativeWorkClaim, WorkRefusal,
};
use harw_core::session::{AgentSession, TurnHandle};
use harw_job_runtime::{JobKind, JobScope, LeaseToken, StoredJob};
use harw_native_model_bridge::session_context::{
    ContextAdmission,
    round::{RoundFence, WorkRound},
};
use harw_native_model_bridge::work_state::history_allows_advice;
use harw_ops::work_driver::{
    AdmittedPlanBaseline, WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND,
    WorkDriverJobInput,
};
use harw_plan::{
    Plan,
    goal::{Goal, GoalId, GoalStatus},
};
use harw_plan_bridge::{
    native_work_state::{HistoricalCheck, read_claimed_work_fence},
    work_driver::{WorkDriveInput, WorkDrivePlan},
};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant};

type AbortProbe = Arc<dyn Fn() -> bool + Send + Sync>;

// Exact journal projection and commitment, never serialized or sent to the model.
type ReviewHistory = (Vec<HistoricalCheck>, ContentDigest);

mod hosted;
pub use hosted::HostedTurnOwner;
#[cfg(feature="native-command-evidence")]
pub use hosted::CommandEvidenceSelection;
pub use hosted::relations;
#[cfg(all(unix,any(feature="native-local-goal-history",feature="native-local-plan-history")))]
pub use hosted::history;

/// Non-wire correlation only. The lease field is the token's endpoint commitment.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnBinding {
    pub admission: ContextAdmission,
    pub work_id: WorkId,
    pub scope: JobScope,
    pub lease: ContentDigest,
    /// One-based attempt and exact durable snapshot admitted by the host.
    /// Even a same-token renewal invalidates this observation.
    pub attempt: NonZeroU32,
    pub job_revision: NonZeroU64,
    pub goal_id: GoalId,
    pub goal_revision: NonZeroU64,
    pub plan: AdmittedPlanBaseline,
    /// Independent host grant deadline, never inferred from lease TTL.
    pub expires_at: Timestamp,
    pub owner_generation: NonZeroU64,
    pub turn_revision: ContentDigest,
}

impl TurnBinding {
    // Use the same attempt predicate as the store's endpoint gate. Read only.
    // No lease renewal or record lock is needed for an observation.
    fn live_job(&self, jobs: &JobStore, token: &LeaseToken) -> Option<StoredJob> {
        let row = jobs.get(&self.work_id).ok()?;
        let now = Timestamp::now();
        (row.job.id == self.work_id
            && row.scope == self.scope
            && row.submitted_at <= now
            && row.admits_endpoint_attempt(self.attempt.get(), token.epoch, self.lease, now)
            && row.lease.as_ref().is_some_and(|lease| {
                lease.matches_token(token) && lease.acquired_at <= now && lease.heartbeat_at <= now
            })
            && row.revision == self.job_revision.get()
            && row.revision != u64::MAX
            && matches!(&row.job.kind, JobKind::Custom(name) if name == WORK_DRIVER_JOB_KIND)
            && row.job.budget.check(&row.job.usage).is_ok()
            && !crate::chat_work_driver::remaining_wall(&row).is_zero()
            && now < self.expires_at)
            .then_some(row)
    }
}

// Compare the advisory snapshot to the same ceilings as the live driver.
// The durable row preserves omission. Only the worker's existing policy
// resolves an omitted wall/token cap for the immutable planning input.
fn review_resources_match(
    row: &StoredJob, job: &WorkDriverJobInput, input: &WorkDriveInput<'_>,
) -> bool {
    use harw_agent_dsl::ir_v2::WorkDriverSpec;

    let spec = &job.spec;
    // The driver's compatibility conversion clamps old zero values. A
    // reviewed job must already declare valid bounds before conversion.
    if !(1..=WorkDriverSpec::MAX_ITERATIONS).contains(&spec.max_iterations)
        || !(1..=WorkDriverSpec::MAX_ATTEMPTS_PER_WORKER).contains(&spec.max_attempts_per_worker)
        || !(1..=WorkDriverSpec::MAX_PARALLEL_WORKERS).contains(&spec.max_parallel_workers)
        || !(1..=spec.max_iterations).contains(&spec.stall_iterations)
        || spec.worker_role.trim().is_empty()
    {
        return false;
    }
    let limits = crate::job_worker::limits_from_spec(spec);
    let wall = match spec.wall_budget_secs {
        Some(seconds) => {
            let Ok(seconds) = i64::try_from(seconds) else { return false };
            if seconds <= 0 || limits.wall_budget.whole_seconds() != seconds {
                return false;
            }
            Some(SignedDuration::from_secs(seconds))
        }
        None => None,
    };
    // Both conversions preserve nanoseconds and reject negative usage.
    // A subsecond debit cannot disappear by rounding to policy seconds.
    let Ok(stored_wall) = std::time::Duration::try_from(row.job.usage.wall) else {
        return false;
    };
    let Ok(elapsed) = std::time::Duration::try_from(input.now - input.usage.started_at) else {
        return false;
    };
    // RunMemory starts at the durable submission, including any queue
    // time and earlier attempts. A later claim cannot reset that clock.
    // In-flight charges can legitimately exceed the last durable debit.
    let Some(lease) = row.lease.as_ref() else { return false };
    if input.usage.started_at.unix_timestamp_nanos() != row.submitted_at.as_nanosecond()
        || input.now.unix_timestamp_nanos() < lease.acquired_at.as_nanosecond()
        || input.now.unix_timestamp_nanos() > Timestamp::now().as_nanosecond()
        || !harw_plan_bridge::work_driver::WorkDriver::has_review_budget(input)
    {
        return false;
    }
    input.limits == limits
        && row.job.budget.max_tokens == spec.token_budget
        && row.job.budget.max_wall == wall
        && elapsed >= stored_wall
        && input.usage.tokens_used >= row.job.usage.tokens
        && input.usage.tokens_used < limits.token_budget
        && input.now - input.usage.started_at < limits.wall_budget
        && input.iteration < limits.max_iterations
        && input.worker_role.unwrap_or(harw_plan_bridge::DEFAULT_WORKER_ROLE)
            == spec.worker_role.trim()
}

/// Trusted, claim-specific session host. Never implement this with cached
/// enqueue arguments or model input. Each current() must authenticate the
/// exact turn-to-job grant, cancellation, budget, route and admitted mounts.
/// Return None if no consistent read is possible. Rotate generation on any
/// regrant, restart, migration or remount, and revision on ledger changes.
/// Revoke and stop the old claim before replacement, even between rounds.
///
/// The driver must retain the originating running session and handle, and
/// join its authenticated execution admission to the exact approved work
/// at enqueue and again at claim. A session epoch, activity counts and a
/// token-keyed cancellation registry cannot reconstruct that association.
/// No detached worker implements this interface.
pub trait TurnOwner: Sync {
    /// A hosted owner pins its exact in-process references as well as IDs.
    fn take_advice(&self, jobs: &JobStore) -> bool;
    /// Preserve diagnostic fixture implementations; the actual hosted owner
    /// overrides this with exact original WorkTurn purpose/pins and readback.
    fn take_admitted_product(&self,jobs:&JobStore,product:&LinkedWorkProduct,bound:&TurnBinding)->bool {
        self.admits_product(product,bound) && self.take_advice(jobs)
    }
    fn admits_session(&self, session: &AgentSession) -> bool;
    /// Read the authenticated consumer artifact independently of the pack.
    fn artifact(&self) -> Option<harw_agent_artifact::ArtifactDigest>;

    /// Legacy hosts cannot approve subsequent journal revisions.
    fn admits_product(&self, _product: &LinkedWorkProduct, bound: &TurnBinding) -> bool {
        bound.job_revision.get() == 1
    }
    fn current(&self) -> Option<TurnBinding>;
    /// Fresh, scoped store read under the same owner admission.
    fn latest(&self) -> Option<(Goal, Plan)>;
}

/// The underlying model cannot be extracted or reused as a job-only advisor.
pub struct NativeTurnClaim<'a> {
    bound: TurnBinding,
    owner: &'a dyn TurnOwner,
    jobs: &'a JobStore,
    token: &'a LeaseToken,
    claim: NativeWorkClaim,
}

impl<'a> NativeTurnClaim<'a> {
    /// Only the owner host can provide the loader. Never resolve a missing
    /// factory from ambient CLI state. Loading is deferred to step admission.
    ///
    /// # Errors
    /// Missing grant, mismatched lease or no linked factory.
    pub fn bind(
        owner: &'a dyn TurnOwner,
        jobs: &'a JobStore,
        token: &'a LeaseToken,
        product: Option<LinkedWorkProduct>,
    ) -> Result<Self, WorkRefusal> {
        let product = product.ok_or(WorkRefusal::Denied)?;
        if product.guard != harw_agent_compiler::model_pack::WorkGuard::HostedTurnV1 {
            return Err(WorkRefusal::Denied);
        }
        product.check_live().map_err(WorkRefusal::Model)?;
        let bound = owner.current().ok_or(WorkRefusal::Denied)?;
        if !owner.admits_product(&product, &bound)
            || owner.artifact() != Some(product.owner)
            || bound.work_id != token.work_id
            || token.nonce.trim().is_empty()
            || bound.lease != token.endpoint_commitment()
            || bound.admission.scope().as_bytes() == &[0; 32]
            || bound.turn_revision.as_bytes() == &[0; 32]
            || bound.scope.tenant().as_str().trim().is_empty()
            || bound.scope.workspace().as_str().trim().is_empty()
            || bound.live_job(jobs, token).is_none()
            || owner.current().as_ref() != Some(&bound)
            || Timestamp::now() >= bound.expires_at
            || !owner.take_admitted_product(jobs,&product,&bound)
        {
            return Err(WorkRefusal::Denied);
        }
        Ok(Self {
            bound,
            owner,
            jobs,
            token,
            claim: NativeWorkClaim::new(product),
        })
    }

    #[must_use]
    pub fn status(&self) -> ClaimStatus {
        self.claim.status()
    }

    /// Permanently retire this association and cancel any active inference.
    ///
    /// # Errors
    /// Propagates a native shutdown failure.
    pub fn stop(&self) -> Result<(), Error> {
        self.claim.stop()
    }

    /// Exactly one deterministic decision, with an independent review hint.
    /// Immediate consumption only. Across an await use `step_pending` and
    /// `PendingTurnReview::readback`. Neither authorizes any effect.
    ///
    /// # Errors
    /// Any failed round retires the binding. A busy caller cannot displace
    /// the active one. Never retry a refusal through a weaker admission.
    pub fn step(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        // WorkRound performs the final live read after planning. No handoff
        // here, so preserve the single exclusive section for immediate use.
        self.step_pending(session, handle, input, plan)
            .map(|review| review.output)
    }

    /// Keep both outputs opaque until the owner consumes them after a wait.
    /// No lock is held across the handoff.
    ///
    /// # Errors
    /// Same admission and retirement rules as `step`.
    pub fn step_pending(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<PendingTurnReview<'_, 'a>, WorkRefusal> {
        self.claim.exclusive(|| {
            // This deadline begins before source reads or cold model load.
            // A lease renewal is a different admitted row, not more time for
            // this immutable review.
            let abort = self.round_abort(session, handle)?;
            if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
            let (expected, history) = self.read(session, handle, input, plan)?;
            // The same four labels could result from a different sequence
            // of runs. Fence the exact journal as well as its projection.
            let read = || {
                if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
                let (live, observed) = self.read(session, handle, input, plan)?;
                if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
                if live != expected || observed != history {
                    return Err(WorkRefusal::Stale);
                }
                Ok(live)
            };
            // Skip a deterministically inadmissible hint before activation.
            // There is no unassisted retry after a load or inference refusal.
            let model = if history_allows_advice(input, plan, &history.0)? {
                Some(self.claim.model_for(input, plan, || Ok(read()?.claim))?)
            } else {
                None
            };
            let round = WorkRound {
                admission: &self.bound.admission,
                session,
                handle,
                expected,
            };
            let engine_abort = abort.clone();
            let (decision, hint) = round.step_with_history_cancellable(
                model, input, plan, &history.0, |_| read(), move || engine_abort(),
            )?;
            read()?;
            Ok(PendingTurnReview {
                turn: self,
                expected,
                history,
                abort,
                output: (decision, hint),
            })
        })
    }

    /// Capture only the stop signal and the strictest remaining deadline.
    /// No source, job token, approval data or durable-store reads occur on
    /// the engine thread via this closure. Revocation/row changes still need
    /// the mandatory full readback; a deadline cannot renew a lease.
    fn round_abort(&self, session: &AgentSession, handle: &TurnHandle)
        -> Result<AbortProbe, WorkRefusal>
    {
        let start = Instant::now();
        let now = Timestamp::now();
        let row = self.bound.live_job(self.jobs, self.token).ok_or(WorkRefusal::Stale)?;
        if now < row.submitted_at { return Err(WorkRefusal::Stale); }
        let lease = row.lease.as_ref().ok_or(WorkRefusal::Stale)?;
        let expires = self.bound.expires_at.min(lease.expires_at);
        let allowed = Duration::try_from(expires.duration_since(now))
            .map_err(|_| WorkRefusal::Stale)?
            .min(harw_ops::work_driver::remaining_wall_at(&row, now));
        if allowed.is_zero() { return Err(WorkRefusal::Stale); }
        let deadline = start.checked_add(allowed).ok_or(WorkRefusal::Denied)?;
        // HostedTurnOwner requires the original running control. Diagnostic
        // fixture owners without a control still have the same claim deadline.
        let turn = session.native_turn_abort_probe(handle);
        Ok(Arc::new(move || Instant::now() >= deadline || Timestamp::now() >= expires
            || turn.as_ref().is_some_and(|probe| probe())))
    }

    fn read(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<(RoundFence, ReviewHistory), WorkRefusal> {
        self.claim.check_open()?;
        let b = &self.bound;
        let session_scope = b.admission.scope();
        if self.owner.artifact() != Some(self.claim.product.owner)
            || !self.owner.admits_session(session)
            || self.owner.current().as_ref() != Some(b)
            || ContextAdmission::new(session_scope, session, handle).as_ref() != Some(&b.admission)
        {
            return Err(WorkRefusal::Stale);
        }
        let registered_tools = harw_core::turn_loop::capabilities::registered_tool_revision(session)
            .map_err(|_| WorkRefusal::Denied)?;
        let activity = session
            .native_context_activity(handle)
            .ok_or(WorkRefusal::Denied)?;
        let claim = read_claimed_work_fence(
            self.jobs,
            self.token,
            &b.scope,
            input,
            plan,
            || self.owner.current().as_ref() == Some(b) && self.matches_job(input, plan),
            || self.owner.latest(),
        )
        .map_err(WorkRefusal::Projection)?;
        let row = b.live_job(self.jobs, self.token).ok_or(WorkRefusal::Stale)?;
        let history = harw_ops::work_driver::observations::claimed_history(
            self.jobs, &row, self.token, input.goal, plan,
        ).ok_or(WorkRefusal::Denied)?;
        if !self.owner.admits_product(&self.claim.product, b)
            || history.1.as_bytes() == &[0; 32] || self.owner.artifact() != Some(self.claim.product.owner)
            || claim.lease != b.lease
            || session.native_context_activity(handle) != Some(activity)
            || self.owner.current().as_ref() != Some(b)
            || b.live_job(self.jobs, self.token).as_ref() != Some(&row)
        {
            return Err(WorkRefusal::Stale);
        }
        self.claim.check_open()?;
        Ok((RoundFence {
            session_scope,
            owner_generation: b.owner_generation,
            turn_revision: b.turn_revision,
            registered_tools,
            activity,
            claim,
        }, history))
    }

    // Only direct, tenant-bound, goal-based WorkDriver admissions are supported.
    // read_claimed_work_fence separately checks lease, cancellation and source.
    fn matches_job(&self, input: &WorkDriveInput<'_>, plan: &Plan) -> bool {
        let Some(row) = self.bound.live_job(self.jobs, self.token) else {
            return false;
        };
        let Ok(job) = WorkDriverJobInput::from_job(&row) else {
            return false;
        };
        let Ok(baseline) = AdmittedPlanBaseline::capture(plan) else {
            return false;
        };
        // A live endpoint must also fall within the job's retry policy.
        // Its attempt counter is distinct from a delegated worker's chain.
        self.bound.attempt.get() <= row.job.retry.max_attempts
            && job.schema_version == WORK_DRIVER_INPUT_SCHEMA_VERSION
            && job.prerequisites.is_none()
            && review_resources_match(&row, &job, input)
            && job.tenant.as_ref() == Some(row.scope.tenant())
            && job.tenant == input.goal.tenant
            && input.goal.status == GoalStatus::Active
            && input.goal.id == self.bound.goal_id
            && input.goal.revision == self.bound.goal_revision.get()
            && baseline == self.bound.plan
            && job.goal_id == input.goal.id.as_str()
            && job.plan_id.as_deref() == Some(plan.id.as_str())
            && job.plan_revision == Some(plan.revision.value())
            && job.admitted_plan.as_ref() == Some(&baseline)
            && job
                .frozen_scope
                .as_ref()
                .is_none_or(|pin| pin.plan_revision == baseline.plan_revision)
            && !job.requested_by.trim().is_empty()
            && matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == &job.requested_by)
    }
}

/// A one-shot result tied to its exact claim. No hint or decision can be
/// extracted after a wait without another live read of the entire round.
#[must_use]
pub struct PendingTurnReview<'claim, 'host> {
    turn: &'claim NativeTurnClaim<'host>,
    expected: RoundFence,
    history: ReviewHistory,
    abort: AbortProbe,
    output: (WorkDrivePlan, Option<NativeWorkAdvice>),
}

impl PendingTurnReview<'_, '_> {
    /// Consume on the isolated work runtime. The caller must still use the
    /// normal WorkDriver gates immediately before each effect.
    ///
    /// # Errors
    /// Refuses and retires a stale or cancelled round without re-planning.
    pub fn readback(
        self,
        session: &AgentSession,
        handle: &TurnHandle,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        self.turn.claim.exclusive(|| {
            if (self.abort)() { return Err(WorkRefusal::Model(Error::Cancelled)); }
            let (current, history) = self.turn.read(session, handle, input, plan)?;
            if (self.abort)() { return Err(WorkRefusal::Model(Error::Cancelled)); }
            if current != self.expected || history != self.history {
                return Err(WorkRefusal::Stale);
            }
            Ok(self.output)
        })
    }
}
