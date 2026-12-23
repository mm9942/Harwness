//! Personal WorkDriver stops keep the original submitter and lease fence.
//! A selector is an additional condition on an approved cancellation. It is
//! never a bearer credential and never selects a job by itself.

use super::{
    ApprovalActor, CancelRequest, CancelTarget, CancellationTransition, ContentDigest,
    DriverLaunch, JobState, JobStore, RecordStore, SessionStoreError, SessionStoreResult,
    StoredJob, Timestamp, WorkId, driver_launch, parked_checkpoint,
};

impl JobStore {
    /// Bind one observed, complete personal launch to its current attempt.
    /// A heartbeat may refresh the same claim without invalidating the
    /// review. A new claim, resumed pause or a different question cannot.
    ///
    /// # Errors
    /// Missing, stale, uncommitted or inconsistent personal launch data.
    pub fn personal_driver_stop_review(
        &self,
        observed: &StoredJob,
    ) -> SessionStoreResult<Option<ContentDigest>> {
        let work = &observed.job.id;
        let mismatch = || SessionStoreError::JobApprovalMismatch {
            work_id: work.clone(),
        };
        let store = self.existing_store()?.ok_or_else(mismatch)?;
        let _lock = store.lock(work.as_str())?;
        let current = store.load(work.as_str())?;
        if current != *observed {
            return Err(mismatch());
        }
        self.personal_driver_fence(&store, &current)
    }

    /// Stop the reviewed attempt, with the caller holding the membership,
    /// catalog, live grant and approved operator invocation. The expiry and
    /// selection are checked inside the same lock as the durable transition.
    ///
    /// # Errors
    /// Refuses a changed review, expired grant or foreign submitter and all
    /// errors of [`Self::cancel_or_deny_blocked`].
    pub fn stop_personal_driver(
        &self,
        work: &WorkId,
        reviewed: ContentDigest,
        expires_at: Timestamp,
        request: &CancelRequest,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected_when(work, request, CancelTarget::ActiveOrBlocked, |store| {
            // Still under the original job lock, after the temporary file
            // has been synced and immediately before the atomic rename.
            let current = store.load(work.as_str())?;
            if &current.job.id != work
                || !matches!(&request.cancelled_by, ApprovalActor::Operator { .. })
                || &request.cancelled_by != current.scope.submitter()
                || current.job.updated_at > request.cancelled_at
                || self.personal_driver_fence(store, &current)? != Some(reviewed)
                || Timestamp::now() >= expires_at
            {
                return Err(SessionStoreError::JobApprovalMismatch {
                    work_id: work.clone(),
                });
            }
            Ok(())
        })
    }

    fn personal_driver_fence(
        &self,
        store: &RecordStore<StoredJob>,
        row: &StoredJob,
    ) -> SessionStoreResult<Option<ContentDigest>> {
        let work = &row.job.id;
        let mismatch = || SessionStoreError::JobApprovalMismatch {
            work_id: work.clone(),
        };
        if !matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver")
            || row.input.get("admitted_launch_digest").is_none()
            || row.job.retry.max_attempts != 1
        {
            return Err(mismatch());
        }
        let DriverLaunch::Personal { binding, .. } = driver_launch(row, store)? else {
            return Err(mismatch());
        };
        if row.job.attempts != 0 || row.cancellation.is_some() {
            return Ok(None);
        }
        let phase = match row.job.state {
            JobState::Running if row.completion.is_none() => {
                let lease = row.lease.as_ref().ok_or_else(mismatch)?;
                if lease.work_id != *work || lease.epoch == 0 || lease.epoch != row.lease_epoch {
                    return Err(mismatch());
                }
                if lease.is_expired(Timestamp::now()) {
                    return Ok(None);
                }
                // The raw nonce never enters the status response.
                serde_json::to_vec(&(
                    lease.token().endpoint_commitment(),
                    &lease.holder,
                    lease.acquired_at,
                ))?
            }
            JobState::Ready if row.completion.is_none() && row.lease.is_none() => {
                serde_json::to_vec(&(row.revision, row.job.updated_at, row.not_before))?
            }
            JobState::Blocked if row.lease.is_none() => {
                let (checkpoint, _) = parked_checkpoint(row, store)?;
                serde_json::to_vec(&(
                    row.revision,
                    &row.completion,
                    ContentDigest::of(&checkpoint),
                ))?
            }
            _ => return Ok(None),
        };
        let approval = self.read_approval(store, work)?;
        let bytes = serde_json::to_vec(&(
            "harw/personal-work-driver/stop/v1",
            work,
            &row.scope,
            &row.job.kind,
            &row.job.budget,
            &row.job.retry,
            row.job.created_at,
            row.submitted_at,
            &row.input,
            binding,
            row.job.state,
            row.lease_epoch,
            approval,
            ContentDigest::of(&phase),
        ))?;
        Ok(Some(ContentDigest::of(&bytes)))
    }
}
