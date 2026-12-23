//! Receiver-side placement, effect and reconciliation of both kinds of work.
//! A text review runs here, without a model, network, generic tool, write or
//! delegation capability. `work.rs` admits and settles an analysis or review,
//! and only observation and cancellation of it pass through [`handle`].
use std::{num::NonZeroU64, path::PathBuf, sync::Arc};

use harw_authority::{
    Permission, PermissionSet, SandboxSpec, WorkspaceBinding, WorkspaceRegistration,
    WorkspaceRegistry,
};
use harw_core::admission::{
    AdmissionContext, JobAdmissionError, JobAdmissionPolicy, JobAdmissionService, JobIntent,
    ResolvedAdmission, SubmitOptions,
};
use harw_job_runtime::{
    Budget, BudgetUsage, JobKind, JobOutcome, JobState, RetryPolicy, StoredJob,
};
use harw_plan_bridge::team_contribution::{TeamError, TeamResult, check_result};
use harw_protocol::internal_probe::peer_work::{Action, Placement, Receipt, State, WorkUse};
use harw_session_store::{
    CancelRequest, ClaimRequest, CompleteRequest, JobStore, SessionStoreError,
};
use harw_types::ApprovalActor;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::{
    Side,
    grant::MAX_LEASE_SECS,
    journal::{Entry, Journal},
};

const WORKER: &str = "personal-uia-text-review-v1";
const WORK_WORKER: &str = "personal-uia-assistant-work-v1";
/// Lets a finished attempt record its outcome after the approved run time.
const WORK_LEASE_MARGIN_SECS: i64 = 60;
const FAILED: &str = "approved text could not be verified";
/// The measured use is stored with the job.
pub(super) const WORK_FAILED: &str = "peer contribution failed";
/// The use is unknown. The job is charged with the whole limit.
pub(super) const WORK_FAILED_UNMETERED: &str = "peer contribution failed with unknown use";
const STOPPED: &str = "exact peer contribution cancelled";

pub(super) fn worker(row: &Entry) -> &'static str {
    if row.grant.work().is_some() {
        WORK_WORKER
    } else {
        WORKER
    }
}

fn budget(row: &Entry) -> Budget {
    let (tokens, wall) = row.grant.work().map_or((0, MAX_LEASE_SECS), |spec| {
        (spec.max_tokens.get(), i64::from(spec.wall_secs.get()))
    });
    Budget {
        max_tokens: Some(tokens),
        max_tool_calls: Some(0),
        max_wall: Some(SignedDuration::from_secs(wall)),
    }
}

pub(super) fn max_lease(row: &Entry) -> SignedDuration {
    SignedDuration::from_secs(row.grant.work().map_or(MAX_LEASE_SECS, |spec| {
        i64::from(spec.wall_secs.get()) + WORK_LEASE_MARGIN_SECS
    }))
}

fn retry() -> Result<RetryPolicy, JobAdmissionError> {
    let delay = SignedDuration::from_secs(1);
    Ok(RetryPolicy::try_new(1, delay, 1.0, delay)?)
}

fn task(row: &Entry) -> Value {
    if row.grant.work().is_some() {
        // The operation commits to the brief, the artifacts and every limit.
        return json!({
            "kind": WORK_WORKER, "operation": row.ticket.operation,
            "logical_key": row.ticket.logical_key, "attempt": row.ticket.attempt,
        });
    }
    json!({
        "kind": WORKER, "operation": row.ticket.operation, "logical_key": row.ticket.logical_key,
        "attempt": row.ticket.attempt, "evidence": row.grant.request.artifact,
    })
}

struct Policy {
    context: AdmissionContext,
    workspace: WorkspaceBinding,
    task: Value,
    worker: &'static str,
    budget: Budget,
}

