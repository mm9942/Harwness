//! Trusted caller only. This module cannot mint a grant or choose a route.
use crate::{kind, Source};
use harw_core::admission::{
    AdmissionContext, AdmissionOutcome, IdempotencyKey, JobAdmissionPolicy,
    JobAdmissionService, JobIntent, SubmitOptions, idempotent_work_id,
};
use harw_job_core::{Budget, BudgetUsage, JobClaim, JobOutcome, JobScope, JobState, StoredJob, WorkId};
use harw_session_store::{ClaimRequest, CompleteRequest, JobStore};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};

#[derive(Debug)]
pub struct Refused;

pub struct Review {
    pub id: WorkId,
    pub scope: JobScope,
    pub binding: ContentDigest,
    pub source: ContentDigest,
    pub budget: Budget,
    pub until: Timestamp,
}

impl Review {
    pub fn task(&self) -> Value {
        json!({ "audio_binding_v1": self.binding.as_bytes() })
    }

    fn limits_ok(&self, now: Timestamp) -> bool {
        self.budget.max_tool_calls == Some(0) && self.until > now
            && self.budget.max_wall.is_some_and(|d| d > SignedDuration::ZERO
                && d <= SignedDuration::from_secs(60)
                && now.checked_add(d).is_ok_and(|t| self.until <= t))
    }

    fn accepts(&self, row: &StoredJob, now: Timestamp) -> bool {
        row.job.id == self.id && row.scope == self.scope && row.job.kind == kind()
            && row.job.budget == self.budget && row.input == self.task()
            && row.job.retry.max_attempts == 1 && row.job.attempts == 0
            && self.limits_ok(row.submitted_at)
            && row.job.budget.check(&row.job.usage).is_ok()
            && row.completion.is_none() && row.cancellation.is_none()
            && row.revision < u64::MAX && now < self.until
    }

    /// Invoke only on a host-private service with an audio-aware policy.
    /// The policy resolves this exact binding to the reviewed sandbox and limits.
    pub fn submit<P: JobAdmissionPolicy>(&self, service: &JobAdmissionService<P>,
            context: &AdmissionContext, key: IdempotencyKey,
            current: impl Fn(&Review) -> bool) -> Result<AdmissionOutcome, Refused> {
        let now = Timestamp::now();
        if self.scope.tenant() != context.tenant() || self.scope.submitter() != context.submitter()
            || self.id != idempotent_work_id(context.tenant(), self.scope.workspace(),
                                            context.submitter(), &key)
            || !self.limits_ok(now) || !current(self)
        { return Err(Refused); }
        let intent = JobIntent {
            workspace: self.scope.workspace().as_str().to_owned(), task: self.task(),
        };
        let options = SubmitOptions {
            idempotency_key: Some(key), requested_budget: Some(self.budget.clone()),
        };
        let result = service.submit(intent, &options, context, now).map_err(|_| Refused)?;
        let row = &result.record;
        if row.scope != self.scope || row.job.id != self.id || row.job.kind != kind()
            || row.input != self.task() || row.job.budget != self.budget
            || row.job.retry.max_attempts != 1 || !current(self) || Timestamp::now() >= self.until
        { return Err(Refused); }
        Ok(result)
    }

    /// The caller retains the grant through the short commit. No model under lock.
    pub fn claim(self, store: &JobStore, row: &StoredJob, request: &ClaimRequest,
                 current: impl Fn(&Review) -> bool) -> Result<Run, Refused> {
        if request.now > Timestamp::now() || request.lease_ttl <= SignedDuration::ZERO
            || !self.accepts(row, Timestamp::now()) || !current(&self)
            || row.job.state != JobState::Ready || row.lease.is_some() || row.lease_epoch != 0
        { return Err(Refused); }
        let claim = store.claim_worker_exact(row, request,
            || Timestamp::now() < self.until && current(&self)).map_err(|_| Refused)?;
        Ok(Run { review: self, claim })
    }
}

pub struct Run { review: Review, claim: JobClaim }
pub struct Issued { review: Review, claim: JobClaim, source: Source }
pub struct Invoked { review: Review, claim: JobClaim }

impl Run {
    /// reserve writes the host's once-only dispatch marker, with no network IO.
    /// On any uncertain outcome reconcile by ID. Never requeue the clip.
    pub fn issue(self, store: &JobStore, source: Source,
                 reserve: impl FnOnce(&Review, &JobClaim) -> bool) -> Result<Issued, Refused> {
        let r = &self.review;
        let c = &self.claim;
        if source.clip().digest() != r.source || c.scope != r.scope
            || c.job.id != r.id || c.token.work_id != r.id || c.token.epoch != 1
            || !c.lease.matches_token(&c.token)
        { return Err(Refused); }
        let ok = store.with_admitted_endpoint_attempt(
            &r.id, 1, c.token.epoch, c.token.endpoint_commitment(),
            |row| r.accepts(row, Timestamp::now())
                && row.lease.as_ref().is_some_and(|l| l.holder == c.lease.holder
                    && l.acquired_at == c.lease.acquired_at && l.matches_token(&c.token))
                && reserve(r, c)
        ).map_err(|_| Refused)?;
        if ok != Some(true) { return Err(Refused); }
        Ok(Issued { review: self.review, claim: self.claim, source })
    }
}

impl Issued {
    /// Invoke only on a fresh owner check. The adapter owns cancellation,
    /// deadline enforcement, provider authorization and independent accounting.
    pub fn invoke<T>(self, store: &JobStore, current: impl Fn(&Review) -> bool,
                     run: impl FnOnce(&Review, &JobClaim, &[u8]) -> T)
        -> Result<(Invoked, T), Refused>
    {
        let Self { review, claim, source } = self;
        let row = store.get(&review.id).map_err(|_| Refused)?;
        if !current(&review) || !review.accepts(&row, Timestamp::now())
            || !row.admits_endpoint_attempt(1, claim.token.epoch,
                    claim.token.endpoint_commitment(), Timestamp::now())
        { return Err(Refused); }
        let output = run(&review, &claim, source.bytes());
        Ok((Invoked { review, claim }, output))
    }
}

impl Invoked {
    /// Host must settle usage independently even on refusal or disconnect.
    /// Pass only a commitment to an already recipient-sealed, journaled result.
    pub fn publish(self, store: &JobStore, usage: &BudgetUsage, sealed: ContentDigest,
                   settled: impl Fn(&Review, ContentDigest) -> bool) -> Result<(), Refused> {
        let r = self.review;
        let token = self.claim.token;
        if Timestamp::now() >= r.until || !settled(&r, sealed)
            || r.budget.check(usage).is_err() || usage.wall < SignedDuration::ZERO
        { return Err(Refused); }
        store.record_usage(&r.id, &token, usage).map_err(|_| Refused)?;
        let request = CompleteRequest {
            token,
            completed_at: Timestamp::now(),
            outcome: JobOutcome::Succeeded {
                result: json!({ "audio_receipt_v1": sealed.as_bytes() }),
            },
        };
        store.complete_checked(&r.id, &request, |lease_end| {
            settled(&r, sealed) && Timestamp::now() < r.until.min(lease_end)
        }).map_err(|_| Refused)?;
        Ok(())
    }
}
