//! Records only the direct, explicitly revision-pinned Goal path. The
//! operation has already succeeded. This observation cannot schedule work.
use super::*;
use harw_job_runtime::JobClaim;
use harw_plan::goal::Goal;
use harw_session_store::job_store::{DriverStartWatch, DriverObservation, IssuedWorkerClaim};

/// Non-wire admission kept on the executing control. No public constructor.
pub struct ApprovedWork {
    jobs: Arc<JobStore>,
    goals: Arc<dyn GoalStore>,
    plans: Arc<dyn PlanStore>,
    admitted: StoredJob,
    goal_revision: u64,
    first: Option<Arc<DriverStartWatch>>,
}

impl ApprovedWork {
    pub(super) fn capture(
        ctx: &OpContext,
        arguments: &serde_json::Value,
        admitted: StoredJob,
        input: &WorkDriverJobInput,
        goal_revision: u64,
        jobs: Arc<JobStore>,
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
        // observe_enqueue verifies the hosted human response both before
        // and after capture. A discarded capture drops the only strong
        // observer. No command, lease or new right is issued by this watch.
        let first = if args.hosted_review.is_some() {
            Some(jobs.watch_driver_start(&admitted)?)
        } else {
            None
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

    // Before reading any row or invoking an optional source callback,
    // verify both process-local issuance and this admission's exact identity.
    fn issued_for<'a>(&self,issued:&'a IssuedWorkerClaim)->Option<&'a JobClaim> {
        let claim=issued.claim_for(&self.jobs)?;
        (claim.job.id==self.admitted.job.id && claim.token.work_id==self.admitted.job.id
            && claim.lease.work_id==self.admitted.job.id && claim.scope==self.admitted.scope
            && claim.lease.token()==claim.token).then_some(claim)
    }

