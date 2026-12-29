//! Intent-cycle worker: an `intent_cycle` job drives one PL-90 read-only
//! intent cycle through `harw_plan_bridge::CycleDriver`.
//!
//! # One claim, one fenced driver run
//! `intent_cycle.start` (`harw_ops::intent_cycle`) admits the job with the
//! approved [`harw_plan_bridge::ReadOnlyCycleSpec`] in its input. Every
//! claim:
//! 1. checks the claim fence and that the input does not redirect the scope;
//! 2. rebuilds admission, read-target map and acceptance checks from the
//!    stored spec with exactly the validation `intent_cycle.start` used
//!    ([`ReadOnlyCycleSpec::plan`](harw_plan_bridge::ReadOnlyCycleSpec::plan));
//! 3. derives the trusted authority ceiling of the job from the runtime
//!    profile table (`runtime_jobs::job_sandbox`, read-only explore entry:
//!    `{ReadWorkspace}` on the project root, nothing else);
//! 4. creates the durable cycle record on the first claim (epoch 0, so the
//!    first lease takes the regular reissue-and-rebind path) or loads it;
//! 5. runs the driver under the claim's [`LeaseToken`](harw_job_core::LeaseToken):
//!    [`ModelCycleProposer`] over the job's (budgeted) provider proposes,
//!    [`ExplorerCycleExecutor`] reads and verifies, [`CeilingReissuer`]
//!    re-cuts the persisted authority snapshot against the current ceiling.
//!
//! A retryable proposer outage (rate limit, overload) leaves the cycle
//! non-terminal. `JobOutcome::Failed` is terminal in the job store (retry
//! policies only apply to lease expiry/reclaim and an explicit operator
//! `retry`), so the worker itself re-runs the driver under the same lease after
//! a bounded backoff ([`PROPOSER_RETRY_BACKOFF`]); only when that is used up
//! does the job fail, with the cycle still non-terminal so an operator retry
//! resumes the fenced checkpoint. The job has two attempts
//! (`harw_ops::intent_cycle`): consumed wall time and tokens are persisted
//! lease-fenced (`PromptTokenLedger::persisted` flushes to
//! `JobStore::record_usage`), so a reclaim after a lost lease resumes with the
//! consumed budget (`remaining_wall` reads the persisted wall) instead of a
//! fresh one. Usage that could not be persisted is left as a durable marker;
//! every claim settles it first (`settle_claim_usage`) and fails the job
//! without a model call if it cannot. Everything else maps through
//! `harw_plan_bridge::job_outcome`: `CompletionProposed` is a succeeded job
//! that still needs owner acceptance.
//!
//! # Routes
//! The proposer runs on a [`RoutePolicy`] built by [`routes_from`]: the
//! default route is the configured `Explorer` internal model (when it runs on
//! the job's provider), falling back to the default model. When the default
//! model differs from the explorer model it becomes the escalation route: the
//! proposer switches to it after 2 consecutive refusals or 2 stalled
//! transitions (`RoutePolicy::with_escalation(route, 2, 2)`). The choice is
//! made from trusted counters only; no model output influences it. Both
//! candidates are canonicalised (catalog key, id or alias → the requested
//! model id) and admitted against the provider lifecycle on the job's
//! provider first, exactly like an explicit live selection
//! (`harw_runtime::live_model::check_explicit_selection`), because the
//! proposer puts the route's model straight into the request: a retired
//! default never becomes the escalation route, a retired explorer leaves the
//! default as the only route, a deprecated model stays with a warning.
//! Without any admitted model the job is blocked, and the blocked reason names
//! the actual cause (`RouteFailure`): the configuration could not be
//! read or assembled, no model is configured at all, the only Explorer model
//! cannot run on this job's provider (or resolves to the main model) and no
//! default exists, or every configured model is retired. No reasoning effort
//! is configured here (the internal-model settings carry none), so the
//! provider default applies.
//!
//! # Excerpt cache
//! One [`ExplorerReadCache`] per claim is shared by the executor (it fills the
//! cache with the text of every successful read) and the proposer (it shows
//! bounded excerpts of observed repository evidence, and only when the cached
//! text carries exactly the digest the checkpoint recorded). The cache is
//! process-local and digest-bound; it is not persisted. After a lease
//! takeover (the loaded checkpoint has `fence.sequence > 0`) the worker
//! re-reads the recorded evidence files once ([`warm_cache`], on a blocking
//! thread) so the proposer sees the same excerpts it would have seen without
//! the restart; files that changed meanwhile or are unreadable are skipped.
//!
//! # Learning and recall (W09a/W09b)
//! Only when the trusted job input names a project memories root
//! (`IntentCycleJobInput::learning_root`, written solely by
//! `intent_cycle.start` from the operator's resolved home); without it
//! nothing is learned or recalled. Before the driver runs, the matching
//! project lessons (at most eight lines) are handed to the proposer as
//! low-trust data (`ModelCycleProposer::with_lessons`). After the run, only
//! reviewed completions and fenced negative terminals may publish lessons.
//! Pending observations are drained into project pitfall facts and acknowledged
//! under the claim's lease; that also settles entries an earlier claim left
//! between commit and acknowledgement, including those it committed with a
//! terminal step: the driver rebinds the cycle to the claim's lease before it
//! returns, for an already terminal cycle too (only the fence epoch moves; no
//! step runs). There is no drain before the run: the store fence needs the
//! rebound lease, which only exists after the driver ran. A run that ended
//! before its rebind (refused reissue, resume or rebind, or the timeout)
//! leaves the drain refused (`NotRebound`) and the entries pending for the
//! next claim. Store access runs on blocking threads; a drain or recall
//! failure is only logged and never changes the job outcome.
//!
//! The root in the input is not trusted by itself: it must belong to the
//! project memory of the claim (next section). New lessons carry the label of
//! that project.
//!
//! # Project memory
//! A job may also arrive wrapped as `harw_ops::memory_job::ReleasedSourceWork`
//! when its conversation has read the released memory of another isolated
//! project; the worker runs the contained cycle under the same rules. Every
//! claim resolves its project memory again ([`JobMemory::open`]): the job ledger
//! decides which part it belongs to, never the input. That is checked before
//! the store, a record or a model is touched, before the recall, before every
//! model call ([`MemoryGuardedProvider`], outside the budget, so a refused call
//! reserves nothing) and before every learned fact. If a right was withdrawn, a
//! release ended or the part was deleted meanwhile, no further model call and
//! no write follows, the observations stay pending and the job fails with a
//! fixed reason.
//!
//! # Records released for a personal cycle
//! The launch binding of a personal cycle may name single records which the
//! Owner released for exactly this work. They are read again before every model
//! call and reach only its data block, never the checkpoint, a lesson or a
//! reason. Once one of them is withdrawn, no further call follows and the job
//! ends with its own fixed reason.
//!
//! # Fenced to the live claim
//! The cycle store is opened with a lease guard
//! ([`CycleStore::with_lease_liveness`]) backed by
//! [`JobStore::hold_live_lease`]: every fenced read and write — the
//! driver's rebind, journal and commits as well as the drain's read,
//! decision and acknowledgement — first renews the claim's lease (a fresh
//! TTL window, persisted like a heartbeat), then runs while the job's record
//! lock is held and the token was verified under it as the current,
//! non-expired lease. No cancellation, reclaim or expiry scan can replace
//! the lease between that verification and the cycle write, and the write's
//! last step checks the renewed deadline before it is published
//! ([`JobLeaseGuard::still_live`]). Lock order: job record first, cycle
//! record second. The epoch fence alone would
//! still admit an expired lease until a reclaim rebinds the cycle. So once
//! the job lease has expired or been revoked (lost heartbeat, operator
//! cancellation), the driver's next write fails closed and the drain learns
//! nothing — whichever way the run ended, cancellation and wall-clock
//! timeout included; the observations stay pending for the claim that takes
//! over.
//!
//! The holds are short (one cycle-record write or read). A heartbeat renewal
//! that meets one sees `JobLockContended`, which `DurableJobRunner` treats as
//! transient and retries; `JobStore::hold_live_lease` itself retries a lock
//! it meets held by the heartbeat or the usage flush, so neither side makes
//! a live lease look lost.
//!
//! Learning is delivered in two phases (see
//! `intent_cycle_learning::drain_cycle_observations_with`): the drain commits its
//! decision under the held lease (accepted lessons stay in the outbox), then
//! writes the facts idempotently, and acknowledges each lesson only once its
//! fact is durable.
//!
//! # Workspace binding
//! The ceiling is cut from the worker's `runtime_root.cwd`. `claim.scope`
//! carries only the submitter's tenant/workspace *aliases* (the worker
//! sandbox always uses tenant `job`, workspace `project`), so the ids are not
//! comparable. `intent_cycle.start` therefore records the caller's canonical
//! workspace root in `IntentCycleJobInput::workspace_root`, and the worker
//! refuses (`Blocked`, before any record or model call) unless it equals the
//! canonical root of its own sandbox; a missing root is refused too. Only then
//! is the project memory of that folder resolved.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harw_core::ModelProvider;
use harw_core::cancel::{CancelReason, CancelToken};
use harw_job_runtime::{JobClaim, JobKind, JobOutcome, LeaseToken, StoredJob};
use harw_ops::intent_cycle::IntentCycleJobInput;
use harw_ops::memory_job::{JobMemory, JobMemoryError, effective_job};
use harw_plan::PlanNodeKind;
use harw_plan_bridge::{
    CycleProposer, CycleRunOutcome, CycleTerminal, ReadOnlyCyclePlan,
    cycle_benchmark::{Assessment, assess_checkpoint},
    cycle_compiled::CompiledRead, cycle_spec::Execution,
};
use harw_plan_bridge::{
    CeilingReissuer, CycleCheckpoint, CycleDriver, CycleRecord, CycleRunError, CycleStore,
    CycleStoreError, DEFAULT_CACHE_BYTES, DEFAULT_MAX_READ_BYTES, ExplorerCycleExecutor,
    ExplorerReadCache, INTENT_CYCLE_JOB_KIND, LeaseHold, LeaseLivenessGuard, ModelCycleProposer,
    ProposerRoute, RoutePolicy, job_outcome, warm_cache,
};
use harw_runtime::live_model;
use harw_session_store::JobStore;
use harw_session_store::job_store::JobLeaseGuard;
use harw_types::{ModelId, SessionId};

use super::{
    BudgetedModelProvider, JobWorkerContext, PromptTokenLedger, WorkerExecutionControl,
    check_claim_fence, check_input_declared_scope, job_state_store, sanitize_failure,
};
use crate::runtime_jobs::{
    JobAssemblyInputs, JobEntry, job_assembly, job_principal, job_sandbox, open_job_memory,
    withhold_part,
};

/// Output cap of one proposal (one small JSON object).
const PROPOSAL_MAX_OUTPUT_TOKENS: u32 = 512;

/// Consecutive refusals after which the proposer escalates to the default model.
const ESCALATE_AFTER_REFUSALS: u32 = 2;

/// Stalled transitions after which the proposer escalates to the default model.
const ESCALATE_AT_STALL_TRANSITIONS: u32 = 2;

/// Fallback wall budget when the job carries none.
const DEFAULT_CYCLE_WALL: Duration = Duration::from_secs(30 * 60);

/// In-claim waits before the driver is re-run after a retryable proposer
/// outage; once used up the job fails.
const PROPOSER_RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(20),
    Duration::from_secs(60),
];

/// Aborts the cancellation bridge when the claim future ends or is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `true` for the intent-cycle discriminator.
pub(super) fn is_intent_cycle_kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == INTENT_CYCLE_JOB_KIND)
}

// The durable job determines the expected holder. The generic worker and
// the detached Personal UIA launcher cannot use each other's claims.
fn check_cycle_claim_fence(claim: &JobClaim, record: &StoredJob) -> Result<(), String> {
    if harw_plan_bridge::cycle_job::needs_personal_launcher(record) {
        super::check_claim_fence_for(claim, super::PERSONAL_CYCLE_WORKER_ID)
    } else {
        check_claim_fence(claim)
    }
}

/// Outermost provider of a cycle: asks the project memory before every model
/// call.
struct MemoryGuardedProvider {
    inner: Arc<dyn ModelProvider>,
    memory: Arc<JobMemory>,
}

