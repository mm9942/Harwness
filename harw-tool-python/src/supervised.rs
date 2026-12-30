//! Host-only, single-attempt adapter. The job store contains a reference,
//! never Python, an executable, file contents, credentials or a reusable grant.
mod program;
pub use program::{CsvAdapter, Operation, Program};

use std::collections::BTreeMap;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use harw_job_core::{
    AttemptId, Budget, ExitOutcome, JobKind, JobOutcome, JobState, ResourceRequest,
    SandboxReport, SandboxRequirement, StoredJob, WorkId,
};
use harw_job_runtime::coordinator::{
    AttemptContext, AttemptControl, AttemptEvent, AttemptEventSender, AttemptEvents,
    AttemptRun, CoordinatorConfig, CoordinatorStore, JobHandle, JobResult,
    PythonCoordinator, ReviewedPythonExecutor, ReviewedPythonSpec,
    RuntimeError, StartedAttempt, attempt_id_for,
};
use harw_job_store::StoreError;
use harw_protocol::approvals::{ApprovalKind, ApprovalRequest};
use harw_session_store::approval::HostedJobReview;
use harw_types::{ApprovalId, ReviewDecision, RiskLevel, SystemClock};
use harw_python_core::{FileRef, ResolvedFile};
use jiff::{SignedDuration, Timestamp};

