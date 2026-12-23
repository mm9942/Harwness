//! Pure, I/O-free lease and lifecycle mutations of one [`StoredJob`].
//!
//! Each function runs inside [`crate::RecordStore::update_locked`]: it gets
//! the freshly loaded record under the record lock, mutates it, and returns
//! either the result (the record is then persisted) or an error (nothing is
//! persisted, so partial mutations before an error are harmless).
//!
//! # Fencing
//! Every claim advances `lease_epoch` and embeds it in the lease token
//! ([`FencingToken`]). Cancellation and reclaim advance it again, so a token
//! from an earlier holder can never match the record's current epoch. A
//! mutation carrying a stale token is rejected with
//! [`StoreError::StaleLease`] and writes nothing (Job-Runtime-Doc §7, §21.4
//! "stale lease attempts mutation"). Expiry alone moves no ownership: until a
//! takeover drops the lease, its holder may still revive it with
//! [`renew_lapsed`].

use harw_job_core::{
    BudgetUsage, FencingToken, JobCancellation, JobClaim, JobCompletion, JobOutcome,
    JobRuntimeError, JobState, Lease, LeaseToken, StoredJob,
};
use jiff::{SignedDuration, Timestamp};

use crate::error::{Conflict, StaleLease, StoreError, StoreResult};

/// The record's current fencing token (its last issued lease epoch).
#[must_use]
pub fn current_fencing(record: &StoredJob) -> FencingToken {
    FencingToken::new(record.lease_epoch)
}

/// The fencing token a lease token carries.
#[must_use]
pub fn token_fencing(token: &LeaseToken) -> FencingToken {
    FencingToken::new(token.epoch)
}

/// Returns the record's current lease if `token` still authorizes a write
/// at `now`.
///
/// # Errors
/// [`StoreError::StaleLease`]: no lease ([`StaleLease::Missing`]), a
/// mismatching token or superseded fencing epoch
/// ([`StaleLease::TokenMismatch`]), or an expired lease
/// ([`StaleLease::Expired`]).
pub fn verify_lease<'a>(
    record: &'a mut StoredJob,
    token: &LeaseToken,
    now: Timestamp,
) -> StoreResult<&'a mut Lease> {
    let id = record.job.id.clone();
    let lease = fenced_lease(record, token)?;
    if lease.is_expired(now) {
        return Err(StoreError::stale(
            id.as_str(),
            StaleLease::Expired {
                expired_at: lease.expires_at,
            },
        ));
    }
    Ok(lease)
}

/// The record's current lease if `token` names exactly this lease and its
/// fencing epoch is current; says nothing about the expiry.
fn fenced_lease<'a>(record: &'a mut StoredJob, token: &LeaseToken) -> StoreResult<&'a mut Lease> {
    let current = current_fencing(record);
    let id = record.job.id.clone();
    let Some(lease) = record.lease.as_mut() else {
        return Err(StoreError::stale(id.as_str(), StaleLease::Missing));
    };
    if !lease.matches_token(token) || !token_fencing(token).admits(current) {
        return Err(StoreError::stale(id.as_str(), StaleLease::TokenMismatch));
    }
    Ok(lease)
}

/// Maps a job-model error: an expired lease is a lost lease, everything else
/// a rejected transition.
#[must_use]
pub fn job_error(id: &str, error: JobRuntimeError) -> StoreError {
    match error {
        JobRuntimeError::LeaseExpired { expired_at, .. } => {
            StoreError::stale(id, StaleLease::Expired { expired_at })
        }
        error => StoreError::conflict(
            id,
            Conflict::Rejected {
                detail: error.to_string(),
            },
        ),
    }
}

/// Terminal state a completion outcome leads to.
#[must_use]
pub fn outcome_state(outcome: &JobOutcome) -> JobState {
    match outcome {
        JobOutcome::Succeeded { .. } => JobState::Completed,
        JobOutcome::Failed { .. } => JobState::Failed,
        JobOutcome::Cancelled { .. } => JobState::Cancelled,
        JobOutcome::Blocked { .. } => JobState::Blocked,
    }
}

