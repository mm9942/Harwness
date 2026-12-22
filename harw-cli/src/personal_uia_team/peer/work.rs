//! Admission, claim and settlement of one analysis or review for another
//! gateway. The recipient alone decides whether and when it starts.
//!
//! The claim in [`begin`] is the no-repeat boundary. Before it a repeated
//! request may start a worker again. After it the work either gets one recorded
//! outcome or stays uncertain and charged until the owner stops it. Every
//! function here runs under the locks of the local owner, so the model call
//! lies between [`begin`] and [`settle`].
use std::sync::Arc;

use harw_job_runtime::{BudgetUsage, JobOutcome, JobState, LeaseToken, StoredJob};
use harw_plan_bridge::team_contribution::{
    ContributionResult, ContributionSpec, TeamError, TeamResult, check_result,
};
use harw_protocol::internal_probe::peer_work::{
    DeclineReason, MAX_WORK_RESULT, Placement, Receipt, State, Ticket, WorkUse,
    assistant_commitment,
};
use harw_session_store::{ClaimRequest, CompleteRequest, JobStore};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};

use super::{
    Side,
    accept::Accept,
    jobs::{self, WORK_FAILED, WORK_FAILED_UNMETERED},
    journal::Journal,
};

/// The only permission to make the model call. A lost value cannot be
/// obtained again. The lease is not renewed, so its placement stays the same.
#[derive(Clone)]
pub(super) struct Claimed {
    token: LeaseToken,
    placement: Placement,
    started: Timestamp,
}

impl Claimed {
    pub fn started(&self) -> Timestamp {
        self.started
    }

    fn held(&self, job: &StoredJob, now: Timestamp) -> bool {
        job.job.state == JobState::Running
            && job.completion.is_none()
            && job.cancellation.is_none()
            && job
                .lease
                .as_ref()
                .is_some_and(|lease| lease.matches_token(&self.token) && !lease.is_expired(now))
    }
}

/// Answer a request without admitting it, and hold nothing for it. The caller
/// has seen under the journal lock that there is no job.
fn unadmitted(
    journal: &mut Journal,
    index: usize,
    status: State,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let held = std::mem::take(&mut journal.entry_mut(index)?.reserved);
    let receipt = jobs::persist(journal, index, status, current)?;
    if held {
        journal.save(current)?;
    }
    Ok(receipt)
}

/// Answer one request to admit. Repeating it returns the same outcome, or
/// asks again while the recipient is not ready for new work.
///
/// `accept` is the operator's entry for this assistant and purpose. It limits
/// the approved grant further and never replaces it.
pub(super) fn offer(
    journal: &mut Journal,
    index: usize,
    accept: Option<&Accept>,
    paused: bool,
    has_model: bool,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let row = journal.entry(index)?;
    let status = row.status();
    if row.side != Side::Recipient
        || row.revoked
        || (row.cancel_requested && !status.terminal())
        || !current()
    {
        return Err(TeamError::Denied);
    }
    let terms = row.grant.terms()?.ok_or(TeamError::Denied)?;
    let store = Arc::new(JobStore::new(&journal.root));
    if let Some(job) = jobs::latest(&store, row)? {
        let receipt = jobs::project(row, &job)?;
        return jobs::keep(journal, index, receipt, current);
    }
    if status.terminal() {
        return row.receipt.clone().ok_or(TeamError::Denied);
    }
    let recipient = &row.grant.request.recipient.instance.key;
    let now = Timestamp::now();
    let accept = accept
        .filter(|entry| entry.assistant == recipient.instance_id && entry.purpose == terms.purpose);
    let refusal = terms
        .refusal(&assistant_commitment(recipient)?)
        .or_else(|| (now >= terms.deadline).then_some(DeclineReason::Expired))
        .or_else(|| match accept {
            None => Some(DeclineReason::PurposeNotAccepted),
            Some(_) if !has_model => Some(DeclineReason::NoModel),
            Some(entry) => entry.refuses(&terms),
        });
    // An entry of this row without a job does not count against itself.
    let others = journal
        .active_work(recipient)
        .saturating_sub(usize::from(row.reserved));
    if let Some(reason) = refusal {
        return unadmitted(journal, index, State::Declined { reason }, current);
    }
    let ready =
        !paused && accept.is_some_and(|entry| entry.open(now) && others < entry.max_parallel());
    if !ready {
        return unadmitted(journal, index, State::Waiting, current);
    }
    match journal.reserve(index, current) {
        // Other work may release its part later.
        Err(TeamError::Budget) => return unadmitted(journal, index, State::Waiting, current),
        reserved => reserved?,
    }
    if !current() {
        return Err(TeamError::Denied);
    }
    let job = jobs::admit(journal, index, store)?;
    let receipt = jobs::project(journal.entry(index)?, &job)?;
    jobs::keep(journal, index, receipt, current)
}

