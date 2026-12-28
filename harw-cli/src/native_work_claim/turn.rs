//! Combined entry for an in-process CLI owner on its isolated work runtime.
//! Use this *instead of* pre-planning a round. The detached job worker lacks
//! the originating session grant and must never manufacture one from a job,
//! a chat alias, a worker turn or the presence of the linked factory.

use super::{
    ClaimStatus, CompiledWorkFactory, Error, NativeWorkAdvice, NativeWorkClaim, WorkRefusal,
};
use harw_core::session::{AgentSession, TurnHandle};
use harw_job_runtime::{JobKind, JobScope, LeaseToken, StoredJob};
use harw_native_model_bridge::session_context::{
    ContextAdmission,
    round::{RoundFence, WorkRound},
};
use harw_ops::work_driver::{
    AdmittedPlanBaseline, WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND,
    WorkDriverJobInput,
};
use harw_plan::{
    Plan,
    goal::{Goal, GoalId, GoalStatus},
};
use harw_plan_bridge::{
    native_work_state::read_claimed_work_fence,
    work_driver::{WorkDriveInput, WorkDrivePlan},
};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, ContentDigest, WorkId};
use jiff::Timestamp;

use std::num::{NonZeroU32, NonZeroU64};

mod hosted;
pub use hosted::HostedTurnOwner;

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
    fn take_advice(&self, _jobs: &JobStore) -> bool {
        true
    }
    fn admits_session(&self, _session: &AgentSession) -> bool {
        true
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
        factory: Option<CompiledWorkFactory>,
    ) -> Result<Self, WorkRefusal> {
        let factory = factory.ok_or(WorkRefusal::Denied)?;
        let bound = owner.current().ok_or(WorkRefusal::Denied)?;
        if bound.work_id != token.work_id
            || token.nonce.trim().is_empty()
            || bound.lease != token.endpoint_commitment()
            || bound.admission.scope().as_bytes() == &[0; 32]
            || bound.turn_revision.as_bytes() == &[0; 32]
            || bound.scope.tenant().as_str().trim().is_empty()
            || bound.scope.workspace().as_str().trim().is_empty()
            || bound.live_job(jobs, token).is_none()
            || owner.current().as_ref() != Some(&bound)
            || Timestamp::now() >= bound.expires_at
            || !owner.take_advice(jobs)
        {
            return Err(WorkRefusal::Denied);
        }
        Ok(Self {
            bound,
            owner,
            jobs,
            token,
            claim: NativeWorkClaim::new(factory),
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
            let read = || self.read(session, handle, input, plan);
            let expected = read()?;
            let model = self.claim.model_for(input, plan, || {
                let live = read()?;
                if live != expected {
                    return Err(WorkRefusal::Stale);
                }
                Ok(live.claim)
            })?;
            let round = WorkRound {
                admission: &self.bound.admission,
                session,
                handle,
                expected,
            };
            let output = round.step(Some(model), input, plan, |_| read())?;
            Ok(PendingTurnReview {
                turn: self,
                expected,
                output,
            })
        })
    }

    fn read(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<RoundFence, WorkRefusal> {
        self.claim.check_open()?;
        let b = &self.bound;
        let session_scope = b.admission.scope();
        if !self.owner.admits_session(session)
            || self.owner.current().as_ref() != Some(b)
            || ContextAdmission::new(session_scope, session, handle).as_ref() != Some(&b.admission)
        {
            return Err(WorkRefusal::Stale);
        }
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
        if claim.lease != b.lease
            || session.native_context_activity(handle) != Some(activity)
            || self.owner.current().as_ref() != Some(b)
            || b.live_job(self.jobs, self.token).is_none()
        {
            return Err(WorkRefusal::Stale);
        }
        self.claim.check_open()?;
        Ok(RoundFence {
            session_scope,
            owner_generation: b.owner_generation,
            turn_revision: b.turn_revision,
            activity,
            claim,
        })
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
        job.schema_version == WORK_DRIVER_INPUT_SCHEMA_VERSION
            && job.prerequisites.is_none()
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
            if self.turn.read(session, handle, input, plan)? != self.expected {
                return Err(WorkRefusal::Stale);
            }
            Ok(self.output)
        })
    }
}