impl JobAdmissionPolicy for Policy {
    fn resolve(
        &self,
        context: &AdmissionContext,
        workspace: &WorkspaceBinding,
        task: &Value,
    ) -> Result<ResolvedAdmission, JobAdmissionError> {
        if &self.context != context || &self.workspace != workspace || &self.task != task {
            return Err(JobAdmissionError::PolicyRejected(
                "peer review scope".into(),
            ));
        }
        Ok(ResolvedAdmission {
            kind: JobKind::Custom(self.worker.into()),
            budget: self.budget.clone(),
            retry: retry()?,
            sandbox: SandboxSpec::from_resolved(
                workspace.clone(),
                PermissionSet::from_policy([Permission::ReadWorkspace]),
            ),
        })
    }
}

pub(super) fn admit(journal: &Journal, index: usize, jobs: Arc<JobStore>) -> TeamResult<StoredJob> {
    let row = journal.entry(index)?;
    let tenant = row
        .grant
        .request
        .recipient
        .instance
        .key
        .scope
        .tenant
        .clone();
    let workspace = row.grant.workspace()?;
    let relative = PathBuf::from("evidence").join(row.ticket.operation.to_string());
    let registry = WorkspaceRegistry::build(
        &journal.root,
        [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: relative.clone(),
        }],
    )
    .map_err(|_| TeamError::Denied)?;
    let resolved = registry
        .resolve(&tenant, &workspace)
        .map_err(|_| TeamError::Denied)?;
    if resolved.canonical_root() != journal.root.join(relative) {
        return Err(TeamError::Denied);
    }
    let context = AdmissionContext::new(tenant, row.grant.actor()?);
    let intent = JobIntent {
        workspace: workspace.as_str().to_owned(),
        task: task(row),
    };
    let policy = Policy {
        context: context.clone(),
        workspace: resolved,
        task: intent.task.clone(),
        worker: worker(row),
        budget: budget(row),
    };
    let options = SubmitOptions {
        idempotency_key: Some(row.grant.key()?),
        requested_budget: Some(budget(row)),
    };
    let outcome = JobAdmissionService::new(jobs, Arc::new(registry), policy)
        .submit(intent, &options, &context, Timestamp::now())
        .map_err(|_| TeamError::Denied)?;
    verify(row, &outcome.record)?;
    Ok(outcome.record)
}

fn verify(row: &Entry, job: &StoredJob) -> TeamResult<()> {
    // A model may use more than the limit. That ends as a failure which keeps
    // the true use.
    let measured = row.grant.work().is_some();
    if !row.reserved
        || job.job.id != row.ticket.work_id
        || job.input != task(row)
        || job.scope.tenant() != &row.grant.request.recipient.instance.key.scope.tenant
        || job.scope.submitter() != &row.grant.actor()?
        || job.scope.workspace() != &row.grant.workspace()?
        || job.job.kind != JobKind::Custom(worker(row).into())
        || job.job.budget != budget(row)
        || (!measured && job.job.usage.tokens != 0)
        || job.job.usage.tool_calls != 0
        || (!measured && job.job.usage.wall > SignedDuration::from_secs(MAX_LEASE_SECS))
        || job.job.retry != retry().map_err(|_| TeamError::Denied)?
        || job.job.attempts.checked_add(1) != Some(row.ticket.attempt.get())
        || job.submitted_at >= row.grant.expires_at
    {
        return Err(TeamError::Conflict);
    }
    Ok(())
}

pub(super) fn latest(jobs: &JobStore, row: &Entry) -> TeamResult<Option<StoredJob>> {
    match jobs.get(&row.ticket.work_id) {
        Ok(job) => {
            verify(row, &job)?;
            Ok(Some(job))
        }
        Err(SessionStoreError::JobNotFound { .. })
            if matches!(
                row.status(),
                State::Unseen
                    | State::Waiting
                    | State::Declined { .. }
                    | State::CancelledBeforeAdmission,
            )
            // An admitted analysis or review had a job. If that is lost, its
            // outcome is unknown, and it must not be admitted once more.
            || (row.status() == State::Reserved && row.grant.work().is_none()) =>
        {
            Ok(None)
        }
        _ => Err(TeamError::Denied),
    }
}

