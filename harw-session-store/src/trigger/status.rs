//! Read-only reattachment to the exact job handoff in a trigger outbox.

use harw_job_core::{JobDisposition, JobKind, JobScope, JobState, StoredJob};
use harw_job_store::RecordStore;
use harw_types::WorkId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{JobStore, SessionStoreError};

use super::{
    TriggerAdmissionStore, TriggerFence, TriggerOccurrence, TriggerRecord, TriggerSchedule,
    TriggerStoreResult, load, require_fresh_job,
};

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

/// A committed outbox occurrence whose corresponding job was absent when read.
/// The original fence is historical evidence and provides no launch right.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerPendingAdmission {
    pub work_id: WorkId,
    pub original_fence: TriggerFence,
    pub due_at: Timestamp,
}

impl TriggerAdmissionStore {
    /// Observe an exact pre-admission occurrence using independently verified
    /// recovery authority and the original reviewed job request. This snapshot
    /// creates no store and cannot acknowledge, claim, launch or re-fence work.
    /// A concurrent writer may finish after the job absence was observed.
    pub fn read_pending_admission(
        &self,
        expected: &TriggerSchedule,
        reviewed_job: &StoredJob,
        jobs: &JobStore,
    ) -> TriggerStoreResult<Option<TriggerPendingAdmission>> {
        let work_id = &reviewed_job.job.id;
        if expected.occurrence_id().as_ref() != Some(work_id)
            || reviewed_job.scope.tenant() != &expected.key.tenant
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
        let Some(occurrence) = observed_occurrence(&before, expected, work_id, false)
            .filter(|occurrence| !occurrence.admitted())
        else {
            return Ok(None);
        };
        require_fresh_job(&expected.key, occurrence, reviewed_job)?;
        match jobs.get(work_id) {
            Ok(job) => {
                occurrence.matches_job(&job)?;
                return Ok(None);
            }
            Err(SessionStoreError::JobNotFound { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        let after = load(&store, &expected.key, &id)?;
        let still_pending = after
            .as_ref()
            .and_then(|row| observed_occurrence(row, expected, work_id, false));
        if still_pending != Some(occurrence) {
            return Ok(None);
        }
        Ok(Some(TriggerPendingAdmission {
            work_id: work_id.clone(),
            original_fence: occurrence.fence,
            due_at: occurrence.due_at,
        }))
    }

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
        self.read_exact_job(expected, scope, kind, work_id, jobs, true)
    }

    /// Project an existing job that matches the exact committed intent even
    /// if a coordinator restart interrupted acknowledgment. This remains a
    /// read: an absent row stays absent, and no launch or acknowledgment is
    /// performed. The current observation authority is still required.
    pub fn read_existing_job(
        &self,
        expected: &TriggerSchedule,
        scope: &JobScope,
        kind: &JobKind,
        work_id: &WorkId,
        jobs: &JobStore,
    ) -> TriggerStoreResult<Option<TriggerJobStatus>> {
        self.read_exact_job(expected, scope, kind, work_id, jobs, false)
    }

    fn read_exact_job(
        &self,
        expected: &TriggerSchedule,
        scope: &JobScope,
        kind: &JobKind,
        work_id: &WorkId,
        jobs: &JobStore,
        require_ack: bool,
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
        let Some(occurrence) = observed_occurrence(&before, expected, work_id, require_ack) else {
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
        // Its acknowledgment may advance independently after the read.
        let after = load(&store, &expected.key, &id)?;
        let still_current = after
            .as_ref()
            .and_then(|row| observed_occurrence(row, expected, work_id, require_ack));
        if still_current.is_none_or(|current| current.payload != occurrence.payload) {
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
    require_ack: bool,
) -> Option<&'a TriggerOccurrence> {
    row.occurrence.as_ref().filter(|occurrence| {
        &row.schedule == expected
            && (!require_ack || occurrence.admitted)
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
    fn reports_the_original_pending_admission_after_pre_jobstore_crash() -> TestResult {
        let root = tempfile::tempdir()?;
        let schedule = schedule();
        let job = job(&schedule)?;
        let work = &job.job.id;
        {
            let initial = TriggerAdmissionStore::new(root.path());
            initial.create(&schedule).map_err(ctx("create trigger"))?;
            let occurrence = initial
                .commit_due(&schedule, &job, Timestamp::UNIX_EPOCH)
                .map_err(ctx("commit exact outbox"))?;
            let _unfinished_admission = initial
                .claim(&schedule, &occurrence)
                .map_err(ctx("acquire original admission claim"))?
                .ok_or(TestError::Missing("original admission claim"))?;
            // Process loss here leaves the outbox durable and JobStore absent.
        }
        let reopened = TriggerAdmissionStore::new(root.path());
        let jobs = JobStore::new(root.path());
        assert!(!jobs.root().exists());
        let store = RecordStore::<()>::open_existing_ambient(&reopened.root)
            .map_err(ctx("reopen outbox"))?
            .ok_or(TestError::Missing("outbox"))?;
        let outbox = || store.read_sidecar(super::super::OUTBOX, &schedule.key.storage_key());
        let original = outbox().map_err(ctx("read durable outbox"))?;
        let pending = reopened
            .read_pending_admission(&schedule, &job, &jobs)
            .map_err(ctx("inspect committed occurrence after crash"))?
            .ok_or(TestError::Missing("pending admission"))?;
        assert_eq!(&pending.work_id, work);
        assert_eq!(pending.original_fence, schedule.fence);
        assert_eq!(Some(pending.due_at), schedule.due_at);

        let mut wrong_epoch = schedule.clone();
        wrong_epoch.fence.owner_epoch += 1;
        assert_eq!(wrong_epoch.occurrence_id().as_ref(), Some(work));
        assert!(
            reopened
                .read_pending_admission(&wrong_epoch, &job, &jobs)
                .map_err(ctx("refuse a replacement fence for the same WorkId"))?
                .is_none()
        );
        let mut changed = job.clone();
        changed.input = serde_json::json!({"different": "request"});
        assert!(matches!(
            reopened.read_pending_admission(&schedule, &changed, &jobs),
            Err(super::super::TriggerStoreError::PayloadConflict),
        ));
        assert_eq!(outbox().map_err(ctx("outbox unchanged"))?, original);
        assert!(!jobs.root().exists());

        jobs.admit(&job)?;
        assert!(
            reopened
                .read_pending_admission(&schedule, &job, &jobs)
                .map_err(ctx("admitted row is no longer pre-write pending"))?
                .is_none()
        );
        assert!(
            reopened
                .read_existing_job(&schedule, &job.scope, &job.job.kind, work, &jobs)
                .map_err(ctx("read exact durable job before ack"))?
                .is_some()
        );
        assert_eq!(
            outbox().map_err(ctx("status left ack untouched"))?,
            original
        );
        Ok(())
    }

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
        assert!(initial.read_existing_job(&schedule, scope, kind, work_id, &jobs)
            .map_err(ctx("missing job cannot be observed"))?.is_none());
        let claim = initial.claim(&schedule, &occurrence).map_err(ctx("claim occurrence"))?
            .ok_or(TestError::Missing("admission claim"))?;

        // Simulate process loss after JobStore admission and before the ack.
        jobs.admit(&job)?;
        drop(claim);
        let reopened = TriggerAdmissionStore::new(root.path());
        let status = || reopened.read_admitted_job(&schedule, scope, kind, work_id, &jobs);
        assert!(status().map_err(ctx("unacknowledged job cannot be observed"))?.is_none());
        let recovered = reopened.read_existing_job(&schedule, scope, kind, work_id, &jobs)
            .map_err(ctx("read exact committed job after restart"))?
            .ok_or(TestError::Missing("existing job status"))?;
        assert_eq!(recovered.state, JobState::Ready);
        assert!(status().map_err(ctx("observation did not acknowledge the job"))?.is_none());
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
        assert!(matches!(
            reopened.create_or_verify(&schedule),
            Err(super::super::TriggerStoreError::Stale),
        ));
        reopened.create_or_verify(&next).map_err(ctx("verify current schedule"))?;
        assert!(status().map_err(ctx("replaced schedule has no status"))?.is_none());
        Ok(())
    }
}