use super::{
    ApprovalActor, ApprovalRecord, ContentDigest, Host, ItemId, PlanDigest,
    ResolvedBindings, Review,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Reject {
    Unsupported, Review, MissingOwner, MissingGrant, MissingWorker, Mismatch,
    Lease, Isolation, Enforcement(SandboxReport), Supervisor, Cancelled, Exit, Stage,
}

/// References only. The lead's authority must independently verify a positive
/// decision, reviewer, live process grant, scope and exact payload commitment.
pub struct References {
    pub request: ItemId,
    pub reviewer: ApprovalActor,
    pub decision: ContentDigest,
    pub process: ContentDigest,
}

pub struct Payload {
    review: Review,
    refs: References,
    job: WorkId,
    commitment: ContentDigest,
    spec: ReviewedPythonSpec,
}

// The request is generated before a decision exists. Its preimage must
// never include the decision, which itself commits the exact wire payload.
fn effect(
    review: &Review, job: &WorkId, process: ContentDigest,
) -> Result<ContentDigest, Reject> {
    let b = &review.binding;
    let descriptors = crate::planning::descriptor_digest(&b.environment, b.limits)
        .map_err(|_| Reject::Mismatch)?;
    let bytes = serde_json::to_vec(&(
        JobKind::PYTHON_REVIEWED, job, &b.scope, &b.session, &b.turn, &b.call,
        (&b.actor, &b.reviewer, &b.agent_snapshot),
        (&b.store_root, &b.approval_root, &b.workspace_root, &b.write_scope),
        descriptors, b.projection, review.digest(), process,
    )).map_err(|_| Reject::Mismatch)?;
    Ok(ContentDigest::of(&bytes))
}

/// The hosted approval owner persists this exact request on the active
/// turn. No capability or decision is issued by this function.
pub fn review_request(
    review: &Review, host: &Host<'_>, current: &ResolvedBindings, job: &WorkId,
    record: &ApprovalRecord, process: ContentDigest,
) -> Result<ApprovalRequest, Reject> {
    if review.stop.is_none() || host.context.cancel().is_none() {
        return Err(Reject::Cancelled);
    }
    review.check_request_route(host, current, &record.request, record, host.job.submitter())
        .map_err(|_| Reject::Review)?;
    let program = program::lower(&review.plan)?;
    let effect = effect(review, job, process)?;
    let timeout_at = ApprovalRequest::default_timeout_at(record.issued_at);
    if timeout_at <= record.issued_at { return Err(Reject::Review); }
    Ok(ApprovalRequest {
        id: ApprovalId::try_from_str(record.request.as_str()).map_err(|_| Reject::Review)?,
        work_id: WorkId::try_from_str(host.call.as_str()).map_err(|_| Reject::Review)?,
        kind: ApprovalKind::DynamicTool {
            turn_id: host.context.turn_id().clone(),
            tool_name: JobKind::PYTHON_REVIEWED.into(),
            arguments: serde_json::json!({
                "job": job, "call": host.call, "scope": host.job, "session": host.context.session_id(),
                "actor": host.actor, "reviewer": host.reviewer, "agent_snapshot": host.agent_snapshot,
                "effect": effect, "process": process, "plan": program.digest,
                "projection": review.binding.projection, "limits": program.limits,
                "bindings": program.bindings, "steps": review.plan.checked().draft(),
            }),
        },
        summary: format!("Run one isolated CSV plan for job {job}. No network or workspace writes. Stage only. Plan {}.", program.digest),
        risk: RiskLevel::High, requested_at: record.issued_at, timeout_at,
        decisions: vec![ReviewDecision::ApprovedOnce, ReviewDecision::Rejected],
    })
}

fn decision(
    review: &Review, host: &Host<'_>, current: &ResolvedBindings, job: &WorkId,
    record: &ApprovalRecord, process: ContentDigest,
) -> Result<ContentDigest, Reject> {
    let wire = review_request(review, host, current, job, record, process)?;
    let payload = serde_json::to_value(wire).map_err(|_| Reject::Review)?;
    host.approvals.verify_hosted_job(&HostedJobReview {
        session: host.context.session_id(), call: host.call, request: &record.request,
        payload: &payload, scope: host.job, actor: host.actor, reviewer: &record.actor,
        reviewer_principal: host.reviewer,
    }, &SystemClock).map_err(|_| Reject::Review)
}

impl Payload {
    pub fn reviewed(
        review: Review, host: &Host<'_>, current: &ResolvedBindings, job: WorkId,
        process: ContentDigest, record: &ApprovalRecord,
    ) -> Result<Self, Reject> {
        let pinned = host.approvals.pending(host.context.session_id(), &record.request)
            .map_err(|_| Reject::Review)?;
        if pinned != *record { return Err(Reject::Review); }
        let decision = decision(&review, host, current, &job, record, process)?;
        Self::pack(review, job, References {
            request: record.request.clone(), reviewer: record.actor.clone(), decision, process,
        })
    }

    /// Re-read the exact persisted decision around durable admission and
    /// at every execution boundary. Success does not grant a claim or lease.
    pub fn verify_live(&self, host: &Host<'_>, current: &ResolvedBindings) -> Result<(), Reject> {
        let record = host.approvals.pending(host.context.session_id(), &self.refs.request)
            .map_err(|_| Reject::Review)?;
        if record.actor != self.refs.reviewer
            || decision(&self.review, host, current, &self.job, &record, self.refs.process)?
                != self.refs.decision
        {
            return Err(Reject::Review);
        }
        Ok(())
    }

    fn pack(review: Review, job: WorkId, refs: References) -> Result<Self, Reject> {
        let program = program::lower(&review.plan)?;
        let bytes = serde_json::to_vec(&(
            "harw/reviewed-python/v1", effect(&review, &job, refs.process)?,
            &refs.request, &refs.reviewer, refs.decision,
        )).map_err(|_| Reject::Mismatch)?;
        let commitment = ContentDigest::of(&bytes);
        let r = program.limits;
        let millis = i64::try_from(r.wall_time_ms.get()).map_err(|_| Reject::Unsupported)?;
        let resources = ResourceRequest {
            wall_timeout: Some(SignedDuration::from_millis(millis)),
            memory_max: Some(r.memory_bytes.get()),
            pids_max: Some(r.max_processes.get()),
            // The process boundary must enforce exact cumulative ms and
            // staged bytes too. Whole-second and per-file limits alone cannot.
            cpu_time_max: Some(r.cpu_time_ms.get().div_ceil(1000)),
            file_size_max: Some(r.output_bytes.get()),
            require_rlimits: true,
            memory_high: None, cpu_weight: None, cpu_max: None, io_weight: None,
            address_space_max: None, process_count_max: None, open_files_max: None,
        };
        let spec = ReviewedPythonSpec::new(commitment, resources).map_err(|_| Reject::Isolation)?;
        Ok(Self { review, refs, job, commitment, spec })
    }

    pub fn spec(&self) -> &ReviewedPythonSpec { &self.spec }
    pub fn budget(&self) -> Budget {
        Budget { max_tokens: Some(0), max_tool_calls: Some(0), max_wall: self.spec.resources().wall_timeout }
    }
    pub fn review(&self) -> &Review { &self.review }
    pub fn references(&self) -> &References { &self.refs }
    /// Exact profile roots from the original authenticated request.
    pub fn matches_roots(&self, knowledge: &std::path::Path, approvals: &std::path::Path) -> bool {
        self.review.binding.store_root == knowledge && self.review.binding.approval_root == approvals
    }
    pub fn job(&self) -> &WorkId { &self.job }
    pub fn commitment(&self) -> ContentDigest { self.commitment }

    /// Check the submitted host offer against the immutable reviewed payload.
    /// No approval can be granted here. The exact persisted decision is
    /// checked again under the coordinator lock and at process release.
    pub fn admits_registration(
        &self, reviewer: &harw_types::Principal, stored: &StoredJob, config: &CoordinatorConfig,
    ) -> bool {
        reviewer == &self.review.binding.reviewer
            && super::reviewer_matches(reviewer, &self.refs.reviewer)
            && stored.scope.submitter() == &self.refs.reviewer
            && self.review.stop.as_ref().is_some_and(|stop| !stop.is_cancelled())
            && self.exact(stored) && stored.job.state == JobState::Ready
            && stored.lease_epoch == 0 && stored.lease.is_none()
            && stored.job.attempts == 0 && stored.job.usage == Default::default()
            && stored.completion.is_none() && config.scope == stored.scope
            && config.retry == stored.job.retry
            && config.workspace_root == self.review.binding.workspace_root
    }

    fn exact(&self, stored: &StoredJob) -> bool {
        stored.job.id == self.job && stored.scope == self.review.binding.scope
            && stored.job.kind == JobKind::Custom(JobKind::PYTHON_REVIEWED.into())
            && stored.job.budget == self.budget() && self.spec.commitment() == self.commitment
            && stored.job.usage.tokens == 0 && stored.job.usage.tool_calls == 0
            && stored.job.budget.check(&stored.job.usage).is_ok()
            && stored.job.retry.max_attempts == 1 && stored.cancellation.is_none()
            && serde_json::to_value(&self.spec).is_ok_and(|value| value == stored.input)
    }
}

/// A host-owned one-use capability. No implementation or issuance here.
/// The owner checks the approval decision and process mandate for this exact
/// commitment and attempt. Supply the live locked store view, independent
/// lease commitment and freshly resolved input, target, adapter and image pins.
/// Hold the reservation until release, invalidate on cancellation or revoke.
pub trait Grant: Send {
    fn commitment(&self) -> ContentDigest;
    fn process_commitment(&self) -> ContentDigest;
    fn lease_commitment(&self) -> ContentDigest;
    fn record(&self) -> &StoredJob;
    fn host(&self) -> Host<'_>;
    fn current(&self) -> &ResolvedBindings;
}

/// Trusted, already isolated and *paused* backend. No work before release.
/// Dropping an unreleased backend tears it down. Release must atomically
/// consume the live grant under its last lease and cancellation check, keep
/// revocation linked to AttemptControl, enforce all limits and provide sealed
/// input slots only. No raw grant, store or workspace goes to the child.
pub trait PausedWorker<G: Grant>: Send {
    fn measured(&self) -> &ResolvedBindings;
    /// Independent measurements from the isolated launch boundary.
    fn payload_commitment(&self) -> ContentDigest;
    fn lease_commitment(&self) -> ContentDigest;
    fn enforced_limits(&self) -> harw_python_core::ResourceBounds;
    /// Effective workspace writes must be the exact empty set. All outputs
    /// go to private stage slots outside the workspace.
    fn enforced_workspace_writes(&self) -> &harw_authority::FileWriteScope;
    fn report(&self) -> SandboxReport;
    fn release(self, grant: G, program: Program, exit: ExitSink)
        -> Result<Arc<dyn AttemptControl>, Reject>;
}

/// The isolated backend can report exactly one terminal event after reaping.
/// A dropped sender is an unknown exit. No stdout, stderr or diagnostic
/// frames are accepted from the worker. Any adapter error invalidates staging.
pub struct ExitSink(AttemptEventSender);

impl ExitSink {
    pub async fn reaped(self, outcome: ExitOutcome, sandbox: SandboxReport) -> bool {
        self.0.send(AttemptEvent::Exited { outcome, sandbox: Some(sandbox) }).await
    }
}

pub struct LiveReview<'a> {
    pub host: Host<'a>,
    pub current: &'a ResolvedBindings,
    pub process: ContentDigest,
}