impl ModelProvider for MemoryGuardedProvider {
    fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            self.memory
                .check()
                .map_err(|error| harw_core::ModelError::RequestFailed(error.to_string()))?;
            self.inner.respond(request).await
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }

    fn active_model_limits(
        &self,
        session: &SessionId,
    ) -> Option<harw_core::model::ActiveModelLimits> {
        self.inner.active_model_limits(session)
    }
}

/// The labelled text of the released records, or None if they cannot be used
/// now.
#[cfg(all(target_os = "linux", feature = "onion"))]
type RecordSource = Arc<dyn Fn() -> Option<zeroize::Zeroizing<String>> + Send + Sync>;

/// Outermost provider of a personal cycle with released records: reads them
/// again for every model call and makes none without them.
#[cfg(all(target_os = "linux", feature = "onion"))]
struct RecordsProvider {
    inner: Arc<dyn ModelProvider>,
    records: RecordSource,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
impl ModelProvider for RecordsProvider {
    fn respond<'a>(&'a self, mut request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            let records = Arc::clone(&self.records);
            let text = tokio::task::spawn_blocking(move || records())
                .await
                .ok()
                .flatten()
                .ok_or_else(|| {
                    harw_core::ModelError::RequestFailed(
                        "the records released for this work are unavailable".to_owned(),
                    )
                })?;
            let mut data = request.data_block.take().unwrap_or_default();
            if !data.is_empty() {
                data.push_str("\n\n");
            }
            data.push_str(&text);
            request.data_block = Some(data);
            self.inner.respond(request).await
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }

    fn active_model_limits(
        &self,
        session: &SessionId,
    ) -> Option<harw_core::model::ActiveModelLimits> {
        self.inner.active_model_limits(session)
    }
}

/// Outcome of a cycle whose project memory cannot be used (any more).
fn memory_refused(claim: &JobClaim, error: JobMemoryError, personal: bool) -> JobOutcome {
    tracing::warn!(work_id = %claim.job.id.as_str(), reason = %error, "intent-cycle project memory refused");
    if personal {
        personal_authority_unavailable()
    } else {
        JobOutcome::Failed {
            reason: error.to_string(),
        }
    }
}

enum WorkerProposer {
    Compiled(CompiledRead),
    Adaptive(ModelCycleProposer),
}

impl CycleProposer for WorkerProposer {
    async fn propose(
        &mut self,
        admission: &harw_plan_bridge::CycleAdmission,
        state: &CycleCheckpoint,
        last_refusal: Option<harw_plan_bridge::CycleRefusal>,
        cancel: &CancelToken,
    ) -> Result<harw_plan_bridge::CycleProposal, harw_plan_bridge::StepFailure> {
        match self {
            Self::Compiled(read) => read.propose(admission, state, last_refusal, cancel).await,
            Self::Adaptive(model) => model.propose(admission, state, last_refusal, cancel).await,
        }
    }
}

/// A terminal record can be replayed without consulting the proposer. Check
/// its lineage again before projecting even a proposed completion to the job.
fn reviewed_outcome(
    input: &IntentCycleJobInput,
    claim: &JobClaim,
    plan: &ReadOnlyCyclePlan,
    compiled: Option<&CompiledRead>,
    result: Result<CycleRunOutcome, CycleRunError>,
    ledger: &PromptTokenLedger,
) -> JobOutcome {
    let mut score = None;
    if let Ok(CycleRunOutcome::Terminal { terminal: CycleTerminal::CompletionProposed, checkpoint }) = &result {
        let usage = {
            let state = ledger.state();
            if state.unproven_spend || state.rounds_in_flight != 0 {
                return JobOutcome::Blocked { reason: "cycle usage remains unproven".into() };
            }
            ledger.snapshot_of(&state)
        };
        if claim.job.budget.max_tokens.is_some_and(|limit| usage.tokens > limit)
            || claim.job.budget.max_wall.is_some_and(|limit| usage.wall > limit)
            || claim.job.budget.max_tool_calls.is_some_and(|limit| usage.tool_calls > limit)
        {
            return JobOutcome::Failed { reason: "budget: cycle completion exceeds its reservation".into() };
        }
        if checkpoint.fence.epoch != claim.token.epoch
            || checkpoint.fence.sequence != u64::from(checkpoint.transitions_used)
            || checkpoint.transitions_used > input.spec.limits.max_transitions
            || plan.verified_criteria_at_completion(checkpoint).is_none()
        {
            return JobOutcome::Failed { reason: "cycle completion evidence mismatch".into() };
        }
        match (input.spec.execution, compiled) {
            (Execution::CompiledRead { .. }, Some(read))
                if read.completed(&plan.admission, checkpoint) && usage.tokens == 0 => {}
            (Execution::Adaptive, None) => {}
            (Execution::ScoredAdaptive { .. }, None) => {
                match assess_checkpoint(&input.spec, plan, checkpoint, &claim.job.id, &usage) {
                    Assessment::Accepted(verified) => score = Some(verified),
                    Assessment::Rejected => return JobOutcome::Failed {
                        reason: "cycle coverage or budget rejected".into(),
                    },
                    Assessment::Abstained => return JobOutcome::Blocked {
                        reason: "cycle measurement incomplete".into(),
                    },
                }
            }
            _ => return JobOutcome::Failed { reason: "cycle execution lineage mismatch".into() },
        }
    }
    let mut outcome = job_outcome(&input.cycle_id, result);
    if let (Some(audit), JobOutcome::Succeeded { result }) = (score, &mut outcome) {
        result["verified_coverage"] = serde_json::json!({
            "intent_digest": plan.admission.intent().digest,
            "path_accuracy_milli": audit.path_accuracy_milli,
            "evidence_coverage_milli": audit.evidence_coverage_milli,
            "unsupported_claims": audit.unsupported_claims,
            "tokens": audit.tokens,
            "wall_ms": audit.wall_ms,
        });
    }
    outcome
}