/// Whether `state` admits no further completion.
#[must_use]
pub fn is_terminal(state: JobState) -> bool {
    matches!(
        state,
        JobState::Completed | JobState::Failed | JobState::Cancelled
    )
}

/// Claims a `Ready`, eligible job for `holder`: advances the fencing epoch,
/// issues a fenced lease with `nonce`, sets `Running`, bumps the revision.
///
/// # Errors
/// [`Conflict::InvalidLeaseTtl`], [`Conflict::NotClaimable`],
/// [`Conflict::NotEligible`], [`Conflict::EpochExhausted`], or a mapped
/// job-model error ([`job_error`]).
pub fn claim(
    record: &mut StoredJob,
    holder: &str,
    lease_ttl: SignedDuration,
    now: Timestamp,
    nonce: String,
) -> StoreResult<JobClaim> {
    let id = record.job.id.clone();
    if lease_ttl <= SignedDuration::ZERO {
        return Err(StoreError::conflict(id.as_str(), Conflict::InvalidLeaseTtl));
    }
    if record.job.state != JobState::Ready {
        return Err(StoreError::conflict(
            id.as_str(),
            Conflict::NotClaimable {
                state: record.job.state,
            },
        ));
    }
    if now < record.not_before {
        return Err(StoreError::conflict(
            id.as_str(),
            Conflict::NotEligible {
                not_before: record.not_before,
            },
        ));
    }
    let epoch = current_fencing(record)
        .next()
        .ok_or_else(|| StoreError::conflict(id.as_str(), Conflict::EpochExhausted))?
        .get();
    let lease = Lease::acquire_fenced(id.clone(), holder, now, lease_ttl, epoch, nonce)
        .map_err(|error| job_error(id.as_str(), error))?;
    record.job.state = JobState::Running;
    record.job.updated_at = now;
    record.lease_epoch = epoch;
    record.lease = Some(lease.clone());
    record.revision = record.revision.saturating_add(1);
    Ok(JobClaim {
        job: record.job.clone(),
        scope: record.scope.clone(),
        token: lease.token(),
        lease,
    })
}

/// Extends the current lease by its TTL from `now` (heartbeat).
///
/// # Errors
/// [`StoreError::StaleLease`] from [`verify_lease`] or the lease itself.
pub fn renew(record: &mut StoredJob, token: &LeaseToken, now: Timestamp) -> StoreResult<Lease> {
    let renewed = {
        let id = record.job.id.clone();
        let lease = verify_lease(record, token, now)?;
        lease
            .renew(now)
            .map_err(|error| job_error(id.as_str(), error))?;
        lease.clone()
    };
    record.revision = record.revision.saturating_add(1);
    Ok(renewed)
}

/// Extends the current lease by its TTL from `now` even if it has already
/// expired, for an owner that was paused together with the machine (standby).
///
/// Expiry alone does not move ownership. A takeover does: it drops the lease
/// and advances the fencing epoch under the record lock. A `Running` record
/// that still carries exactly this lease therefore proves that nobody took
/// over. The proof only holds while that lock is held, so this must run
/// inside [`crate::RecordStore::update_locked`]. Holder, epoch and nonce stay
/// unchanged.
///
/// # Errors
/// [`StaleLease::Missing`] if the job is not running or carries no lease,
/// [`StaleLease::TokenMismatch`] for a superseded token, or a mapped time
/// error ([`job_error`]).
pub fn renew_lapsed(
    record: &mut StoredJob,
    token: &LeaseToken,
    now: Timestamp,
) -> StoreResult<Lease> {
    let id = record.job.id.clone();
    if record.job.state != JobState::Running
        || record.completion.is_some()
        || record.cancellation.is_some()
    {
        return Err(StoreError::stale(id.as_str(), StaleLease::Missing));
    }
    let renewed = {
        let lease = fenced_lease(record, token)?;
        let expires_at = now
            .checked_add(lease.ttl)
            .map_err(|error| job_error(id.as_str(), JobRuntimeError::Time(error)))?;
        lease.expires_at = expires_at;
        lease.heartbeat_at = now;
        lease.clone()
    };
    record.revision = record.revision.saturating_add(1);
    Ok(renewed)
}