    /// Check the exact first Ready -> Running transition using the *issued*
    /// claim. No renewal, recovery or same-worker reattachment is admissible.
    #[must_use]
    pub fn claimed(&self, issued: &IssuedWorkerClaim) -> Option<StoredJob> {
        let claim=self.issued_for(issued)?;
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

    /// Recheck the first-claim pin published by the original store's Ready
    /// watch. This is not a late pin creator: even an actual issued first
    /// claim cannot replace a missing pre-claim observer. No fallback to a
    /// reconstructed or newly attached continuity chain.
    #[must_use]
    pub fn pin_first_claim(&self, issued: &IssuedWorkerClaim) -> Option<StoredJob> {
        let (saved,_pin)=self.first.as_ref()?.observed(&self.jobs,issued)?;
        let first = self.claimed(issued)?;
        if *saved != first {return None;}
        self.latest()?;
        (self.claimed(issued)?==first).then_some(first)
    }

    /// A continuity check, never a new admission. Callers must still prove
    /// the original turn, active approval and authorized observation set.
    /// The original claim deadline also bounds all continued observations.
    #[must_use]
    pub fn continued(
        &self, issued: &IssuedWorkerClaim, expected: &[DriverObservation],
    ) -> Option<StoredJob> {
        let claim=self.issued_for(issued)?;
        let (first, pin) = self.first.as_ref()?.observed(&self.jobs,issued)?;
        if expected.is_empty() || !first_claim(&self.admitted, first, claim, Timestamp::now()) {
            return None;
        }
        self.latest()?;
        let (row, first_observation_revision) = self.jobs
            .continued_driver_row_and_first_revision(&self.admitted.job.id, pin, expected)?;
        let lease = claim.token.endpoint_commitment();
        if !first_claim(&self.admitted, first, claim, Timestamp::now())
            || !row.admits_endpoint_attempt(1, 1, lease, Timestamp::now())
            || !row.lease.as_ref()?.matches_token(&claim.token)
            || !expected.iter().enumerate().all(|(index, item)|
                item.epoch == 1 && item.attempt == 1 && item.lease == lease
                    && u64::try_from(index).ok().and_then(|i| i.checked_add(first_observation_revision)) == Some(item.revision))
        {
            return None;
        }
        Some(row)
    }

    /// Recheck the exact original admitted claim or its pinned continuation.
    /// No new lease or detached model use is admitted by this source seam.
    #[cfg(unix)]
    fn history_row_current(&self,issued:&IssuedWorkerClaim,expected:&StoredJob)->bool {
        if self.issued_for(issued).is_none()
            || self.first.as_ref().and_then(|watch|watch.observed(&self.jobs,issued)).is_none()
            || expected.job.id!=self.admitted.job.id || expected.scope!=self.admitted.scope {
            return false;
        }
        if self.pin_first_claim(issued).as_ref()==Some(expected) { return true; }
        let Ok(entries)=self.jobs.driver_observations(expected) else {return false;};
        self.continued(issued,&entries).as_ref()==Some(expected)
    }

    /// Cheap independent job/lease check usable while a Goal/Plan reader
    /// holds its physical lock. Never re-enter either planning store here.
    #[cfg(unix)]
    fn history_claim_live(&self,claim:&JobClaim,expected:&StoredJob)->bool {
        let now=Timestamp::now();
        self.jobs.get(&expected.job.id).ok().as_ref()==Some(expected)
            && expected.scope==self.admitted.scope && expected.job.id==self.admitted.job.id
            && expected.lease.as_ref().is_some_and(|lease|lease.matches_token(&claim.token)
                && lease.acquired_at<=now && lease.heartbeat_at<=now && now<lease.expires_at)
            && expected.job.attempts.checked_add(1).is_some_and(|attempt|
                expected.admits_endpoint_attempt(attempt,claim.token.epoch,claim.token.endpoint_commitment(),now))
            && expected.job.budget.check(&expected.job.usage).is_ok()
            && !remaining_wall_at(expected,now).is_zero()
    }

    /// Host-only source projection on the exact approved Work's own store.
    /// The actual caller must first bind the independent Goal product, source
    /// policy, CPU reservation and original live turn. The callback must not
    /// re-enter planning storage or block. No model or authority here.
    #[cfg(unix)]
    pub fn local_goal_history(&self,issued:&IssuedWorkerClaim,expected:&StoredJob,
        limits:harw_plan::goal_history_density::GoalHistoryLimits,mut live:impl FnMut()->bool)
        ->Result<harw_plan::goal_history_density::GoalHistoryObservation,harw_plan::goal_history_density::GoalHistoryRefusal> {
        use harw_plan::goal_history_density::{GoalHistorySelection,GoalHistoryRefusal as E,goal_snapshot_digest};
        let claim=self.issued_for(issued).ok_or(E::Denied)?;
        if !limits.valid() || !live() {return Err(E::Denied);}
        if !self.history_row_current(issued,expected) || !self.history_claim_live(claim,expected) {return Err(E::Stale);}
        let (goal,plan)=self.latest().ok_or(E::Stale)?;
        let snapshot=goal_snapshot_digest(&goal).ok_or(E::Inconsistent)?;
        let plan_snapshot=harw_plan::plan_history_density::plan_snapshot_digest(&plan).ok_or(E::Inconsistent)?;
        let selection=GoalHistorySelection {id:&goal.id,tenant:goal.tenant.as_ref(),revision:goal.revision,snapshot};
        let store=ScopedGoalStore::new(self.goals.as_ref(),Some(expected.scope.tenant().clone()));
        let mut current=||live() && self.history_claim_live(claim,expected);
        let observation=store.observe_local_history(selection,limits,&mut current)?;
        if !live() || !self.history_row_current(issued,expected) {return Err(E::Stale);}
        let (after_goal,after_plan)=self.latest().ok_or(E::Stale)?;
        if goal_snapshot_digest(&after_goal)!=Some(snapshot)
            || harw_plan::plan_history_density::plan_snapshot_digest(&after_plan)!=Some(plan_snapshot)
            || !self.history_claim_live(claim,expected) || !live() {return Err(E::Stale);}
        Ok(observation)
    }

    /// Separate Plan source: no Goal tensor, Job journal or command receipt
    /// is substituted. The selected catalogue metadata is independently
    /// checked by the actual descriptor-bound reader under its physical lock.
    #[cfg(unix)]
    pub fn local_plan_history(&self,issued:&IssuedWorkerClaim,expected:&StoredJob,
        limits:harw_plan::plan_history_density::PlanHistoryLimits,mut live:impl FnMut()->bool)
        ->Result<harw_plan::plan_history_density::PlanHistoryObservation,harw_plan::plan_history_density::PlanHistoryRefusal> {
        use harw_plan::plan_history_density::{PlanHistorySelection,PlanHistoryRefusal as E,plan_snapshot_digest};
        let claim=self.issued_for(issued).ok_or(E::Denied)?;
        if !limits.valid() || !live() {return Err(E::Denied);}
        if !self.history_row_current(issued,expected) || !self.history_claim_live(claim,expected) {return Err(E::Stale);}
        let (goal,plan)=self.latest().ok_or(E::Stale)?;
        let snapshot=plan_snapshot_digest(&plan).ok_or(E::Inconsistent)?;
        let goal_snapshot=harw_plan::goal_history_density::goal_snapshot_digest(&goal).ok_or(E::Inconsistent)?;
        let store=ScopedPlanStore::new(self.plans.as_ref(),Some(expected.scope.tenant().clone()));
        let meta=store.plan_meta(&plan.id).map_err(|_|E::Stale)?;
        let selection=PlanHistorySelection {id:&plan.id,tenant:plan.tenant.as_ref(),revision:plan.revision,snapshot,meta};
        let mut current=||live() && self.history_claim_live(claim,expected);
        let observation=store.observe_local_history(selection,limits,&mut current)?;
        if !live() || !self.history_row_current(issued,expected) {return Err(E::Stale);}
        let (after_goal,after_plan)=self.latest().ok_or(E::Stale)?;
        if plan_snapshot_digest(&after_plan)!=Some(snapshot)
            || harw_plan::goal_history_density::goal_snapshot_digest(&after_goal)!=Some(goal_snapshot)
            || store.plan_meta(&plan.id).ok()!=Some(meta)
            || !self.history_claim_live(claim,expected) || !live() {return Err(E::Stale);}
        Ok(observation)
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
    use harw_plan::{FilePlanStore, PlanAction, PlanId};
    #[cfg(not(unix))]
    use harw_plan::InMemoryGoalStore;
    use harw_session_store::job_store::ClaimRequest;
    use harw_types::WorkspaceId;

    #[test]
    fn continuation_requires_a_live_first_pin_and_the_complete_original_journal() -> TestResult {
        continuation_fixture(false)
    }

    #[test]
    fn prepared_startup_keeps_real_goal_plan_history_contiguous() -> TestResult {
        continuation_fixture(true)
    }

    fn continuation_fixture(prepared_startup: bool) -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("home"))?;
        let jobs = Arc::new(JobStore::new(home.path()));
        let mut config=harw_plan::PlanToolConfig::enabled_defaults();config.persist=true;
        let plans = Arc::new(FilePlanStore::with_config(&home.path().join("plans"),config).map_err(ctx("plans"))?);
        let id = PlanId::new("source");
        let tenant = TenantId::from_str("tenant");
        plans.create_for_tenant(id.clone(), "original".into(), Some(tenant.clone()), "test")
            .map_err(ctx("create"))?;
        plans.apply(PlanAction::BindGoal { goal_id: "original".into() }, "test")
            .map_err(ctx("bind"))?;
        let plan = plans.current().map_err(ctx("snapshot"))?;
        #[cfg(unix)]
        let goals=Arc::new(harw_plan::FileGoalStore::new(home.path().join("goals")).map_err(ctx("goals"))?);
        #[cfg(not(unix))]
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
        let watch=jobs.watch_driver_start(&admitted).ok_or(TestError::Missing("Ready watch"))?;
        let control = |first| ApprovedWork {
            jobs: Arc::clone(&jobs), goals: goals.clone(), plans: plans.clone(),
            admitted: admitted.clone(), goal_revision: goals.revision(), first,
        };
        let original = control(Some(watch));
        let unpinned = control(None);
        let request=ClaimRequest {
            worker_id:"worker".into(),lease_ttl:SignedDuration::from_secs(60),
            now:Timestamp::now(),
        };
        let issued=jobs.claim_worker_exact_issued(&admitted,&request,||true).map_err(ctx("claim"))?;
        let claim=issued.claim_for(&jobs).ok_or(TestError::Missing("issued claim"))?;
        assert!(unpinned.claimed(&issued).is_some());
        assert!(unpinned.pin_first_claim(&issued).is_none());
        let first = original.pin_first_claim(&issued).ok_or(TestError::Missing("first claim"))?;
        // A real receipt for another job, including one issued by a reopened
        // store on the same directory, is not this admission.
        let mut unrelated=admitted.clone();
        unrelated.job.id=WorkId::new();
        jobs.admit(&unrelated).map_err(ctx("unrelated admit"))?;
        let other=jobs.claim_worker_exact_issued(&unrelated,&request,||true).map_err(ctx("unrelated claim"))?;
        let reopened=Arc::new(JobStore::new(home.path()));
        let mut separate=admitted.clone();
        separate.job.id=WorkId::new();
        reopened.admit(&separate).map_err(ctx("separate admit"))?;
        let foreign=reopened.claim_worker_exact_issued(&separate,&request,||true).map_err(ctx("separate claim"))?;
        assert!(original.claimed(&other).is_none());
        assert!(original.claimed(&foreign).is_none());
        assert!(original.pin_first_claim(&foreign).is_none());
        assert_eq!(first.revision, 1);
        #[cfg(unix)]
        {
            use harw_plan::goal_history_density::{GoalHistoryLimits,GoalHistoryRefusal};
            use harw_plan::plan_history_density::{PlanHistoryLimits,PlanHistoryRefusal};
            let gl=GoalHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
            let pl=PlanHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
            assert!(original.local_goal_history(&issued,&first,gl,||true).is_ok());
            assert!(original.local_plan_history(&issued,&first,pl,||true).is_ok());
            // A real issued claim is not a substitute for the pre-claim watch,
            // even before the first journal append. No history source is admitted.
            assert_eq!(unpinned.local_goal_history(&issued,&first,gl,||true).err(),Some(GoalHistoryRefusal::Stale));
            assert_eq!(unpinned.local_plan_history(&issued,&first,pl,||true).err(),Some(PlanHistoryRefusal::Stale));
            assert_eq!(original.local_goal_history(&issued,&first,gl,||false).err(),Some(GoalHistoryRefusal::Denied));
            let mut forged_raw=claim.clone();forged_raw.token.nonce.push('x');
            assert!(!first_claim(&admitted,&first,&forged_raw,Timestamp::now()));
            assert_eq!(original.local_plan_history(&other,&first,pl,||panic!("unrelated proof read")).err(),Some(PlanHistoryRefusal::Denied));
            assert_eq!(original.local_plan_history(&foreign,&first,pl,||panic!("foreign proof read")).err(),Some(PlanHistoryRefusal::Denied));
        }

        if prepared_startup {
            let prepared = issued.prepare_worker_start(&jobs).ok_or(TestError::Missing("prepared"))?;
            let (held, _) = jobs.hold_prepared_worker_start(prepared, request.lease_ttl)
                .map_err(ctx("startup"))?;
            held.still_live().map_err(ctx("lease"))?;
            drop(held);
            let startup = jobs.get(&admitted.job.id).map_err(ctx("startup row"))?;
            assert_eq!(startup.revision, 2);
            assert!(jobs.driver_observations(&startup).map_err(ctx("no startup journal"))?.is_empty());
            assert!(original.claimed(&issued).is_none());
            #[cfg(unix)]
            {
                use harw_plan::goal_history_density::{GoalHistoryLimits,GoalHistoryRefusal};
                assert_eq!(original.local_goal_history(&issued,&startup,
                    GoalHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024},||true).err(),
                    Some(GoalHistoryRefusal::Stale));
            }
        }
        assert!(original.continued(&issued, &[]).is_none());
        let mut prior = Vec::new();
        for payload in [b"one", b"two"] {
            jobs.append_driver_observation(&claim.token, payload, |_| Ok(())).map_err(ctx("append"))?;
            let row = jobs.get(&admitted.job.id).map_err(ctx("read"))?;
            let entries = jobs.driver_observations(&row).map_err(ctx("journal"))?;
            assert!(original.claimed(&issued).is_none());
            assert!(unpinned.pin_first_claim(&issued).is_none());
            assert!(unpinned.continued(&issued, &entries).is_none());
            assert!(original.continued(&issued, &prior).is_none());
            assert_eq!(entries[0].revision, if prepared_startup { 3 } else { 2 });
            assert_eq!(original.continued(&issued, &entries), Some(row.clone()));
            #[cfg(unix)]
            {
                use harw_plan::goal_history_density::{GoalHistoryLimits,GoalHistoryRefusal};
                use harw_plan::plan_history_density::PlanHistoryLimits;
                let gl=GoalHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
                let pl=PlanHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
                assert_eq!(original.local_goal_history(&issued,&first,gl,||true).err(),Some(GoalHistoryRefusal::Stale));
                assert_eq!(unpinned.local_goal_history(&issued,&row,gl,||true).err(),Some(GoalHistoryRefusal::Stale));
                assert!(original.local_goal_history(&issued,&row,gl,||true).is_ok());
                assert!(original.local_plan_history(&issued,&row,pl,||true).is_ok());
            }
            let mut forged = entries.clone();
            forged.first_mut().ok_or(TestError::Missing("observation"))?.payload.push(1);
            assert!(original.continued(&issued, &forged).is_none());
            assert!(original.continued(&foreign, &entries).is_none());
            assert!(original.continued(&other, &entries).is_none());
            prior = entries;
        }
        plans.apply(PlanAction::Inspect, "test").map_err(ctx("new revision"))?;
        assert!(original.continued(&issued, &prior).is_none());
        Ok(())
    }
}