/// Claim admitted work. None if there is nothing to start: it has started
/// before, is stopped, or its deadline has passed.
pub(super) fn begin(
    journal: &mut Journal,
    index: usize,
    current: &dyn Fn() -> bool,
) -> TeamResult<Option<Claimed>> {
    let row = journal.entry(index)?;
    let spec = row.grant.work().ok_or(TeamError::Denied)?;
    if row.side != Side::Recipient || row.revoked || !current() {
        return Err(TeamError::Denied);
    }
    let store = JobStore::new(&journal.root);
    let Some(job) = jobs::latest(&store, row)? else {
        return Ok(None);
    };
    if row.cancel_requested
        || job.job.state != JobState::Ready
        || job.lease_epoch != 0
        || Timestamp::now() >= spec.deadline
    {
        return Ok(None);
    }
    let ready = jobs::project(row, &job)?;
    jobs::keep(journal, index, ready, current)?;
    let row = journal.entry(index)?;
    let now = Timestamp::now();
    let lease_ttl = row
        .grant
        .expires_at
        .duration_since(now)
        .min(jobs::max_lease(row));
    if !current() || lease_ttl <= SignedDuration::ZERO {
        return Err(TeamError::Denied);
    }
    // An error from here on is never tried again as if nothing had started.
    let claim = store
        .claim_exact(
            &job,
            &ClaimRequest {
                now,
                lease_ttl,
                worker_id: jobs::worker(row).into(),
            },
        )
        .map_err(|_| TeamError::Job)?;
    let job = jobs::latest(&store, row)?.ok_or(TeamError::Job)?;
    let placement = jobs::placement(row, &job)?;
    let running = jobs::project(row, &job)?;
    jobs::keep(journal, index, running, current)?;
    Ok(Some(Claimed {
        token: claim.token,
        placement,
        started: now,
    }))
}

/// Whether exactly this attempt may still go on. Takes no journal lock.
pub(super) fn live(store: &JobStore, claimed: &Claimed) -> bool {
    store
        .get(&claimed.token.work_id)
        .is_ok_and(|job| claimed.held(&job, Timestamp::now()))
}

/// The receipt of a usable result. None if a limit or a rule is broken.
fn completed(
    ticket: &Ticket,
    placement: Placement,
    spec: &ContributionSpec,
    result: ContributionResult,
    used: WorkUse,
) -> TeamResult<Option<Receipt>> {
    if used
        .tokens
        .is_some_and(|tokens| tokens > spec.max_tokens.get())
        || !check_result(spec, &result)
    {
        return Ok(None);
    }
    let text = serde_json::to_vec(&result)?;
    let Some(bytes) = u32::try_from(text.len())
        .ok()
        .filter(|bytes| (1..=MAX_WORK_RESULT).contains(bytes))
    else {
        return Ok(None);
    };
    let mut receipt = Receipt::new(
        ticket.clone(),
        State::Completed {
            placement,
            result: ContentDigest::of(&text),
            bytes,
            used,
        },
    )?;
    receipt.output = Some(Box::new(result));
    Ok(Some(receipt))
}

/// Record the only outcome of an attempt. Without a usable `result` it is a
/// failure with its true use. `tokens` is None if nobody measured them, and
/// then the whole limit is charged. Refused once the lease has ended.
pub(super) fn settle(
    journal: &mut Journal,
    index: usize,
    claimed: &Claimed,
    result: Option<ContributionResult>,
    tokens: Option<u64>,
    wall_secs: u64,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let row = journal.entry(index)?;
    let spec = row.grant.work().ok_or(TeamError::Denied)?;
    let work = &row.ticket.work_id;
    let store = JobStore::new(&journal.root);
    let job = jobs::latest(&store, row)?.ok_or(TeamError::Job)?;
    if job.completion.is_some() {
        // Recorded before, but the journal may not know it yet.
        let receipt = jobs::project(row, &job)?;
        return jobs::keep(journal, index, receipt, current);
    }
    if row.side != Side::Recipient
        || row.status().placement() != Some(claimed.placement)
        || !claimed.held(&job, Timestamp::now())
    {
        return Err(TeamError::Job);
    }
    let used = WorkUse { tokens, wall_secs };
    let done = match result {
        Some(result) => completed(&row.ticket, claimed.placement, spec, result, used)?,
        None => None,
    };
    let outcome = match done {
        Some(receipt) => JobOutcome::Succeeded {
            result: serde_json::to_value(receipt)?,
        },
        None => JobOutcome::Failed {
            reason: if tokens.is_some() {
                WORK_FAILED
            } else {
                WORK_FAILED_UNMETERED
            }
            .into(),
        },
    };
    if !current() {
        return Err(TeamError::Denied);
    }
    // The use comes first. A crash in between leaves a charged attempt.
    store
        .record_usage(
            work,
            &claimed.token,
            &BudgetUsage {
                tokens: tokens.unwrap_or(spec.max_tokens.get()),
                wall: SignedDuration::from_secs(i64::try_from(wall_secs).unwrap_or(i64::MAX)),
                tool_calls: 0,
            },
        )
        .map_err(|_| TeamError::Job)?;
    store
        .complete_checked(
            work,
            &CompleteRequest {
                token: claimed.token.clone(),
                completed_at: Timestamp::now(),
                outcome,
            },
            |deadline| {
                deadline == claimed.placement.expires_at && Timestamp::now() < deadline && current()
            },
        )
        .map_err(|_| TeamError::Job)?;
    let job = jobs::latest(&store, row)?.ok_or(TeamError::Job)?;
    let receipt = jobs::project(row, &job)?;
    jobs::keep(journal, index, receipt, current)
}
