//! Live approval checks for a claimed WorkDriver. A checked turn may be
//! waiting on a provider while a different process edits its plan or goal.
//! Recheck before further dispatch, after verification and before success.
//! This does not grant publication, which remains a separate operator action.

use super::*;
use harw_core::{ToolCallAdmissionFuture, ToolCallMeter};
use harw_job_runtime::{JobState, StoredJob};

const CHANGED: &str =
    "The approved WorkDriver target, launch or lease changed. Review the current revision.";

impl ParentClaimAccess {
    pub(super) fn check_goal_revision(
        &self,
        goal: &Goal,
        goals: &dyn GoalStore,
    ) -> Result<(), String> {
        let mut pin = self.goal_revision.lock().map_err(|_| CHANGED)?;
        if goal.status != harw_plan::GoalStatus::Active {
            return Err(CHANGED.into());
        }
        if let Some(expected) = *pin {
            return (goal.revision == expected)
                .then_some(())
                .ok_or_else(|| CHANGED.into());
        }
        let row = self.jobs.get(&self.token.work_id).map_err(|_| CHANGED)?;
        if has_admitted_launch(&row)
            && (!prepared_goal_is_current(&row, goals)
                || !goals
                    .current()
                    .is_ok_and(|latest| latest.revision == goal.revision && latest.id == goal.id))
        {
            return Err(CHANGED.into());
        }
        *pin = Some(goal.revision);
        Ok(())
    }
}

pub(super) struct Gate {
    goals: Arc<StoreGoalAccess>,
    cwd: PathBuf,
    input: serde_json::Value,
    personal: bool,
}

impl Gate {
    pub(super) fn new(
        goals: Arc<StoreGoalAccess>,
        record: &StoredJob,
        cwd: &Path,
        personal: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            goals,
            cwd: cwd.to_owned(),
            input: record.input.clone(),
            personal,
        })
    }

    fn current(&self) -> Result<(), String> {
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row = parent
            .jobs
            .get(&parent.token.work_id)
            .map_err(|_| CHANGED)?;
        if *parent.control.cancellation().borrow()
            || row.job.state != JobState::Running
            || crate::chat_work_driver::remaining_wall(&row).is_zero()
            || row.scope != parent.scope
            || row.input != self.input
            || row.lease_epoch != parent.token.epoch
            || row.lease.as_ref().is_none_or(|lease| {
                !lease.matches_token(&parent.token) || lease.is_expired(Timestamp::now())
            })
        {
            return Err(CHANGED.into());
        }
        if self.personal
            || has_admitted_launch(&row)
            || parent
                .jobs
                .work_driver_launch_digest(&row.job.id)
                .map_err(|_| CHANGED)?
                .is_some()
        {
            crate::chat_work_driver::require_active_binding(
                &parent.jobs,
                &self.cwd,
                &row,
                self.personal,
            )?;
        }
        match WorkDriverRunInput::from_job(&row).map_err(|_| CHANGED)? {
            WorkDriverRunInput::Plan(input) => {
                let plan = self
                    .goals
                    .plan(Some(&input.target.plan_id))?
                    .ok_or(CHANGED)?;
                input.validate_snapshot(&plan)?;
                self.goals.require_plan_unbound(&plan)
            }
            WorkDriverRunInput::Goal(input) => {
                let goal = self.goals.goal(&input.goal_id)?;
                if input.prerequisites.is_some() {
                    // This is a read under the plan lock only. The upstream
                    // tool permit can already hold the live parent lease.
                    let services = self.goals.plan.as_ref().ok_or(CHANGED)?;
                    let scoped = ScopedPlanStore::new(services.plan(), input.tenant.clone());
                    let view = harw_plan::PlanStore::reconcile_parent_progress(
                        &scoped,
                        &parent_admission(&input, &row.job.id)?,
                    )
                    .map_err(|_| CHANGED)?;
                    reconciled_round_binding(&input, &goal, &view)?;
                    return Ok(());
                }
                let plan = match input.plan_id.as_deref() {
                    Some(id) => Some(self.goals.plan(Some(id))?.ok_or(CHANGED)?),
                    None => None,
                };
                check_admitted_plan_revision(&input, plan.as_ref())
            }
        }
    }

    /// Native model observation only. The caller must run this synchronous
    /// read on the existing isolated worker, outside the UI/reactor. Start
    /// with directly bound rounds; prerequisite reconciliation has separate
    /// progress evidence and is not representable by this initial reader.
    /// A caller must re-read after inference and compare all three fences.
    pub(super) fn native_work_fence(&self, input: &WorkDriveInput<'_>, plan: &Plan)
        -> Result<harw_plan_bridge::native_work_state::NativeWorkFence, String> {
        self.current()?;
        let parent=self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row=parent.jobs.get(&parent.token.work_id).map_err(|_|CHANGED)?;
        let WorkDriverRunInput::Goal(admitted)=WorkDriverRunInput::from_job(&row).map_err(|_|CHANGED)? else {return Err(CHANGED.into());};
        if admitted.prerequisites.is_some()||admitted.admitted_plan.is_none()||admitted.plan_revision.is_none()||
            admitted.goal_id!=input.goal.id.as_str()||admitted.plan_id.as_deref()!=Some(plan.id.as_str()) {return Err(CHANGED.into());}
        harw_plan_bridge::native_work_state::read_claimed_work_fence(&parent.jobs,&parent.token,&parent.scope,input,plan,
            ||self.current().is_ok(),||{
                let goal=self.goals.goal(&admitted.goal_id).ok()?;
                let plan=self.goals.plan(admitted.plan_id.as_deref()).ok()??;
                Some((goal,plan))
            }).map_err(|_|CHANGED.to_owned())
    }

    /// Keep filesystem work off the worker's single-thread reactor. No
    /// model-facing error includes a goal, path, sidecar or approval value.
    pub(super) async fn validate(self: &Arc<Self>) -> Result<(), String> {
        let gate = Arc::clone(self);
        tokio::task::spawn_blocking(move || gate.current())
            .await
            .map_err(|_| CHANGED)?
            .map_err(|_| CHANGED.to_owned())
    }

    pub(super) fn provider(
        self: &Arc<Self>,
        inner: Arc<dyn ModelProvider>,
    ) -> Arc<dyn ModelProvider> {
        Arc::new(Provider {
            gate: Arc::clone(self),
            inner,
        })
    }

    pub(super) fn meter(self: &Arc<Self>, inner: Arc<dyn ToolCallMeter>) -> Arc<dyn ToolCallMeter> {
        Arc::new(Meter {
            gate: Arc::clone(self),
            inner,
        })
    }

    pub(super) fn verifier<'a>(
        self: &Arc<Self>,
        inner: &'a dyn VerificationRunner,
    ) -> Verifier<'a> {
        Verifier {
            gate: Arc::clone(self),
            inner,
        }
    }
}