pub trait Owner: Send + Sync + 'static {
    type Permit: Grant;
    type Worker: PausedWorker<Self::Permit>;

    /// Called under the coordinator store mutation lock. Never reacquire it.
    /// Check durable positive approval and capability validity here as well.
    fn review_locked(&self, payload: &Payload, stored: &StoredJob) -> Result<LiveReview<'_>, Reject>;
    fn reserve(&self, payload: &Payload, ctx: &AttemptContext) -> Option<Self::Permit>;
    fn paused(&self, grant: &Self::Permit) -> Option<Self::Worker>;

    /// Revalidate owner, grant, scope and decision and independently measure
    /// sealed staged bytes for this completed attempt. Never trust stdout.
    fn collect(&self, payload: &Payload, attempt: &AttemptId) -> Option<Collected<'_>>;
}

pub struct Collected<'a> {
    pub host: Host<'a>,
    pub current: &'a ResolvedBindings,
    pub stage: Stage,
}

/// Metadata only. The Writer must retain private staged bytes separately
/// and repeat all authorization, revision and target checks at publication.
pub struct Stage {
    pub job: WorkId,
    pub attempt: AttemptId,
    pub commitment: ContentDigest,
    pub plan: PlanDigest,
    pub files: BTreeMap<FileRef, ResolvedFile>,
}

