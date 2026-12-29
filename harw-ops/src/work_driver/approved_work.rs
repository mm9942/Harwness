//! Records only the direct, explicitly revision-pinned Goal path. The
//! operation has already succeeded. This observation cannot schedule work.
use super::*;
use harw_job_runtime::JobClaim;
use harw_plan::goal::Goal;
use harw_session_store::job_store::{DriverJournalPin, DriverObservation};
use std::sync::OnceLock;

/// Non-wire admission kept on the executing control. No public constructor.
pub struct ApprovedWork {
    jobs: Arc<JobStore>,
    goals: Arc<dyn GoalStore>,
    plans: Arc<dyn PlanStore>,
    admitted: StoredJob,
    goal_revision: u64,
    first: Arc<OnceLock<(StoredJob, Arc<DriverJournalPin>)>>,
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
        let jobs = ctx.service::<Arc<JobStore>>()?.clone();
        // observe_enqueue verifies the hosted human response both before
        // and after capture. A discarded capture drops the only strong
        // observer. No command, lease or new right is issued by this watch.
        let first = if args.hosted_review.is_some() {
            jobs.watch_driver_start(&admitted)?
        } else {
            Arc::new(OnceLock::new())
        };
        let work = Self {
            jobs,
            goals: ctx.goal_store()?,
            plans: ctx.plan_store()?,
            admitted,
            goal_revision,
            first,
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

    /// Called only on the owning control after its independent live checks.
    /// The ordinary first-claim accessor remains read-only. This association
    /// cannot be recreated from a claim after even one renewal.
    #[must_use]
    pub fn pin_first_claim(&self, claim: &JobClaim) -> Option<StoredJob> {
        let first = self.claimed(claim)?;
        self.latest()?;
        let pin = self.jobs.pin_driver_first_claim(&first)?;
        let (saved, trace) = self.first.get_or_init(|| (first.clone(), Arc::clone(&pin)));
        if *saved != first || !Arc::ptr_eq(trace, &pin) || self.claimed(claim)? != first {
            return None;
        }
        Some(first)
    }

    /// A continuity check, never a new admission. Callers must still prove
    /// the original turn, active approval and authorized observation set.
    /// The original claim deadline also bounds all continued observations.
    #[must_use]
    pub fn continued(
        &self, claim: &JobClaim, expected: &[DriverObservation],
    ) -> Option<StoredJob> {
        let (first, pin) = self.first.get()?;
        if expected.is_empty() || !first_claim(&self.admitted, first, claim, Timestamp::now()) {
            return None;
        }
        self.latest()?;
        let row = self.jobs.continued_driver_row(&self.admitted.job.id, pin, expected)?;
        let lease = claim.token.endpoint_commitment();
        if !first_claim(&self.admitted, first, claim, Timestamp::now())
            || !row.admits_endpoint_attempt(1, 1, lease, Timestamp::now())
            || !row.lease.as_ref()?.matches_token(&claim.token)
            || !expected.iter().enumerate().all(|(index, item)|
                item.epoch == 1 && item.attempt == 1 && item.lease == lease
                    && u64::try_from(index).ok().and_then(|i| i.checked_add(2)) == Some(item.revision))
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
            || !confirmed_work_plan(&plans, &plan)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_plan::goal::{GoalAction, GoalId};
    use harw_plan::{FilePlanStore, InMemoryGoalStore, PlanAction, PlanId};
    use harw_session_store::job_store::ClaimRequest;
    use harw_types::WorkspaceId;

    #[test]
    fn continuation_requires_a_live_first_pin_and_the_complete_original_journal() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("home"))?;
        let jobs = Arc::new(JobStore::new(home.path()));
        let plans = Arc::new(FilePlanStore::new(&home.path().join("plans")).map_err(ctx("plans"))?);
        let id = PlanId::new("source");
        let tenant = TenantId::from_str("tenant");
        plans.create_for_tenant(id.clone(), "original".into(), Some(tenant.clone()), "test")
            .map_err(ctx("create"))?;
        plans.apply(PlanAction::BindGoal { goal_id: "original".into() }, "test")
            .map_err(ctx("bind"))?;
        let plan = plans.current().map_err(ctx("snapshot"))?;
        let goals = Arc::new(InMemoryGoalStore::default());
        let goal = Goal {
            id: GoalId::new("original"), revision: 0, statement: "original".into(),
            non_goals: vec![], invariants: vec![], constraints: vec![], open_questions: vec![],
            status: GoalStatus::Active, plan_id: Some(id.clone()), plan_revision: Some(plan.revision),
            evidence: vec![], created_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_at: time::OffsetDateTime::UNIX_EPOCH, tenant: Some(tenant.clone()),
            acceptance_criteria: vec![],
        };
        goals.apply(GoalAction::Set { goal }, "human:test").map_err(ctx("goal"))?;
        let input = WorkDriverJobInput {
            schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
            goal_id: "original".into(), plan_id: Some(id.as_str().into()),
            plan_revision: Some(plan.revision.value()),
            admitted_plan: Some(AdmittedPlanBaseline::capture(&plan).map_err(ctx("baseline"))?),
            prerequisites: None, orchestrator_role: "driver".into(), requested_by: "owner".into(),
            spec: WorkDriverSpec {
                max_iterations: 2, max_parallel_workers: 1, max_attempts_per_worker: 1,
                stall_iterations: 1, worker_role: "analyst".into(), judge_role: None,
                verify: vec![], token_budget: Some(1000), wall_budget_secs: None,
            },
            frozen_scope: Some(FrozenPlanScope {
                plan_revision: plan.revision.value(), scope_summary: "original".into(),
            }),
            tenant: Some(tenant.clone()),
        };
        let now = Timestamp::now();
        let mut job = Job::new(WorkId::new(), JobKind::Custom(WORK_DRIVER_JOB_KIND.into()),
            Budget::unbounded(), RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0,
                SignedDuration::ZERO).map_err(ctx("retry"))?, now);
        job.mark_ready(now).map_err(ctx("ready"))?;
        let admitted = StoredJob {
            job, input: serde_json::to_value(&input).map_err(ctx("input"))?,
            scope: JobScope::new(tenant, WorkspaceId::from_str("ws"),
                ApprovalActor::Operator { id: "owner".into() }),
            submitted_at: now, not_before: now, lease: None, lease_epoch: 0, completion: None,
            cancellation: None, revision: 0, trace: None,
        };
        jobs.admit(&admitted).map_err(ctx("admit"))?;
        let claim = jobs.claim_exact(&admitted, &ClaimRequest {
            worker_id: "worker".into(), lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        }).map_err(ctx("claim"))?;
        let control = || ApprovedWork {
            jobs: Arc::clone(&jobs), goals: goals.clone(), plans: plans.clone(),
            admitted: admitted.clone(), goal_revision: goals.revision(), first: Arc::new(OnceLock::new()),
        };
        let original = control();
        let unpinned = control();
        assert!(unpinned.claimed(&claim).is_some());
        let first = original.pin_first_claim(&claim).ok_or(TestError::Missing("first claim"))?;
        assert_eq!(first.revision, 1);
        assert!(original.continued(&claim, &[]).is_none());
        let mut prior = Vec::new();
        for payload in [b"one", b"two"] {
            jobs.append_driver_observation(&claim.token, payload, |_| Ok(())).map_err(ctx("append"))?;
            let row = jobs.get(&admitted.job.id).map_err(ctx("read"))?;
            let entries = jobs.driver_observations(&row).map_err(ctx("journal"))?;
            assert!(original.claimed(&claim).is_none());
            assert!(unpinned.pin_first_claim(&claim).is_none());
            assert!(unpinned.continued(&claim, &entries).is_none());
            assert!(original.continued(&claim, &prior).is_none());
            assert_eq!(original.continued(&claim, &entries), Some(row));
            let mut forged = entries.clone();
            forged.first_mut().ok_or(TestError::Missing("observation"))?.payload.push(1);
            assert!(original.continued(&claim, &forged).is_none());
            let mut foreign = claim.clone();
            foreign.token.nonce.push('x');
            assert!(original.continued(&foreign, &entries).is_none());
            prior = entries;
        }
        plans.apply(PlanAction::Inspect, "test").map_err(ctx("new revision"))?;
        assert!(original.continued(&claim, &prior).is_none());
        Ok(())
    }
}
