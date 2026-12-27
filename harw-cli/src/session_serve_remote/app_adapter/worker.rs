//! One private-store claim for the existing serve worker. No poller, process
//! launch or provider fallback. Only a real profile admission activates it.
use super::*;
use harw_app_adapter_worker::ExecutionError;
use harw_job_runtime::{RunnerId, lanes::profile::{ProfileAdmission, ProfilePermit}};

/// The lane stays charged through execution and publication. A lost
/// acknowledgement goes to journal recovery, never a second dispatch.
pub(crate) struct ManagedClaim {
    claim: JobClaim,
    binding: [u8; 32],
    started: bool,
    _permit: ProfilePermit,
}

impl ManagedClaim {
    pub(crate) fn claim(&self) -> &JobClaim {
        &self.claim
    }

    pub(super) fn begin(&mut self, binding: [u8; 32]) -> Result<&JobClaim, ExecutionError> {
        if self.started || binding != self.binding || self.claim.lease.is_expired(Timestamp::now()) {
            return Err(ExecutionError::Revoked);
        }
        self.started = true;
        Ok(&self.claim)
    }

    pub(super) fn matches(&self, binding: [u8; 32], claim: &JobClaim) -> bool {
        self.started && self.binding == binding && self.claim.token == claim.token
            && self.claim.scope == claim.scope && self.claim.job.id == claim.job.id
            && self.claim.lease == claim.lease
    }
}

pub(super) fn ready(
    store: &FsJobRecordStore, approved: &ApprovedJob, binding: [u8; 32], revision: u64,
) -> Result<StoredJob, HostError> {
    let row = approved.load(store)?;
    if approved.binding != binding || row.revision != revision || revision == u64::MAX
        || row.job.state != JobState::Ready || row.lease.is_some()
        || row.completion.is_some() || row.cancellation.is_some()
        || row.lease_epoch != 0 || row.not_before > Timestamp::now()
    {
        return Err(HostError::Revoked);
    }
    Ok(row)
}

pub(super) fn activate(
    store: &FsJobRecordStore,
    approved: &ApprovedJob,
    before: &StoredJob,
    runner: &RunnerId,
    seat: ProfileAdmission,
) -> Result<ManagedClaim, HostError> {
    let claim = claim_once(store, approved, before, runner)?;
    // Activation reopens the exact persisted lease. If it fails, never run
    // or roll the epoch back. Normal fenced reconciliation owns the row.
    let permit = seat.activate(&claim).map_err(|_| HostError::Revoked)?;
    approved.check_claim(store, &claim)?;
    Ok(ManagedClaim { claim, binding: approved.binding, started: false, _permit: permit })
}

fn claim_once(
    store: &FsJobRecordStore, approved: &ApprovedJob, before: &StoredJob, runner: &RunnerId,
) -> Result<JobClaim, HostError> {
    if &ready(store, approved, approved.binding, before.revision)? != before {
        return Err(HostError::Revoked);
    }
    struct Refused;
    impl From<StoreError> for Refused {
        fn from(_: StoreError) -> Self { Self }
    }
    store.records().update_locked_checked(
        approved.id.as_str(),
        |row| {
            let now = Timestamp::now();
            let ttl = now.duration_until(approved.expires).min(SignedDuration::from_secs(30));
            if &*row != before || ttl <= SignedDuration::ZERO {
                return Err(Refused);
            }
            Ok(harw_job_store::mechanics::claim(
                row, runner.as_str(), ttl, now, WorkId::new().as_str().to_owned(),
            )?)
        },
        || approved.check(Timestamp::now()).map_err(|_| Refused),
    ).map_err(|_| HostError::Revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::approved;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_one_claim_and_cancellation_fences_the_winner() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let store = FsJobRecordStore::create_ambient(tmp.path())?;
        let job = approved();
        job.submit(&store)?;
        let before = ready(&store, &job, job.binding, 1)?;
        let runner = RunnerId::new("paired-worker")?;
        let claim = claim_once(&store, &job, &before, &runner)?;
        job.check_claim(&store, &claim)?;
        assert!(claim_once(&store, &job, &before, &runner).is_err());
        let revision = store.load(&job.id)?.revision;
        job.handle(&store, &Request::Cancel { job: job.id.clone(), revision })?;
        assert!(job.check_claim(&store, &claim).is_err());
        assert!(claim_once(&store, &job, &before, &runner).is_err());
        Ok(())
    }

    #[test]
    fn stale_reservation_cannot_cross_pause_and_resume() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let store = FsJobRecordStore::create_ambient(tmp.path())?;
        let job = approved();
        job.submit(&store)?;
        assert!(ready(&store, &job, [9; 32], 1).is_err());
        let before = ready(&store, &job, job.binding, 1)?;
        job.handle(&store, &Request::Pause { job: job.id.clone(), revision: 1 })?;
        job.handle(&store, &Request::Resume { job: job.id.clone(), revision: 2 })?;
        let runner = RunnerId::new("paired-worker")?;
        assert!(claim_once(&store, &job, &before, &runner).is_err());
        let current = ready(&store, &job, job.binding, 3)?;
        assert_eq!(current.lease_epoch, 0);
        assert!(current.lease.is_none());
        Ok(())
    }
}