struct Adapter<O> {
    owner: Arc<O>,
    payload: Arc<Payload>,
    started: AtomicBool,
    active: Arc<dyn Fn() -> bool + Send + Sync>,
}

fn denied() -> RuntimeError {
    RuntimeError::PermissionDenied {
        operation: "reviewed Python plan", detail: "admission refused".into(),
    }
}

fn verify_attempt(
    p: &Payload, ctx: &AttemptContext, stored: &StoredJob,
    proof: ContentDigest, now: Timestamp,
) -> Result<(), Reject> {
    if ctx.job_id != p.job || ctx.workspace_root != p.review.binding.workspace_root
        || ctx.output_files.is_some() || ctx.stdio_handoff.is_some()
        || ctx.lease_epoch != 1
        || attempt_id_for(&p.job, ctx.lease_epoch).map_err(|_| Reject::Lease)? != ctx.attempt_id
        || !p.exact(stored)
        || !stored.admits_endpoint_attempt(1, ctx.lease_epoch, proof, now)
        || !stored.lease.as_ref().is_some_and(|lease| {
            lease.holder == ctx.runner_id.as_str() && !lease.nonce.trim().is_empty()
                && lease.acquired_at <= lease.heartbeat_at && lease.heartbeat_at <= now
                && stored.job.budget.max_wall.is_some_and(|wall|
                    lease.acquired_at.checked_add(wall).is_ok_and(|deadline| now < deadline))
        })
    {
        return Err(Reject::Lease);
    }
    Ok(())
}