/// Executes one claimed intent-cycle job (see module docs).
pub(super) async fn execute_intent_cycle_claim(
    mut claim: JobClaim,
    input: serde_json::Value,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    control: Arc<WorkerExecutionControl>,
    context: &JobWorkerContext,
) -> JobOutcome {
    let work_id = claim.job.id.clone();
    let stored = match job_store.get(&work_id) {
        Ok(record) => record,
        Err(error) => {
            let error = withhold_part(&job_store, error);
            return JobOutcome::Failed {
                reason: sanitize_failure(&format!("intent-cycle job unreadable: {error}")),
            };
        }
    };
    // Released-source work runs as the cycle it contains; only the project
    // memory needs the stored record.
    let effective = match effective_job(&stored) {
        Ok((record, _)) => record,
        Err(error) => return memory_refused(&claim, error, false),
    };
    let record: &StoredJob = &effective;
    if let Err(reason) = check_cycle_claim_fence(&claim, record)
        .and_then(|()| check_input_declared_scope(&claim.scope, &input))
        .and_then(|()| check_input_declared_scope(&claim.scope, &record.input))
    {
        tracing::warn!(work_id = %work_id.as_str(), reason = %reason, "intent-cycle job rejected before any model call");
        return JobOutcome::Failed { reason };
    }
    let Ok(cycle_input) = IntentCycleJobInput::from_job(record) else {
        return JobOutcome::Failed {
            reason: "intent-cycle input is malformed".to_owned(),
        };
    };
    let mut plan = match cycle_input.spec.plan(&cycle_input.intent_id) {
        Ok(plan) => plan,
        Err(error) => {
            return JobOutcome::Failed {
                reason: sanitize_failure(&format!("intent-cycle spec refused: {error}")),
            };
        }
    };
    let Some(runtime_root) = context.runtime_root.as_ref() else {
        return JobOutcome::Blocked {
            reason: super::MISSING_RUNTIME_ROOT.to_owned(),
        };
    };

    // Trusted ceiling: the read-only explore sandbox of the job's project.
    let sandbox = match job_sandbox(
        JobEntry::PlanNode {
            kind: PlanNodeKind::Explore,
            may_write: false,
        },
        &runtime_root.cwd,
    ) {
        Ok(sandbox) => sandbox,
        Err(error) => {
            tracing::error!(work_id = %work_id.as_str(), error = %error, "intent-cycle sandbox unavailable");
            return JobOutcome::Blocked {
                reason: "intent cycle: the job workspace sandbox is unavailable".to_owned(),
            };
        }
    };
    // The cycle was approved for one workspace root; the worker's ceiling
    // must be bound to exactly that root (fail closed, before any record or
    // model call). Ids differ by construction (tenant alias), so the
    // canonical roots are compared, as `ensure_same_workspace_root` does.
    if cycle_input.workspace_root.as_deref() != Some(sandbox.workspace().canonical_root()) {
        tracing::warn!(work_id = %work_id.as_str(), "intent-cycle workspace root mismatch");
        return JobOutcome::Blocked {
            reason:
                "intent cycle: the job was approved for another workspace than this worker serves"
                    .to_owned(),
        };
    }
    // Only the reviewed, durable field can select the compiled lane. Verify
    // the graph pin after checking the claim and canonical workspace.
    let compiled = match cycle_input.spec.execution {
        Execution::CompiledRead { definition } => {
            let Ok(graph) = cycle_input.spec.read_definition() else {
                return JobOutcome::Failed { reason: "invalid cycle definition".into() };
            };
            let Ok((read, bound)) = CompiledRead::bind(graph, work_id.clone(), definition) else {
                return JobOutcome::Failed { reason: "cycle definition differs from approval".into() };
            };
            plan = bound;
            Some(read)
        }
        Execution::Adaptive | Execution::ScoredAdaptive { .. } => None,
    };
    let authority = sandbox.authority().clone();
    let is_personal = harw_plan_bridge::cycle_job::needs_personal_launcher(record);
    let memory = match open_job_memory(&runtime_root.home, &runtime_root.cwd, &job_store, &stored) {
        Ok(memory) => Arc::new(memory),
        Err(error) => return memory_refused(&claim, error, is_personal),
    };
    // Learning and recall only under the trusted project memories root.
    let learning_root = match memory.learning_root(cycle_input.learning_root.as_deref()) {
        Ok(root) => root,
        Err(error) => return memory_refused(&claim, error, is_personal),
    };

    #[cfg(all(target_os = "linux", feature = "onion"))]
    let personal = if is_personal {
        match crate::personal_uia_cycle::execution::Execution::open(
            &runtime_root.home,
            sandbox.workspace().canonical_root(),
            Arc::clone(&job_store),
            &claim,
        )
        .await
        {
            Ok(execution) => Some(Arc::new(execution)),
            Err(error) if crate::personal_uia_cycle::execution::source_withdrawn(&error) => {
                return source_withdrawn_outcome();
            }
            Err(_reason) => return personal_authority_unavailable(),
        }
    } else {
        None
    };
    #[cfg(not(all(target_os = "linux", feature = "onion")))]
    if is_personal {
        return personal_authority_unavailable();
    }

    let exact_model: Option<ModelId> = {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        {
            personal.as_ref().map(|execution| execution.model_id())
        }
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        {
            None
        }
    };
    let routes = if compiled.is_some() {
        None
    } else if let Some(model) = exact_model {
        Some(exact_cycle_route(model))
    } else {
        match proposer_routes(context, runtime_root, &job_store, &provider, &claim) {
            Ok(routes) => Some(routes),
            Err(failure) => return route_blocked(&failure),
        }
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let provider = personal
        .as_ref()
        .map_or(provider, |execution| execution.model());

    // Fenced to the live claim, not only to its epoch (see "Fenced to the
    // live claim"): the driver and the learning drain share this store.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let liveness: Arc<dyn LeaseLivenessGuard> = match &personal {
        Some(execution) => execution.clone(),
        None => lease_liveness(&job_store),
    };
    #[cfg(not(all(target_os = "linux", feature = "onion")))]
    let liveness = lease_liveness(&job_store);
    let store = match CycleStore::open_in_job_root(job_store.root()) {
        Ok(store) => Arc::new(store.with_lease_liveness(liveness)),
        Err(error) => {
            // Before the reason is cut: a shortened path still names the part.
            let error = withhold_part(&job_store, error);
            return JobOutcome::Failed {
                reason: sanitize_failure(&format!("intent-cycle store unavailable: {error}")),
            };
        }
    };
    // Settle the open usage of an earlier attempt first (review P1 on #151):
    // `remaining_wall` and the ledger start from the settled state, a reclaim
    // never starts with a fresh budget.
    if let Err(reason) = super::settle_claim_usage(&job_store, &mut claim).await {
        tracing::error!(work_id = %work_id.as_str(), reason = %reason, "intent-cycle usage accounting unresolved");
        return JobOutcome::Failed { reason };
    }
    // Budget first: an exhausted wall budget must never become a fresh one,
    // and no record is created or model called for it.
    let Some(remaining) = remaining_wall(&claim.job.budget, &claim.job.usage) else {
        return JobOutcome::Failed {
            reason: "budget: the wall-clock budget is already exhausted".to_owned(),
        };
    };
    // Initial creation precedes the driver's fenced store operations.
    let ensure = || {
        ensure_record(
            &job_store,
            &store,
            &cycle_input,
            &claim,
            &plan.admission,
            &authority,
        )
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let ensured = match &personal {
        Some(execution) => match execution.with_current_lease(ensure) {
            Ok(result) => result,
            Err(_) if execution.source_withdrawn() => return source_withdrawn_outcome(),
            Err(_) => return personal_authority_unavailable(),
        },
        None => ensure(),
    };
    #[cfg(not(all(target_os = "linux", feature = "onion")))]
    let ensured = ensure();
    if let Err(reason) = ensured {
        return JobOutcome::Failed { reason };
    }
    // Shared by the executor (fills it on every read) and the proposer (shows
    // digest-bound excerpts). Process-local, so a lease takeover starts empty
    // and is warmed from the recorded evidence.
    let cache = ExplorerReadCache::new(DEFAULT_CACHE_BYTES);
    if let Some(filled) = warm_after_takeover(
        &job_store,
        Arc::clone(&store),
        cycle_input.cycle_id.clone(),
        cache.clone(),
        authority.clone(),
    )
    .await
    {
        tracing::info!(work_id = %work_id.as_str(), filled, "intent cycle excerpt cache warmed after takeover");
    }
    if let Err(error) = memory.check() {
        return memory_refused(&claim, error, is_personal);
    }
    let lessons = if compiled.is_some() {
        Vec::new()
    } else {
        recall_lessons(learning_root, plan.admission.objective()).await
    };

    let ledger = PromptTokenLedger::persisted(
        claim.job.budget.clone(),
        claim.job.usage.clone(),
        Arc::clone(&job_store),
        claim.token.clone(),
    );
    let _flusher = ledger.spawn_flusher(super::USAGE_FLUSH_INTERVAL);
    let budgeted: Arc<dyn ModelProvider> = Arc::new(BudgetedModelProvider {
        inner: Arc::clone(&provider),
        ledger: Arc::clone(&ledger),
    });
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let budgeted = if let Some(execution) = &personal {
        execution.guard_responses(budgeted)
    } else {
        budgeted
    };
    let guarded: Arc<dyn ModelProvider> = Arc::new(MemoryGuardedProvider {
        inner: budgeted,
        memory: Arc::clone(&memory),
    });
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let guarded = match &personal {
        Some(execution) if execution.has_work_records() => {
            let execution = Arc::clone(execution);
            let provider: Arc<dyn ModelProvider> = Arc::new(RecordsProvider {
                inner: guarded,
                // An unreadable store is as final for this call as a withdrawal.
                records: Arc::new(move || execution.work_records().ok().flatten()),
            });
            provider
        }
        _ => guarded,
    };
    let proposer = match (compiled.clone(), routes) {
        (Some(read), None) => WorkerProposer::Compiled(read),
        (None, Some(routes)) => WorkerProposer::Adaptive(ModelCycleProposer::new(guarded, routes)
            .with_excerpts(cache.clone()).with_lessons(lessons)),
        _ => return JobOutcome::Failed { reason: "ambiguous cycle execution binding".into() },
    };
    let executor = ExplorerCycleExecutor::new(
        authority.clone(), plan.targets.clone(), plan.checks.clone(),
    ).with_cache(cache);
    let mut driver = CycleDriver::new(
        Arc::clone(&store),
        proposer,
        executor,
        Arc::new(CeilingReissuer::new(authority)),
    );

    // Job cancellation (stop, lease loss) → driver cancel token.
    let cancel = CancelToken::new();
    let _bridge = {
        let cancel = cancel.clone();
        let mut cancellation = control.cancellation();
        AbortOnDrop(tokio::spawn(async move {
            loop {
                if *cancellation.borrow() {
                    cancel.cancel(CancelReason::User);
                    return;
                }
                if cancellation.changed().await.is_err() {
                    return;
                }
            }
        }))
    };

    let cycle_id = cycle_input.cycle_id.clone();
    let admission = &plan.admission;
    let run = async {
        let mut backoff = PROPOSER_RETRY_BACKOFF.iter();
        loop {
            let attempt = driver.run(&cycle_id, &claim.token, admission, &cancel);
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let result = match &personal {
                Some(execution) => execution.during(attempt).await,
                None => attempt.await,
            };
            #[cfg(not(all(target_os = "linux", feature = "onion")))]
            let result = attempt.await;
            match result {
                Err(CycleRunError::ProposerUnavailable(reason)) => {
                    // No later attempt could use the withdrawn record.
                    #[cfg(all(target_os = "linux", feature = "onion"))]
                    if personal
                        .as_ref()
                        .is_some_and(|execution| execution.source_withdrawn())
                    {
                        return Err(CycleRunError::ProposerUnavailable(reason));
                    }
                    let Some(wait) = backoff.next() else {
                        return Err(CycleRunError::ProposerUnavailable(reason));
                    };
                    tracing::info!(work_id = %work_id.as_str(), wait_secs = wait.as_secs(), reason = %reason, "intent cycle proposer unavailable; retrying in-claim");
                    // A cancel ends the wait; the next `run` then reports it.
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(*wait) => {}
                    }
                }
                other => return other,
            }
        }
    };
    let finished = tokio::time::timeout(remaining, run).await;
    // A failed deterministic check may teach a negative lesson. Failed
    // review of a purported success, timeout and cancellation may not.
    let negative_terminal = matches!(
        &finished,
        Ok(Ok(CycleRunOutcome::Terminal { terminal, checkpoint }))
            if *terminal != CycleTerminal::CompletionProposed
                && checkpoint.terminal == Some(*terminal)
                && checkpoint.fence.epoch == claim.token.epoch
                && checkpoint.fence.sequence == u64::from(checkpoint.transitions_used)
                && checkpoint.intent_id == plan.admission.intent().id
                && checkpoint.intent_digest == plan.admission.intent().digest
                && checkpoint.intent_revision == plan.admission.intent().revision
    );
    let memory_ended = memory.check().err();
    let memory_live = memory_ended.is_none();
    let outcome = match finished {
        Ok(result) => {
            if let Err(error) = &result {
                let error = withhold_part(&job_store, error);
                tracing::warn!(work_id = %work_id.as_str(), error = %error, "intent cycle run ended with an error");
            }
            let reviewed = reviewed_outcome(
                &cycle_input, &claim, &plan, compiled.as_ref(), result, &ledger,
            );
            super::withhold_part_in(&job_store, reviewed)
        }
        Err(_) => JobOutcome::Failed {
            reason: "budget: the intent cycle exceeded its wall-clock budget".to_owned(),
        },
    };
    // What the run reached may rest on memory it may no longer read. The usage
    // is still persisted below.
    let outcome = match (memory_ended, outcome) {
        (Some(error), outcome) if !matches!(outcome, JobOutcome::Cancelled { .. }) => {
            memory_refused(&claim, error, false)
        }
        (_, outcome) => outcome,
    };
    cancel.cancel(CancelReason::Budget);
    // Persist the final usage first; a lost lease closes the ledger, which the
    // match below then reports. Usage that cannot be recorded turns even a
    // successful outcome into `Failed` (`PromptTokenLedger::finish`).
    let outcome = ledger.finish(outcome).await;
    // A budget stop surfaces as a blocked/failed proposer; report the budget.
    let outcome = match (outcome, ledger.exceeded()) {
        (JobOutcome::Blocked { .. } | JobOutcome::Failed { .. } | JobOutcome::Succeeded { .. }, Some(reason)) => {
            JobOutcome::Failed { reason }
        }
        (other, _) => other,
    };
    // Do not publish lessons until the completion proof and the final
    // ledger flush have both been reviewed. The drain rechecks its lease
    // and memory access before each effect. Personal jobs have no learning.
    if !is_personal && memory_live && ledger.exceeded().is_none()
        && (negative_terminal || matches!(&outcome, JobOutcome::Succeeded { .. }))
    {
        drain_learning(
            &job_store,
            &store,
            &cycle_id,
            &claim.token,
            learning_root,
            &memory,
        )
        .await;
    }
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if let Some(execution) = &personal {
        let verified = execution.verify_after_run().await;
        if execution.source_withdrawn() {
            return withdrawn_cycle_outcome(outcome);
        }
        if verified.is_err()
            || (matches!(&outcome, JobOutcome::Succeeded { .. })
                && !control.personal_success.bind(execution))
        {
            return personal_authority_unavailable();
        }
        return personal_cycle_outcome(outcome);
    }
    sanitize_outcome(outcome)
}

// Only success is authorized again during commit. The profile-wide job
// overview also displays reasons, which can include a model's free-form
// proposal or a provider error. Keep those out of every other outcome.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn personal_cycle_outcome(outcome: JobOutcome) -> JobOutcome {
    match outcome {
        JobOutcome::Succeeded { .. } => outcome,
        JobOutcome::Blocked { .. } => JobOutcome::Blocked {
            reason: "Personal UIA intent cycle blocked".into(),
        },
        JobOutcome::Failed { .. } if outcome.is_timed_out() => {
            JobOutcome::timed_out("Personal UIA intent cycle")
        }
        JobOutcome::Failed { reason } if reason.starts_with("budget:") => JobOutcome::Failed {
            reason: "budget: Personal UIA intent cycle exceeded its budget".into(),
        },
        JobOutcome::Failed { .. } => JobOutcome::Failed {
            reason: "Personal UIA intent cycle failed".into(),
        },
        JobOutcome::Cancelled { .. } => JobOutcome::Cancelled {
            reason: "Personal UIA intent cycle cancelled".into(),
        },
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn source_withdrawn_outcome() -> JobOutcome {
    JobOutcome::Blocked {
        reason: "Personal UIA intent cycle stopped: source withdrawn".to_owned(),
    }
}

/// Whatever the run reached may rest on the withdrawn record. Only a
/// cancellation keeps its own outcome.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn withdrawn_cycle_outcome(outcome: JobOutcome) -> JobOutcome {
    if matches!(outcome, JobOutcome::Cancelled { .. }) {
        personal_cycle_outcome(outcome)
    } else {
        source_withdrawn_outcome()
    }
}

fn personal_authority_unavailable() -> JobOutcome {
    JobOutcome::Blocked {
        reason: "the exact Personal UIA work authority is unavailable".to_owned(),
    }
}

fn exact_cycle_route(model: ModelId) -> RoutePolicy {
    RoutePolicy::new(ProposerRoute {
        model,
        effort: None,
        max_output_tokens: PROPOSAL_MAX_OUTPUT_TOKENS,
    })
}

/// Lease guard of the cycle store: [`JobStore::hold_live_lease`] renews the
/// presented token's lease (a fresh commit window), verifies under the job's
/// record lock that it is still the current, non-expired lease and keeps
/// that lock until the cycle operation is done. Any error — expired,
/// revoked, replaced, terminal, unreadable or a lock that stays contended
/// beyond the store's retries — refuses the cycle operation (fail closed).
struct JobLeaseLiveness(Arc<JobStore>);

impl LeaseLivenessGuard for JobLeaseLiveness {
    fn hold(&self, token: &LeaseToken) -> Result<Box<dyn LeaseHold>, String> {
        let held = self
            .0
            .hold_live_lease(token)
            .map_err(|error| error.to_string())?;
        Ok(Box::new(HeldJobLease(held)))
    }
}

/// One held job lease; its deadline is the renewed `expires_at`
/// ([`JobLeaseGuard::still_live`]), checked by the cycle store right before
/// it publishes.
struct HeldJobLease(JobLeaseGuard);