/// Records the cumulative budget `usage` of a running job under its current,
/// unexpired lease. Usage is monotonic: no field may fall below the stored
/// value. An unchanged `usage` is a no-op (no revision bump). The lease expiry
/// is not touched; returns the usage that is stored after the call.
///
/// # Errors
/// [`StaleLease::TokenMismatch`] if the token names another job,
/// [`Conflict::AlreadyTerminal`], [`verify_lease`] errors, or
/// [`Conflict::Rejected`] for a negative wall time or any field that is
/// lower than the stored value.
pub fn record_usage(
    record: &mut StoredJob,
    token: &LeaseToken,
    usage: &BudgetUsage,
    now: Timestamp,
) -> StoreResult<BudgetUsage> {
    if token.work_id != record.job.id {
        return Err(StoreError::stale(
            record.job.id.as_str(),
            StaleLease::TokenMismatch,
        ));
    }
    if is_terminal(record.job.state) {
        return Err(StoreError::conflict(
            record.job.id.as_str(),
            Conflict::AlreadyTerminal {
                state: record.job.state,
            },
        ));
    }
    verify_lease(record, token, now)?;
    let rejected = |detail: String| {
        StoreError::conflict(record.job.id.as_str(), Conflict::Rejected { detail })
    };
    if usage.wall.is_negative() {
        return Err(rejected("usage: negative wall time".to_owned()));
    }
    let stored = &record.job.usage;
    if usage.tokens < stored.tokens {
        return Err(rejected(format!(
            "usage regression: tokens {} < {}",
            usage.tokens, stored.tokens
        )));
    }
    if usage.wall < stored.wall {
        return Err(rejected(format!(
            "usage regression: wall {} < {}",
            usage.wall, stored.wall
        )));
    }
    if usage.tool_calls < stored.tool_calls {
        return Err(rejected(format!(
            "usage regression: tool_calls {} < {}",
            usage.tool_calls, stored.tool_calls
        )));
    }
    if *usage == *stored {
        return Ok(stored.clone());
    }
    record.job.usage = usage.clone();
    record.job.updated_at = now;
    record.revision = record.revision.saturating_add(1);
    Ok(record.job.usage.clone())
}

/// Completes a non-terminal job exactly once with the current, unexpired
/// lease. Consumes the lease and records the outcome. A worker failure
/// quoting the store's exact expiry marker is identified as a worker report.
///
/// # Errors
/// [`StaleLease::TokenMismatch`] if the token names another job,
/// [`Conflict::AlreadyTerminal`], or [`verify_lease`] errors.
pub fn complete(
    record: &mut StoredJob,
    token: &LeaseToken,
    completed_at: Timestamp,
    mut outcome: JobOutcome,
) -> StoreResult<JobCompletion> {
    if token.work_id != record.job.id {
        return Err(StoreError::stale(
            record.job.id.as_str(),
            StaleLease::TokenMismatch,
        ));
    }
    if is_terminal(record.job.state) {
        return Err(StoreError::conflict(
            record.job.id.as_str(),
            Conflict::AlreadyTerminal {
                state: record.job.state,
            },
        ));
    }
    verify_lease(record, token, completed_at)?;
    // Reserve the exact marker for lease reconciliation. A retry can have
    // the same timestamp and fence as an exhausted first lease. Older
    // records with identical fields cannot be disambiguated on read.
    if let JobOutcome::Failed { reason } = &mut outcome
        && reason.as_str() == crate::LEASE_EXPIRED_EXHAUSTED_REASON
    {
        reason.insert_str(0, "[worker] ");
    }
    let completion = JobCompletion {
        completed_at,
        outcome,
    };
    record.job.state = outcome_state(&completion.outcome);
    record.job.updated_at = completed_at;
    record.lease = None;
    record.completion = Some(completion.clone());
    record.revision = record.revision.saturating_add(1);
    Ok(completion)
}

