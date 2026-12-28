//! Combined entry for an in-process CLI owner on its isolated work runtime.
//! Use this *instead of* pre-planning a round. The detached job worker lacks
//! the originating session grant and must never manufacture one from a job,
//! a chat alias, a worker turn or the presence of the linked factory.

use super::{ClaimStatus, CompiledWorkFactory, Error, NativeWorkAdvice, NativeWorkClaim, WorkRefusal};
use harw_core::session::{AgentSession, TurnHandle};
use harw_job_runtime::{JobKind, JobScope, LeaseToken};
use harw_native_model_bridge::session_context::{
    ContextAdmission,
    round::{RoundFence, WorkRound},
};
use harw_ops::work_driver::{
    AdmittedPlanBaseline, WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND, WorkDriverJobInput,
};
use harw_plan::{Plan, goal::{Goal, GoalStatus}};
use harw_plan_bridge::{
    native_work_state::read_claimed_work_fence,
    work_driver::{WorkDriveInput, WorkDrivePlan},
};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, ContentDigest, WorkId};
use std::num::NonZeroU64;

/// Non-wire correlation only. The lease field is the token's endpoint commitment.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnBinding {
    pub admission: ContextAdmission,
    pub work_id: WorkId,
    pub scope: JobScope,
    pub lease: ContentDigest,
    pub owner_generation: NonZeroU64,
    pub turn_revision: ContentDigest,
}

/// Trusted, claim-specific session host. Never implement this with cached
/// enqueue arguments or model input. Each current() must authenticate the
/// exact turn-to-job grant, cancellation, budget, route and admitted mounts.
/// Return None if no consistent read is possible. Rotate generation on any
/// regrant, restart, migration or remount, and revision on ledger changes.
/// Revoke and stop the old claim before replacement, even between rounds.
pub trait TurnOwner: Sync {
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
    /// Prefer the host's linked factory, otherwise use the existing embedded
    /// entrypoint's factory. Neither path loads anything until step admission.
    ///
    /// # Errors
    /// Missing grant, mismatched lease or no linked factory.
    pub fn bind(
        owner: &'a dyn TurnOwner,
        jobs: &'a JobStore,
        token: &'a LeaseToken,
        factory: Option<CompiledWorkFactory>,
    ) -> Result<Self, WorkRefusal> {
        let bound = owner.current().ok_or(WorkRefusal::Denied)?;
        if bound.work_id != token.work_id
            || bound.lease != token.endpoint_commitment()
            || bound.admission.scope().as_bytes() == &[0; 32]
            || bound.turn_revision.as_bytes() == &[0; 32]
        {
            return Err(WorkRefusal::Denied);
        }
        let factory = factory.or_else(crate::native_work_model_entry::factory)
            .ok_or(WorkRefusal::Denied)?;
        Ok(Self { bound, owner, jobs, token, claim: NativeWorkClaim::new(factory) })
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
    /// Neither authorizes execution. Recheck authority before any effect.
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
            let round = WorkRound { admission: &self.bound.admission, session, handle, expected };
            round.step(Some(model), input, plan, |_| read())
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
        if self.owner.current().as_ref() != Some(b)
            || ContextAdmission::new(session_scope, session, handle).as_ref() != Some(&b.admission)
        {
            return Err(WorkRefusal::Stale);
        }
        let activity = session.native_context_activity(handle).ok_or(WorkRefusal::Denied)?;
        let claim = read_claimed_work_fence(
            self.jobs, self.token, &b.scope, input, plan,
            || self.owner.current().as_ref() == Some(b) && self.matches_job(input, plan),
            || self.owner.latest(),
        ).map_err(WorkRefusal::Projection)?;
        if claim.lease != b.lease || self.owner.current().as_ref() != Some(b) {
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
        let Ok(row) = self.jobs.get(&self.bound.work_id) else { return false };
        if row.scope != self.bound.scope || row.job.id != self.bound.work_id
            || !matches!(&row.job.kind, JobKind::Custom(name) if name == WORK_DRIVER_JOB_KIND)
        {
            return false;
        }
        let Ok(job) = WorkDriverJobInput::from_job(&row) else { return false };
        let Ok(baseline) = AdmittedPlanBaseline::capture(plan) else { return false };
        job.schema_version == WORK_DRIVER_INPUT_SCHEMA_VERSION
            && job.prerequisites.is_none()
            && job.tenant.as_ref() == Some(row.scope.tenant())
            && job.tenant == input.goal.tenant
            && input.goal.status == GoalStatus::Active
            && job.goal_id == input.goal.id.as_str()
            && job.plan_id.as_deref() == Some(plan.id.as_str())
            && job.plan_revision == Some(plan.revision.value())
            && job.admitted_plan.as_ref() == Some(&baseline)
            && job.frozen_scope.as_ref().is_none_or(|pin| pin.plan_revision == baseline.plan_revision)
            && !job.requested_by.trim().is_empty()
            && matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == &job.requested_by)
    }
}
