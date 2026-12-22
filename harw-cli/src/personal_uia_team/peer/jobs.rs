//! Receiver-side placement, effect and reconciliation. The worker has no
//! model, network, generic tool, write or delegation capability.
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
use harw_plan_bridge::team_contribution::{TeamError, TeamResult};
use harw_protocol::internal_probe::peer_work::{Action, Command, Placement, Receipt, State};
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
const FAILED: &str = "approved text could not be verified";
const STOPPED: &str = "exact peer contribution cancelled";

fn budget() -> Budget {
    Budget {
        max_tokens: Some(0),
        max_tool_calls: Some(0),
        max_wall: Some(SignedDuration::from_secs(MAX_LEASE_SECS)),
    }
}

fn retry() -> Result<RetryPolicy, JobAdmissionError> {
    let delay = SignedDuration::from_secs(1);
    Ok(RetryPolicy::try_new(1, delay, 1.0, delay)?)
}

fn task(row: &Entry) -> Value {
    json!({
        "kind": WORKER, "operation": row.ticket.operation, "logical_key": row.ticket.logical_key,
        "attempt": row.ticket.attempt, "evidence": row.grant.request.artifact,
    })
}

struct Policy {
    context: AdmissionContext,
    workspace: WorkspaceBinding,
    task: Value,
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
            kind: JobKind::Custom(WORKER.into()),
            budget: budget(),
            retry: retry()?,
            sandbox: SandboxSpec::from_resolved(
                workspace.clone(),
                PermissionSet::from_policy([Permission::ReadWorkspace]),
            ),
        })
    }
}

fn admit(journal: &Journal, index: usize, jobs: Arc<JobStore>) -> TeamResult<StoredJob> {
    let row = journal.entry(index)?;
    // Model work belongs to the local ledger. A remote peer only compares.
    if row.grant.request.work.is_some() {
        return Err(TeamError::Denied);
    }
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
    };
    let options = SubmitOptions {
        idempotency_key: Some(row.grant.key()?),
        requested_budget: Some(budget()),
    };
    let outcome = JobAdmissionService::new(jobs, Arc::new(registry), policy)
        .submit(intent, &options, &context, Timestamp::now())
        .map_err(|_| TeamError::Denied)?;
    verify(row, &outcome.record)?;
    Ok(outcome.record)
}

fn verify(row: &Entry, job: &StoredJob) -> TeamResult<()> {
    if !row.reserved
        || job.job.id != row.ticket.work_id
        || job.input != task(row)
        || job.scope.tenant() != &row.grant.request.recipient.instance.key.scope.tenant
        || job.scope.submitter() != &row.grant.actor()?
        || job.scope.workspace() != &row.grant.workspace()?
        || job.job.kind != JobKind::Custom(WORKER.into())
        || job.job.budget != budget()
        || job.job.usage.tokens != 0
        || job.job.usage.tool_calls != 0
        || job.job.usage.wall > SignedDuration::from_secs(MAX_LEASE_SECS)
        || job.job.retry != retry().map_err(|_| TeamError::Denied)?
        || job.job.attempts.checked_add(1) != Some(row.ticket.attempt.get())
        || job.submitted_at >= row.grant.expires_at
    {
        return Err(TeamError::Conflict);
    }
    Ok(())
}

fn latest(jobs: &JobStore, row: &Entry) -> TeamResult<Option<StoredJob>> {
    match jobs.get(&row.ticket.work_id) {
        Ok(job) => {
            verify(row, &job)?;
            Ok(Some(job))
        }
        Err(SessionStoreError::JobNotFound { .. })
            if matches!(
                row.status(),
                State::Unseen | State::Reserved | State::CancelledBeforeAdmission,
            ) =>
        {
            Ok(None)
        }
        _ => Err(TeamError::Denied),
    }
}

