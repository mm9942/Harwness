//! Direct predecessor receipts for a single claimed plan-node worker.
//! The job store has no role as a discovery surface here. The bound plan
//! supplies the edges and only explicit assignments are looked up.

use std::collections::BTreeSet;
use std::sync::Arc;

use harw_extension_api::contributors::{
    ContextOutput, ContextRead, ContextReadRequest, ContextSourceRevision,
};
use harw_extension_api::{ContextFragment, ContextProvider, ExtFuture, TurnInputContext};
use harw_job_runtime::{JobClaim, JobOutcome, JobScope, JobState};
use harw_plan::{EvidenceKind, Plan, PlanNode, PlanNodeStatus, PlanStore, RevisionId, TaskId};
use harw_plan_bridge::PlanJobBridge;
use harw_runtime::contributors::{AssemblyContributor, AssemblyInputs, AssemblyParts};
use harw_runtime::{EntryKind, RuntimeError, RuntimeResult};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, SessionId, WorkId};
use jiff::Timestamp;

use super::{
    PlanNodePayload, PlanNodeServices, WORKER_ID, check_claim_fence, durable_session_id,
    is_plan_node_kind, is_scope_identifier,
};

const LABEL: &str = "job.dependencies";
const OUTPUTS: &[ContextOutput] = &[ContextOutput::legacy(LABEL)];
const MAX_EDGES: usize = 16;

pub(super) fn for_claim(
    claim: &JobClaim,
    payload: &PlanNodePayload,
    revision: RevisionId,
    services: &PlanNodeServices,
    jobs: &Arc<JobStore>,
) -> Option<Dependencies> {
    let ApprovalActor::Operator { id } = claim.scope.submitter() else {
        return None;
    };
    if !is_scope_identifier(id)
        || !is_plan_node_kind(&claim.job.kind)
        || check_claim_fence(claim).is_err()
        || claim.scope.workspace() != services.sandbox().workspace().workspace()
        || !claim.lease.matches_token(&claim.token)
    {
        return None;
    }
    Some(Dependencies {
        plan: Arc::clone(&services.plan),
        jobs: Arc::clone(jobs),
        session: durable_session_id(claim),
        recipient: claim.job.id.clone(),
        scope: claim.scope.clone(),
        plan_id: payload.plan_id.clone(),
        task: payload.task_id.clone(),
        assignment: payload.assignment_attempt,
        revision,
        attempt: claim.job.attempts.checked_add(1)?,
        epoch: claim.token.epoch,
        proof: claim.token.endpoint_commitment(),
        salt: WorkId::new(),
    })
}

#[derive(Clone)]
pub(super) struct Dependencies {
    plan: Arc<dyn PlanStore>,
    jobs: Arc<JobStore>,
    session: SessionId,
    recipient: WorkId,
    scope: JobScope,
    plan_id: String,
    task: TaskId,
    assignment: u32,
    revision: RevisionId,
    attempt: u32,
    epoch: u64,
    proof: ContentDigest,
    salt: WorkId,
}

impl AssemblyContributor for Dependencies {
    fn contribute(
        &self,
        inputs: &AssemblyInputs<'_>,
        parts: &mut AssemblyParts,
    ) -> RuntimeResult<()> {
        let principal = &inputs.spec.principal;
        if inputs.spec.entry == EntryKind::JobPlanNode
            && principal.surface() == IngressSurface::JobWorker
            && matches!(self.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
            && inputs.spawn_context.sandbox.workspace().workspace() == self.scope.workspace()
        {
            parts.registry = std::mem::take(&mut parts.registry)
                .context_provider(Arc::new(self.clone()))
                .map_err(|_| RuntimeError::Registry {
                    detail: "could not register job dependencies".to_owned(),
                })?;
        }
        Ok(())
    }
}

struct Snapshot {
    revision: ContentDigest,
    completed: Vec<ContentDigest>,
}

fn unique_node<'a>(plan: &'a Plan, id: &TaskId) -> Option<&'a PlanNode> {
    let mut nodes = plan.nodes.iter().filter(|node| &node.id == id);
    let only = nodes.next()?;
    nodes.next().is_none().then_some(only)
}

