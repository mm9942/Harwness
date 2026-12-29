//! What the coordinator needs from a job store beyond [`JobRecordStore`].
//!
//! [`JobRecordStore`] covers the fenced record mutations. The coordinator
//! additionally reads a single record (to rebuild a claim after a restart)
//! and keeps one attempt sidecar per attempt (see [`super::attempt`]).
//! [`FsJobRecordStore`] implements both on top of
//! [`harw_job_store::RecordStore::write_sidecar`].

use harw_job_core::{JobClaim, JobOutcome, RunnerId, StoredJob};
use super::runner::python::{DispatchKey, ReviewedPythonSpec};
use harw_job_store::{
    ClaimTerms, Conflict, FsJobRecordStore, JobRecordStore, StoreError, StoreResult,
};
use harw_types::WorkId;

use super::attempt::ATTEMPTS_SIDECAR;

/// Trusted local admission recheck for the exact locked durable job record.
/// Use the supplied record instead of reacquiring its mutation lock.
pub type ExistingJobReview = Box<dyn FnOnce(&StoredJob) -> StoreResult<()> + Send>;

/// A [`JobRecordStore`] the coordinator can run on.
///
/// Implementations are shared between coordinator tasks and called from
/// Tokio's blocking pool.
pub trait CoordinatorStore: JobRecordStore + Send + Sync + 'static {
    /// Loads one job record.
    ///
    /// # Errors
    /// [`harw_job_store::StoreError::NotFound`], corrupt record, I/O.
    fn load_job(&self, job: &WorkId) -> StoreResult<StoredJob>;

    /// Claims exactly the record the caller validated, under the mutation lock.
    /// Any change (including input, scope, scheduling or cancellation) refuses
    /// the claim without allocating a lease. Backends must opt in atomically;
    /// a separate load followed by `claim_job` cannot satisfy this contract.
    ///
    /// # Errors
    /// Unsupported backend, changed record, or the normal claim errors.
    fn claim_existing_job(
        &self,
        _expected: StoredJob,
        _runner: &RunnerId,
        _terms: ClaimTerms,
    ) -> StoreResult<JobClaim> {
        Err(StoreError::Unsupported {
            operation: "claim_existing_job",
            detail: "store does not implement atomic validated-record claiming".to_owned(),
        })
    }

    /// Validates current local authority and claims the exact reviewed record
    /// under one mutation lock. Backends must not run the review before taking
    /// that lock or delegate to an unchecked claim after releasing it.
    fn claim_reviewed_existing_job(
        &self,
        _expected: StoredJob,
        _runner: &RunnerId,
        _terms: ClaimTerms,
        _review: ExistingJobReview,
    ) -> StoreResult<JobClaim> {
        Err(StoreError::Unsupported {
            operation: "claim_reviewed_existing_job",
            detail: "store does not implement locked admission review".to_owned(),
        })
    }

    /// Explicit backend opt-in. The coordinator supplies a one-use key.
    fn claim_python(
        &self, _: DispatchKey, _: StoredJob, _: &RunnerId, _: ClaimTerms, _: ExistingJobReview,
    ) -> StoreResult<JobClaim> {
        Err(python_refusal())
    }

    /// The reserved lane cannot use a generic successful transition.
    fn complete_python(
        &self, _: DispatchKey, _: &JobClaim, _: &ReviewedPythonSpec, _: JobOutcome,
    ) -> StoreResult<()> {
        Err(python_refusal())
    }

    /// Atomically writes (or replaces) the attempt sidecar `attempt`.
    ///
    /// # Errors
    /// Invalid id, I/O.
    fn write_attempt(&self, attempt: &str, bytes: &[u8]) -> StoreResult<()>;

    /// Reads the attempt sidecar `attempt`; `Ok(None)` if absent.
    ///
    /// # Errors
    /// Invalid id, I/O.
    fn read_attempt(&self, attempt: &str) -> StoreResult<Option<Vec<u8>>>;
}

fn python_refusal() -> StoreError {
    StoreError::Unsupported {
        operation: "reviewed Python",
        detail: "missing or changed locked Python admission".into(),
    }
}