impl LeaseHold for HeldJobLease {
    fn still_live(&self) -> Result<(), String> {
        self.0.still_live().map_err(|error| error.to_string())
    }
}

/// The cycle store's lease guard for `job_store` (see [`JobLeaseLiveness`]).
pub(super) fn lease_liveness(job_store: &Arc<JobStore>) -> Arc<dyn LeaseLivenessGuard> {
    Arc::new(JobLeaseLiveness(Arc::clone(job_store)))
}

/// Wall time left for this claim: `max_wall - used`, `None` once nothing is
/// left (never a fresh default); [`DEFAULT_CYCLE_WALL`] only without a budget.
fn remaining_wall(
    budget: &harw_job_runtime::Budget,
    usage: &harw_job_runtime::BudgetUsage,
) -> Option<Duration> {
    match budget.max_wall {
        Some(max_wall) => Duration::try_from(max_wall.saturating_sub(usage.wall))
            .ok()
            .filter(|left| !left.is_zero()),
        None => Some(DEFAULT_CYCLE_WALL),
    }
}

/// Creates the cycle record on the first claim; later claims must find a
/// record of the same job and intent.
fn ensure_record(
    job_store: &JobStore,
    store: &CycleStore,
    input: &IntentCycleJobInput,
    claim: &JobClaim,
    admission: &harw_plan_bridge::CycleAdmission,
    authority: &harw_authority::AuthorityContext,
) -> Result<(), String> {
    let refused = |error: CycleStoreError| {
        let error = withhold_part(job_store, error);
        sanitize_failure(&format!("intent cycle record: {error}"))
    };
    match store.load(&input.cycle_id) {
        Ok(existing) => {
            if existing.work_id != claim.job.id
                || existing.checkpoint.intent_id != admission.intent().id
                || existing.checkpoint.intent_digest != admission.intent().digest
            {
                return Err("intent cycle record does not belong to this job".to_owned());
            }
            Ok(())
        }
        Err(CycleStoreError::Store(harw_job_store::StoreError::NotFound { .. })) => {
            let record = CycleRecord::new(
                input.cycle_id.clone(),
                claim.job.id.clone(),
                CycleCheckpoint::initial(admission, authority, 0),
            )
            .map_err(refused)?;
            match store.create(&record) {
                Ok(()) => Ok(()),
                // A concurrent first claim created it; the fence decides.
                Err(CycleStoreError::Store(harw_job_store::StoreError::AlreadyExists {
                    ..
                })) => Ok(()),
                Err(error) => Err(refused(error)),
            }
        }
        Err(error) => Err(refused(error)),
    }
}

/// Refills `cache` from the evidence of a stored checkpoint after a lease
/// takeover. `None` when nothing was attempted (fresh cycle at sequence 0) or
/// the record could not be read; the warm-up is an optimisation, never a
/// reason to fail the claim.
async fn warm_after_takeover(
    job_store: &JobStore,
    store: Arc<CycleStore>,
    cycle_id: String,
    cache: ExplorerReadCache,
    authority: harw_authority::AuthorityContext,
) -> Option<usize> {
    let joined = tokio::task::spawn_blocking(move || {
        let record = store.load(&cycle_id)?;
        if record.checkpoint.fence.sequence == 0 {
            return Ok(None);
        }
        let filled = warm_cache(
            &cache,
            &authority,
            &record.checkpoint,
            DEFAULT_MAX_READ_BYTES,
        );
        Ok::<_, CycleStoreError>(Some(filled))
    })
    .await;
    match joined {
        Ok(Ok(filled)) => filled,
        Ok(Err(error)) => {
            let error = withhold_part(job_store, error);
            tracing::warn!(error = %error, "intent cycle excerpt cache not warmed: record unreadable");
            None
        }
        Err(error) => {
            tracing::warn!(error = %error, "intent cycle excerpt cache warm-up task failed");
            None
        }
    }
}

/// Drains the pending observations of `cycle_id` into project lessons (see
/// `intent_cycle_learning::drain_cycle_observations_with`) on a blocking thread,
/// under the claim's lease. Does nothing without a learning root and never
/// fails the claim: the result is only logged.
///
/// Called after [`CycleDriver::run`], terminal review and ledger settlement.
/// The store fence only lets the lease read and
/// acknowledge the outbox once the cycle is rebound to it, and that rebind
/// happens inside `CycleDriver::run`; a drain before the run would always be
/// refused (`NotRebound`). The drain after the run also settles entries an
/// earlier incarnation committed but did not acknowledge: after the rebind
/// they are pending under the new fence and are acknowledged under the new
/// token. That includes a cycle the earlier incarnation already ended:
/// `CycleDriver::run` hands a terminal record over to a newer lease before
/// it returns `Terminal`. A run that ended before its rebind leaves the drain
/// refused (`NotRebound`) and the entries pending for the next claim.
/// `store` carries the claim's lease guard: if the job lease expired or was
/// revoked meanwhile, the read and the decision are refused and no lesson is
/// written. Cancellation, timeout and rejected completion skip the drain.
/// `memory` labels the lessons and is asked again before each of them.
async fn drain_learning(
    job_store: &JobStore,
    store: &Arc<CycleStore>,
    cycle_id: &str,
    token: &LeaseToken,
    learning_root: Option<&Path>,
    memory: &Arc<JobMemory>,
) {
    let Some(root) = learning_root else {
        return;
    };
    let (store, id, lease, root, memory) = (
        Arc::clone(store),
        cycle_id.to_owned(),
        token.clone(),
        root.to_path_buf(),
        Arc::clone(memory),
    );
    let joined = tokio::task::spawn_blocking(move || {
        super::intent_cycle_learning::drain_cycle_observations_with(
            &store,
            &id,
            &lease,
            &root,
            memory.fact_origin(),
            &|| memory.check().map_err(|error| error.to_string()),
        )
    })
    .await;
    match joined {
        Ok(Ok(report)) => {
            if report.acked > 0 || report.written > 0 {
                tracing::info!(
                    cycle_id,
                    acked = report.acked,
                    written = report.written,
                    screened_out = report.screened_out,
                    pending_materialization = report.pending_materialization,
                    "intent cycle observations drained into project lessons"
                );
            }
            if report.pending_materialization > 0 {
                tracing::warn!(
                    cycle_id,
                    pending_materialization = report.pending_materialization,
                    "intent cycle lessons stay accepted until their facts can be written"
                );
            }
        }
        Ok(Err(reason)) => {
            let reason = withhold_part(job_store, reason);
            tracing::warn!(cycle_id, reason = %reason, "intent cycle observations not drained");
        }
        Err(error) => {
            tracing::warn!(cycle_id, error = %error, "intent cycle observation drain task failed");
        }
    }
}

/// Project lesson lines for the proposer prompt (see
/// `intent_cycle_learning::lesson_lines`), read on a blocking thread. Empty
/// without a learning root or when the recall task fails.
async fn recall_lessons(learning_root: Option<&Path>, objective: &str) -> Vec<String> {
    let Some(root) = learning_root.map(Path::to_path_buf) else {
        return Vec::new();
    };
    let objective = objective.to_owned();
    let now_unix = jiff::Timestamp::now().as_second();
    let joined = tokio::task::spawn_blocking(move || {
        super::intent_cycle_learning::lesson_lines(&root, &objective, now_unix)
    })
    .await;
    match joined {
        Ok(lines) => lines,
        Err(error) => {
            tracing::warn!(error = %error, "intent cycle lesson recall task failed");
            Vec::new()
        }
    }
}

/// Why no model route could be built for the cycle proposer.
///
/// Every variant is a distinct wiring failure and is reported as its own
/// Blocked reason (`route_blocked`): a missing model must never read as
/// "retired" and vice versa.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RouteFailure {
    /// The configuration could not be read or assembled; only the
    /// path-free phase of the assembly error is kept (see [`AssemblyPhase`]).
    Configuration(AssemblyPhase),
    /// Neither an Explorer nor a default model is configured.
    NoCandidate,
    /// The Explorer choice was discarded (same model as the main model, or a
    /// different provider) and no default model is configured.
    ExplorerUnusable {
        /// Short, sanitized reason (main model or provider switch).
        reason: String,
    },
    /// Every configured candidate is retired (lifecycle).
    AllRetired {
        /// One refusal per retired candidate (slot and model).
        refusals: Vec<String>,
    },
}

/// The phase of a runtime assembly that failed, read from the fixed prefix of
/// the `RuntimeError` text (`runtime <phase> error: <detail>`). Only this
/// prefix ever reaches a Blocked reason: the detail can name configuration
/// paths, project roots or trust details (R3, the same rule as
/// `RUNTIME_ASSEMBLY_FAILED_REASON` in the worker), so it is only logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssemblyPhase {
    /// `runtime config error`: the configuration could not be loaded or
    /// resolved.
    Config,
    /// `runtime trust error`: the trust check failed.
    Trust,
    /// `runtime discovery error`: project discovery failed.
    Discovery,
    /// Any other phase (registry, sandbox, provider, store, spawner) or a text
    /// without a known prefix.
    Other,
}

impl AssemblyPhase {
    /// Classifies an assembly error by its fixed prefix and keeps nothing of
    /// the text after it.
    fn of(error: &str) -> Self {
        if error.starts_with("runtime config error") {
            Self::Config
        } else if error.starts_with("runtime trust error") {
            Self::Trust
        } else if error.starts_with("runtime discovery error") {
            Self::Discovery
        } else {
            Self::Other
        }
    }

    /// Fixed, path-free wording for the Blocked reason.
    fn as_str(self) -> &'static str {
        match self {
            Self::Config => "configuration error",
            Self::Trust => "trust error",
            Self::Discovery => "project discovery error",
            Self::Other => "assembly error",
        }
    }
}

/// Exactly one line each, free of secrets and paths: the text goes verbatim
/// into the job's Blocked reason. It stays short because `sanitize_failure`
/// cuts reasons to `MAX_REASON_BYTES` characters and no model name should be
/// truncated by that.
impl std::fmt::Display for RouteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(phase) => write!(
                f,
                "the model configuration could not be assembled ({}; see the worker log)",
                phase.as_str()
            ),
            Self::NoCandidate => f.write_str(
                "no model is configured for the cycle proposer (no Explorer internal model and no default model)",
            ),
            Self::ExplorerUnusable { reason } => write!(
                f,
                "Explorer model unusable and no default model configured ({reason})"
            ),
            Self::AllRetired { refusals } => write!(
                f,
                "no admitted model for the cycle proposer: {}",
                refusals.join("; ")
            ),
        }
    }
}

/// Blocked outcome of a job whose proposer route could not be built: the
/// prefix `intent cycle:` plus the text of the [`RouteFailure`], bounded to
/// the first line and `MAX_REASON_BYTES` like every outcome reason.
fn route_blocked(failure: &RouteFailure) -> JobOutcome {
    JobOutcome::Blocked {
        reason: sanitize_failure(&format!("intent cycle: {failure}")),
    }
}

/// Builds the proposer's route policy (see [`routes_from`]) from the
/// configuration of the claim's job runtime (see [`routes_from_assembly`]).
///
/// The submitter only names the principal of the throwaway configuration
/// assembly: an operator id that passes the scope-identifier check, otherwise
/// a fixed name.
fn proposer_routes(
    context: &JobWorkerContext,
    runtime_root: &super::JobRuntimeRoot,
    job_store: &Arc<JobStore>,
    provider: &Arc<dyn ModelProvider>,
    claim: &JobClaim,
) -> Result<RoutePolicy, RouteFailure> {
    let submitter = match claim.scope.submitter() {
        harw_types::ApprovalActor::Operator { id } if super::is_scope_identifier(id) => id.clone(),
        _ => "intent-cycle".to_owned(),
    };
    routes_from_assembly(
        &context.transcript_root,
        runtime_root,
        job_store,
        provider,
        &submitter,
        claim.job.id.as_str(),
    )
}

