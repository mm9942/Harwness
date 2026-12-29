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
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary {
        return Err(reserved(record));
    }
    claim_inner(record, holder, lease_ttl, now, nonce)
}

fn reserved(record: &StoredJob) -> StoreError {
    StoreError::conflict(record.job.id.as_str(), Conflict::Rejected {
        detail: "job requires its exact reviewed owner".to_owned(),
    })
}

fn is_digest(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(|s| s.len() == 64 && s.bytes().all(|b|
        b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn python_resources_match(record: &StoredJob) -> bool {
    let Some(input) = record.input.as_object() else { return false };
    if input.len() != 2 || !input.get("commitment").is_some_and(is_digest) {
        return false;
    }
    let Some(wire) = input.get("resources") else { return false };
    let Ok(limits) = serde_json::from_value::<harw_job_core::ResourceRequest>(wire.clone())
        else { return false };
    limits.validate().is_ok() && limits.require_rlimits && limits.memory_max.is_some()
        && limits.pids_max.is_some() && limits.cpu_time_max.is_some()
        && limits.file_size_max.is_some() && limits.wall_timeout == record.job.budget.max_wall
        && limits.wall_timeout.is_some_and(|wall| wall > SignedDuration::ZERO)
}

/// Called under the dedicated coordinator's checked claim. The typed
/// executor still verifies the full input, owner and limits under that lock.
pub fn claim_python(
    record: &mut StoredJob, holder: &str, lease_ttl: SignedDuration, now: Timestamp, nonce: String,
) -> StoreResult<JobClaim> {
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::PythonReviewed
        || record.lease_epoch != 0 || record.lease.is_some() || record.job.attempts != 0
        || record.job.retry.max_attempts != 1 || record.job.usage != BudgetUsage::default()
        || record.job.budget.max_tokens != Some(0) || record.job.budget.max_tool_calls != Some(0)
        || record.job.budget.max_wall.is_none_or(|wall| wall <= SignedDuration::ZERO)
        || record.cancellation.is_some() || record.completion.is_some()
        || record.submitted_at > now || record.job.created_at > now
        || !python_resources_match(record)
    {
        return Err(reserved(record));
    }
    claim_inner(record, holder, lease_ttl, now, nonce)
}

pub(crate) fn claim_projection(
    record: &mut StoredJob, holder: &str, lease_ttl: SignedDuration, now: Timestamp, nonce: String,
) -> StoreResult<JobClaim> {
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::FrontendProjection
        || record.lease_epoch != 0 || record.lease.is_some() || record.job.attempts != 0
        || record.job.retry.max_attempts != 1 || record.job.usage != BudgetUsage::default()
        || record.job.budget.max_tokens != Some(0) || record.job.budget.max_tool_calls != Some(0)
        || record.job.budget.max_wall.is_none_or(|wall|
            wall < lease_ttl || wall > SignedDuration::from_secs(30))
        || record.cancellation.is_some() || record.completion.is_some()
        || record.submitted_at > now || record.job.created_at > now
        || !record.input.as_object().is_some_and(|o| o.len() == 1
            && o.get("frontend_review_v1").is_some_and(is_digest))
    {
        return Err(reserved(record));
    }
    claim_inner(record, holder, lease_ttl, now, nonce)
}

const READ_TTL: SignedDuration = SignedDuration::from_secs(60);

fn read_contract(record: &StoredJob, holder: &str) -> bool {
    let v = &record.input;
    record.job.kind.review_route() == harw_job_core::job::ReviewRoute::AssignedRead
        && record.job.id.as_str().starts_with("assigned-read-")
        && record.job.attempts == 0 && record.job.retry.max_attempts == 1
        && record.job.budget.max_tokens == Some(0) && record.job.budget.max_tool_calls == Some(2)
        && record.job.budget.max_wall == Some(READ_TTL)
        && record.cancellation.is_none() && record.completion.is_none()
        && v["schema"] == "harw.assigned-read.job.v1" && v["job"] == record.job.id.as_str()
        && !holder.is_empty() && v["child"] == holder
        && v["call"].as_str().is_some_and(|s| !s.is_empty())
        && v["path"].as_str().is_some_and(|path| !path.contains(['*', '?', '[', ']', '\u{005c}'])
            && path.split('/').all(|c| !matches!(c, "" | "." | "..")))
        && ["digest", "snapshot", "criterion", "actor", "authorization"].iter().all(|k| is_digest(&v[*k]))
        && v["decisions"].as_array().is_some_and(|pair|
            matches!(pair.as_slice(), [a, b] if is_digest(a) && is_digest(b) && a != b))
}

/// Reserved for the single-use admitted child. No renewal or retry.
pub fn claim_assigned_read(
    record: &mut StoredJob, holder: &str, lease_ttl: SignedDuration, now: Timestamp, nonce: String,
) -> StoreResult<JobClaim> {
    if !read_contract(record, holder) || lease_ttl != READ_TTL || record.revision != 0
        || record.lease_epoch != 0 || record.lease.is_some() || record.job.usage != BudgetUsage::default()
        || record.submitted_at > now || record.job.created_at > now
    {
        return Err(reserved(record));
    }
    claim_inner(record, holder, lease_ttl, now, nonce)
}

/// The owner compares both observations before submitting this receipt.
pub fn complete_assigned_read(
    record: &mut StoredJob, token: &LeaseToken, completed_at: Timestamp, outcome: JobOutcome,
) -> StoreResult<JobCompletion> {
    let Some(lease) = &record.lease else { return Err(reserved(record)) };
    if !read_contract(record, &lease.holder) || record.lease_epoch != 1 || token.epoch != 1
        || record.job.state != JobState::Running || completed_at < lease.acquired_at
        || completed_at >= lease.expires_at || record.job.usage.tokens != 0
        || record.job.usage.wall < SignedDuration::ZERO || record.job.usage.wall > READ_TTL
    {
        return Err(reserved(record));
    }
    let mut outcome = outcome;
    match &mut outcome {
        JobOutcome::Blocked { .. } => {}
        JobOutcome::Succeeded { result } => {
            let Some(binding) = record.assigned_read_binding() else { return Err(reserved(record)) };
            let Some(bytes) = result["bytes"].as_u64() else { return Err(reserved(record)) };
            if !(1..=65_536).contains(&bytes) || record.job.usage.tool_calls != 2 || &*result != &serde_json::json!({
                "schema": "harw.assigned-read.result.v1", "binding": binding,
                "child": record.input["child"], "call": record.input["call"],
                "attempt": 1, "lease_epoch": 1, "lease": token.endpoint_commitment(),
                "digest": record.input["digest"], "bytes": bytes,
            }) {
                return Err(reserved(record));
            }
            let publication = record.assigned_read_publication(completed_at, result)
                .ok_or_else(|| reserved(record))?;
            result["publication"] = publication;
        }
        _ => return Err(reserved(record)),
    }
    let mut terminal = record.clone();
    let completion = complete_inner(&mut terminal, token, completed_at, outcome)?;
    if matches!(&completion.outcome, JobOutcome::Succeeded { .. })
        && !terminal.verified_assigned_read_at(completed_at)
    { return Err(reserved(record)); }
    *record = terminal;
    Ok(completion)
}

fn claim_inner(
    record: &mut StoredJob, holder: &str, lease_ttl: SignedDuration, now: Timestamp, nonce: String,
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
    use harw_job_core::job::ReviewRoute;
    match record.job.kind.review_route() {
        ReviewRoute::Ordinary => {}
        ReviewRoute::PythonReviewed if record.lease_epoch == 1
            && record.cancellation.is_none() && record.completion.is_none()
            && record.job.state == JobState::Running && record.lease.as_ref().is_some_and(|lease|
                now >= lease.heartbeat_at && record.job.budget.max_wall.is_some_and(|wall|
                    lease.acquired_at.checked_add(wall).is_ok_and(|end| now < end))) => {}
        _ => return Err(reserved(record)),
    }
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
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary {
        return Err(reserved(record));
    }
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
    outcome: JobOutcome,
) -> StoreResult<JobCompletion> {
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary
        && matches!(outcome, JobOutcome::Succeeded { .. })
    {
        return Err(reserved(record));
    }
    complete_inner(record, token, completed_at, outcome)
}

/// Low-level transition inside the projection owner's locked publication.
/// The delivery witness and immutable manifest are checked by that owner.
/// A generic job completion cannot represent a reviewed delivery.
///
/// # Errors
/// Wrong kind, stale attempt, invalid charge, or lease failure.
pub fn complete_projection(
    record: &mut StoredJob, token: &LeaseToken, completed_at: Timestamp, result: serde_json::Value,
) -> StoreResult<JobCompletion> {
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::FrontendProjection
        || token.epoch != 1 || record.lease_epoch != 1 || record.job.attempts != 0
        || record.job.retry.max_attempts != 1 || record.cancellation.is_some()
        || record.job.usage.tokens != 0 || record.job.usage.tool_calls != 0
        || record.job.budget.check(&record.job.usage).is_err()
        || !result.as_object().is_some_and(|o| o.len() == 4 &&
            ["projection_v1", "bundle", "output"].iter().all(|key|
                o.get(*key).is_some_and(is_digest)) &&
            matches!(o.get("format").and_then(serde_json::Value::as_str), Some("html" | "react-data")))
    {
        return Err(reserved(record));
    }
    complete_inner(record, token, completed_at, JobOutcome::Succeeded { result })
}

/// Terminal supervisor observation only. A successful attempt carries no
/// checkout publication or independent Goal evidence.
pub fn complete_python(
    record: &mut StoredJob, token: &LeaseToken, completed_at: Timestamp, outcome: JobOutcome,
) -> StoreResult<JobCompletion> {
    if record.job.kind.review_route() != harw_job_core::job::ReviewRoute::PythonReviewed
        || token.epoch != 1 || record.lease_epoch != 1 || record.job.attempts != 0
        || record.job.retry.max_attempts != 1 || record.cancellation.is_some()
    {
        return Err(reserved(record));
    }
    if let JobOutcome::Succeeded { result } = &outcome {
        if record.job.usage.tokens != 0 || record.job.usage.tool_calls != 0
            || record.job.budget.check(&record.job.usage).is_err()
            || !python_resources_match(record)
            || result != &serde_json::json!({
                "attempt_id": format!("{}-e1", record.job.id.as_str()),
                "exit": harw_job_core::ExitOutcome::Exited(0).to_string()
            }) || !record.lease.as_ref().is_some_and(|lease|
                completed_at >= lease.heartbeat_at && record.job.budget.max_wall.is_some_and(|wall|
                    lease.acquired_at.checked_add(wall).is_ok_and(|end| completed_at < end)))
        {
            return Err(reserved(record));
        }
    }
    complete_inner(record, token, completed_at, outcome)
}

fn complete_inner(
    record: &mut StoredJob, token: &LeaseToken, completed_at: Timestamp,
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

    #[test]
    fn python_claim_has_no_command_route_or_unbounded_retry() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let mut row = ready_job(now)?;
        row.job.kind = JobKind::Custom(JobKind::PYTHON_REVIEWED.into());
        row.job.retry.max_attempts = 1;
        row.job.budget.max_wall = Some(TTL);
        row.job.budget.max_tool_calls = Some(0);
        row.job.budget.max_tokens = Some(0);
        let limits = harw_job_core::ResourceRequest {
            wall_timeout: Some(TTL), require_rlimits: true, memory_max: Some(64 * 1024 * 1024),
            pids_max: Some(2), cpu_time_max: Some(10), file_size_max: Some(1_024),
            ..Default::default()
        };
        row.input = serde_json::json!({"commitment": "a".repeat(64), "resources": limits});
        let take = |r: &mut StoredJob| super::claim_python(r, "owner", TTL, now, "nonce".into());
        let mut command = row.clone();
        command.input["program"] = serde_json::json!("untrusted");
        assert!(take(&mut command).is_err());
        let mut mismatch = row.clone();
        mismatch.job.budget.max_wall = Some(SignedDuration::from_secs(31));
        assert!(take(&mut mismatch).is_err());
        let held = take(&mut row)?;
        assert!(take(&mut row).is_err());
        assert!(super::complete_python(&mut row, &held.token, now, succeeded()).is_err());
        assert!(super::renew_lapsed(&mut row, &held.token, now).is_err());
        Ok(())
    }

    #[test]
    fn read_publication_requires_live_owner_and_survives_reopen() -> TestResult {
        use harw_types::ContentDigest;
        use serde_json::json;
        let now = Timestamp::UNIX_EPOCH;
        let mut row = ready_job(now)?;
        row.job.id = WorkId::from_str("assigned-read-proof");
        row.job.kind = JobKind::Custom(JobKind::ASSIGNED_READ.into());
        row.job.retry.max_attempts = 1;
        row.job.budget = Budget {
            max_tokens: Some(0), max_tool_calls: Some(2), max_wall: Some(super::READ_TTL),
        };
        let digest = ContentDigest::of(b"proof");
        row.input = json!({
            "schema": "harw.assigned-read.job.v1", "job": row.job.id, "path": "proof.txt",
            "child": "child", "call": "read", "actor": digest, "criterion": digest,
            "snapshot": digest, "digest": digest, "authorization": ContentDigest::of(b"authority"),
            "decisions": [ContentDigest::of(b"appoint"), ContentDigest::of(b"execute")],
        });
        let mut replay = row.clone();
        replay.input["decisions"] = json!([digest, digest]);
        assert!(super::claim_assigned_read(&mut replay, "child", super::READ_TTL, now, "n".into()).is_err());
        let claim = super::claim_assigned_read(&mut row, "child", super::READ_TTL, now, "private-nonce".into())?;
        let mut usage = row.job.usage.clone();
        usage.tool_calls = 2;
        super::record_usage(&mut row, &claim.token, &usage, now)?;
        let result = json!({
            "schema": "harw.assigned-read.result.v1", "binding": row.assigned_read_binding(),
            "child": "child", "call": "read", "attempt": 1, "lease_epoch": 1,
            "lease": claim.token.endpoint_commitment(), "digest": digest, "bytes": 5,
        });
        let before = row.clone();
        let mut forged = result.clone();
        forged["publication"] = json!({});
        assert!(super::complete_assigned_read(&mut row, &claim.token, now,
            JobOutcome::Succeeded { result: forged }).is_err());
        assert_eq!(row, before);
        super::complete_assigned_read(&mut row, &claim.token, now, JobOutcome::Succeeded { result })?;
        let durable = serde_json::to_string(&row)?;
        assert!(!durable.contains("private-nonce"));
        let row: StoredJob = serde_json::from_str(&durable)?;
        assert!(row.verified_assigned_read_at(now));
        for key in ["holder", "epoch", "commitment", "acquired", "deadline", "completed", "revision"] {
            let mut changed = row.clone();
            let Some(JobOutcome::Succeeded { result }) = changed.completion.as_mut().map(|c| &mut c.outcome)
                else { return Err(crate::test_support::TestError::Missing("read result")) };
            result["publication"]["owner"][key] = json!(null);
            assert!(!changed.verified_assigned_read_at(now));
        }
        let mut stale = row.clone();
        stale.revision += 1;
        assert!(!stale.verified_assigned_read_at(now));
        let mut substituted = row;
        substituted.input["call"] = json!("other");
        assert!(!substituted.verified_assigned_read_at(now));
        Ok(())
    }

    #[test]
    fn generic_claim_and_success_cannot_take_reviewed_jobs() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        for kind in ["assigned-read.v1", "assigned-read.v2", "frontend.projection.v1", "frontend.projection.v10", "py3.exec", "py3.reviewed.v1", "python", "nodejs"] {
            let mut row = ready_job(now)?;
            row.job.kind = JobKind::Custom(kind.to_owned());
            let before = row.clone();
            assert!(claim(&mut row, "generic", TTL, now, "nonce".into()).is_err());
            assert_eq!(row, before);
            assert!(super::claim_assigned_read(&mut row, "generic", TTL, now, "nonce".into()).is_err());
            assert!(super::claim_projection(&mut row, "generic", TTL, now, "nonce".into()).is_err());
            let mut ordinary = ready_job(now)?;
            let held = claim(&mut ordinary, "worker", TTL, now, "nonce".into())?;
            ordinary.job.kind = row.job.kind.clone();
            let original = ordinary.clone();
            assert!(super::renew_lapsed(&mut ordinary, &held.token, now).is_err());
            assert!(super::complete(&mut ordinary, &held.token, now,
                JobOutcome::Succeeded { result: serde_json::json!({}) }).is_err());
            assert_eq!(ordinary, original);
        }
        Ok(())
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
