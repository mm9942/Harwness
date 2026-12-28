//! Records only the direct, explicitly revision-pinned Goal path. The
//! operation has already succeeded. This observation cannot schedule work.
use super::*;
use harw_job_runtime::JobClaim;
use harw_plan::goal::Goal;

/// Non-wire admission kept on the executing control. No public constructor.
pub struct ApprovedWork {
    jobs: Arc<JobStore>,
    goals: Arc<dyn GoalStore>,
    plans: Arc<dyn PlanStore>,
    admitted: StoredJob,
    goal_revision: u64,
}

impl ApprovedWork {
    pub(super) fn capture(
        ctx: &OpContext,
        arguments: &serde_json::Value,
        admitted: StoredJob,
        input: &WorkDriverJobInput,
        goal_revision: u64,
    ) -> Option<Self> {
        let args: WorkDriverEnqueueArgs = serde_json::from_value(arguments.clone()).ok()?;
        let caller = ctx.service::<Arc<WorkDriverCaller>>()?;
        let spec = narrow_spec(&caller.spec, &args.overrides.unwrap_or_default()).ok()?;
        if args.plan_target.is_some()
            || args.reviewed_plan_digest.is_some()
            || args.expected_goal_revision != Some(goal_revision)
            || args.goal_id.as_deref()? != input.goal_id
            || args.plan_id.as_deref()? != input.plan_id.as_deref()?
            || args.frozen_scope.as_ref()? != input.frozen_scope.as_ref()?
            || args.frozen_scope.as_ref()?.scope_summary.trim().is_empty()
            || serde_json::to_value(spec).ok()? != serde_json::to_value(&input.spec).ok()?
            || ctx.tenant()? != admitted.scope.tenant()
            || input.tenant.as_ref() != ctx.tenant()
            || input.prerequisites.is_some()
            || admitted.input != serde_json::to_value(input).ok()?
            || !matches!(&admitted.job.kind, JobKind::Custom(kind) if kind == WORK_DRIVER_JOB_KIND)
        {
            return None;
        }
        let work = Self {
            jobs: ctx.service::<Arc<JobStore>>()?.clone(),
            goals: ctx.goal_store()?,
            plans: ctx.plan_store()?,
            admitted,
            goal_revision,
        };
        work.latest()?;
        Some(work)
    }

    /// Require the same store instance as the enqueue. No alternate mounts.
    #[must_use]
    pub fn owns_store(&self, jobs: &JobStore) -> bool {
        std::ptr::eq(jobs, self.jobs.as_ref())
    }

    /// Check the exact first Ready -> Running transition using the *issued*
    /// claim. No renewal, recovery or same-worker reattachment is admissible.
    #[must_use]
    pub fn claimed(&self, claim: &JobClaim) -> Option<StoredJob> {
        let row = self.jobs.get(&self.admitted.job.id).ok()?;
        let now = Timestamp::now();
        if !first_claim(&self.admitted, &row, claim, now)
            || self
                .jobs
                .has_work_driver_launch_metadata(&row.job.id)
                .ok()?
        {
            return None;
        }
        Some(row)
    }

    /// Read both current stores through the original tenant view and require
    /// the approved graph to remain retrievable from committed history.
    #[must_use]
    pub fn latest(&self) -> Option<(Goal, Plan)> {
        let row = &self.admitted;
        if self
            .jobs
            .has_work_driver_launch_metadata(&row.job.id)
            .ok()?
        {
            return None;
        }
        let input = WorkDriverJobInput::from_job(row).ok()?;
        let tenant = Some(row.scope.tenant().clone());
        let goal = ScopedGoalStore::new(self.goals.as_ref(), tenant.clone())
            .current()
            .ok()?;
        let plans = ScopedPlanStore::new(self.plans.as_ref(), tenant.clone());
        let plan = plans.current().ok()?;
        let baseline = input.admitted_plan.as_ref()?;
        if goal.status != GoalStatus::Active
            || goal.tenant != tenant
            || plan.tenant != tenant
            || goal.revision != self.goal_revision
            || goal.id.as_str() != input.goal_id
            || goal.plan_id.as_ref() != Some(&plan.id)
            || goal.plan_revision != Some(plan.revision)
            || plan.goal_id.as_deref() != Some(goal.id.as_str())
            || AdmittedPlanBaseline::capture(&plan).ok()? != *baseline
        {
            return None;
        }
        pinned_graph(&plans, &row.job.id, baseline)?;
        Some((goal, plan))
    }
}

pub(super) fn first_claim(
    ready: &StoredJob,
    live: &StoredJob,
    claim: &JobClaim,
    now: Timestamp,
) -> bool {
    if ready.job.state != JobState::Ready
        || ready.job.attempts != 0
        || ready.lease_epoch != 0
        || ready.lease.is_some()
        || ready.revision != 0
        || live.revision != 1
        || claim.job != live.job
        || claim.scope != live.scope
        || claim.lease.token() != claim.token
        || claim.lease.holder.trim().is_empty()
        || claim.token.nonce.trim().is_empty()
        || claim.lease.acquired_at < ready.not_before
        || claim.lease.acquired_at > now
        || claim.lease.acquired_at != claim.lease.heartbeat_at
        || !live.admits_endpoint_attempt(1, 1, claim.token.endpoint_commitment(), now)
    {
        return false;
    }
    // Only these fields are changed by harw_job_store::mechanics::claim.
    let mut expected = ready.clone();
    expected.job.state = JobState::Running;
    expected.job.updated_at = claim.lease.acquired_at;
    expected.lease_epoch = claim.lease.epoch;
    expected.lease = Some(claim.lease.clone());
    expected.revision = live.revision;
    expected == *live
}