/// Assembles the job runtime's configuration and derives the route policy
/// from it ([`config_routes`]).
///
/// # Errors
/// [`RouteFailure::Configuration`] if the runtime assembly cannot read or
/// assemble the configuration (the reason carries only the path-free
/// [`AssemblyPhase`]; the full error is only logged, R3); otherwise the
/// failures of [`config_routes`].
fn routes_from_assembly(
    transcript_root: &Path,
    runtime_root: &super::JobRuntimeRoot,
    job_store: &Arc<JobStore>,
    provider: &Arc<dyn ModelProvider>,
    submitter: &str,
    work_id: &str,
) -> Result<RoutePolicy, RouteFailure> {
    let assembly = job_assembly(JobAssemblyInputs {
        entry: JobEntry::Prompt,
        home: &runtime_root.home,
        cwd: &runtime_root.cwd,
        principal: job_principal(submitter),
        session_id: SessionId::from_str(format!("intent-cycle-{work_id}-config")),
        state_store: job_state_store(transcript_root),
        job_store: Arc::clone(job_store),
        model: Arc::clone(provider),
        narrowing: None,
    })
    .map_err(|error| {
        let shown = withhold_part(job_store, &error);
        tracing::warn!(error = %shown, "intent cycle could not read the configuration");
        RouteFailure::Configuration(AssemblyPhase::of(&error))
    })?;
    let config = assembly.config();
    let active = provider
        .pinned_provider_id()
        .or_else(|| config.harness.default_provider.clone());
    // Both candidates run on the job's provider: admit them there like an
    // explicit live selection (as `LiveModelRouting` does), because
    // `ModelCycleProposer` puts the route's model straight into the request.
    let admit = |model: &ModelId| -> RouteAdmission {
        live_model::check_explicit_selection(config, active.as_deref(), model.as_str())
            .map_err(|error| error.to_string())
    };
    config_routes(config, active.as_deref(), &admit)
}

/// Route policy from a resolved configuration: the `Explorer` internal model
/// counts only when it is an explicit choice that runs on the job's provider
/// `active`; the default model is the second candidate.
///
/// # Errors
/// Everything [`routes_from`] reports; a missing candidate
/// ([`RouteFailure::NoCandidate`]) becomes [`RouteFailure::ExplorerUnusable`]
/// when the Explorer model was configured but rejected here (it resolves to
/// the main model, or it runs on another provider than the job).
fn config_routes(
    config: &harw_config::ResolvedConfig,
    active: Option<&str>,
    admit: &dyn Fn(&ModelId) -> RouteAdmission,
) -> Result<RoutePolicy, RouteFailure> {
    let resolved =
        harw_config::resolve_internal_model(config, harw_config::InternalModelPoint::Explorer);
    let same_provider = resolved.provider.is_none() || resolved.provider.as_deref() == active;
    let main_model = resolved.is_main_model();
    // Canonical model ids (catalog key, id or alias → the id that is actually
    // requested), so the escalation compares and requests real offerings.
    let canonical =
        |model: &str| ModelId::from(live_model::resolve_model_id(config, model).as_str());
    // Explorer candidate, or why a configured Explorer model is not used.
    let (explorer, rejection) = if main_model {
        // Without an entry there simply is no Explorer model; an entry
        // without a model forces the main model.
        let forced = config
            .harness
            .internal_models
            .choice(harw_config::InternalModelPoint::Explorer)
            .is_some();
        (None, forced.then(|| "set to the main model".to_owned()))
    } else {
        match resolved.model {
            Some(model) if same_provider => (Some(canonical(model.as_str())), None),
            Some(_) => {
                let explorer_provider = resolved.provider.as_deref().unwrap_or("unknown");
                let reason = match active {
                    Some(active) => {
                        format!(
                            "provider '{explorer_provider}' is not the job's provider '{active}'"
                        )
                    }
                    None => format!(
                        "provider '{explorer_provider}' differs from the job's provider (unknown)"
                    ),
                };
                (None, Some(reason))
            }
            None => (None, None),
        }
    };
    let default = config.harness.default_model.as_deref().map(canonical);
    routes_from(explorer, default, PROPOSAL_MAX_OUTPUT_TOKENS, admit).map_err(|failure| {
        match (failure, rejection) {
            (RouteFailure::NoCandidate, Some(reason)) => RouteFailure::ExplorerUnusable { reason },
            (failure, _) => failure,
        }
    })
}

/// Lifecycle verdict of a route candidate on the job's provider: `Ok(None)`
/// live, `Ok(Some(warning))` deprecated (kept, the warning is logged),
/// `Err(reason)` retired (never routed to).
type RouteAdmission = Result<Option<String>, String>;

/// `model` if `admit` lets it run; a deprecated model is kept with a
/// warning, a retired one is dropped (logged once per claim) and comes back
/// as the refusal that names its slot and model (the lifecycle reason with
/// provider and replacement hint stays in the log: it would not fit into the
/// bounded job reason).
fn admitted(
    model: ModelId,
    slot: &'static str,
    admit: &dyn Fn(&ModelId) -> RouteAdmission,
) -> Result<ModelId, String> {
    match admit(&model) {
        Ok(None) => Ok(model),
        Ok(Some(warning)) => {
            tracing::warn!(slot, model = %model.as_str(), warning = %warning, "intent cycle proposer route is deprecated");
            Ok(model)
        }
        Err(reason) => {
            tracing::warn!(slot, model = %model.as_str(), reason = %reason, "intent cycle proposer route is retired and not used");
            Err(format!("{slot} model {} is retired", model.as_str()))
        }
    }
}

/// [`admitted`] for an optional candidate; the refusal of a retired one is
/// appended to `refusals`.
fn keep_admitted(
    model: Option<ModelId>,
    slot: &'static str,
    admit: &dyn Fn(&ModelId) -> RouteAdmission,
    refusals: &mut Vec<String>,
) -> Option<ModelId> {
    match admitted(model?, slot, admit) {
        Ok(model) => Some(model),
        Err(refusal) => {
            refusals.push(refusal);
            None
        }
    }
}

/// Route policy from the two candidate models, each admitted by `admit`
/// first (lifecycle on the job's provider; a retired candidate counts as
/// absent). The default slot is the explorer model, falling back to the
/// default model. The escalation slot is the default model, and only when it
/// differs from the explorer model (an escalation to the same model would
/// change nothing). A retired default therefore never becomes the
/// escalation; a retired explorer leaves the default as the only route.
/// `effort` stays `None`; the provider chooses.
///
/// # Errors
/// No admitted model at all blocks the job: [`RouteFailure::AllRetired`] with
/// one refusal per retired candidate, or [`RouteFailure::NoCandidate`] when
/// there was no candidate to begin with.
fn routes_from(
    explorer: Option<ModelId>,
    default: Option<ModelId>,
    max_output_tokens: u32,
    admit: &dyn Fn(&ModelId) -> RouteAdmission,
) -> Result<RoutePolicy, RouteFailure> {
    let mut refusals = Vec::new();
    let explorer = keep_admitted(explorer, "explorer", admit, &mut refusals);
    let default = keep_admitted(default, "default", admit, &mut refusals);
    let route = |model: ModelId| ProposerRoute {
        model,
        effort: None,
        max_output_tokens,
    };
    let escalation = match (&explorer, &default) {
        (Some(first), Some(second)) if first != second => Some(second.clone()),
        _ => None,
    };
    let Some(primary) = explorer.or(default) else {
        return Err(if refusals.is_empty() {
            RouteFailure::NoCandidate
        } else {
            RouteFailure::AllRetired { refusals }
        });
    };
    let policy = RoutePolicy::new(route(primary));
    Ok(match escalation {
        Some(model) => policy.with_escalation(
            route(model),
            ESCALATE_AFTER_REFUSALS,
            ESCALATE_AT_STALL_TRANSITIONS,
        ),
        None => policy,
    })
}