impl<O: Owner> Adapter<O> {
    fn launch(&self, spec: &ReviewedPythonSpec, ctx: &AttemptContext) -> Result<StartedAttempt<()>, Reject> {
        let p = self.payload.as_ref();
        if !(self.active)() || spec != &p.spec || self.started.swap(true, Ordering::AcqRel) {
            return Err(Reject::Mismatch);
        }
        let program = program::lower(&p.review.plan)?;
        let grant = self.owner.reserve(p, ctx).ok_or(Reject::MissingGrant)?;
        if grant.commitment() != p.commitment || grant.process_commitment() != p.refs.process {
            return Err(Reject::Mismatch);
        }
        let lease = grant.lease_commitment();
        verify_attempt(p, ctx, grant.record(), lease, Timestamp::now())?;
        p.verify_live(&grant.host(), grant.current())?;
        let worker = self.owner.paused(&grant).ok_or(Reject::MissingWorker)?;
        let report = worker.report();
        if !report.satisfies(SandboxRequirement::Required) {
            return Err(Reject::Enforcement(report));
        }
        let empty = harw_authority::FileWriteScope::exact_files(Vec::<String>::new())
            .map_err(|_| Reject::Isolation)?;
        let (sender, events) = AttemptEvents::channel(1);
        let workbench = (*grant.host().store).clone();
        let b = &p.review.binding;
        // Hold the session projection through release. The grant owns the
        // live job fence. No callback may reacquire either mutation lock.
        let active = Arc::clone(&self.active);
        let control = harw_knowledge::workbench::with_session_revision(
            &workbench, b.session.as_str(), b.projection, move || {
                p.verify_live(&grant.host(), grant.current())?;
                if worker.measured() != &program.bindings
                    || worker.payload_commitment() != p.commitment
                    || worker.lease_commitment() != lease || worker.report() != report
                    || worker.enforced_limits() != program.limits
                    || worker.enforced_workspace_writes() != &empty
                {
                    return Err(Reject::Isolation);
                }
                if grant.commitment() != p.commitment || grant.process_commitment() != p.refs.process
                    || grant.lease_commitment() != lease
                {
                    return Err(Reject::Mismatch);
                }
                verify_attempt(p, ctx, grant.record(), lease, Timestamp::now())?;
                if !active() || p.review.stop.as_ref().is_none_or(|t| t.is_cancelled())
                    || grant.host().context.cancel().is_none_or(|t| t.is_cancelled())
                {
                    return Err(Reject::Cancelled);
                }
                worker.release(grant, program, ExitSink(sender))
            },
        ).map_err(|_| Reject::Review)?.ok_or(Reject::Review)??;
        let run = AttemptRun::new(events, control);
        Ok(StartedAttempt { identity: None, pid: None, sandbox: Some(report), run })
    }
}

impl<O: Owner> ReviewedPythonExecutor for Adapter<O> {
    fn start(&self, spec: &ReviewedPythonSpec, ctx: &AttemptContext) -> Result<StartedAttempt<()>, RuntimeError> {
        self.launch(spec, ctx).map_err(|why| match why {
            Reject::Enforcement(report) => RuntimeError::SandboxRequirementNotMet {
                report, shortfalls: report.shortfalls(),
            },
            _ => denied(),
        })
    }
}

