//! Observe an existing reviewed trigger job through current read authority.

use harw_authority::WorkspaceBinding;
use harw_job_core::{JobKind, JobScope};
use harw_session_store::trigger::TriggerJobStatus;
use harw_session_store::{JobStore, TriggerAdmissionStore, TriggerKey, TriggerSchedule};
use harw_types::{ApprovalActor, Principal, WorkId};

use super::{TriggerCycleError, TriggerCycleResult, require_operator};

/// Independently authorize an exact detached job observation. Implementations
/// must verify the live viewer, owner, source revision, scope and observation
/// grant for this trigger and WorkId, and retain their ordering guard through
/// the read. The callback receives the authoritative schedule and the
/// original admitted workspace and operator binding from trusted state.
/// The schedule can be reloaded after restart. A trigger admission grant
/// is insufficient.
pub trait TriggerJobObservationAuthority {
    fn with_current_job_observation<T>(
        &self,
        key: &TriggerKey,
        work_id: &WorkId,
        operation: impl FnOnce(
            &TriggerSchedule,
            &WorkspaceBinding,
            &Principal,
        ) -> TriggerCycleResult<T>,
    ) -> TriggerCycleResult<T>;
}

/// Recover a fixed-size status projection of the exact admitted Intent Cycle
/// job. The original admission deadline limits launching the job. Observation
/// uses current read authority and the durable schedule and handoff.
pub fn observe_admitted_job(
    authority: &impl TriggerJobObservationAuthority,
    key: &TriggerKey,
    work_id: &WorkId,
    triggers: &TriggerAdmissionStore,
    jobs: &JobStore,
) -> TriggerCycleResult<Option<TriggerJobStatus>> {
    with_observed_job(authority, key, work_id, |schedule, scope, kind| {
        Ok(triggers.read_admitted_job(schedule, scope, kind, work_id, jobs)?)
    })
}

pub(super) fn with_observed_job<T>(
    authority: &impl TriggerJobObservationAuthority,
    key: &TriggerKey,
    work_id: &WorkId,
    operation: impl FnOnce(&TriggerSchedule, &JobScope, &JobKind) -> TriggerCycleResult<T>,
) -> TriggerCycleResult<T> {
    authority.with_current_job_observation(key, work_id, |schedule, workspace, operator| {
        require_operator(operator)?;
        if &schedule.key != key || workspace.tenant() != &key.tenant {
            return Err(TriggerCycleError::Authority);
        }
        let scope = JobScope::new(
            workspace.tenant().clone(),
            workspace.workspace().clone(),
            ApprovalActor::Operator { id: operator.id().to_owned() },
        );
        let kind = JobKind::Custom(crate::INTENT_CYCLE_JOB_KIND.to_owned());
        operation(schedule, &scope, &kind)
    })
}
