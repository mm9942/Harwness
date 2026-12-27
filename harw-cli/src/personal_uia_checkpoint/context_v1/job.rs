//! Adapter for the existing worker. Never admits, claims or completes on its own.
use super::publication::{self, Candidate, Current};
use harw_job_runtime::{JobClaim, JobKind, JobOutcome, JobScope, JobState, StoredJob};
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde_json::Value;

pub(in super::super) const KIND: &str = "context_compact_v1";

// A host-generated random handle, never a plaintext digest or bearer capability.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct Handle(pub(in super::super) [u8; 32]);

impl Handle {
    pub(in super::super) fn value(self) -> Option<Value> {
        if self.0 == [0; 32] { return None; }
        serde_json::to_value((1_u8, self.0)).ok()
    }
}

pub(in super::super) fn running_attempt(
    record: &StoredJob, claim: &JobClaim, expected: &JobScope,
    request: Handle, now: Timestamp,
) -> Option<ContentDigest> {
    let token = &claim.token;
    let proof = token.endpoint_commitment();
    if !matches!(&record.job.kind, JobKind::Custom(name) if name == KIND)
        || record.job.id != claim.job.id || claim.job.kind != record.job.kind
        || claim.job.state != JobState::Running || claim.job.attempts != record.job.attempts
        || claim.job.id != token.work_id || !claim.lease.matches_token(token)
        || &record.scope != expected || &claim.scope != expected
        || record.input != request.value()?
        || !record.admits_endpoint_attempt(
            record.job.attempts.checked_add(1)?, token.epoch, proof, now)
    { return None; }
    Some(proof)
}

// The owner activates its reserved per-attempt receipt only after private staging.
// Its sealed entry binds request, job identity, epoch, proof, base and body digest.
pub(in super::super) struct Staged {
    pub(in super::super) work: WorkId,
    pub(in super::super) scope: JobScope,
    pub(in super::super) epoch: u64,
    pub(in super::super) request: Handle,
    pub(in super::super) receipt: Handle,
    pub(in super::super) candidate: Candidate,
}

impl Staged {
    pub(in super::super) fn outcome(&self) -> Option<JobOutcome> {
        if self.request == self.receipt || self.epoch == 0 { return None; }
        Some(JobOutcome::Succeeded { result: self.receipt.value()? })
    }

    // Pass an independent terminal snapshot from JobStore after releasing its lock.
    // The owner reopens the sealed stage through its exact receipt and then invokes
    // this inside the current authority and checkpoint revision guard.
    pub(in super::super) fn compare(
        &self, finished: &StoredJob, expected: &JobScope,
        live: Current, clear: &[u8], tokens: u64,
    ) -> Option<u64> {
        let completion = finished.completion.as_ref()?;
        if &self.scope != expected || &finished.scope != expected
            || self.work != finished.job.id || finished.job.state != JobState::Completed
            || !matches!(&finished.job.kind, JobKind::Custom(name) if name == KIND)
            || finished.lease.is_some() || finished.cancellation.is_some()
            || finished.lease_epoch != self.epoch || finished.input != self.request.value()?
            || completion.outcome != self.outcome()?
        { return None; }
        publication::next_generation(&self.candidate, &live, clear, tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_receipt_alone_cannot_supply_the_winner() -> Result<(), &'static str> {
        use harw_job_runtime::{Budget, Job, JobCompletion, RetryPolicy};
        use harw_types::{ApprovalActor, TenantId, WorkspaceId};
        use jiff::SignedDuration;
        let (candidate, mut live) = publication::tests::fixture();
        let now = Timestamp::now();
        let scope = JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("ws"),
            ApprovalActor::Operator { id: "operator".to_owned() });
        let mut job = Job::new(WorkId::from_str("work-1"), JobKind::Custom(KIND.to_owned()),
            Budget::unbounded(), RetryPolicy { max_attempts: 1,
                base_delay: SignedDuration::from_secs(1), factor: 2.0,
                max_delay: SignedDuration::from_secs(2), jitter: 0.0 }, now);
        job.state = JobState::Completed;
        let s = Staged { work: job.id.clone(), scope: scope.clone(), epoch: 2,
            request: Handle([1; 32]), receipt: Handle([2; 32]), candidate };
        let finished = StoredJob {
            job, scope: scope.clone(), input: s.request.value().ok_or("input")?,
            submitted_at: now, not_before: now, lease: None, lease_epoch: 2,
            completion: Some(JobCompletion { completed_at: now,
                outcome: s.outcome().ok_or("outcome")? }),
            cancellation: None, revision: 3, trace: None,
        };
        live.completed = None;
        assert_eq!(s.compare(&finished, &scope, live, b"summary", 2), None);
        let (_, mut wrong) = publication::tests::fixture();
        wrong.completed = Some(Candidate { attempt: ContentDigest::of(b"old"), ..candidate });
        assert_eq!(s.compare(&finished, &scope, wrong, b"summary", 2), None);
        let (_, current) = publication::tests::fixture();
        assert_eq!(s.compare(&finished, &scope, current, b"summary", 2), Some(5));
        Ok(())
    }

    #[test]
    fn opaque_refs_are_distinct_and_versioned() {
        assert!(Handle([0; 32]).value().is_none());
        let a = Handle([1; 32]).value();
        let b = Handle([2; 32]).value();
        assert_ne!(a, b);
        assert!(a.as_ref().and_then(|v| v.get(0)).and_then(Value::as_u64) == Some(1));
    }
}
