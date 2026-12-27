//! Observations only. Job control goes through the existing guarded operations.
//! Never perform these blocking reads inside a store/lease lock.

use std::sync::Arc;

use harw_job_runtime::{JobState, WorkId};
use harw_operations::OpContext;
use harw_plan::parent_progress::{ParentAdmission, snapshot_digest};
use harw_plan::task_pin::TaskPin;
use harw_plan::{GoalId, GoalStore, PlanApproval, PlanId, PlanNodeStatus, PlanStore, RevisionId,
    ScopedGoalStore, ScopedPlanStore, TaskId};
use harw_plan_bridge::OpContextPlanExt;
use harw_session_store::JobStore;
use harw_types::{ContentDigest, SessionId};
use jiff::Timestamp;

use super::Selection;
use super::super::{
    plan_is_unbound,
    WORK_DRIVER_STATE_SCHEMA_VERSION, WorkDriverRunInput, driver_lifecycle,
    has_admitted_launch, load_driver_job, owned_frozen_plan_for_review,
    prepared_goal_is_current, read_state_sidecar,
};

/// Versioned host evidence for an admitted relation. Persist in the owning
/// run record only. Scope, cycle revision, phase, run and artifact references
/// come from their existing issuers. This type has no tool input decoder.
#[derive(serde::Serialize)]
pub struct RunLink<C, P, R, A> {
    pub scope: ContentDigest,
    pub goal: Option<(GoalId, u64)>,
    pub plan: PlanId,
    pub revision: RevisionId,
    pub snapshot: ContentDigest,
    pub task: TaskId,
    pub cycle_revision: C,
    pub phase: P,
    pub run: R,
    pub work: WorkId,
    pub session: SessionId,
    pub artifact: Option<A>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Execution {
    Recorded(JobState),
    OutcomeUnknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Validation {
    Unconfirmed,
    JobLocalNodeVerified,
}

/// Job state describes the parent, not proof this task started or an effect
/// happened. Only the effect owner can supply a separate settlement receipt.
pub struct DriverObservation {
    fence: ContentDigest,
    work: WorkId,
    paused: bool,
    pub job_revision: u64,
    pub lease_epoch: u64,
    pub execution: Execution,
    pub checkpoint_round: Option<u32>,
    pub validation: Validation,
    pub task_status: PlanNodeStatus,
    pub progress_head: Option<ContentDigest>,
}

impl Selection<'_> {
    /// Local human review only. Require a host check of the binding to scope,
    /// the issued run relation, session and authority generation at each call.
    /// The host checks both the exact run relation
    /// and the release again before display. No output text or private pause
    /// material crosses this interface. A miss cannot authorize retry.
    pub fn observe<C: serde::Serialize, P: serde::Serialize, R: serde::Serialize, A: serde::Serialize>(
        &self,
        ctx: &OpContext,
        id: &str,
        pin: &TaskPin,
        link: &RunLink<C, P, R, A>,
        current: impl Fn(&ContentDigest, &RunLink<C, P, R, A>) -> bool,
    ) -> Option<DriverObservation> {
        let node = self.exact(id, pin)?.node;
        if self.meta.approval != PlanApproval::Confirmed || node.id != link.task
            || self.plan.id != link.plan || ctx.tenant()? != self.tenant
            || ctx.session_id() != &link.session || !current(&self.binding, link)
        {
            return None;
        }
        let jobs = ctx.service::<Arc<JobStore>>()?;
        let row = load_driver_job(ctx, jobs, Some(link.work.as_str())).ok()?;
        if !has_admitted_launch(&row) || row.scope.tenant() != self.tenant {
            return None;
        }
        let admitted = owned_frozen_plan_for_review(ctx, &link.work, |w| {
            w == &link.work && current(&self.binding, link)
        })?;
        if admitted.tenant.as_ref() != Some(self.tenant) || admitted.id != link.plan
            || admitted.revision != link.revision || snapshot_digest(&admitted).ok()? != link.snapshot
            || admitted.nodes.iter().filter(|n| n.id == link.task).count() != 1
        {
            return None;
        }
        let tip = snapshot_digest(self.plan).ok()?;
        let mut progress_head = None;
        let independent = match WorkDriverRunInput::from_job(&row).ok()? {
            WorkDriverRunInput::Plan(input) => {
                if link.goal.is_some() || input.tenant.as_ref() != Some(self.tenant)
                    || !plan_is_unbound(ctx, self.plan).ok()?
                {
                    return None;
                }
                input.validate_snapshot(self.plan).ok()?;
                true
            }
            WorkDriverRunInput::Goal(input) => {
                let (goal_id, revision) = link.goal.as_ref()?;
                let goals = ctx.goal_store()?;
                let scoped = ScopedGoalStore::new(goals.as_ref(), Some(self.tenant.clone()));
                let goal = scoped.current().ok()?;
                if !prepared_goal_is_current(&row, goals.as_ref()) || goal.id != *goal_id
                    || goal.revision != *revision || input.goal_id != goal_id.as_str()
                    || goal.plan_id.as_ref() != Some(&admitted.id)
                    || goal.plan_revision != Some(admitted.revision)
                    || admitted.goal_id.as_deref() != Some(goal_id.as_str())
                {
                    return None;
                }
                if input.prerequisites.is_some() {
                    let plans = ctx.plan_store()?;
                    let scoped = ScopedPlanStore::new(plans.as_ref(), Some(self.tenant.clone()));
                    let view = scoped.reconcile_parent_progress(&ParentAdmission {
                        parent_work_id: link.work.as_str().to_owned(),
                        plan_id: link.plan.clone(),
                        revision: link.revision,
                        snapshot_digest: link.snapshot,
                    }).ok()?;
                    if snapshot_digest(view.plan()).ok()? != tip {
                        return None;
                    }
                    progress_head = view.chain_head().copied();
                } else if tip != link.snapshot {
                    return None;
                }
                false
            }
        };
        let checkpoint = read_state_sidecar(jobs, &link.work).ok().flatten();
        let latest = load_driver_job(ctx, jobs, Some(link.work.as_str())).ok()?;
        if latest != row || !current(&self.binding, link)
        {
            return None;
        }
        let now = Timestamp::now();
        let state = latest.job.state;
        let uncertain = state == JobState::Running && driver_lifecycle(&latest, now).lease_state != "unexpired";
        let checked = checkpoint.as_ref().filter(|s| {
            !uncertain && !matches!(state, JobState::Ready | JobState::Pending)
                && s.schema_version == WORK_DRIVER_STATE_SCHEMA_VERSION
                && s.work_id == link.work && s.updated_at >= latest.submitted_at
                && s.updated_at <= now && (state != JobState::Running || s.updated_at >= latest.job.updated_at)
        });
        let verified = independent && checked.and_then(|s| s.plan_progress.as_ref())
            .is_some_and(|p| p.verified_nodes.contains(&node.id));
        let paused = state == JobState::Blocked && latest.lease_epoch != 0
            && checked.is_some_and(|s| s.paused_lease_epoch == Some(latest.lease_epoch)
                && s.paused_question.as_deref() == Some(super::super::personal::OWNER_PAUSE));
        let fence = control_fence(self.binding, self.content, link, latest.revision, latest.lease_epoch)?;
        Some(DriverObservation {
            fence,
            work: link.work.clone(),
            paused,
            job_revision: latest.revision,
            lease_epoch: latest.lease_epoch,
            execution: if uncertain { Execution::OutcomeUnknown } else { Execution::Recorded(state) },
            checkpoint_round: checked.map(|s| s.iteration),
            validation: if verified { Validation::JobLocalNodeVerified } else { Validation::Unconfirmed },
            task_status: node.status,
            progress_head,
        })
    }
}

fn control_fence<C: serde::Serialize, P: serde::Serialize, R: serde::Serialize, A: serde::Serialize>(
    binding: ContentDigest,
    content: ContentDigest,
    link: &RunLink<C, P, R, A>,
    revision: u64,
    epoch: u64,
) -> Option<ContentDigest> {
    let bytes = serde_json::to_vec(&("harw.task.review/v1", binding, content, link, revision, epoch)).ok()?;
    Some(ContentDigest::of(&bytes))
}

/// Which existing owner review to open. Never an executable command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Pause,
    Resume,
    Stop,
}