/// Result of [`cancel`].
#[derive(Debug, Clone, PartialEq)]
pub struct Cancelled {
    /// State before the cancellation.
    pub previous_state: JobState,
    /// The lease that was revoked; an outer supervisor signals its holder.
    pub prior_lease: Option<Lease>,
    /// The recorded terminal completion.
    pub completion: JobCompletion,
}

/// Cancels a `Pending`, `Ready` or `Running` job. A running job's fencing
/// epoch is advanced before its lease is returned, so the old holder can
/// neither renew nor complete afterwards.
///
/// # Errors
/// [`Conflict::EmptyReason`], [`Conflict::NotCancellable`],
/// [`Conflict::EpochExhausted`].
pub fn cancel(record: &mut StoredJob, cancellation: JobCancellation) -> StoreResult<Cancelled> {
    let id = record.job.id.clone();
    if cancellation.reason.trim().is_empty() {
        return Err(StoreError::conflict(id.as_str(), Conflict::EmptyReason));
    }
    let previous_state = record.job.state;
    if !matches!(
        previous_state,
        JobState::Pending | JobState::Ready | JobState::Running
    ) {
        return Err(StoreError::conflict(
            id.as_str(),
            Conflict::NotCancellable {
                state: previous_state,
            },
        ));
    }
    let prior_lease = record.lease.take();
    if previous_state == JobState::Running {
        record.lease_epoch = record
            .lease_epoch
            .checked_add(1)
            .ok_or_else(|| StoreError::conflict(id.as_str(), Conflict::EpochExhausted))?;
    }
    let completion = JobCompletion {
        completed_at: cancellation.cancelled_at,
        outcome: JobOutcome::Cancelled {
            reason: cancellation.reason.clone(),
        },
    };
    record.job.state = JobState::Cancelled;
    record.job.updated_at = cancellation.cancelled_at;
    record.completion = Some(completion.clone());
    record.cancellation = Some(cancellation);
    record.revision = record.revision.saturating_add(1);
    Ok(Cancelled {
        previous_state,
        prior_lease,
        completion,
    })
}

/// Result of [`reclaim`] and [`expire_if_due`].
#[derive(Debug, Clone, PartialEq)]
pub struct Reclaimed {
    /// The revoked lease (the zombie holder to cancel/observe).
    pub expired_lease: Lease,
    /// When the job becomes claimable again; `None` if the retry budget is
    /// exhausted and the job is now terminally `Failed`.
    pub retry_scheduled_for: Option<Timestamp>,
}

/// Explicitly takes a `Running` job away from its (live or dead) holder: the
/// lease is dropped, the fencing epoch advanced, and a failed attempt
/// recorded. With retry budget left the job is `Ready` again at
/// `now + backoff`; otherwise it is `Failed` with `exhausted_reason`.
///
/// # Errors
/// A mapped job-model error (not `Running`, unrepresentable backoff),
/// [`Conflict::Rejected`] if a `Running` job carries no lease,
/// [`Conflict::EpochExhausted`].
pub fn reclaim(
    record: &mut StoredJob,
    now: Timestamp,
    exhausted_reason: &str,
) -> StoreResult<Reclaimed> {
    let id = record.job.id.clone();
    let prior_lease = record.lease.take();
    let retry_scheduled_for = match record.job.record_failure(now) {
        Ok(delay) => Some(
            now.checked_add(delay)
                .map_err(|error| job_error(id.as_str(), JobRuntimeError::Time(error)))?,
        ),
        Err(JobRuntimeError::RetryExhausted { .. }) => {
            record.completion = Some(JobCompletion {
                completed_at: now,
                outcome: JobOutcome::Failed {
                    reason: exhausted_reason.to_owned(),
                },
            });
            None
        }
        Err(error) => return Err(job_error(id.as_str(), error)),
    };
    let Some(expired_lease) = prior_lease else {
        return Err(StoreError::conflict(
            id.as_str(),
            Conflict::Rejected {
                detail: "job is Running but carries no lease to reclaim".to_owned(),
            },
        ));
    };
    record.lease_epoch = record
        .lease_epoch
        .checked_add(1)
        .ok_or_else(|| StoreError::conflict(id.as_str(), Conflict::EpochExhausted))?;
    if let Some(not_before) = retry_scheduled_for {
        record.not_before = not_before;
    }
    record.revision = record.revision.saturating_add(1);
    Ok(Reclaimed {
        expired_lease,
        retry_scheduled_for,
    })
}