pub(super) fn placement(row: &Entry, job: &StoredJob) -> TeamResult<Placement> {
    let lease = job.lease.as_ref().ok_or(TeamError::Denied)?;
    if job.lease_epoch != 1
        || lease.epoch != job.lease_epoch
        || lease.work_id != job.job.id
        || lease.holder != worker(row)
        || job.cancellation.is_some()
        || job.completion.is_some()
        || lease.ttl > max_lease(row)
        || lease.acquired_at != lease.heartbeat_at
    {
        return Err(TeamError::Conflict);
    }
    Ok(Placement {
        lease_epoch: NonZeroU64::MIN,
        lease_commitment: lease.token().endpoint_commitment(),
        expires_at: lease.expires_at,
    })
}

// Reconstruct the terminal receipt from the actual job even if the process
// died after the JobStore rename and before the journal or HTTP reply.
pub(super) fn project(row: &Entry, job: &StoredJob) -> TeamResult<Receipt> {
    verify(row, job)?;
    let prior = row.status();
    let work = row.grant.work();
    let outcome = job
        .completion
        .as_ref()
        .map(|completion| &completion.outcome);
    let status = match (job.job.state, outcome) {
        (JobState::Ready, None)
            if job.lease_epoch == 0
                && job.lease.is_none()
                && matches!(prior, State::Unseen | State::Waiting | State::Reserved) =>
        {
            State::Reserved
        }
        (JobState::Running, None) => {
            let placement = placement(row, job)?;
            if prior.placement().is_some_and(|p| p != placement) || prior.terminal() {
                return Err(TeamError::Conflict);
            }
            if matches!(prior, State::Uncertain { .. }) || Timestamp::now() >= placement.expires_at
            {
                State::Uncertain { placement }
            } else if work.is_some() {
                State::Running { placement }
            } else {
                State::Placed { placement }
            }
        }
        (JobState::Completed, Some(JobOutcome::Succeeded { result })) => {
            let receipt: Receipt = serde_json::from_value(result.clone())?;
            let expected = match receipt.status {
                State::Reviewed { .. } => {
                    matches!(prior, State::Uncertain { .. } | State::Reviewed { .. })
                }
                State::Completed { .. } => {
                    matches!(
                        prior,
                        State::Running { .. } | State::Uncertain { .. } | State::Completed { .. }
                    ) && work
                        .zip(receipt.output.as_deref())
                        .is_some_and(|(spec, output)| check_result(spec, output))
                }
                _ => false,
            };
            if !expected
                || prior.placement() != receipt.status.placement()
                || job.lease_epoch != 1
                || job.lease.is_some()
                || !receipt.matches(&row.grant.command(Action::Inspect)?)
            {
                return Err(TeamError::Conflict);
            }
            return Ok(receipt);
        }
        (JobState::Failed, Some(JobOutcome::Failed { reason }))
            if work.is_none()
                && reason == FAILED
                && job.lease_epoch == 1
                && job.lease.is_none()
                && matches!(prior, State::Uncertain { .. } | State::Failed { .. }) =>
        {
            State::Failed {
                placement: prior.placement().ok_or(TeamError::Conflict)?,
                used: None,
            }
        }
        (JobState::Failed, Some(JobOutcome::Failed { reason }))
            if work.is_some()
                && (reason == WORK_FAILED || reason == WORK_FAILED_UNMETERED)
                && job.lease_epoch == 1
                && job.lease.is_none()
                && matches!(
                    prior,
                    State::Running { .. } | State::Uncertain { .. } | State::Failed { .. }
                ) =>
        {
            State::Failed {
                placement: prior.placement().ok_or(TeamError::Conflict)?,
                used: Some(WorkUse {
                    tokens: (reason == WORK_FAILED).then_some(job.job.usage.tokens),
                    wall_secs: u64::try_from(job.job.usage.wall.as_secs())
                        .map_err(|_| TeamError::Conflict)?,
                }),
            }
        }
        (JobState::Cancelled, Some(JobOutcome::Cancelled { reason }))
            if reason == STOPPED
                && job.lease.is_none()
                && row.cancel_requested
                && job.cancellation.is_some()
                && job.lease_epoch == if prior.placement().is_some() { 2 } else { 0 } =>
        {
            State::Cancelled {
                placement: prior.placement(),
                started: matches!(
                    prior,
                    State::Running { .. }
                        | State::Uncertain { .. }
                        | State::Cancelled { started: true, .. }
                ),
            }
        }
        _ => return Err(TeamError::Conflict),
    };
    Ok(Receipt::new(row.ticket.clone(), status)?)
}

