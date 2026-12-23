//! The only remote workload is a read of one independently pinned object.
//! It runs in a separate JobStore namespace, with no ToolHost or inference
//! right and with wall time capped by the still-held originating attempt.
use std::{
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    sync::Arc,
};

use harw_authority::{
    PermissionSet, SandboxSpec, WorkspaceBinding, WorkspaceRegistration, WorkspaceRegistry,
};
use harw_core::admission::{
    AdmissionContext, AdmissionDisposition, IdempotencyKey, JobAdmissionError, JobAdmissionPolicy,
    JobAdmissionService, JobIntent, ResolvedAdmission, SubmitOptions, idempotent_work_id,
};
use harw_job_runtime::{Budget, BudgetUsage, JobKind, JobOutcome, JobState, RetryPolicy};
use harw_protocol::internal_probe::runtime::{Observation, Permit, Request, Stage, WorkProof};
use harw_session_store::{CancelRequest, ClaimRequest, CompleteRequest, JobStore};
use harw_types::{ApprovalActor, ChannelId, ContentDigest, PeerId, TenantId, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::{Channels, Grant, observation};

const WORKER: &str = "internal-artifact-check-v1";
const CANCELLED: &str = "Internal artifact verification admission ended";

/// This private namespace has no generic worker. A fresh one-attempt job
/// must not remain runnable when its origin, owner or connection withdraws.
struct Pending<'a> {
    jobs: &'a JobStore,
    actor: &'a AdmissionContext,
    id: &'a WorkId,
    task: &'a Value,
    finished: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Ok(job) = self.jobs.get(self.id) else {
            return;
        };
        if job.scope.tenant() != self.actor.tenant()
            || job.scope.submitter() != self.actor.submitter()
            || &job.input != self.task
            || job.job.kind != JobKind::Custom(WORKER.into())
            || job.job.attempts != 0
            || job.lease_epoch > 1
            || job.completion.is_some()
            || !matches!(job.job.state, JobState::Ready | JobState::Running)
        {
            return;
        }
        let _ = self.jobs.cancel(
            self.id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: self.actor.submitter().clone(),
                reason: CANCELLED.into(),
            },
        );
    }
}

struct Fixed {
    actor: AdmissionContext,
    workspace: WorkspaceBinding,
    task: Value,
    wall: SignedDuration,
}

impl JobAdmissionPolicy for Fixed {
    fn resolve(
        &self,
        actor: &AdmissionContext,
        workspace: &WorkspaceBinding,
        task: &Value,
    ) -> Result<ResolvedAdmission, JobAdmissionError> {
        if actor != &self.actor || workspace != &self.workspace || task != &self.task {
            return Err(JobAdmissionError::PolicyRejected(
                "internal review scope".into(),
            ));
        }
        Ok(ResolvedAdmission {
            kind: JobKind::Custom(WORKER.into()),
            budget: Budget {
                max_tokens: Some(0),
                max_tool_calls: Some(0),
                max_wall: Some(self.wall),
            },
            retry: RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)?,
            sandbox: SandboxSpec::from_resolved(workspace.clone(), PermissionSet::empty()),
        })
    }
}

fn context(grant: &Grant) -> Option<AdmissionContext> {
    Some(AdmissionContext::new(
        TenantId::try_from_str(&grant.tenant).ok()?,
        ApprovalActor::ChannelPeer {
            channel: ChannelId::from_str("agent-internal-artifact-v1"),
            peer: PeerId::from_str(grant.sender.credential.to_string()),
        },
    ))
}

fn intent(
    grant: &Grant,
    request: Request,
    artifact: ContentDigest,
    bytes: NonZeroU32,
) -> JobIntent {
    JobIntent {
        workspace: grant.workspace.clone(),
        task: json!({ "kind": WORKER, "operation": request.operation, "scope": request.scope,
            "artifact": artifact, "bytes": bytes }),
    }
}

