//! One private-store claim for the existing serve worker. No poller, process
//! launch or provider fallback. Only a real profile admission activates it.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use harw_app_adapter_worker::ExecutionError;
use harw_job_runtime::{RunnerId, lanes::profile::{ProfileAdmission, ProfilePermit}};

/// The lane stays charged through execution and publication. A lost
/// acknowledgement goes to journal recovery, never a second dispatch.
pub(crate) struct ManagedClaim {
    claim: JobClaim,
    binding: [u8; 32],
    started: AtomicBool,
    _permit: ProfilePermit,
}

impl ManagedClaim {
    pub(crate) fn claim(&self) -> &JobClaim {
        &self.claim
    }

    pub(super) fn begin(&self, binding: [u8; 32]) -> Result<&JobClaim, ExecutionError> {
        // The native transaction already borrows claim(). Acquiring the
        // one-shot send right must not replace or clone that assignment.
        if binding != self.binding || !self.claim.lease.matches_token(&self.claim.token)
            || self.started.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err()
        {
            return Err(ExecutionError::Revoked);
        }
        Ok(&self.claim)
    }

    pub(super) fn matches(&self, binding: [u8; 32], claim: &JobClaim) -> bool {
        self.started.load(Ordering::Acquire) && self.binding == binding && self.claim.token == claim.token
            && self.claim.scope == claim.scope && self.claim.job.id == claim.job.id
            && self.claim.job.attempts == claim.job.attempts
            && self.claim.lease.holder == claim.lease.holder
            && self.claim.lease.acquired_at == claim.lease.acquired_at
            && claim.lease.matches_token(&self.claim.token)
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
    index: &impl GrantIndex,
    member: &VerifiedUserMembership,
    store: &FsJobRecordStore,
    before: &StoredJob,
    runner: &RunnerId,
    seat: ProfileAdmission,
    binding: [u8; 32],
) -> Result<ManagedClaim, HostError> {
    let request = Request::Submit { job: before.job.id.clone() };
    let mut pending = None;
    // Keep the token outside the callback. The membership guard can still
    // reject the operation after a successful activation but before handoff.
    let checked = index.with_current(Origin::Dispatch(member), &request, |approved| {
        if approved.binding != binding {
            return Err(HostError::Revoked);
        }
        let claim = pending.insert(claim_once(store, approved, before, runner)?);
        let permit = seat.activate(claim).map_err(|_| HostError::Revoked)?;
        approved.check_claim(store, claim)?;
        Ok(permit)
    });
    let Some(claim) = pending else {
        return Err(checked.err().unwrap_or(HostError::Revoked));
    };
    finish_admission(store, claim, binding, checked)
}

fn finish_admission(
    store: &FsJobRecordStore,
    claim: JobClaim,
    binding: [u8; 32],
    checked: Result<ProfilePermit, HostError>,
) -> Result<ManagedClaim, HostError> {
    let permit = match checked {
        Ok(permit) => permit,
        Err(error) => {
            // This token never escaped to a runner. Do not roll back the
            // epoch, retry the work or modify a concurrent cancellation.
            fail_unstarted(store, &claim, binding)?;
            return Err(error);
        }
    };
    Ok(ManagedClaim { claim, binding, started: AtomicBool::new(false), _permit: permit })
}

// Also used on a definite local rejection before entering owner.reserve.
pub(super) fn fail_unstarted(
    store: &FsJobRecordStore, claim: &JobClaim, binding: [u8; 32],
) -> Result<(), HostError> {
    use harw_job_store::mechanics;
    struct Refused;
    impl From<StoreError> for Refused {
        fn from(_: StoreError) -> Self { Self }
    }
    store.records().update_locked_checked(
        claim.job.id.as_str(),
        |row| {
            if row.job.id != claim.job.id || row.scope != claim.scope
                || row.job.kind != JobKind::Custom(KIND.into())
                || row.job.state != JobState::Running || row.lease_epoch != claim.token.epoch
                || row.lease.as_ref().is_none_or(|lease| {
                    lease.holder != claim.lease.holder || !lease.matches_token(&claim.token)
                })
                || !claim.lease.matches_token(&claim.token)
                || row.input != serde_json::json!({ "adapter_binding_v1": binding })
                || row.completion.is_some() || row.cancellation.is_some()
            {
                return Err(Refused);
            }
            let now = Timestamp::now();
            if row.lease.as_ref().is_some_and(|lease| lease.is_expired(now)) {
                let _ = mechanics::expire_if_due(row, now, harw_job_store::LEASE_EXPIRED_EXHAUSTED_REASON)?;
                if row.job.state != JobState::Failed {
                    return Err(Refused);
                }
            } else {
                mechanics::complete(row, &claim.token, now, JobOutcome::Failed {
                    reason: "paired worker refused before reservation".into(),
                })?;
            }
            Ok(())
        },
        || Ok::<(), Refused>(()),
    ).map_err(|_| unavailable())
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
        let cancelled = store.load(&job.id)?;
        assert!(fail_unstarted(&store, &claim, job.binding).is_err());
        assert_eq!(store.load(&job.id)?, cancelled);
        assert!(claim_once(&store, &job, &before, &runner).is_err());
        Ok(())
    }

    #[test]
    fn rejected_activation_closes_only_the_unissued_claim() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let store = FsJobRecordStore::create_ambient(tmp.path())?;
        let job = approved();
        job.submit(&store)?;
        let before = ready(&store, &job, job.binding, 1)?;
        let runner = RunnerId::new("paired-worker")?;
        let claim = claim_once(&store, &job, &before, &runner)?;
        assert!(fail_unstarted(&store, &claim, [9; 32]).is_err());
        job.check_claim(&store, &claim)?;
        let rejected = finish_admission(&store, claim, job.binding, Err(HostError::Revoked));
        assert!(matches!(rejected, Err(HostError::Revoked)));
        let row = store.load(&job.id)?;
        assert_eq!(row.job.state, JobState::Failed);
        assert!(row.lease.is_none());
        assert!(row.completion.is_some());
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