impl CoordinatorStore for FsJobRecordStore {
    fn load_job(&self, job: &WorkId) -> StoreResult<StoredJob> {
        self.load(job)
    }

    fn claim_existing_job(
        &self,
        expected: StoredJob,
        runner: &RunnerId,
        terms: ClaimTerms,
    ) -> StoreResult<JobClaim> {
        self.claim_reviewed_existing_job(expected, runner, terms, Box::new(|_| Ok(())))
    }

    fn claim_reviewed_existing_job(
        &self,
        expected: StoredJob,
        runner: &RunnerId,
        terms: ClaimTerms,
        review: ExistingJobReview,
    ) -> StoreResult<JobClaim> {
        self.records().update_locked_checked(
            expected.job.id.as_str(),
            |record| {
                if *record != expected {
                    return Err(StoreError::Conflict {
                        id: expected.job.id.as_str().to_owned(),
                        conflict: Conflict::Rejected {
                            detail: "job changed after process dispatch validation".to_owned(),
                        },
                    });
                }
                let nonce = WorkId::new().as_str().to_owned();
                harw_job_store::mechanics::claim(
                    record,
                    runner.as_str(),
                    terms.lease_ttl,
                    terms.now,
                    nonce,
                )
            },
            || review(&expected),
        )
    }

    fn claim_python(
        &self, _: DispatchKey, expected: StoredJob, runner: &RunnerId, terms: ClaimTerms,
        review: ExistingJobReview,
    ) -> StoreResult<JobClaim> {
        let window = std::cell::Cell::new(None);
        self.records().update_locked_checked(
            expected.job.id.as_str(),
            |record| {
                if *record != expected { return Err(python_refusal()); }
                let claim = harw_job_store::mechanics::claim_python(
                    record, runner.as_str(), terms.lease_ttl, jiff::Timestamp::now(),
                    WorkId::new().as_str().to_owned(),
                )?;
                let start = claim.lease.acquired_at;
                let end = record.job.budget.max_wall.and_then(|wall| start.checked_add(wall).ok())
                    .ok_or_else(python_refusal)?;
                window.set(Some((start, end.min(claim.lease.expires_at))));
                Ok(claim)
            },
            || {
                review(&expected)?;
                let now = jiff::Timestamp::now();
                if window.get().is_none_or(|(start, end)| now < start || now >= end) {
                    return Err(python_refusal());
                }
                Ok(())
            },
        )
    }

    fn complete_python(
        &self, _: DispatchKey, claim: &JobClaim, spec: &ReviewedPythonSpec, outcome: JobOutcome,
    ) -> StoreResult<()> {
        let until = std::cell::Cell::new(None);
        self.records().update_locked_checked(
            claim.job.id.as_str(),
            |record| {
                if !spec.same_claim(record, claim) { return Err(python_refusal()); }
                let lease = record.lease.as_ref().ok_or_else(python_refusal)?;
                let end = if matches!(&outcome, JobOutcome::Succeeded { .. }) {
                    let wall = record.job.budget.max_wall.ok_or_else(python_refusal)?;
                    lease.acquired_at.checked_add(wall).map_err(|_| python_refusal())?
                        .min(lease.expires_at)
                } else {
                    lease.expires_at
                };
                until.set(Some((lease.heartbeat_at, end)));
                harw_job_store::mechanics::complete_python(
                    record, &claim.token, jiff::Timestamp::now(), outcome,
                ).map(|_| ())
            },
            || {
                let now = jiff::Timestamp::now();
                if until.get().is_none_or(|(start, end)| now < start || now >= end) {
                    return Err(python_refusal());
                }
                Ok(())
            },
        )
    }

    fn write_attempt(&self, attempt: &str, bytes: &[u8]) -> StoreResult<()> {
        self.records()
            .write_sidecar(ATTEMPTS_SIDECAR, attempt, bytes)
    }

    fn read_attempt(&self, attempt: &str) -> StoreResult<Option<Vec<u8>>> {
        self.records().read_sidecar(ATTEMPTS_SIDECAR, attempt)
    }
}