pub(super) fn verify(
    channel: &Channels,
    grant: &Grant,
    request: Request,
    artifact: ContentDigest,
    bytes: NonZeroU32,
    current: &dyn Fn() -> bool,
) -> Option<Observation> {
    let parent = channel.parent(grant)?;
    let lease = parent.lease.as_ref()?;
    let now = Timestamp::now();
    if now < lease.acquired_at
        || parent
            .job
            .budget
            .max_tokens
            .is_some_and(|max| parent.job.usage.tokens > max)
        || parent
            .job
            .budget
            .max_tool_calls
            .is_some_and(|max| parent.job.usage.tool_calls > max)
    {
        return None;
    }
    let deadline = Timestamp::from_millisecond(request.valid_until_ms.get().try_into().ok()?)
        .ok()?
        .min(lease.expires_at);
    let mut wall = deadline
        .duration_since(now)
        .min(SignedDuration::from_secs(5));
    if let Some(ceiling) = parent.job.budget.max_wall {
        let spent = parent
            .job
            .usage
            .wall
            .max(now.duration_since(lease.acquired_at));
        wall = wall.min(ceiling.checked_sub(spent)?);
    }
    if wall <= SignedDuration::ZERO || !current() {
        return None;
    }
    // Pin the exact source before admitting a job and recheck it under
    // the destination's own lease immediately before evaluating the read.
    if channel.object(artifact, bytes.get()).is_none() {
        return Some(observation(&request, Stage::Declined));
    }
    let actor = context(grant)?;
    let id = WorkspaceId::try_from_str(&grant.workspace).ok()?;
    let registry = WorkspaceRegistry::build(
        &channel.journal.directory,
        [WorkspaceRegistration {
            tenant: actor.tenant().clone(),
            workspace: id.clone(),
            root: PathBuf::from("artifacts"),
        }],
    )
    .ok()?;
    let workspace = registry.resolve(actor.tenant(), &id).ok()?;
    if workspace.canonical_root() != channel.journal.directory.join("artifacts") {
        return None;
    }
    let jobs = Arc::new(JobStore::new(&channel.journal.directory));
    let task = intent(grant, request, artifact, bytes);
    let policy = Fixed {
        actor: actor.clone(),
        workspace,
        task: task.task.clone(),
        wall,
    };
    let options = SubmitOptions {
        idempotency_key: Some(IdempotencyKey::parse(&request.operation.to_string()).ok()?),
        requested_budget: None,
    };
    let hard_stop = now.checked_add(wall).ok()?;
    if !current() || Timestamp::now() >= hard_stop {
        return None;
    }
    let admitted = JobAdmissionService::new(jobs.clone(), Arc::new(registry), policy)
        .submit(task, &options, &actor, now)
        .ok()?;
    if admitted.disposition == AdmissionDisposition::Duplicate {
        return recover(channel, grant, request);
    }
    let mut pending = Pending {
        jobs: &jobs,
        actor: &actor,
        id: &admitted.record.job.id,
        task: &admitted.record.input,
        finished: false,
    };
    let claim_at = Timestamp::now();
    if !current() || claim_at >= hard_stop {
        return None;
    }
    let claimed = jobs
        .claim_exact(
            &admitted.record,
            &ClaimRequest {
                worker_id: WORKER.into(),
                lease_ttl: hard_stop.duration_since(claim_at),
                now: claim_at,
            },
        )
        .ok()?;
    let proof = claimed.token.endpoint_commitment();
    let work = &claimed.job.id;
    let verified = jobs
        .with_admitted_endpoint_attempt(work, 1, 1, proof, |_| {
            current() && channel.object(artifact, bytes.get()).is_some()
        })
        .ok()??;
    let mut result = observation(
        &request,
        if verified {
            Stage::Consumed
        } else {
            Stage::Declined
        },
    );
    if verified {
        result.evidence = Some(artifact);
        result.work = Some(WorkProof {
            id: work.clone(),
            attempt: NonZeroU32::MIN,
            lease_epoch: NonZeroU64::MIN,
            lease_commitment: proof,
            verified_bytes: bytes,
        });
    }
    let outcome = if verified {
        JobOutcome::Succeeded {
            result: serde_json::to_value(&result).ok()?,
        }
    } else {
        JobOutcome::Failed {
            reason: "approved artifact unavailable".into(),
        }
    };
    let completed = Timestamp::now();
    if !current() || completed < claim_at || completed >= hard_stop {
        return None;
    }
    jobs.record_usage(
        work,
        &claimed.token,
        &BudgetUsage {
            wall: completed.duration_since(claim_at),
            ..BudgetUsage::default()
        },
    )
    .ok()?;
    jobs.complete_checked(
        work,
        &CompleteRequest {
            token: claimed.token,
            completed_at: Timestamp::now(),
            outcome,
        },
        |actual| actual == hard_stop && Timestamp::now() < actual && current(),
    )
    .ok()?;
    pending.finished = true;
    Some(result)
}