/// Only a fresh durable record with this exact reference is eligible.
/// The owner creates it via its registry. No generic submit or recovery path.
pub async fn start<S: CoordinatorStore, O: Owner>(
    store: S, config: CoordinatorConfig, stored: StoredJob,
    payload: Payload, owner: Option<Arc<O>>, active: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<Running<S, O>, Reject> {
    let owner = owner.ok_or(Reject::MissingOwner)?;
    if !payload.admits_registration(&payload.review.binding.reviewer, &stored, &config) {
        return Err(Reject::Mismatch);
    }
    let payload = Arc::new(payload);
    let executor = Adapter {
        owner: owner.clone(), payload: payload.clone(), started: AtomicBool::new(false),
        active: active.clone(),
    };
    let coordinator = PythonCoordinator::new(store, executor, config).map_err(|_| Reject::Supervisor)?;
    let review = Box::new(move |locked: &StoredJob| {
        if payload.exact(locked) && locked.job.state == JobState::Ready
            && locked.job.attempts == 0 && locked.lease_epoch == 0
            && locked.lease.is_none() && locked.completion.is_none()
            && let Ok(live) = owner.review_locked(&payload, locked)
            && live.process == payload.refs.process
            && payload.verify_live(&live.host, live.current).is_ok() && active()
        {
            Ok(())
        } else {
            Err(StoreError::Unsupported {
                operation: "reviewed Python plan", detail: "locked review refused".into(),
            })
        }
    });
    let handle = coordinator.start_reviewed_existing(stored, review)
        .await.map_err(|_| Reject::Supervisor)?;
    Ok(Running { coordinator, handle: Some(handle) })
}

#[must_use = "dropping a running job requests cancellation"]
pub struct Running<S: CoordinatorStore, O: Owner> {
    coordinator: PythonCoordinator<S, Adapter<O>>,
    handle: Option<JobHandle>,
}

impl<S: CoordinatorStore, O: Owner> Drop for Running<S, O> {
    fn drop(&mut self) {
        let _ = self.coordinator.cancel(&self.coordinator.executor().payload.job);
    }
}

fn successful(job: &WorkId, attempt: &AttemptId, result: &JobResult) -> Result<(), Reject> {
    if result.cancellation.is_some() {
        return Err(Reject::Cancelled);
    }
    if &result.job_id != job || &result.attempt_id != attempt || result.recovered
        || !result.is_success() || result.exit != Some(ExitOutcome::Exited(0))
        || !result.sandbox.is_some_and(|r| r.satisfies(SandboxRequirement::Required))
        || result.reason.is_some() || result.output_truncated || result.stdout_total_bytes() != 0
        || result.stderr_total_bytes() != 0
    {
        return Err(Reject::Exit);
    }
    Ok(())
}

fn check_stage(p: &Payload, attempt: &AttemptId, stage: &Stage) -> Result<(), Reject> {
    let plan = &p.review.plan;
    if stage.job != p.job || &stage.attempt != attempt || stage.commitment != p.commitment
        || stage.plan != plan.digest() || !stage.files.keys().eq(plan.bindings().outputs.keys())
    {
        return Err(Reject::Stage);
    }
    let limit = plan.checked().draft().requested_bounds.output_bytes.get();
    let bytes = stage.files.values().try_fold(0_u64, |n, file| n.checked_add(file.size_bytes));
    if !bytes.is_some_and(|n| n <= limit) {
        return Err(Reject::Stage);
    }
    Ok(())
}

impl<S: CoordinatorStore, O: Owner> Running<S, O> {
    pub fn cancel(&self) {
        if let Some(handle) = &self.handle { handle.cancel(); }
    }

    /// Return no stage unless the live result AND durable attempt agree.
    /// The owner must also quarantine/discard unclaimed output on all failures.
    pub async fn wait(mut self) -> Result<Stage, Reject> {
        let handle = self.handle.take().ok_or(Reject::Supervisor)?;
        let attempt = handle.attempt_id().clone();
        let result = handle.wait().await.map_err(|_| Reject::Supervisor)?;
        let coordinator = self.coordinator.clone();
        tokio::task::spawn_blocking(move || finish(&coordinator, &attempt, result))
            .await.map_err(|_| Reject::Supervisor)?
    }
}

fn finish<S: CoordinatorStore, O: Owner>(
    c: &PythonCoordinator<S, Adapter<O>>, attempt: &AttemptId, result: JobResult,
) -> Result<Stage, Reject> {
    let adapter = c.executor();
    let p = adapter.payload.as_ref();
    successful(&p.job, attempt, &result)?;
    let persisted = c.finalized_attempt(&p.job, attempt)
        .map_err(|_| Reject::Supervisor)?.ok_or(Reject::Exit)?;
    successful(&p.job, attempt, &persisted)?;
    let stored = c.store().load_job(&p.job).map_err(|_| Reject::Supervisor)?;
    if !p.exact(&stored) || stored.lease_epoch != 1 || stored.lease.is_some()
        || stored.job.state != JobState::Completed || result.sandbox != persisted.sandbox
        || result.reason != persisted.reason
        || !stored.completion.as_ref().is_some_and(|c| matches!(&c.outcome,
            JobOutcome::Succeeded { result } if result == &serde_json::json!({
                "attempt_id": attempt.to_string(), "exit": ExitOutcome::Exited(0).to_string(),
            })))
    {
        return Err(Reject::Mismatch);
    }
    let collected = adapter.owner.collect(p, attempt).ok_or(Reject::Stage)?;
    p.verify_live(&collected.host, collected.current)?;
    check_stage(p, attempt, &collected.stage)?;
    if !(adapter.active)() { return Err(Reject::Cancelled); }
    Ok(collected.stage)
}

#[cfg(test)]
mod tests;