// A workbench read cannot reconcile the journal. Only report an already
// recorded recipient receipt that agrees with the exact current job.
pub(super) fn receipt_job(journal: &Journal, row: &Entry) -> TeamResult<Option<StoredJob>> {
    if row.side != Side::Recipient {
        return Err(TeamError::Denied);
    }
    let job = latest(&JobStore::new(&journal.root), row)?;
    match &job {
        None if matches!(
            row.status(),
            State::CancelledBeforeAdmission | State::Waiting | State::Declined { .. }
        ) => {}
        Some(job) => {
            let actual = project(row, job)?.status;
            if actual != row.status()
                && !matches!((row.status(), actual),
                    (State::Placed { placement: prior } | State::Running { placement: prior },
                        State::Uncertain { placement }) if prior == placement)
            {
                return Err(TeamError::Conflict);
            }
        }
        None => return Err(TeamError::Denied),
    }
    Ok(job)
}

pub(super) fn persist(
    journal: &mut Journal,
    index: usize,
    status: State,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let receipt = Receipt::new(journal.entry(index)?.ticket.clone(), status)?;
    keep(journal, index, receipt, current)
}

/// Record a projected receipt. The returned one still has its text.
pub(super) fn keep(
    journal: &mut Journal,
    index: usize,
    receipt: Receipt,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    journal.record(index, receipt.clone(), current)?;
    current().then_some(receipt).ok_or(TeamError::Denied)
}

fn execute(
    jobs: &JobStore,
    journal: &mut Journal,
    index: usize,
    job: &StoredJob,
    admitted: Placement,
    current: &dyn Fn() -> bool,
) -> TeamResult<()> {
    let lease = job.lease.as_ref().ok_or(TeamError::Denied)?;
    let token = lease.token();
    if placement(journal.entry(index)?, job)? != admitted
        || !current()
        || lease.is_expired(Timestamp::now())
    {
        return Err(TeamError::Denied);
    }
    // Durable no-repeat boundary. A crash from here on must retain the
    // charge and await reconciliation, even when the file is unchanged.
    persist(
        journal,
        index,
        State::Uncertain {
            placement: admitted,
        },
        current,
    )?;
    let row = journal.entry(index)?;
    let ticket = &row.ticket;
    let review = jobs
        .with_admitted_endpoint_attempt(
            &ticket.work_id,
            ticket.attempt.get(),
            admitted.lease_epoch.get(),
            admitted.lease_commitment,
            |running| {
                if running != job || !current() {
                    return Err(TeamError::Denied);
                }
                journal.review(index)
            },
        )
        .map_err(|_| TeamError::Denied)?
        .ok_or(TeamError::Denied)?;
    let outcome = match review {
        Ok(review) => JobOutcome::Succeeded {
            result: serde_json::to_value(Receipt::new(
                ticket.clone(),
                State::Reviewed {
                    placement: admitted,
                    review,
                },
            )?)?,
        },
        Err(TeamError::Evidence) => JobOutcome::Failed {
            reason: FAILED.into(),
        },
        Err(error) => return Err(error),
    };
    let now = Timestamp::now();
    if !current() || lease.is_expired(now) || now < lease.acquired_at {
        return Err(TeamError::Denied);
    }
    jobs.record_usage(
        &ticket.work_id,
        &token,
        &BudgetUsage {
            wall: now.duration_since(lease.acquired_at),
            ..BudgetUsage::default()
        },
    )
    .map_err(|_| TeamError::Denied)?;
    jobs.complete_checked(
        &ticket.work_id,
        &CompleteRequest {
            token,
            completed_at: Timestamp::now(),
            outcome,
        },
        |deadline| deadline == admitted.expires_at && Timestamp::now() < deadline && current(),
    )
    .map_err(|_| TeamError::Denied)?;
    Ok(())
}