pub(super) fn recover(channel: &Channels, grant: &Grant, request: Request) -> Option<Observation> {
    let Permit::VerifyArtifact { artifact, bytes } = channel
        .journal
        .policy
        .grants
        .get(request.sequence.get() as usize - 1)?
    else {
        return None;
    };
    let actor = context(grant)?;
    let workspace = WorkspaceId::try_from_str(&grant.workspace).ok()?;
    let key = IdempotencyKey::parse(&request.operation.to_string()).ok()?;
    let id = idempotent_work_id(actor.tenant(), &workspace, actor.submitter(), &key);
    let job = JobStore::new(&channel.journal.directory).get(&id).ok()?;
    if job.scope.tenant() != actor.tenant()
        || job.scope.workspace() != &workspace
        || job.scope.submitter() != actor.submitter()
        || job.job.id != id
        || job.input != intent(grant, request, *artifact, *bytes).task
        || job.job.kind != JobKind::Custom(WORKER.into())
        || job.job.attempts != 0
        || job.job.budget.max_tokens != Some(0)
        || job.job.budget.max_tool_calls != Some(0)
        || job.lease.is_some()
        || job.job.usage.tokens != 0
        || job.job.usage.tool_calls != 0
        || !job.job.budget.max_wall.is_some_and(|max| {
            max > SignedDuration::ZERO
                && max <= SignedDuration::from_secs(5)
                && job.job.usage.wall <= max
        })
    {
        return None;
    }
    match (job.job.state, job.completion?.outcome) {
        (JobState::Completed, JobOutcome::Succeeded { result }) if job.lease_epoch == 1 => {
            let row: Observation = serde_json::from_value(result).ok()?;
            (row.operation == request.operation
                && row.evidence == Some(*artifact)
                && row.stage == Stage::Consumed
                && row.choice.is_none()
                && row.work.as_ref().is_some_and(|proof| {
                    proof.id == id
                        && proof.verified_bytes == *bytes
                        && proof.attempt == NonZeroU32::MIN
                        && proof.lease_epoch == NonZeroU64::MIN
                        && proof.lease_commitment.as_bytes() != &[0; 32]
                }))
            .then_some(row)
        }
        (JobState::Failed, JobOutcome::Failed { reason })
            if reason == "approved artifact unavailable" && job.lease_epoch == 1 =>
        {
            Some(observation(&request, Stage::Declined))
        }
        (JobState::Cancelled, JobOutcome::Cancelled { reason })
            if reason == CANCELLED
                && matches!(job.lease_epoch, 0 | 2)
                && job
                    .cancellation
                    .is_some_and(|entry| &entry.cancelled_by == actor.submitter()) =>
        {
            Some(observation(&request, Stage::Declined))
        }
        _ => None,
    }
}