/// Failure reasons go back to MCP clients verbatim; keep them bounded.
fn sanitize_outcome(outcome: JobOutcome) -> JobOutcome {
    match outcome {
        JobOutcome::Failed { reason } => JobOutcome::Failed {
            reason: sanitize_failure(&reason),
        },
        JobOutcome::Blocked { reason } => JobOutcome::Blocked {
            reason: sanitize_failure(&reason),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_model_catalog::lifecycle;

    #[test]
    fn cycle_claim_requires_the_worker_for_the_stored_job() -> TestResult {
        use super::super::{
            LEASE_TTL_SECONDS, PERSONAL_CYCLE_WORKER_ID, WORKER_ID,
            prompt_claim_guard_tests::{admit, operator_scope, record, temp_dir},
        };
        use harw_job_runtime::Budget;
        use harw_session_store::ClaimRequest;

        for (personal, worker, accepted) in [
            (false, WORKER_ID, true),
            (false, PERSONAL_CYCLE_WORKER_ID, false),
            (true, WORKER_ID, false),
            (true, PERSONAL_CYCLE_WORKER_ID, true),
        ] {
            let root = temp_dir()?;
            let store = JobStore::new(root.path());
            let mut input = serde_json::json!({});
            if personal {
                input["personal_execution"] =
                    serde_json::json!(harw_types::ContentDigest::of(b"review"));
            }
            let mut job = record("cycle-fence", input, Budget::unbounded(), operator_scope())?;
            job.job.kind = JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned());
            admit(&store, &job)?;
            let mut claim = store
                .claim(
                    &job.job.id,
                    &ClaimRequest {
                        worker_id: worker.to_owned(),
                        lease_ttl: jiff::SignedDuration::from_secs(LEASE_TTL_SECONDS),
                        now: jiff::Timestamp::now(),
                    },
                )
                .map_err(ctx("claim cycle"))?;
            let stored = store.get(&job.job.id).map_err(ctx("read cycle"))?;
            assert_eq!(check_cycle_claim_fence(&claim, &stored).is_ok(), accepted);
            assert_eq!(check_claim_fence(&claim).is_ok(), worker == WORKER_ID);
            claim.token.work_id = harw_types::WorkId::from_str("other-cycle");
            assert!(check_cycle_claim_fence(&claim, &stored).is_err());
        }
        Ok(())
    }

    #[test]
    fn personal_cycle_route_cannot_escalate_to_the_workers_default() -> TestResult {
        let expected = ModelId::from("reviewed-model");
        let policy = exact_cycle_route(expected.clone());
        let slot = policy.select(u32::MAX, u32::MAX);
        assert_eq!(
            policy
                .route(slot)
                .ok_or(TestError::Missing("approved route"))?
                .model,
            expected
        );
        assert!(
            policy
                .route(harw_plan_bridge::RouteSlot::Escalation)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn exhausted_wall_budget_is_never_refreshed() {
        use harw_job_runtime::{Budget, BudgetUsage};
        use jiff::SignedDuration;
        let budget = Budget {
            max_tokens: None,
            max_wall: Some(SignedDuration::from_secs(60)),
            max_tool_calls: None,
        };
        let mut usage = BudgetUsage::default();
        assert_eq!(
            remaining_wall(&budget, &usage),
            Some(Duration::from_secs(60))
        );
        usage.wall = SignedDuration::from_secs(25);
        assert_eq!(
            remaining_wall(&budget, &usage),
            Some(Duration::from_secs(35)),
            "a persisted usage.wall is honoured on reclaim"
        );
        usage.wall = SignedDuration::from_secs(60);
        assert_eq!(remaining_wall(&budget, &usage), None);
        usage.wall = SignedDuration::from_secs(3_600);
        assert_eq!(
            remaining_wall(&budget, &usage),
            None,
            "overdrawn stays exhausted"
        );
        let unbounded = Budget {
            max_wall: None,
            ..budget
        };
        assert_eq!(remaining_wall(&unbounded, &usage), Some(DEFAULT_CYCLE_WALL));
    }

    #[test]
    fn only_the_intent_cycle_kind_matches() {
        assert!(is_intent_cycle_kind(&JobKind::Custom(
            INTENT_CYCLE_JOB_KIND.to_owned()
        )));
        assert!(super::super::is_supported_kind(&JobKind::Custom(
            INTENT_CYCLE_JOB_KIND.to_owned()
        )));
        assert!(!is_intent_cycle_kind(&JobKind::Worker));
        assert!(!is_intent_cycle_kind(&JobKind::Custom(
            "work_driver".to_owned()
        )));
        assert_eq!(
            INTENT_CYCLE_JOB_KIND,
            harw_runtime::job_ledger::INTENT_CYCLE_JOB_KIND
        );
    }

    #[test]
    fn routes_escalate_to_the_default_model_when_it_differs() {
        use harw_plan_bridge::RouteSlot;
        fn model(name: &str) -> ModelId {
            ModelId::from(name)
        }
        let route = |name: &str| ProposerRoute {
            model: model(name),
            effort: None,
            max_output_tokens: 128,
        };
        let live = |_: &ModelId| -> RouteAdmission { Ok(None) };

        // Explorer a, default b: a runs by default, b takes over on escalation.
        let both = routes_from(Some(model("a")), Some(model("b")), 128, &live);
        assert_eq!(
            both,
            Ok(RoutePolicy::new(route("a")).with_escalation(
                route("b"),
                ESCALATE_AFTER_REFUSALS,
                ESCALATE_AT_STALL_TRANSITIONS
            ))
        );
        let Ok(both) = both else {
            return;
        };
        assert_eq!(both.select(0, 0), RouteSlot::Default);
        assert_eq!(both.select(0, 2), RouteSlot::Escalation);
        assert_eq!(both.select(2, 0), RouteSlot::Escalation);
        assert_eq!(
            both.route(RouteSlot::Escalation).map(|r| r.model.clone()),
            Some(model("b"))
        );

        // Same model twice: one route, nothing to escalate to.
        let same = routes_from(Some(model("a")), Some(model("a")), 128, &live);
        assert_eq!(same, Ok(RoutePolicy::new(route("a"))));
        assert!(same.is_ok_and(|policy| policy.route(RouteSlot::Escalation).is_none()));

        // No explorer model: the default model is the only route.
        assert_eq!(
            routes_from(None, Some(model("b")), 128, &live),
            Ok(RoutePolicy::new(route("b")))
        );
        // Explorer model without a default: one route as well.
        assert_eq!(
            routes_from(Some(model("a")), None, 128, &live),
            Ok(RoutePolicy::new(route("a")))
        );
        // No model at all blocks the job, and it says that nothing is configured.
        assert_eq!(
            routes_from(None, None, 128, &live),
            Err(RouteFailure::NoCandidate)
        );
    }

    /// The bundled Mistral lifecycle table at the injected instant `unix`.
    fn mistral_at(unix: i64) -> TestResult<impl Fn(&ModelId) -> RouteAdmission> {
        let now = lifecycle::OffsetDateTime::from_unix_timestamp(unix)
            .map_err(ctx("valid test instant"))?;
        Ok(move |model: &ModelId| {
            lifecycle::enforce_explicit("mistral", model.as_str(), now)
                .map_err(|error| error.to_string())
        })
    }

    /// 2026-08-01T00:00Z, before `mistral/labs-leanstral-1-5` retires.
    const BEFORE_RETIREMENT: i64 = 1_785_542_400;

    /// 2026-10-15T00:00Z, after it retired (2026-09-30).
    const AFTER_RETIREMENT: i64 = 1_792_022_400;

    fn route(name: &str) -> ProposerRoute {
        ProposerRoute {
            model: ModelId::from(name),
            effort: None,
            max_output_tokens: 128,
        }
    }

    #[test]
    fn retired_default_is_never_selected_for_escalation() -> TestResult {
        use harw_plan_bridge::RouteSlot;
        let explorer = || Some(ModelId::from("mistral-small-latest"));
        let retired = || Some(ModelId::from("labs-leanstral-1-5"));

        // Control: before the cutoff the default is a live escalation route.
        let before = routes_from(explorer(), retired(), 128, &mistral_at(BEFORE_RETIREMENT)?);
        assert_eq!(
            before,
            Ok(
                RoutePolicy::new(route("mistral-small-latest")).with_escalation(
                    route("labs-leanstral-1-5"),
                    ESCALATE_AFTER_REFUSALS,
                    ESCALATE_AT_STALL_TRANSITIONS
                )
            )
        );
        // After it: the explorer runs alone, nothing to escalate to.
        let after = routes_from(explorer(), retired(), 128, &mistral_at(AFTER_RETIREMENT)?)
            .map_err(ctx("the live explorer keeps the job running"))?;
        assert_eq!(after, RoutePolicy::new(route("mistral-small-latest")));
        assert!(after.route(RouteSlot::Escalation).is_none());
        assert_eq!(after.select(9, 9), RouteSlot::Default);
        // A deprecated default stays usable (with a warning).
        let deprecated = |_: &ModelId| -> RouteAdmission { Ok(Some("deprecated".to_owned())) };
        assert!(
            routes_from(explorer(), retired(), 128, &deprecated)
                .is_ok_and(|policy| policy.route(RouteSlot::Escalation).is_some())
        );
        Ok(())
    }

    #[test]
    fn retired_explorer_falls_back_to_a_live_default() -> TestResult {
        let after = mistral_at(AFTER_RETIREMENT)?;
        assert_eq!(
            routes_from(
                Some(ModelId::from("labs-leanstral-1-5")),
                Some(ModelId::from("mistral-large-latest")),
                128,
                &after
            ),
            Ok(RoutePolicy::new(route("mistral-large-latest")))
        );
        // Both retired: no route at all, the job is blocked (fail closed) and
        // the failure names both retired candidates.
        let both_retired = routes_from(
            Some(ModelId::from("labs-leanstral-1-5")),
            Some(ModelId::from("mistral-ocr-4-0")),
            128,
            &after,
        );
        let refusals = match both_retired {
            Err(RouteFailure::AllRetired { refusals }) => refusals,
            other => {
                return Err(TestError::Unexpected(format!(
                    "both retired must give AllRetired, got {other:?}"
                )));
            }
        };
        assert_eq!(refusals.len(), 2, "one refusal per retired candidate");
        assert!(
            refusals
                .iter()
                .any(|refusal| refusal.contains("explorer")
                    && refusal.contains("labs-leanstral-1-5"))
        );
        assert!(
            refusals
                .iter()
                .any(|refusal| refusal.contains("default") && refusal.contains("mistral-ocr-4-0"))
        );
        // A single retired candidate is reported as that candidate alone, not
        // as a missing configuration.
        assert_eq!(
            routes_from(None, Some(ModelId::from("mistral-ocr-4-0")), 128, &after),
            Err(RouteFailure::AllRetired {
                refusals: vec!["default model mistral-ocr-4-0 is retired".to_owned()]
            })
        );
        Ok(())
    }

    /// A provider that is never asked: route selection only reads the
    /// configuration.
    struct UnusedProvider;

    impl ModelProvider for UnusedProvider {
        fn respond<'a>(&'a self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async {
                Err::<harw_core::ModelResponse, _>(harw_core::ModelError::RequestFailed(
                    "unused".to_owned(),
                ))
            })
        }
    }

    /// The failure of a route result; a built route is a test failure here.
    fn failure_of(result: Result<RoutePolicy, RouteFailure>) -> TestResult<RouteFailure> {
        match result {
            Err(failure) => Ok(failure),
            Ok(policy) => Err(TestError::Unexpected(format!(
                "expected a route failure, got {policy:?}"
            ))),
        }
    }

    /// Configuration with provider `mistral` and an Explorer choice.
    fn explorer_config(provider: Option<&str>, model: Option<&str>) -> harw_config::ResolvedConfig {
        let mut config = harw_config::ResolvedConfig::default();
        config.harness.default_provider = Some("mistral".to_owned());
        config.harness.internal_models.set_choice(
            harw_config::InternalModelPoint::Explorer,
            Some(harw_config::InternalModelChoice {
                provider: provider.map(str::to_owned),
                model: model.map(str::to_owned),
            }),
        );
        config
    }

    /// The model of the route in `slot`.
    fn model_in(policy: &RoutePolicy, slot: harw_plan_bridge::RouteSlot) -> Option<ModelId> {
        policy.route(slot).map(|route| route.model.clone())
    }

    #[test]
    fn config_assembly_failure_is_reported_as_configuration() -> TestResult {
        const CANARY: &str = "sk-canary-4711";
        let temp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let home = temp.path().join("home");
        let cwd = temp.path().join("cwd");
        harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
        std::fs::create_dir_all(&cwd).map_err(ctx("create cwd"))?;
        // Invalid TOML (garbage after the value) whose source line carries a
        // secret-looking value: the assembly cannot read the configuration.
        std::fs::write(
            home.join("config.toml"),
            format!("api_key = \"{CANARY}\" garbage\n"),
        )
        .map_err(ctx("write config"))?;
        let job_store = Arc::new(JobStore::new(&temp.path().join("store")));
        let provider: Arc<dyn ModelProvider> = Arc::new(UnusedProvider);
        let home_text = home.display().to_string();

        let result = routes_from_assembly(
            temp.path(),
            &super::super::JobRuntimeRoot { home, cwd },
            &job_store,
            &provider,
            "operator",
            "config-broken",
        );
        let failure = failure_of(result)?;
        // The configuration phase is named, not a retirement claim, and
        // neither the offending source line with its value nor the home path
        // reaches the reason (R3).
        assert_eq!(
            failure,
            RouteFailure::Configuration(AssemblyPhase::Config),
            "a broken configuration is a Configuration failure of the config phase"
        );
        let JobOutcome::Blocked { reason: blocked } = route_blocked(&failure) else {
            return Err(TestError::Missing("a blocked outcome"));
        };
        assert!(blocked.starts_with("intent cycle: "), "{blocked}");
        assert!(blocked.contains("configuration"), "{blocked}");
        assert!(!blocked.contains('\n'), "one line: {blocked}");
        assert!(!blocked.contains("retired"), "{blocked}");
        assert!(!blocked.contains(CANARY), "{blocked}");
        assert!(!blocked.contains(&home_text), "no home path: {blocked}");
        Ok(())
    }

    /// R3: an assembly error whose text names a path (project discovery
    /// against a missing cwd names the cwd verbatim) reaches the Blocked
    /// reason only as its phase.
    #[test]
    fn assembly_error_naming_a_path_is_reported_without_it() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let home = temp.path().join("home");
        harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
        let missing_cwd = temp.path().join("does-not-exist");
        let missing_text = missing_cwd.display().to_string();
        let temp_text = temp.path().display().to_string();
        let job_store = Arc::new(JobStore::new(&temp.path().join("store")));
        let provider: Arc<dyn ModelProvider> = Arc::new(UnusedProvider);

        let result = routes_from_assembly(
            temp.path(),
            &super::super::JobRuntimeRoot {
                home,
                cwd: missing_cwd,
            },
            &job_store,
            &provider,
            "operator",
            "cwd-missing",
        );
        let failure = failure_of(result)?;
        let RouteFailure::Configuration(phase) = &failure else {
            return Err(TestError::Unexpected(format!(
                "a failed assembly must be a Configuration failure, got {failure:?}"
            )));
        };
        let JobOutcome::Blocked { reason } = route_blocked(&failure) else {
            return Err(TestError::Missing("a blocked outcome"));
        };
        assert!(!reason.contains(&missing_text), "no cwd path: {reason}");
        assert!(!reason.contains("does-not-exist"), "no cwd path: {reason}");
        assert!(!reason.contains(&temp_text), "no temp path: {reason}");
        assert!(
            reason.contains(phase.as_str()),
            "the phase is named: {reason}"
        );
        Ok(())
    }

    /// Only the fixed prefix of a `RuntimeError` text decides the phase; the
    /// detail after it (paths, trust details) is never kept.
    #[test]
    fn assembly_phase_keeps_only_the_fixed_prefix() {
        const DETAIL: &str = "failed to read file '/home/alice/.harw/config.toml': denied";
        let cases = [
            ("runtime config error", AssemblyPhase::Config),
            ("runtime trust error", AssemblyPhase::Trust),
            ("runtime discovery error", AssemblyPhase::Discovery),
            ("runtime registry error", AssemblyPhase::Other),
            ("runtime sandbox error", AssemblyPhase::Other),
            ("runtime provider error", AssemblyPhase::Other),
            ("runtime store error", AssemblyPhase::Other),
            ("runtime spawner error", AssemblyPhase::Other),
            (
                "/home/alice/.harw/config.toml: unreadable",
                AssemblyPhase::Other,
            ),
            ("", AssemblyPhase::Other),
        ];
        for (prefix, expected) in cases {
            let text = format!("{prefix}: {DETAIL}");
            let phase = AssemblyPhase::of(&text);
            assert_eq!(phase, expected, "{text}");
            let reason = RouteFailure::Configuration(phase).to_string();
            assert!(!reason.contains("alice"), "{reason}");
            assert!(!reason.contains("config.toml"), "{reason}");
            assert!(!reason.contains('/'), "no path separator: {reason}");
        }
    }

    #[test]
    fn cross_provider_explorer_without_default_is_reported_as_explorer_unusable() -> TestResult {
        use harw_plan_bridge::RouteSlot;
        let live = |_: &ModelId| -> RouteAdmission { Ok(None) };
        // The only candidate is an Explorer model on another provider than
        // the job's, and no default model exists.
        let config = explorer_config(Some("openrouter"), Some("nemotron-test"));
        let failure = failure_of(config_routes(&config, Some("mistral"), &live))?;
        let RouteFailure::ExplorerUnusable { reason } = &failure else {
            return Err(TestError::Unexpected(format!(
                "a cross-provider Explorer must be ExplorerUnusable, got {failure:?}"
            )));
        };
        assert!(reason.contains("openrouter"), "{reason}");
        assert!(reason.contains("mistral"), "{reason}");
        let text = failure.to_string();
        assert!(!text.contains("retired"), "{text}");
        assert!(!text.contains('\n'), "{text}");

        // An Explorer entry that forces the main model is unusable as well.
        let forced = explorer_config(None, None);
        let forced_failure = failure_of(config_routes(&forced, Some("mistral"), &live))?;
        assert!(
            matches!(&forced_failure, RouteFailure::ExplorerUnusable { reason } if reason.contains("main model")),
            "{forced_failure:?}"
        );

        // A default model on the job's provider carries the job despite the
        // rejected Explorer: there is nothing to report then.
        let mut with_default = config.clone();
        with_default.harness.default_model = Some("mistral-large-latest".to_owned());
        let policy = config_routes(&with_default, Some("mistral"), &live)
            .map_err(ctx("the default model keeps the job running"))?;
        assert_eq!(
            model_in(&policy, RouteSlot::Default),
            Some(ModelId::from("mistral-large-latest"))
        );
        assert!(policy.route(RouteSlot::Escalation).is_none());

        // Control: an Explorer model on the job's provider is the default
        // route, the default model the escalation.
        let mut same_provider = explorer_config(Some("mistral"), Some("mistral-small-latest"));
        same_provider.harness.default_model = Some("mistral-large-latest".to_owned());
        let policy = config_routes(&same_provider, Some("mistral"), &live)
            .map_err(ctx("an Explorer model on the job's provider is routable"))?;
        assert_eq!(
            model_in(&policy, RouteSlot::Default),
            Some(ModelId::from("mistral-small-latest"))
        );
        assert_eq!(
            model_in(&policy, RouteSlot::Escalation),
            Some(ModelId::from("mistral-large-latest"))
        );
        Ok(())
    }

    #[test]
    fn missing_and_retired_models_are_told_apart() -> TestResult {
        let live = |_: &ModelId| -> RouteAdmission { Ok(None) };
        // Nothing configured at all.
        assert_eq!(
            config_routes(
                &harw_config::ResolvedConfig::default(),
                Some("mistral"),
                &live
            ),
            Err(RouteFailure::NoCandidate)
        );
        // Configured, but retired: a lifecycle refusal naming the model, not
        // a missing configuration.
        let mut config = harw_config::ResolvedConfig::default();
        config.harness.default_model = Some("mistral-large-latest".to_owned());
        let retired = |_: &ModelId| -> RouteAdmission { Err("retired".to_owned()) };
        assert_eq!(
            config_routes(&config, Some("mistral"), &retired),
            Err(RouteFailure::AllRetired {
                refusals: vec!["default model mistral-large-latest is retired".to_owned()]
            })
        );
        Ok(())
    }

    #[test]
    fn route_failures_are_blocked_with_a_distinct_one_line_reason() -> TestResult {
        let failures = [
            RouteFailure::Configuration(AssemblyPhase::Config),
            RouteFailure::NoCandidate,
            RouteFailure::ExplorerUnusable {
                reason: "provider 'openrouter' is not the job's provider 'mistral'".to_owned(),
            },
            RouteFailure::AllRetired {
                refusals: vec![
                    "explorer model labs-leanstral-1-5 is retired".to_owned(),
                    "default model mistral-ocr-4-0 is retired".to_owned(),
                ],
            },
        ];
        let mut reasons = Vec::new();
        for failure in &failures {
            let JobOutcome::Blocked { reason } = route_blocked(failure) else {
                return Err(TestError::Missing("a blocked outcome"));
            };
            assert!(reason.starts_with("intent cycle: "), "{reason}");
            assert!(!reason.contains('\n'), "{reason}");
            assert!(
                reason.chars().count() <= super::super::MAX_REASON_BYTES,
                "within the reason bound, nothing cut: {reason}"
            );
            reasons.push(reason);
        }
        // Only the lifecycle failure talks about retirement, and it keeps both
        // models within the bound.
        let [configuration, no_candidate, unusable, retired] = reasons.as_slice() else {
            return Err(TestError::Missing("one reason per failure"));
        };
        for reason in [configuration, no_candidate, unusable] {
            assert!(!reason.contains("retired"), "{reason}");
        }
        assert!(retired.contains("labs-leanstral-1-5"), "{retired}");
        assert!(retired.contains("mistral-ocr-4-0"), "{retired}");
        for (index, reason) in reasons.iter().enumerate() {
            assert_eq!(
                reasons.iter().filter(|other| *other == reason).count(),
                1,
                "reason {index} is distinct"
            );
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn personal_cycle_keeps_model_reasons_out_of_the_job_overview() {
        let marker = "fixture-file-excerpt-4711";
        for original in [
            JobOutcome::Blocked {
                reason: format!("intent cycle blocked: {marker}"),
            },
            JobOutcome::Blocked {
                reason: format!("intent cycle escalated: {marker}"),
            },
            JobOutcome::Failed {
                reason: format!("intent cycle failed: {marker}"),
            },
            JobOutcome::Failed {
                reason: format!("budget: {marker}"),
            },
            JobOutcome::timed_out(marker),
            JobOutcome::Cancelled {
                reason: marker.into(),
            },
        ] {
            let disposition = original.disposition();
            let projected = personal_cycle_outcome(original);
            assert_eq!(projected.disposition(), disposition);
            assert!(!format!("{projected:?}").contains(marker));
        }
        let success = JobOutcome::Succeeded {
            result: serde_json::json!({"terminal": "completion_proposed"}),
        };
        assert_eq!(personal_cycle_outcome(success.clone()), success);
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_withdrawn_record_ends_every_run_except_a_cancelled_one() {
        let stopped = source_withdrawn_outcome();
        assert_ne!(stopped, personal_authority_unavailable());
        for reached in [
            JobOutcome::Succeeded {
                result: serde_json::json!({"terminal": "completion_proposed"}),
            },
            JobOutcome::Failed {
                reason: "budget: used up".into(),
            },
            JobOutcome::Blocked {
                reason: "intent cycle blocked".into(),
            },
        ] {
            assert_eq!(withdrawn_cycle_outcome(reached), stopped);
        }
        let cancelled = withdrawn_cycle_outcome(JobOutcome::Cancelled {
            reason: "stop".into(),
        });
        assert!(matches!(cancelled, JobOutcome::Cancelled { .. }));
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[tokio::test]
    async fn released_records_are_read_for_every_call_and_none_is_made_without_them() -> TestResult
    {
        use harw_core::{
            ConversationHistory, ModelError, ModelFuture, ModelRequest, ModelResponse,
        };
        use std::sync::Mutex;

        #[derive(Default)]
        struct Seen(Mutex<Vec<Option<String>>>);

        impl ModelProvider for Seen {
            fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
                if let Ok(mut seen) = self.0.lock() {
                    seen.push(request.data_block);
                }
                Box::pin(async { Ok(ModelResponse::text("done")) })
            }

            fn pinned_model_id(&self) -> Option<String> {
                Some("pinned-model".to_owned())
            }

            fn pinned_provider_id(&self) -> Option<String> {
                Some("pinned-provider".to_owned())
            }

            fn pacing_wait(&self) -> Option<Duration> {
                Some(Duration::from_secs(3))
            }
        }

        let seen = Arc::new(Seen::default());
        let released = Arc::new(Mutex::new(Some("first".to_owned())));
        let source = Arc::clone(&released);
        let provider = RecordsProvider {
            inner: seen.clone(),
            records: Arc::new(move || {
                let text = source.lock().ok()?.clone()?;
                Some(zeroize::Zeroizing::new(text))
            }),
        };
        assert_eq!(provider.pinned_model_id().as_deref(), Some("pinned-model"));
        assert_eq!(
            provider.pinned_provider_id().as_deref(),
            Some("pinned-provider")
        );
        assert_eq!(provider.pacing_wait(), Some(Duration::from_secs(3)));

        let request = |data: Option<&str>| {
            ModelRequest::new(
                harw_extension_api::LoadedInstructions::default(),
                Vec::new(),
                ConversationHistory::new(),
                Vec::new(),
            )
            .with_data_block(data.map(str::to_owned))
        };
        let release = |text: Option<&str>| {
            if let Ok(mut released) = released.lock() {
                *released = text.map(str::to_owned);
            }
        };
        provider
            .respond(request(None))
            .await
            .map_err(ctx("first call"))?;
        release(Some("second"));
        provider
            .respond(request(Some("kept")))
            .await
            .map_err(ctx("second call"))?;
        release(None);
        let refused = provider.respond(request(Some("kept"))).await;
        assert!(matches!(refused, Err(ModelError::RequestFailed(_))));
        let calls = seen.0.lock().map_err(|_| TestError::Missing("calls"))?;
        assert_eq!(
            *calls,
            [Some("first".to_owned()), Some("kept\n\nsecond".to_owned())]
        );
        Ok(())
    }

    #[test]
    fn outcomes_are_sanitized_and_successes_pass_through() {
        let long = "x".repeat(10_000);
        let JobOutcome::Failed { reason } = sanitize_outcome(JobOutcome::Failed { reason: long })
        else {
            return;
        };
        assert!(reason.len() < 1_000);
        let ok = JobOutcome::Succeeded {
            result: serde_json::json!({"terminal": "completion_proposed"}),
        };
        assert_eq!(sanitize_outcome(ok.clone()), ok);
    }
}

#[cfg(test)]
mod project_memory_tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_core::{ModelError, ModelFuture, ModelRequest, ModelResponse};
    use harw_home::project_registry::{
        PolicyChange, register_ordinary, select_source, update_policy,
    };
    use harw_home::{ProjectRegistry, RegistryState, ResolvedHomeContext, UiaPrincipal};
    use harw_job_runtime::Budget;
    use harw_memory::{
        FactScope, FactStore, Origin, OriginLabel, PartId, ProjectId, ProjectPartStore,
    };
    use harw_ops::intent_cycle::INTENT_CYCLE_INPUT_SCHEMA_VERSION;
    use harw_ops::memory_job::{ReleasedSourceRef, wrap_released_source};
    use harw_plan_bridge::{CYCLE_STORE_DIR, ContentCheck, ReadOnlyCycleSpec};

    use super::super::JobRuntimeRoot;
    use super::super::prompt_claim_guard_tests::{admit, claim_as_worker, operator_scope, record};
    use super::*;
    use crate::runtime_entry::memory_fixture::{World, tree};
    use crate::runtime_entry::profile_memory_context;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Proposes a read, a verification that fails and then to give up; runs
    /// `meanwhile` while the second proposal is answered.
    struct Steps {
        replies: Mutex<VecDeque<String>>,
        calls: AtomicUsize,
        meanwhile: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    }

    impl Steps {
        fn new(id: &str, meanwhile: Option<Box<dyn Fn() -> bool + Send + Sync>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(VecDeque::from([
                    r#"{"kind":"advance","segments":[{"kind":"read","target":"lib"}]}"#.to_owned(),
                    format!(r#"{{"kind":"verify","evidence_id":"{id}-0:lib"}}"#),
                    r#"{"kind":"failed","reason":"the marker is missing"}"#.to_owned(),
                ])),
                calls: AtomicUsize::new(0),
                meanwhile,
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ModelProvider for Steps {
        fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 1
                && let Some(meanwhile) = &self.meanwhile
            {
                assert!(meanwhile(), "the change during the second call");
            }
            let next = self
                .replies
                .lock()
                .ok()
                .and_then(|mut replies| replies.pop_front())
                .ok_or_else(|| ModelError::RequestFailed("script exhausted".to_owned()));
            Box::pin(async move { next.map(ModelResponse::text) })
        }
    }

    /// A home with the default model the proposer runs on.
    fn world() -> TestResult<World> {
        let world = World::new()?;
        let config = world.home.join("config.toml");
        // Top-level keys must precede the first table.
        let text = std::fs::read_to_string(&config).map_err(ctx("read config"))?;
        std::fs::write(
            &config,
            format!("default_model = \"cycle-test-model\"\n{text}"),
        )
        .map_err(ctx("write config"))?;
        Ok(world)
    }

    /// Puts the file the cycle reads into `folder`; the marker is missing.
    fn with_source(folder: PathBuf) -> TestResult<PathBuf> {
        std::fs::create_dir_all(folder.join("src")).map_err(ctx("mkdir src"))?;
        std::fs::write(folder.join("src/lib.rs"), "pub fn other() {}\n")
            .map_err(ctx("write lib"))?;
        Ok(folder)
    }

    /// The memory of the isolated project in `folder` and its part directory.
    fn part(world: &World, folder: &Path) -> TestResult<(ResolvedHomeContext, PathBuf)> {
        let context = profile_memory_context(&world.home, folder).map_err(TestError::Unexpected)?;
        harw_runtime::prepare_project_home(&context).map_err(ctx("prepare part"))?;
        let layout = context
            .memory
            .part_layout()
            .ok_or(TestError::Missing("isolated part"))?;
        Ok((context, layout.root))
    }

    fn cycle(id: &str, folder: &Path, learning_root: PathBuf) -> TestResult<StoredJob> {
        let input = IntentCycleJobInput {
            schema_version: INTENT_CYCLE_INPUT_SCHEMA_VERSION,
            cycle_id: id.to_owned(),
            intent_id: format!("intent-{id}"),
            spec: ReadOnlyCycleSpec::new(
                "does lib.rs define the marker?".to_owned(),
                BTreeMap::from([("lib".to_owned(), "src/lib.rs".to_owned())]),
                BTreeMap::from([(
                    "marker-defined".to_owned(),
                    ContentCheck {
                        target: "lib".to_owned(),
                        must_contain: vec!["fn cycle_marker".to_owned()],
                        must_not_contain: Vec::new(),
                    },
                )]),
                None,
            ),
            requested_by: "operator".to_owned(),
            tenant: None,
            workspace_root: Some(folder.to_path_buf()),
            learning_root: Some(learning_root),
            personal_execution: None,
        };
        let input = serde_json::to_value(input).map_err(ctx("cycle input"))?;
        let mut row = record(id, input, Budget::unbounded(), operator_scope())?;
        row.job.kind = JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned());
        Ok(row)
    }

    /// Admits `row`, claims it and runs the claim in `folder`.
    async fn execute(
        world: &World,
        folder: &Path,
        jobs: &Arc<JobStore>,
        row: &StoredJob,
        provider: &Arc<Steps>,
    ) -> TestResult<JobOutcome> {
        admit(jobs, row)?;
        let claim = claim_as_worker(jobs, row.job.id.as_str())?;
        let context = JobWorkerContext {
            transcript_root: world.sessions()?,
            configured_submitters: Arc::default(),
            runtime_root: Some(JobRuntimeRoot {
                home: world.home.clone(),
                cwd: folder.to_path_buf(),
            }),
            knowledge: None,
            verify_runner: None,
        };
        let provider: Arc<dyn ModelProvider> = provider.clone();
        Ok(execute_intent_cycle_claim(
            claim,
            row.input.clone(),
            provider,
            Arc::clone(jobs),
            WorkerExecutionControl::new(),
            &context,
        )
        .await)
    }

    /// Every lesson file below the home.
    fn lessons(world: &World) -> TestResult<Vec<PathBuf>> {
        let mut found = tree(&world.home)?;
        found.retain(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pl90-"))
        });
        Ok(found)
    }

    #[tokio::test]
    async fn compiled_worker_binds_approval_and_never_asks_model() -> TestResult {
        let world = world()?;
        let garden = with_source(world.isolated("garden")?)?;
        let (_, root) = part(&world, &garden)?;
        let jobs = Arc::new(JobStore::new(&root));
        for id in ["compiled-missing", "compiled-pass", "compiled-substitution"] {
            if id == "compiled-pass" {
                std::fs::write(garden.join("src/lib.rs"), "pub fn cycle_marker() {}")
                    .map_err(ctx("write marker"))?;
            }
            let mut row = cycle(id, &garden, root.join("memories"))?;
            let mut input = IntentCycleJobInput::from_job(&row).map_err(ctx("input"))?;
            let definition = input.spec.read_definition().map_err(ctx("definition"))?.digest();
            input.spec.execution = Execution::CompiledRead { definition };
            if id == "compiled-substitution" { input.spec.objective.push('!'); }
            row.input = serde_json::to_value(input).map_err(ctx("encode"))?;
            let provider = Steps::new(id, None);
            let outcome = execute(&world, &garden, &jobs, &row, &provider).await?;
            match id {
                "compiled-pass" => assert!(matches!(outcome, JobOutcome::Succeeded { result }
                    if result["requires_owner_acceptance"] == true && result["sequence"] == 3)),
                "compiled-missing" => assert!(matches!(outcome, JobOutcome::Blocked { .. })),
                _ => assert!(matches!(outcome, JobOutcome::Failed { .. })),
            }
            assert_eq!(provider.calls(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_cycle_of_a_part_learns_only_there_with_the_label_of_its_project() -> TestResult {
        let world = world()?;
        let garden = with_source(world.isolated("garden")?)?;
        let (context, root) = part(&world, &garden)?;
        let memories = root.join("memories");
        let jobs = Arc::new(JobStore::new(&root));
        let provider = Steps::new("cycle-part", None);
        let row = cycle("cycle-part", &garden, memories.clone())?;

        let outcome = execute(&world, &garden, &jobs, &row, &provider).await?;
        assert!(
            matches!(&outcome, JobOutcome::Failed { reason } if reason.contains("the marker is missing")),
            "{outcome:?}"
        );
        assert_eq!(provider.calls(), 3);

        let files = lessons(&world)?;
        assert!(!files.is_empty(), "the failed verification is a lesson");
        assert!(files.iter().all(|file| file.starts_with(&memories)));
        let project = context
            .memory
            .project()
            .ok_or(TestError::Missing("project id"))?;
        let label =
            OriginLabel::Project(ProjectId::parse(project.as_str()).map_err(ctx("project id"))?);
        let facts = FactStore::open(&memories, FactScope::Project)
            .map_err(ctx("open facts"))?
            .with_origin(label.clone());
        for fact in facts.list().map_err(ctx("list facts"))? {
            assert_eq!(facts.origin_of(&fact, |_| false), Origin::from(&label));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_foreign_ledger_or_learning_root_fails_before_any_model_call() -> TestResult {
        let world = world()?;
        let garden = with_source(world.isolated("garden")?)?;
        let meadow = with_source(world.folder("meadow")?)?;
        let (_, root) = part(&world, &garden)?;
        let own = root.join("memories");
        let elsewhere = world.profile_dir().join("elsewhere/memories");
        let part_jobs = Arc::new(JobStore::new(&root));
        let profile_jobs = Arc::new(JobStore::new(&world.profile_dir()));

        for (id, folder, jobs, learning_root) in [
            // The part's ledger with a root outside the part.
            ("cycle-root", &garden, &part_jobs, &elsewhere),
            // The profile's ledger for the folder of the isolated project.
            ("cycle-ledger", &garden, &profile_jobs, &own),
            // The part's ledger for another folder.
            ("cycle-folder", &meadow, &part_jobs, &own),
            // An ordinary cycle that would learn into the part.
            ("cycle-into-part", &meadow, &profile_jobs, &own),
        ] {
            let provider = Steps::new(id, None);
            let row = cycle(id, folder, learning_root.clone())?;
            let outcome = execute(&world, folder, jobs, &row, &provider).await?;
            assert_eq!(
                outcome,
                JobOutcome::Failed {
                    reason: JobMemoryError::WrongLedger.to_string()
                },
                "{id}"
            );
            assert_eq!(provider.calls(), 0, "{id}");
            assert!(!jobs.root().join(CYCLE_STORE_DIR).exists(), "{id}");
        }
        assert!(lessons(&world)?.is_empty());
        assert!(!elsewhere.exists());
        Ok(())
    }

    fn revision(home: &Path, id: &harw_home::ProjectId) -> TestResult<u64> {
        let RegistryState::Present(registry) =
            ProjectRegistry::load(home).map_err(ctx("load registry"))?
        else {
            return Err(TestError::Missing("registry"));
        };
        registry
            .get(id)
            .map(|record| record.revision)
            .ok_or(TestError::Missing("project record"))
    }

    fn set_released(home: &Path, id: &harw_home::ProjectId, released: bool) -> TestResult {
        let principal = UiaPrincipal::profile_root("default").map_err(ctx("principal"))?;
        let change = PolicyChange {
            released: Some(released),
            ..PolicyChange::default()
        };
        update_policy(home, id, &principal, revision(home, id)?, change)
            .map(|_| ())
            .map_err(ctx("change release"))
    }

    #[tokio::test]
    async fn a_release_ended_between_two_proposals_stops_the_cycle() -> TestResult {
        let world = world()?;
        let garden = world.isolated("garden")?;
        let (source, _) = part(&world, &garden)?;
        let source = source
            .memory
            .project()
            .cloned()
            .ok_or(TestError::Missing("project id"))?;
        set_released(&world.home, &source, true)?;
        let meadow = with_source(world.folder("meadow")?)?;
        let reading = register_ordinary(&world.home, &meadow, "Meadow")
            .map_err(ctx("register ordinary"))?
            .id;
        let principal = UiaPrincipal::profile_root("default").map_err(ctx("principal"))?;
        select_source(
            &world.home,
            &reading,
            &principal,
            revision(&world.home, &reading)?,
            &source,
        )
        .map_err(ctx("select source"))?;

        // What the conversation read, as the admission records it.
        let context =
            profile_memory_context(&world.home, &meadow).map_err(TestError::Unexpected)?;
        let [selected] = context.memory.reads().sources.as_slice() else {
            return Err(TestError::Missing("one released source"));
        };
        let read = ReleasedSourceRef {
            project: ProjectId::parse(selected.project.as_str()).map_err(ctx("source id"))?,
            part: PartId::parse(selected.part.as_str()).map_err(ctx("source part"))?,
            epoch: selected.epoch,
        };
        let reader = ProjectId::parse(reading.as_str()).map_err(ctx("reader id"))?;
        let parts = ProjectPartStore::new(harw_home::project_parts_dir(&world.profile_dir()));
        parts
            .record_reader(&read.part, "session", &reader)
            .map_err(ctx("record reader"))?;
        let learning_root = parts
            .reader_area(&read.part, &reader)
            .map_err(ctx("reader area"))?
            .join("memories");
        let row = wrap_released_source(
            cycle("cycle-released", &meadow, learning_root)?,
            reader,
            vec![read],
        )
        .map_err(ctx("wrap"))?;

        let jobs = Arc::new(JobStore::new(&world.profile_dir()));
        let home = world.home.clone();
        let provider = Steps::new(
            "cycle-released",
            Some(Box::new(move || {
                set_released(&home, &source, false).is_ok()
            })),
        );
        let outcome = execute(&world, &meadow, &jobs, &row, &provider).await?;

        assert_eq!(
            outcome,
            JobOutcome::Failed {
                reason: JobMemoryError::ReleaseEnded.to_string()
            }
        );
        assert_eq!(provider.calls(), 2, "no call after the release ended");
        assert!(lessons(&world)?.is_empty());
        let status = CycleStore::open_existing_in_job_root(jobs.root())
            .map_err(ctx("open cycle store"))?
            .ok_or(TestError::Missing("cycle store"))?
            .load("cycle-released")
            .map_err(ctx("cycle"))?
            .status();
        assert!(status.pending_observations > 0, "the lessons stay pending");
        Ok(())
    }
}