/// All mutating paths serialize on the same local owner journal. Network
/// waits are always outside this critical section. A local owner stop does
/// not require, or synthesize, a remote cancel grant.
pub(super) fn handle(
    journal: &mut Journal,
    index: usize,
    action: Action,
    local_stop: Option<ApprovalActor>,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let row = journal.entry(index)?;
    if row.side != Side::Recipient
        || !current()
        || (row.revoked && local_stop.is_none())
        // Only `work::offer` admits this kind, and only its worker starts it.
        || (row.grant.work().is_some()
            && matches!(action, Action::Admit | Action::Execute { .. }))
        || (local_stop.is_some() && action != Action::Cancel)
        || (action == Action::Cancel && local_stop.is_none() && !row.grant.allow_origin_cancel)
        || (row.cancel_requested
            && matches!(action, Action::Admit | Action::Execute { .. })
            && !row.status().terminal())
    {
        return Err(TeamError::Denied);
    }
    if matches!(
        row.status(),
        State::CancelledBeforeAdmission | State::Declined { .. }
    ) {
        return if matches!(action, Action::Execute { .. }) {
            Err(TeamError::Denied)
        } else {
            row.receipt.clone().ok_or(TeamError::Denied)
        };
    }
    let jobs = Arc::new(JobStore::new(&journal.root));
    let mut existing = latest(&jobs, row)?;
    if action == Action::Admit && existing.is_none() {
        journal.reserve(index, current)?;
        if !current() {
            return Err(TeamError::Denied);
        }
        existing = Some(admit(journal, index, jobs.clone())?);
    }
    let Some(mut job) = existing else {
        return match action {
            Action::Inspect => match journal.entry(index)?.receipt.clone() {
                Some(receipt) if receipt.status == State::Waiting => Ok(receipt),
                _ => persist(journal, index, State::Unseen, current),
            },
            Action::Cancel => {
                journal.entry_mut(index)?.cancel_requested = true;
                persist(journal, index, State::CancelledBeforeAdmission, current)
            }
            _ => Err(TeamError::Denied),
        };
    };
    let mut receipt = project(journal.entry(index)?, &job)?;
    let status = receipt.status;
    if let Action::Execute { placement } = action
        && status.placement() != Some(placement)
    {
        return Err(TeamError::Denied);
    }
    if status.terminal() || action == Action::Inspect {
        return keep(journal, index, receipt, current);
    }
    match (action, status) {
        (Action::Admit, State::Reserved) => {
            let now = Timestamp::now();
            let lease_ttl = journal
                .entry(index)?
                .grant
                .expires_at
                .duration_since(now)
                .min(SignedDuration::from_secs(MAX_LEASE_SECS));
            if !current() || lease_ttl <= SignedDuration::ZERO {
                return Err(TeamError::Denied);
            }
            jobs.claim_exact(
                &job,
                &ClaimRequest {
                    now,
                    lease_ttl,
                    worker_id: WORKER.into(),
                },
            )
            .map_err(|_| TeamError::Denied)?;
        }
        (Action::Execute { placement }, State::Placed { .. }) => {
            if journal.entry(index)?.status() != status {
                return Err(TeamError::Denied);
            }
            execute(&jobs, journal, index, &job, placement, current)?;
        }
        (Action::Cancel, _) => {
            persist(journal, index, status, current)?;
            journal.entry_mut(index)?.cancel_requested = true;
            journal.save(current)?;
            let actor = match local_stop {
                Some(actor) => actor,
                None => journal.entry(index)?.grant.actor()?,
            };
            if !current() {
                return Err(TeamError::Denied);
            }
            jobs.cancel(
                &job.job.id,
                &CancelRequest {
                    cancelled_by: actor,
                    cancelled_at: Timestamp::now(),
                    reason: STOPPED.into(),
                },
            )
            .map_err(|_| TeamError::Denied)?;
        }
        _ => return keep(journal, index, receipt, current),
    }
    job = latest(&jobs, journal.entry(index)?)?.ok_or(TeamError::Denied)?;
    receipt = project(journal.entry(index)?, &job)?;
    keep(journal, index, receipt, current)
}