fn placement(job: &StoredJob) -> TeamResult<Placement> {
    let lease = job.lease.as_ref().ok_or(TeamError::Denied)?;
    if job.lease_epoch != 1
        || lease.epoch != job.lease_epoch
        || lease.work_id != job.job.id
        || lease.holder != WORKER
        || job.cancellation.is_some()
        || job.completion.is_some()
        || lease.ttl > SignedDuration::from_secs(MAX_LEASE_SECS)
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
fn project(row: &Entry, job: &StoredJob) -> TeamResult<State> {
    verify(row, job)?;
    let prior = row.status();
    let outcome = job
        .completion
        .as_ref()
        .map(|completion| &completion.outcome);
    match (job.job.state, outcome) {
        (JobState::Ready, None)
            if job.lease_epoch == 0
                && job.lease.is_none()
                && matches!(prior, State::Unseen | State::Reserved) =>
        {
            Ok(State::Reserved)
        }
        (JobState::Running, None) => {
            let placement = placement(job)?;
            if prior.placement().is_some_and(|p| p != placement) || prior.terminal() {
                return Err(TeamError::Conflict);
            }
            if matches!(prior, State::Uncertain { .. }) || Timestamp::now() >= placement.expires_at
            {
                Ok(State::Uncertain { placement })
            } else {
                Ok(State::Placed { placement })
            }
        }
        (JobState::Completed, Some(JobOutcome::Succeeded { result })) => {
            let receipt: Receipt = serde_json::from_value(result.clone())?;
            if !matches!(prior, State::Uncertain { .. } | State::Reviewed { .. })
                || !matches!(receipt.status, State::Reviewed { .. })
                || prior.placement() != receipt.status.placement()
                || job.lease_epoch != 1
                || job.lease.is_some()
                || !receipt.matches(&Command {
                    ticket: row.ticket.clone(),
                    operation: Action::Inspect,
                })
            {
                return Err(TeamError::Conflict);
            }
            Ok(receipt.status)
        }
        (JobState::Failed, Some(JobOutcome::Failed { reason }))
            if reason == FAILED
                && job.lease_epoch == 1
                && job.lease.is_none()
                && matches!(prior, State::Uncertain { .. } | State::Failed { .. }) =>
        {
            Ok(State::Failed {
                placement: prior.placement().ok_or(TeamError::Conflict)?,
            })
        }
        (JobState::Cancelled, Some(JobOutcome::Cancelled { reason }))
            if reason == STOPPED
                && job.lease.is_none()
                && row.cancel_requested
                && job.cancellation.is_some()
                && job.lease_epoch == if prior.placement().is_some() { 2 } else { 0 } =>
        {
            Ok(State::Cancelled {
                placement: prior.placement(),
                started: matches!(
                    prior,
                    State::Uncertain { .. } | State::Cancelled { started: true, .. }
                ),
            })
        }
        _ => Err(TeamError::Conflict),
    }
}

// A workbench read cannot reconcile the journal. Only report an already
// recorded recipient receipt that agrees with the exact current job.
pub(super) fn receipt_job(journal: &Journal, row: &Entry) -> TeamResult<Option<StoredJob>> {
    if row.side != Side::Recipient {
        return Err(TeamError::Denied);
    }
    let job = latest(&JobStore::new(&journal.root), row)?;
    match &job {
        None if row.status() == State::CancelledBeforeAdmission => {}
        Some(job) => {
            let actual = project(row, job)?;
            if actual != row.status()
                && !matches!((row.status(), actual),
                    (State::Placed { placement: prior }, State::Uncertain { placement }) if prior == placement)
            {
                return Err(TeamError::Conflict);
            }
        }
        None => return Err(TeamError::Denied),
    }
    Ok(job)
}

fn persist(
    journal: &mut Journal,
    index: usize,
    status: State,
    current: &dyn Fn() -> bool,
) -> TeamResult<Receipt> {
    let receipt = Receipt::new(journal.entry(index)?.ticket.clone(), status)?;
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
    if placement(job)? != admitted || !current() || lease.is_expired(Timestamp::now()) {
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
        // Refused ahead of the reservation as well, see `admit`.
        || (action == Action::Admit && row.grant.request.work.is_some())
        || (local_stop.is_some() && action != Action::Cancel)
        || (action == Action::Cancel && local_stop.is_none() && !row.grant.allow_origin_cancel)
        || (row.cancel_requested
            && matches!(action, Action::Admit | Action::Execute { .. })
            && !row.status().terminal())
    {
        return Err(TeamError::Denied);
    }
    if matches!(row.status(), State::CancelledBeforeAdmission) {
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
            Action::Inspect => persist(journal, index, State::Unseen, current),
            Action::Cancel => {
                journal.entry_mut(index)?.cancel_requested = true;
                persist(journal, index, State::CancelledBeforeAdmission, current)
            }
            _ => Err(TeamError::Denied),
        };
    };
    let mut status = project(journal.entry(index)?, &job)?;
    if let Action::Execute { placement } = action
        && status.placement() != Some(placement)
    {
        return Err(TeamError::Denied);
    }
    if status.terminal() || action == Action::Inspect {
        return persist(journal, index, status, current);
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
        _ => return persist(journal, index, status, current),
    }
    job = latest(&jobs, journal.entry(index)?)?.ok_or(TeamError::Denied)?;
    status = project(journal.entry(index)?, &job)?;
    persist(journal, index, status, current)
}
