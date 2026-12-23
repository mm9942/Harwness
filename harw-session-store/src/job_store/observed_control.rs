//! Conditional operations used by authenticated overview controls.
//! A newer lease, retry, replacement or change in launch scope always wins.

use super::*;

impl JobStore {
    fn require_observed(
        &self,
        store: &RecordStore<StoredJob>,
        expected: &StoredJob,
    ) -> SessionStoreResult<()> {
        // Called after preparation, under the exclusive lock, immediately
        // before publication. load() still sees the authoritative old row.
        let current = store.load(expected.job.id.as_str())?;
        if &current != expected
            || current.revision == u64::MAX
            || current.lease_epoch == u64::MAX
            || !self.is_ordinary_profile_job(&current)?
        {
            return Err(SessionStoreError::JobClaimChanged {
                work_id: expected.job.id.clone(),
            });
        }
        Ok(())
    }

    /// Cancel exactly the previously authorized ordinary job and attempt.
    ///
    /// # Errors
    /// As for [Self::cancel], plus a changed observation or private launch.
    pub fn cancel_observed(
        &self,
        expected: &StoredJob,
        request: &CancelRequest,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected_when(&expected.job.id, request, CancelTarget::Active, |store| {
            self.require_observed(store, expected)
        })
    }

    /// Requeue exactly the previously authorized failed or cancelled attempt.
    ///
    /// # Errors
    /// As for [Self::retry], plus a changed observation or private launch.
    pub fn retry_observed(
        &self,
        expected: &StoredJob,
        request: &RetryRequest,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        self.retry_when(&expected.job.id, request, |store| {
            self.require_observed(store, expected)
        })
    }
}
