//! Profile-scoped durable observation for Personal UIA trigger occurrences.

use std::{collections::HashMap, num::NonZeroU64, path::Path, sync::Arc};

use harw_job_runtime::JobKind;
use harw_plan_bridge::INTENT_CYCLE_JOB_KIND;
use harw_protocol::uia::{AssistantCycleResult, AssistantInstanceRef};
use harw_session_host::{
    AssistantJobStatusProvider, HostError, SessionHost, membership::VerifiedUserMembership,
};
use harw_session_store::{
    JobStore, SessionStoreError, TriggerAdmissionStore, TriggerKey, trigger::TriggerJobStatus,
};
use harw_types::{ApprovalActor, WorkId};

use super::MountedInstance;

struct JobStatus {
    triggers: HashMap<AssistantInstanceRef, (MountedInstance, TriggerAdmissionStore)>,
    jobs: JobStore,
}

pub(super) fn install(
    host: &SessionHost,
    instances: &[MountedInstance],
    profile: &Path,
) -> Result<(), String> {
    let mut triggers = HashMap::new();
    for mounted in instances {
        if triggers
            .insert(
                mounted.instance.clone(),
                (
                    mounted.clone(),
                    TriggerAdmissionStore::new(&mounted.directory),
                ),
            )
            .is_some()
        {
            return Err("Personal UIA activity scope is ambiguous".into());
        }
    }
    if triggers.is_empty() {
        return Ok(());
    }
    host.install_persistent_uia_job_status(Arc::new(JobStatus {
        triggers,
        jobs: JobStore::new(profile),
    }))
    .map_err(|error| error.to_string())
}

impl AssistantJobStatusProvider for JobStatus {
    fn read_job_status(
        &self,
        instance: &AssistantInstanceRef,
        key: &TriggerKey,
        work_id: &WorkId,
        viewer: &VerifiedUserMembership,
        _grant_revision: NonZeroU64,
    ) -> Result<Option<(TriggerJobStatus, Option<AssistantCycleResult>)>, HostError> {
        // The host holds this viewer's exact ObserveActivity admission while
        // this callback runs. The job still belongs to the original operator.
        if viewer.tenant != instance.key.scope.tenant
            || viewer.user_id != instance.key.scope.user_id
            || key.tenant != viewer.tenant
            || key.instance.as_str() != instance.key.instance_id.as_str()
        {
            return Ok(None);
        }
        let Some((mount, triggers)) = self.triggers.get(instance) else {
            return Ok(None);
        };
        mount.require_pinned_directory()?;
        let Some(schedule) = triggers.get(key).map_err(|_| unavailable())? else {
            return Ok(None);
        };
        if schedule.occurrence_id().as_ref() != Some(work_id) {
            return Ok(None);
        }
        let original = match self.jobs.get(work_id) {
            Ok(job) => job,
            Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
            Err(_) => return Err(unavailable()),
        };
        let kind = JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned());
        if original.scope.tenant() != &key.tenant
            || original.job.kind != kind
            || !matches!(original.scope.submitter(), ApprovalActor::Operator { id } if !id.trim().is_empty())
        {
            return Ok(None);
        }
        // The outbox matches the exact original scope, kind and immutable
        // job commitment and rechecks the schedule before releasing status.
        let read = if harw_plan_bridge::cycle_job::needs_personal_launcher(&original) {
            TriggerAdmissionStore::read_existing_single_attempt_job
        } else {
            TriggerAdmissionStore::read_existing_job
        };
        let status = read(
            triggers,
            &schedule,
            &original.scope,
            &kind,
            work_id,
            &self.jobs,
        )
        .map_err(|_| unavailable())?
        .map(|status| {
            let result = crate::personal_uia_result::verified(&self.jobs, &status)?;
            Ok((status, result))
        })
        .transpose();
        mount.require_pinned_directory()?;
        status
    }
}

fn unavailable() -> HostError {
    HostError::Storage("Personal UIA activity store unavailable".into())
}