/// Non-wire stale-selection check, not an operator approval or stop_review.
pub struct ControlReview {
    fence: ContentDigest,
    action: Control,
}

impl DriverObservation {
    /// Offer only applicable reviews. A blocked job may need an answer
    /// instead of a resume. The control owner still checks release and budget.
    pub fn review(
        &self, action: Control,
        host_offers: impl FnOnce(&WorkId, u64, u64, Control) -> bool,
    ) -> Option<ControlReview> {
        let Execution::Recorded(state) = self.execution else { return None };
        let applicable = match action {
            Control::Pause => state == JobState::Running,
            Control::Resume => state == JobState::Blocked && self.paused,
            Control::Stop => matches!(state, JobState::Ready | JobState::Running | JobState::Blocked),
        };
        // Work::driver checks the actual owner-pause record. A matching
        // question alone cannot establish that the owner paused this job.
        (applicable && host_offers(&self.work, self.job_revision, self.lease_epoch, action))
            .then_some(ControlReview { fence: self.fence, action })
    }
}

impl ControlReview {
    /// Reobserve after the dialog, then route through the existing guarded
    /// control adapter. Losing the comparison requires a new review.
    pub fn still_selected(
        &self, fresh: &DriverObservation,
        host_offers: impl FnOnce(&WorkId, u64, u64, Control) -> bool,
    ) -> bool {
        self.fence == fresh.fence && fresh.review(self.action, host_offers).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(state: Execution, paused: bool) -> DriverObservation {
        DriverObservation {
            fence: ContentDigest::of(b"first"),
            work: WorkId::new(),
            paused,
            job_revision: 1,
            lease_epoch: 1,
            execution: state,
            checkpoint_round: None,
            validation: Validation::Unconfirmed,
            task_status: PlanNodeStatus::Ready,
            progress_head: None,
        }
    }

    #[test]
    fn unknown_and_terminal_jobs_never_offer_controls() {
        for state in [
            Execution::OutcomeUnknown, Execution::Recorded(JobState::Cancelled),
            Execution::Recorded(JobState::Failed), Execution::Recorded(JobState::Completed),
        ] {
            let item = observation(state, false);
            for action in [Control::Pause, Control::Resume, Control::Stop] {
                assert!(item.review(action, |_, _, _, _| true).is_none());
            }
        }
    }

    #[test]
    fn resume_needs_a_parked_checkpoint_and_fresh_fence() -> Result<(), &'static str> {
        let blocked = Execution::Recorded(JobState::Blocked);
        assert!(observation(blocked, false).review(Control::Resume, |_, _, _, _| true).is_none());
        let mut item = observation(blocked, true);
        assert!(item.review(Control::Resume, |_, _, _, _| false).is_none());
        let review = item.review(Control::Resume, |_, _, _, _| true).ok_or("resume review")?;
        assert!(review.still_selected(&item, |_, _, _, _| true));
        assert!(!review.still_selected(&item, |_, _, _, _| false));
        item.fence = ContentDigest::of(b"second");
        assert!(!review.still_selected(&item, |_, _, _, _| true));
        Ok(())
    }
}