/// Revokes the lease of a `Running` job only if it has expired at `now`
/// (restart reconciliation). `Ok(None)`: nothing to do, nothing changed.
///
/// # Errors
/// [`Conflict::Rejected`] if the retry schedule cannot be computed.
pub fn expire_if_due(
    record: &mut StoredJob,
    now: Timestamp,
    exhausted_reason: &str,
) -> StoreResult<Option<Reclaimed>> {
    let Some(lease) = record.lease.clone() else {
        return Ok(None);
    };
    if record.job.state != JobState::Running || !lease.is_expired(now) {
        return Ok(None);
    }
    let id = record.job.id.clone();
    record.lease = None;
    record.lease_epoch = record.lease_epoch.saturating_add(1);
    let rejected =
        |detail: String| StoreError::conflict(id.as_str(), Conflict::Rejected { detail });
    let retry_scheduled_for = match record.job.record_failure(now) {
        Ok(delay) => Some(
            now.checked_add(delay)
                .map_err(|error| rejected(error.to_string()))?,
        ),
        Err(JobRuntimeError::RetryExhausted { .. }) => {
            record.completion = Some(JobCompletion {
                completed_at: now,
                outcome: JobOutcome::Failed {
                    reason: exhausted_reason.to_owned(),
                },
            });
            None
        }
        Err(error) => return Err(rejected(error.to_string())),
    };
    if let Some(not_before) = retry_scheduled_for {
        record.not_before = not_before;
    }
    record.revision = record.revision.saturating_add(1);
    Ok(Some(Reclaimed {
        expired_lease: lease,
        retry_scheduled_for,
    }))
}

#[cfg(test)]
mod tests {
    use super::{cancel, claim, complete, expire_if_due, reclaim, renew, renew_lapsed};
    use crate::error::{StaleLease, StoreError, StoreResult};
    use crate::test_support::{TestResult, ctx};
    use harw_job_core::{
        Budget, Job, JobCancellation, JobKind, JobOutcome, JobScope, JobState, Lease, LeaseToken,
        RetryPolicy, StoredJob, WorkId,
    };
    use harw_types::{ApprovalActor, TenantId, WorkspaceId};
    use jiff::{SignedDuration, Timestamp};

    const TTL: SignedDuration = SignedDuration::from_secs(30);

    fn operator() -> ApprovalActor {
        ApprovalActor::Operator {
            id: "test-operator".to_owned(),
        }
    }

