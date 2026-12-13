//! Read-only reattachment to the exact job handoff in a trigger outbox.

use harw_job_core::{JobDisposition, JobKind, JobScope, JobState};
use harw_job_store::RecordStore;
use harw_types::WorkId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{JobStore, SessionStoreError};

use super::{TriggerAdmissionStore, TriggerOccurrence, TriggerRecord, TriggerSchedule, TriggerStoreResult, load};

/// A snapshot of one admitted job's durable lifecycle. The revision is for
/// this exact WorkId. No result, input, failure text, lease, or logs are exposed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerJobStatus {
    pub work_id: WorkId,
    pub revision: u64,
    pub state: JobState,
    pub disposition: JobDisposition,
    pub updated_at: Timestamp,
}

impl TriggerAdmissionStore {
    /// Read one job under the caller's current, independently verified
    /// observation scope. The expected schedule, scope and kind must come
    /// from that trusted boundary. This method does not even take a creating
    /// lock, reconcile an outbox, claim execution, or refresh any grant.
    ///
    /// An absent, unacknowledged, mismatched or replaced occurrence produces
    /// no projection. Store or record integrity errors are returned.
    pub fn read_admitted_job(
        &self,
        expected: &TriggerSchedule,
        scope: &JobScope,
        kind: &JobKind,
        work_id: &WorkId,
        jobs: &JobStore,
    ) -> TriggerStoreResult<Option<TriggerJobStatus>> {
        if expected.occurrence_id().as_ref() != Some(work_id)
            || scope.tenant() != &expected.key.tenant
        {
            return Ok(None);
        }
        let Some(store) = RecordStore::open_existing_ambient(&self.root)? else {
            return Ok(None);
        };
        let id = expected.key.storage_key();
        let Some(before) = load(&store, &expected.key, &id)? else {
            return Ok(None);
        };
        let Some(occurrence) = observed_occurrence(&before, expected, work_id) else {
            return Ok(None);
        };
        let job = match jobs.get(work_id) {
            Ok(job) => job,
            Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if &job.scope != scope || &job.job.kind != kind {
            return Ok(None);
        }
        occurrence.matches_job(&job)?;

        // The schedule's monotone revision fences replacement. Recheck
        // after observing the job so the read can be ordered before a
        // concurrent schedule change without writing a lock or the outbox.
        let after = load(&store, &expected.key, &id)?;
        if after.as_ref().and_then(|row| observed_occurrence(row, expected, work_id))
            != Some(occurrence)
        {
            return Ok(None);
        }
        Ok(Some(TriggerJobStatus {
            work_id: job.job.id.clone(),
            revision: job.revision,
            state: job.job.state,
            disposition: job.disposition(),
            updated_at: job.job.updated_at,
        }))
    }
}

fn observed_occurrence<'a>(
    row: &'a TriggerRecord,
    expected: &TriggerSchedule,
    work_id: &WorkId,
) -> Option<&'a TriggerOccurrence> {
    row.occurrence.as_ref().filter(|occurrence| {
        &row.schedule == expected
            && occurrence.admitted
            && occurrence.fence == expected.fence
            && occurrence.work_id() == work_id
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{job, schedule};
    use crate::{CancelRequest, test_support::{TestError, TestResult, ctx}};
    use harw_types::{ApprovalActor, WorkspaceId};

    #[test]
    fn reattach_projects_only_the_exact_acknowledged_job() -> TestResult {
        let root = tempfile::tempdir()?;
        let initial = TriggerAdmissionStore::new(root.path());
        let jobs = JobStore::new(root.path());
        let schedule = schedule();
        let job = job(&schedule)?;
        let work_id = &job.job.id;
        let scope = &job.scope;
        let kind = &job.job.kind;
        initial.create(&schedule).map_err(ctx("create trigger"))?;
        let occurrence = initial.commit_due(&schedule, &job, Timestamp::UNIX_EPOCH)
            .map_err(ctx("commit exact occurrence"))?;
        let claim = initial.claim(&schedule, &occurrence).map_err(ctx("claim occurrence"))?
            .ok_or(TestError::Missing("admission claim"))?;

        // Simulate process loss after JobStore admission and before the ack.
        jobs.admit(&job)?;
        drop(claim);
        let reopened = TriggerAdmissionStore::new(root.path());
        let status = || reopened.read_admitted_job(&schedule, scope, kind, work_id, &jobs);
        assert!(status().map_err(ctx("unacknowledged job cannot be observed"))?.is_none());
        let claim = reopened.claim(&schedule, &occurrence).map_err(ctx("resume admission"))?
            .ok_or(TestError::Missing("resumed admission claim"))?;
        claim.admit_or_reconcile(&jobs, &job).map_err(ctx("acknowledge exact job"))?;
        let ready = status().map_err(ctx("read exact acknowledged job"))?
            .ok_or(TestError::Missing("ready status"))?;
        assert_eq!(ready.work_id, *work_id);
        assert_eq!(ready.state, JobState::Ready);

        let other_scope = JobScope::new(
            schedule.key.tenant.clone(),
            WorkspaceId::from_str("another-workspace"),
            scope.submitter().clone(),
        );
        assert!(reopened.read_admitted_job(&schedule, &other_scope, kind, work_id, &jobs)
            .map_err(ctx("foreign-workspace status"))?.is_none());
        assert!(reopened.read_admitted_job(&schedule, scope, kind, &WorkId::from_str("other-job"), &jobs)
            .map_err(ctx("unrelated job status"))?.is_none());
        assert!(reopened.read_admitted_job(&schedule, scope, &JobKind::Dream, work_id, &jobs)
            .map_err(ctx("wrong-kind status"))?.is_none());

        jobs.cancel(work_id, &CancelRequest {
            cancelled_at: Timestamp::UNIX_EPOCH,
            cancelled_by: ApprovalActor::Operator { id: "owner".to_owned() },
            reason: "private operational notes".to_owned(),
        })?;
        let stopped = status().map_err(ctx("read after stop"))?
            .ok_or(TestError::Missing("cancelled status"))?;
        assert!(stopped.revision > ready.revision);
        assert_eq!(stopped.state, JobState::Cancelled);
        assert_eq!(stopped.disposition, JobDisposition::Cancelled);
        let json = serde_json::to_value(&stopped).map_err(ctx("encode bounded status"))?;
        assert_eq!(json.as_object().map(serde_json::Map::len), Some(5));
        assert!(!json.to_string().contains("private operational notes"));

        let mut next = schedule.clone();
        next.fence.trigger_revision += 1;
        reopened.replace(&schedule.fence, &next).map_err(ctx("replace schedule"))?;
        assert!(status().map_err(ctx("replaced schedule has no status"))?.is_none());
        Ok(())
    }
}