impl Dependencies {
    fn recipient_live(&self, plan: &Plan, node: &PlanNode) -> bool {
        self.jobs.get(&self.recipient).is_ok_and(|record| {
            record.job.id == self.recipient
                && record.scope == self.scope
                && record
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.holder == WORKER_ID)
                && PlanJobBridge::matches_admission(plan, node, &record)
                && record.admits_endpoint_attempt(
                    self.attempt,
                    self.epoch,
                    self.proof,
                    Timestamp::now(),
                )
        })
    }

    fn snapshot(&self, request: &ContextReadRequest<'_>) -> Option<Snapshot> {
        if request.outputs != Some(OUTPUTS) || request.input.session_id != self.session {
            return None;
        }
        let plan = self.plan.current().ok()?;
        if plan.id.as_str() != self.plan_id
            || plan.revision != self.revision
            || plan.tenant.as_ref() != Some(self.scope.tenant())
        {
            return None;
        }
        let node = unique_node(&plan, &self.task)?;
        let assignment = node.assignment.as_ref()?;
        if node.status != PlanNodeStatus::InProgress
            || assignment.job.as_deref() != Some(self.recipient.as_str())
            || assignment.attempt != self.assignment
            || !(1..=MAX_EDGES).contains(&node.dependencies.len())
            || !self.recipient_live(&plan, node)
        {
            return None;
        }

        let mut seen = BTreeSet::new();
        let mut completed = Vec::new();
        let mut revisions = Vec::new();
        for id in &node.dependencies {
            let dependency = unique_node(&plan, id)?;
            let work = PlanJobBridge::assigned_admission_id(dependency)?;
            if dependency.status != PlanNodeStatus::Completed
                || !seen.insert(work.as_str().to_owned())
                || !dependency
                    .evidence
                    .iter()
                    .any(|e| e.kind == EvidenceKind::Job && e.locator == work.as_str())
            {
                return None;
            }
            let record = self.jobs.get(&work).ok()?;
            if record.job.id != work
                || record.scope != self.scope
                || record.job.state != JobState::Completed
                || record.cancellation.is_some()
                || record.lease.is_some()
                || !matches!(
                    record.completion.as_ref()?.outcome,
                    JobOutcome::Succeeded { .. }
                )
                || !PlanJobBridge::matches_admission(&plan, dependency, &record)
            {
                return None;
            }
            // Per-worker, per-turn opaque IDs. No result, payload, evidence,
            // raw identifier, submitter or lease material enters the fragment.
            let alias =
                serde_json::to_vec(&(&self.salt, &self.session, &request.input.turn_id, &work))
                    .ok()?;
            completed.push(ContentDigest::of(&alias));
            revisions.push(record.revision);
        }
        // A heartbeat or a usage reservation bumps the recipient's record
        // revision. Validate its actual incarnation instead. Terminal predecessor
        // revisions and the pinned plan revision must remain exact.
        let current = self.plan.current().ok()?;
        if current.id != plan.id
            || current.tenant != plan.tenant
            || current.revision != self.revision
            || !self.recipient_live(&plan, node)
        {
            return None;
        }
        let material = serde_json::to_vec(&(
            LABEL,
            &self.scope,
            self.proof,
            self.revision,
            &completed,
            revisions,
        ))
        .ok()?;
        Some(Snapshot {
            revision: ContentDigest::of(&material),
            completed,
        })
    }
}

impl ContextProvider for Dependencies {
    fn namespace(&self) -> &'static str {
        LABEL
    }

    fn context_outputs(&self) -> Option<&'static [ContextOutput]> {
        Some(OUTPUTS)
    }

    fn contribute<'a>(&'a self, _: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
        // The unversioned compatibility path has no dispatch witness.
        Box::pin(async { Vec::new() })
    }

    fn context_revision(&self, request: &ContextReadRequest<'_>) -> ContextSourceRevision {
        self.snapshot(request)
            .map_or(ContextSourceRevision::Unavailable, |snapshot| {
                ContextSourceRevision::Current(snapshot.revision)
            })
    }

    fn read_context<'a>(
        &'a self,
        request: &'a ContextReadRequest<'a>,
    ) -> ExtFuture<'a, ContextRead> {
        Box::pin(async move {
            let Some(snapshot) = self.snapshot(request) else {
                return ContextRead::from_v1(None, ContextSourceRevision::Unavailable);
            };
            let fragment = ContextFragment {
                label: LABEL.to_owned(),
                content: serde_json::json!({"completed": snapshot.completed}).to_string(),
            };
            ContextRead::from_v1(
                [fragment],
                ContextSourceRevision::Current(snapshot.revision),
            )
        })
    }
}

#[cfg(test)]
mod tests;