    fn ready_job(now: Timestamp) -> TestResult<StoredJob> {
        let mut job = Job::new(
            WorkId::from_str("job-lapsed"),
            JobKind::Worker,
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 2,
                base_delay: SignedDuration::from_secs(1),
                factor: 2.0,
                max_delay: SignedDuration::from_secs(10),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now)
            .map_err(ctx("mark_ready on a fresh job"))?;
        Ok(StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("test-tenant"),
                WorkspaceId::from_str("test-workspace"),
                operator(),
            ),
            input: serde_json::json!({}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
    }

    /// A job claimed at the epoch, and an instant one hour later: the lease
    /// has lapsed but nobody touched the record.
    fn lapsed() -> TestResult<(StoredJob, LeaseToken, Timestamp)> {
        let start = Timestamp::UNIX_EPOCH;
        let mut record = ready_job(start)?;
        let claimed = claim(&mut record, "runner-a", TTL, start, "nonce-a".to_owned())?;
        let woken = start
            .checked_add(SignedDuration::from_hours(1))
            .map_err(ctx("wake instant"))?;
        Ok((record, claimed.token, woken))
    }

    fn succeeded() -> JobOutcome {
        JobOutcome::Succeeded {
            result: serde_json::json!({}),
        }
    }

    fn refusal(result: StoreResult<Lease>) -> Option<StaleLease> {
        match result {
            Err(StoreError::StaleLease { reason, .. }) => Some(reason),
            _ => None,
        }
    }

    #[test]
    fn the_untouched_owner_renews_a_lapsed_lease_and_completes() -> TestResult {
        let (mut record, token, woken) = lapsed()?;
        let before = record.clone();
        assert!(matches!(
            refusal(renew(&mut record, &token, woken)),
            Some(StaleLease::Expired { .. })
        ));
        assert_eq!(record, before);

        let lease = renew_lapsed(&mut record, &token, woken)?;
        assert_eq!(lease.token(), token);
        assert_eq!(lease.holder, "runner-a");
        assert_eq!(lease.acquired_at, Timestamp::UNIX_EPOCH);
        assert_eq!(lease.heartbeat_at, woken);
        assert_eq!(
            lease.expires_at,
            woken.checked_add(TTL).map_err(ctx("new expiry"))?
        );
        assert_eq!(record.lease, Some(lease));
        assert_eq!(record.lease_epoch, before.lease_epoch);
        assert_eq!(record.revision, before.revision + 1);

        complete(&mut record, &token, woken, succeeded())?;
        assert_eq!(record.job.state, JobState::Completed);
        assert_eq!(
            refusal(renew_lapsed(&mut record, &token, woken)),
            Some(StaleLease::Missing)
        );
        Ok(())
    }

    #[test]
    fn a_takeover_refuses_the_old_owner() -> TestResult {
        let (mut record, token, woken) = lapsed()?;
        let expired = expire_if_due(&mut record, woken, "exhausted")?;
        assert!(expired.is_some());
        assert_eq!(
            refusal(renew_lapsed(&mut record, &token, woken)),
            Some(StaleLease::Missing)
        );
        let eligible = record.not_before;
        claim(&mut record, "runner-b", TTL, eligible, "nonce-b".to_owned())?;
        let taken = record.clone();
        assert_eq!(
            refusal(renew_lapsed(&mut record, &token, eligible)),
            Some(StaleLease::TokenMismatch)
        );
        assert_eq!(record, taken);
        Ok(())
    }

    #[test]
    fn a_revoked_lease_is_never_revived() -> TestResult {
        let (mut reclaimed, token, woken) = lapsed()?;
        reclaim(&mut reclaimed, woken, "exhausted")?;
        assert_eq!(
            refusal(renew_lapsed(&mut reclaimed, &token, woken)),
            Some(StaleLease::Missing)
        );

        let (mut cancelled, token, woken) = lapsed()?;
        cancel(
            &mut cancelled,
            JobCancellation {
                cancelled_at: woken,
                cancelled_by: operator(),
                reason: "operator stopped the task".to_owned(),
            },
        )?;
        assert_eq!(
            refusal(renew_lapsed(&mut cancelled, &token, woken)),
            Some(StaleLease::Missing)
        );
        Ok(())
    }

    #[test]
    fn a_wrong_nonce_under_the_same_epoch_is_refused() -> TestResult {
        let (mut record, mut token, woken) = lapsed()?;
        token.nonce = "nonce-x".to_owned();
        let before = record.clone();
        assert_eq!(
            refusal(renew_lapsed(&mut record, &token, woken)),
            Some(StaleLease::TokenMismatch)
        );
        assert_eq!(record, before);
        Ok(())
    }
}