struct Provider {
    gate: Arc<Gate>,
    inner: Arc<dyn ModelProvider>,
}

impl ModelProvider for Provider {
    fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            self.gate
                .validate()
                .await
                .map_err(harw_core::ModelError::RequestFailed)?;
            let response = self.inner.respond(request).await?;
            // Usage has been recorded by the inner budgeted provider. Do not
            // expose stale tool requests to the turn loop after a live edit.
            self.gate
                .validate()
                .await
                .map_err(harw_core::ModelError::RequestFailed)?;
            Ok(response)
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }
    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }
    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }
}

struct Meter {
    gate: Arc<Gate>,
    inner: Arc<dyn ToolCallMeter>,
}

impl ToolCallMeter for Meter {
    fn admit_tool_call<'a>(&'a self, tool: &'a str) -> ToolCallAdmissionFuture<'a> {
        Box::pin(async move {
            self.gate.validate().await?;
            let held = self.inner.admit_tool_call(tool).await?;
            self.gate.validate().await?;
            Ok(held)
        })
    }
}

pub(super) struct Verifier<'a> {
    gate: Arc<Gate>,
    inner: &'a dyn VerificationRunner,
}

impl VerificationRunner for Verifier<'_> {
    fn verify<'a>(&'a self, steps: &'a [VerificationStep]) -> BoxFuture<'a, VerificationReport> {
        Box::pin(async move {
            if self.gate.validate().await.is_ok() {
                let report = self.inner.verify(steps).await;
                if self.gate.validate().await.is_ok() {
                    return report;
                }
            }
            VerificationReport {
                verdict: VerifyVerdict::Unverifiable,
                failing: vec![],
                unverifiable: vec![CHANGED.into()],
                evidence: vec![],
                failed_steps: 0,
            }
        })
    }
}
