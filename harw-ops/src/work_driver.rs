//! `work_driver.*` — start, observe and stop a durable WorkDriver run.
//!
//! # Operations
//! | Name | Domain | Tier | Model tool | Web |
//! |---|---|---|---|---|
//! | `work_driver.enqueue` | execution | operator | `approval = "always"` | `POST /api/work-driver/enqueue`, `approval = "always"` |
//! | `work_driver.status` | execution | observer | `readonly`, `approval = "none"` | `GET /api/work-driver/status` |
//! | `work_driver.stop` | execution | operator | `approval = "always"` | `POST /api/work-driver/stop`, `approval = "always"` |
//!
//! There is deliberately **no** `command(...)` surface: the WorkDriver is
//! started by an orchestrator agent (or through the Web UI on its behalf),
//! never through a TUI slash command. `FromRawArgs` of every argument type
//! therefore only exists because the `#[operation]` macro always emits the
//! command parse arm; it is unreachable in a registry without a command
//! surface.
//!
//! # Gating: only callers whose IR has a `[work_driver]` section
//! Tool surfaces are registered per operation, not per role, so the gate
//! cannot be expressed at registration time. `work_driver.enqueue` gates at
//! run time instead, **before any store access**: the runtime puts an
//! `Arc<`[`WorkDriverCaller`]`>` into the [`OpContext`] only for a session
//! whose agent IR carries `work_driver` ([`WorkDriverCaller::from_ir`]).
//! Without it the operation answers [`OpError::NotAvailable`] — on every
//! surface: the effective limits are derived from the caller's
//! [`WorkDriverSpec`], and there is no default spec to fall back on. A Web
//! caller therefore also needs the runtime to name the orchestrator on whose
//! behalf the run is started.
//!
//! The one exception is the UIA (R18 F6, backlog C-04): the runtime puts
//! [`WorkDriverCaller::for_uia`] into the UIA root's context — the UIA
//! definition's own `[work_driver]` section if it has one, else
//! [`WorkDriverCaller::uia_default_spec`]. Nothing else changes for it: the
//! model surface asks a human on every call (`approval = "always"`) and the
//! overrides only narrow.
//!
//! # Worker report tool
//! [`WorkerReportToolProvider`] serves `work_driver.report`
//! ([`harw_plan_bridge::WORK_DRIVER_REPORT_TOOL`]), the structured return of
//! a WorkDriver worker (R18 D-E). It is not an operation: the job worker
//! registers it for WorkDriver worker turns only and reads the result from
//! the turn's [`WorkerReportSlot`].
//!
//! # Narrowing only
//! The job payload carries the caller's [`WorkDriverSpec`] narrowed by the
//! optional [`WorkDriverOverrides`]. Every override must be `>= 1` and at
//! most the caller's effective limit. Unset budgets inherit the driver's
//! defaults. A larger value returns [`OpError::InvalidArguments`]. Roles and
//! verification commands cannot be overridden (`deny_unknown_fields`). The
//! durable job budget mirrors configured or overridden token and wall limits.
//!
//! # Job kind and payload
//! The admitted job has `JobKind::Custom(`[`WORK_DRIVER_JOB_KIND`]`)` and
//! input [`WorkDriverJobInput`]. `harw-runtime` defines the same literal as
//! `harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND`; `harw-ops` cannot depend
//! on `harw-runtime` (the runtime depends on `harw-ops`), so the constant is
//! mirrored here and pinned by a test. A session that read the released
//! memory of an isolated project admits the same job inside a
//! [`crate::memory_job::RELEASED_SOURCE_JOB_KIND`] envelope; every reader of
//! this module sees the contained run, and a malformed envelope is no
//! WorkDriver job. [`WorkDriverJobInput::tenant`] is the
//! enqueuing caller's tenant scope (H12), stamped from [`OpContext::tenant`];
//! `enqueue`'s goal lookup goes through
//! [`harw_plan::tenant_scope::ScopedGoalStore`] with the same scope rule as
//! `goal.rs`, so a scoped caller cannot enqueue on a foreign tenant's goal
//! (it fails exactly like an unknown goal). The "one active run per goal"
//! guard ([`active_run_for_goal`]) is scoped the same way, through
//! [`crate::job_tenant::admits_job`]: `goal_id` alone carries no tenant
//! qualification, so without this a same-named goal of a foreign tenant
//! could block a caller's own run and leak the foreign job's id. An
//! unscoped caller still checks all tenants for duplicates. Disclosing a
//! conflicting job ID requires the same access as work_driver.status.
//!
//! # State sidecar
//! The job worker publishes its round state as [`WorkDriverState`] under
//! `<job-root>/work_driver/<work-id>.json` ([`state_sidecar_path`],
//! [`write_state_sidecar`], [`read_state_sidecar`]) — the same
//! `<kind>/<id>.json` layout the job store uses for its own sidecars.
//! `work_driver.status` reads it; a missing sidecar just means the driver has
//! not finished its first round yet. Publication requires the current live
//! job claim and uses cap-relative atomic replacement with directory sync.
//! Observation is lock-free; recovery reads separately require a live claim.
//! Legacy JSON state is readable, but never grants execution authority.
//!
//! # Concurrency
//! The operation structs are stateless (`Send + Sync`). Job mutations go
//! through the per-record locks of [`JobStore`]; the "one active run per
//! goal" check before admission is best effort (two concurrent enqueues can
//! both pass it), the job worker must tolerate that.

use std::collections::BTreeSet;
use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;

use harw_agent_dsl::ir_v2::{AgentIr, WorkDriverSpec};
use harw_authority::{FileWriteScope, Permission, WorkspaceBinding};
use harw_job_runtime::{
    Budget, Job, JobKind, JobOutcome, JobScope, JobState, LeaseToken, RetryPolicy, StoredJob,
    WorkId,
};
use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};
use harw_plan::error::PlanError;
use harw_plan::goal::{GoalStatus, GoalStore};
use harw_plan::store::PlanStore;
use harw_plan::tenant_scope::{ScopedGoalStore, ScopedPlanStore};
use harw_plan::{
    PathOrSymbol, Plan, PlanNode, PlanNodeKind, PlanNodeStatus, TaskId, VerificationStep,
};
use harw_plan_bridge::{
    JudgeVerdict, OpContextPlanExt, VerificationState, WorkDriveLimits, WorkerState,
};
use harw_session_store::{CancelRequest, JobListQuery, JobStore, SessionStoreError};
use harw_session_store::job_store::CheckedCreateStage;
use harw_types::{ApprovalActor, ContentDigest, Principal, PrincipalKind, TenantId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::memory_job::{effective_job, released_sources_of, wrap_released_source};
use crate::project_memory::unavailable_text;

mod approved_work;
pub mod observations;
pub mod personal;
pub mod task_control;
pub use approved_work::ApprovedWork;

/// Explicit host-only enqueue capability. It does not publish the generic
/// child ledger; status, cancellation, reads and all other job operations
/// still require their own ordinary services. No wire constructor or store
/// accessor is available. The runtime must mount this on the chosen root's
/// model-tool surface only; the actual Core review independently gates use.
pub struct HostedWorkEnqueueStore {
    jobs: Arc<JobStore>,
    session: harw_types::SessionId,
    sandbox: harw_authority::SandboxSpec,
    principal: Principal,
}

impl HostedWorkEnqueueStore {
    #[must_use]
    pub fn new(jobs: Arc<JobStore>, session: harw_types::SessionId,
        sandbox: harw_authority::SandboxSpec, principal: Principal) -> Option<Self> {
        use harw_types::{IngressSurface, PermissionTier};
        if principal.kind() != PrincipalKind::Human || principal.id().trim().is_empty()
            || principal.tier() < PermissionTier::Operator
            || !matches!(principal.surface(), IngressSurface::Gateway | IngressSurface::Tui)
        { return None; }
        Some(Self { jobs, session, sandbox, principal })
    }

    /// Identity check only, no store access, reopening or grant.
    #[must_use]
    pub fn owns_store(&self, jobs: &JobStore) -> bool {
        std::ptr::eq(self.jobs.as_ref(), jobs)
    }

    fn matches(&self, ctx: &OpContext, principal: &Principal) -> bool {
        ctx.session_id() == &self.session && ctx.sandbox() == &self.sandbox
            && ctx.tenant() == Some(self.sandbox.workspace().tenant())
            && principal == &self.principal
    }
}


/// Retain the one actual enqueue operation for the opt-in hosted surface.
/// Its original schema, role ceiling and mandatory approval are preserved;
/// Web exposure and the unrelated WorkDriver status / stop operations are
/// not offered. Other already configured operations are unchanged.
#[must_use]
pub fn restrict_hosted_enqueue_registry(original: &harw_operations::registry::OperationRegistry)
    -> harw_operations::registry::OperationRegistry {
    use harw_operations::{Surface, ApprovalPolicy, registry::OperationRegistry};
    let mut scoped=OperationRegistry::new();
    for op in original.iter() {
        match op.meta().name {
            "work_driver.status" | "work_driver.stop" => continue,
            "work_driver.enqueue" => {
                let mut meta=op.meta().clone();
                meta.surfaces.retain(|surface| matches!(surface, Surface::ModelTool {
                    readonly:false, approval:ApprovalPolicy::Always,
                }));
                if meta.surfaces.len()!=1 { continue; }
                scoped.register(Arc::new(HostedEnqueueOperation { meta, inner:Arc::clone(op) }));
            }
            _ => scoped.register(Arc::clone(op)),
        }
    }
    scoped
}

struct HostedEnqueueOperation {
    meta: harw_operations::OperationMeta,
    inner: Arc<dyn harw_operations::Operation>,
}

impl harw_operations::Operation for HostedEnqueueOperation {
    fn meta(&self)->&harw_operations::OperationMeta { &self.meta }
    fn run<'a>(&'a self, ctx:&'a OpContext, input:harw_operations::OpInput)->harw_operations::OpFuture<'a> {
        Box::pin(async move {
            if !input.invocation.is_model_tool() || ctx.service::<Arc<JobStore>>().is_some()
                || ctx.service::<Arc<HostedWorkEnqueueStore>>().is_none() {
                return Err(OpError::NotAvailable("hosted WorkDriver admission is unavailable".into()));
            }
            self.inner.run(ctx,input).await
        })
    }
}

/// `JobKind::Custom` discriminator of a WorkDriver job. Must equal
/// `harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND` (see module docs).
pub const WORK_DRIVER_JOB_KIND: &str = "work_driver";

/// Schema version of [`WorkDriverJobInput`].
pub const WORK_DRIVER_INPUT_SCHEMA_VERSION: u32 = 1;

/// Schema version of [`WorkDriverState`].
pub const WORK_DRIVER_STATE_SCHEMA_VERSION: u32 = 1;

/// Wall time for a run with no explicit budget, including any approval wait.
pub const DEFAULT_WORK_DRIVER_WALL: SignedDuration = SignedDuration::from_hours(4);

/// Sidecar directory below the job root (`<job-root>/work_driver/`).
pub const WORK_DRIVER_STATE_DIR: &str = "work_driver";

/// Attempts the durable job gets. One: a crashed driver is not restarted
/// behind the operator's back; `/retry` requeues it explicitly.
const WORK_DRIVER_MAX_ATTEMPTS: u32 = 1;

/// Page size of the "one active run per goal" scan.
const ACTIVE_SCAN_PAGE: usize = 200;

/// Default cancellation reason of `work_driver.stop`.
const DEFAULT_STOP_REASON: &str = "stopped through work_driver.stop";

/// The host's existing LIVE predicate checks the prepared workspace and
/// ordinary or Personal UIA origin. It receives no model-supplied route.
pub type WorkDriverLaunchFilter = Arc<dyn Fn(&JobStore, &WorkId) -> bool + Send + Sync>;

/// A trusted launch filter tied to the full workspace that supplied it.
/// Local project directories can share both the profile ledger and the
/// tenant/workspace aliases, so the canonical root is part of this check.
pub struct WorkDriverLaunchScope {
    workspace: WorkspaceBinding,
    matches_launch: WorkDriverLaunchFilter,
}

impl WorkDriverLaunchScope {
    /// Bind the host's predicate once, before the first root model turn.
    #[must_use]
    pub fn new(workspace: WorkspaceBinding, matches_launch: WorkDriverLaunchFilter) -> Self {
        Self {
            workspace,
            matches_launch,
        }
    }

    fn admits(&self, ctx: &OpContext, jobs: &JobStore, record: &StoredJob) -> bool {
        let Some(principal) = ctx.service::<Principal>() else {
            return false;
        };
        ctx.sandbox().workspace() == &self.workspace
            && principal.kind() == PrincipalKind::Human
            && matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
            && (self.matches_launch)(jobs, &record.job.id)
    }
}

// Host metadata lives only in the immutable stored input. It is absent from
// enqueue arguments, operation results and both typed worker payloads.
const ADMITTED_LAUNCH: &str = "admitted_launch_digest";

tokio::task_local! {
    static REQUIRED_LAUNCH: WorkId;
}

/// Constrain the TUI enqueue future to the prepared ID. This can only narrow
/// admission. If preparation disappears before the operation reads it, the
/// approved call cannot fall back to a direct enqueue.
pub async fn require_prepared_launch<F: Future>(id: WorkId, admission: F) -> F::Output {
    REQUIRED_LAUNCH.scope(id, admission).await
}

fn host_owns_launch(ctx: &OpContext, jobs: &JobStore, record: &StoredJob) -> bool {
    ctx.service::<Arc<WorkDriverLaunchScope>>()
        .is_some_and(|scope| scope.admits(ctx, jobs, record))
}

/// Only host-prepared records carry a launch pin. Its presence selects
/// the stricter claim checks and never grants launch authority. A malformed
/// released-source envelope counts as pinned, so it never passes as unpinned.
#[must_use]
pub fn has_admitted_launch(record: &StoredJob) -> bool {
    effective_job(record).map_or(true, |(record, _)| {
        record.input.get(ADMITTED_LAUNCH).is_some()
    })
}

/// An additional restriction on a previously admitted launch. A match never
/// grants access by itself. Older jobs still require the normal sidecar checks.
#[must_use]
pub fn admitted_launch_matches(record: &StoredJob, current: Option<ContentDigest>) -> bool {
    let Ok((record, _)) = effective_job(record) else {
        return false;
    };
    let Some(pin) = record.input.get(ADMITTED_LAUNCH) else {
        return true;
    };
    current.is_some_and(|actual| {
        serde_json::from_value::<ContentDigest>(pin.clone())
            .is_ok_and(|expected| actual == expected)
    })
}

fn launch_pin_current(jobs: &JobStore, record: &StoredJob) -> bool {
    !has_admitted_launch(record)
        || jobs
            .work_driver_launch_digest(&record.job.id)
            .is_ok_and(|digest| admitted_launch_matches(record, digest))
}

fn launch_visible(ctx: &OpContext, jobs: &JobStore, record: &StoredJob) -> bool {
    let Ok(current) = jobs.work_driver_launch_digest(&record.job.id) else {
        return false;
    };
    // A deterministic proposal ID alone cannot distinguish a direct job.
    admitted_launch_matches(record, current)
        && (current.is_none() || host_owns_launch(ctx, jobs, record))
}

// Both approved targets use their final proposal ID here, after the last
// snapshot check. Persist the pin in the same no-clobber write as the job.
fn admit_driver_job(
    ctx: &OpContext,
    jobs: &JobStore,
    mut record: StoredJob,
    original: Option<&harw_plan::Goal>,
) -> Result<StoredJob, OpError> {
    let unavailable = || OpError::NotAvailable("WorkDriver launch is unavailable".to_owned());
    let digest = jobs
        .work_driver_launch_digest(&record.job.id)
        .map_err(|_| unavailable())?;
    if REQUIRED_LAUNCH
        .try_with(|id| id != &record.job.id || digest.is_none())
        .unwrap_or(false)
    {
        return Err(unavailable());
    }
    if let Some(digest) = digest {
        if !host_owns_launch(ctx, jobs, &record) {
            return Err(unavailable());
        }
        record.input[ADMITTED_LAUNCH] = serde_json::json!(digest);
    }
    // The pin belongs to the contained run, so it is set before wrapping.
    if let Some(home) = ctx.service::<Arc<harw_home::ResolvedHomeContext>>()
        && let Some((reader, sources)) = released_sources_of(home, ctx.session_id().as_str())
            .map_err(|error| OpError::NotAvailable(unavailable_text(error)))?
    {
        // The envelope has no place for a personal origin.
        if digest.is_some()
            && !jobs
                .is_ordinary_profile_job(&record)
                .is_ok_and(|ordinary| ordinary)
        {
            return Err(unavailable());
        }
        record = wrap_released_source(record, reader, sources)
            .map_err(|error| OpError::Execution(format!("work_driver job: {error}")))?;
        observations::stamp_reader(ctx, jobs, &mut record, original).ok_or_else(unavailable)?;
    }
    // A project-only local observation association never grants the job
    // access to Dream. Absence preserves normal execution without reuse.
    if let Some(goal) = original
        && let Some(origin) = observations::local_origin(ctx, jobs, &record, goal)
    {
        record.input[observations::LOCAL_ORIGIN] =
            serde_json::to_value(origin).map_err(|_| unavailable())?;
    }
    // The final no-clobber write can race another admission or collide with
    // a terminal proposal. Store errors name the ID for both Plan and Goal.
    jobs.admit(&record).map_err(|error| match &error {
        SessionStoreError::JobAlreadyExists { work_id }
        | SessionStoreError::JobLockContended { work_id }
            if load_driver_job(ctx, jobs, Some(work_id.as_str())).is_err() =>
        {
            OpError::Execution("WorkDriver admission conflict".to_owned())
        }
        _ => OpError::Execution(format!("could not admit the work_driver job: {error}")),
    })?;
    Ok(record)
}

// The contained run of a released-source job; any other row stays as it is.
fn contained_run(record: &StoredJob) -> io::Result<std::borrow::Cow<'_, StoredJob>> {
    effective_job(record)
        .map(|(record, _)| record)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

// Strip only the typed host field. The worker's deny_unknown_fields and
// prerequisite checks continue to apply to every other field.
fn driver_payload(record: &StoredJob) -> io::Result<serde_json::Value> {
    let mut payload = contained_run(record)?.input.clone();
    if let Some(value) = payload.as_object_mut().and_then(|o| o.remove(observations::LOCAL_ORIGIN)) {
        serde_json::from_value::<observations::ReaderOrigin>(value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if !has_admitted_launch(record) || crate::memory_job::is_released_source_kind(&record.job.kind) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected project origin"));
        }
    }
    if let Some(fields) = payload.as_object_mut()
        && let Some(pin) = fields.remove(ADMITTED_LAUNCH)
    {
        serde_json::from_value::<ContentDigest>(pin)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    }
    Ok(payload)
}

// ── Caller service ───────────────────────────────────────────────────────────

/// The calling orchestrator's `[work_driver]` settings, put into the
/// [`OpContext`] by the runtime as `Arc<WorkDriverCaller>`.
///
/// # Description
/// Present only for a session whose agent IR has a `work_driver` section.
/// It is the trust anchor of `work_driver.enqueue`: the limits of every run
/// are derived from `spec` and can only be lowered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkDriverCaller {
    /// Registry role name of the orchestrator.
    pub role: String,
    /// The orchestrator's effective WorkDriver settings.
    pub spec: WorkDriverSpec,
}

/// Role name recorded as `orchestrator_role` for runs the UIA starts.
pub const UIA_WORK_DRIVER_ROLE: &str = "user-interface";

impl WorkDriverCaller {
    /// The caller service for the UIA (R18 F6, backlog C-04).
    ///
    /// # Description
    /// The UIA is not an orchestrator and usually has no `[work_driver]`
    /// section, yet it may start a WorkDriver run on the user's behalf. The
    /// runtime hook (`harw-runtime/src/assembly.rs`) puts this caller into the
    /// UIA root's [`OpContext`]. `configured` is the UIA definition's own
    /// `[work_driver]` section, if it has one; otherwise
    /// [`Self::uia_default_spec`] applies. Admission is unchanged: the model
    /// surface of `work_driver.enqueue` asks a human every time
    /// (`approval = "always"`), and the overrides can only narrow this spec.
    #[must_use]
    pub fn for_uia(configured: Option<&WorkDriverSpec>) -> Self {
        Self {
            role: UIA_WORK_DRIVER_ROLE.to_owned(),
            spec: configured.cloned().unwrap_or_else(Self::uia_default_spec),
        }
    }

    /// Default WorkDriver settings of the UIA: the DSL defaults
    /// (`WorkDriverSpec::DEFAULT_*`), the default worker role
    /// ([`harw_plan_bridge::DEFAULT_WORKER_ROLE`]), no judge role, no own
    /// `verify` commands (the goal's own `Command`/`Artifact` steps are
    /// still verified centrally) and no own budgets (the driver's safety
    /// defaults apply).
    #[must_use]
    pub fn uia_default_spec() -> WorkDriverSpec {
        WorkDriverSpec {
            max_iterations: WorkDriverSpec::DEFAULT_MAX_ITERATIONS,
            max_parallel_workers: WorkDriverSpec::DEFAULT_MAX_PARALLEL_WORKERS,
            max_attempts_per_worker: WorkDriverSpec::DEFAULT_MAX_ATTEMPTS_PER_WORKER,
            stall_iterations: WorkDriverSpec::DEFAULT_STALL_ITERATIONS
                .min(WorkDriverSpec::DEFAULT_MAX_ITERATIONS),
            worker_role: harw_plan_bridge::DEFAULT_WORKER_ROLE.to_owned(),
            judge_role: None,
            verify: Vec::new(),
            token_budget: None,
            wall_budget_secs: None,
        }
    }

    /// Builds the service from a role's IR; `None` without `[work_driver]`.
    #[must_use]
    pub fn from_ir(role: impl Into<String>, ir: &AgentIr) -> Option<Self> {
        Self::from_spec(role, ir.work_driver.as_ref())
    }

    /// Builds the service from a role's executable IR; `None` without
    /// `[work_driver]`. The runtime only holds the executable IR, so this is
    /// the constructor it uses to populate the [`OpContext`] service.
    #[must_use]
    pub fn from_executable(
        role: impl Into<String>,
        ir: &harw_agent_dsl::executable::ExecutableAgentIr,
    ) -> Option<Self> {
        Self::from_spec(role, ir.work_driver.as_ref())
    }

    /// Builds the service from a role name and an optional spec; `None`
    /// without a spec. `from_ir` and `from_executable` both delegate here so
    /// the "present only with `[work_driver]`" semantics stay in one place.
    #[must_use]
    pub fn from_spec(role: impl Into<String>, spec: Option<&WorkDriverSpec>) -> Option<Self> {
        spec.map(|spec| Self {
            role: role.into(),
            spec: spec.clone(),
        })
    }
}

// ── Arguments ────────────────────────────────────────────────────────────────

/// Optional limit overrides of `work_driver.enqueue`; each may only lower
/// the caller's own limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverOverrides {
    /// Lower bound for `max_iterations`.
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// Lower bound for `max_parallel_workers`.
    #[serde(default)]
    pub max_parallel_workers: Option<u32>,
    /// Lower bound for `max_attempts_per_worker`.
    #[serde(default)]
    pub max_attempts_per_worker: Option<u32>,
    /// Lower bound for `stall_iterations`.
    #[serde(default)]
    pub stall_iterations: Option<u32>,
    /// Lower token budget of the whole run.
    #[serde(default)]
    pub token_budget: Option<u64>,
    /// Lower wall-clock budget of the whole run, in seconds.
    #[serde(default)]
    pub wall_budget_secs: Option<u64>,
}

/// Shared request vocabulary. The actual hosted control independently
/// authenticates the human decision over the exact original object.
pub use harw_types::hosted_work_review::{HostedReview, ReviewPurpose};

fn decode_review<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<HostedReview>, D::Error> {
    let v = HostedReview::deserialize(d)?;
    if !v.valid() {
        return Err(serde::de::Error::custom("invalid hosted review bounds"));
    }
    Ok(Some(v))
}

/// Arguments of `work_driver.enqueue`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverEnqueueArgs {
    /// Omission requests no journal continuation. Explicit null is invalid.
    #[serde(default, deserialize_with = "decode_review")]
    pub hosted_review: Option<HostedReview>,
    /// Id of the goal to drive; must be the current, `Active` goal.
    #[serde(default)]
    pub goal_id: Option<String>,
    /// Drives a currently unbound plan at the revision shown for approval.
    /// Mutually exclusive with `goal_id`, `expected_goal_revision` and `plan_id`.
    #[serde(default)]
    pub plan_target: Option<WorkDriverPlanTarget>,
    /// Full typed snapshot reviewed in a local Plan exit dialog.
    #[serde(default)]
    pub reviewed_plan_digest: Option<harw_types::ContentDigest>,
    /// If supplied, start only the goal revision shown during approval.
    #[serde(default)]
    pub expected_goal_revision: Option<u64>,
    /// Plan to drive against; defaults to the plan bound to the goal.
    #[serde(default)]
    pub plan_id: Option<String>,
    /// Frozen, human-approved plan scope (h23 gap 1): when set, the frozen
    /// `plan_revision` must match the current sealed plan revision, otherwise
    /// the enqueue fails closed ("plan revision changed after approval").
    #[serde(default)]
    pub frozen_scope: Option<FrozenPlanScope>,
    /// Optional, narrowing-only limit overrides.
    #[serde(default)]
    pub overrides: Option<WorkDriverOverrides>,
}

impl harw_operations::FromRawArgs for WorkDriverEnqueueArgs {
    /// No command surface (see module docs).
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(no_command_surface("work_driver.enqueue"))
    }
}

impl harw_operations::OpArgsSchema for WorkDriverEnqueueArgs {
    fn json_schema() -> harw_tools::JsonSchema {
        use harw_operations::op_schema::{described_object_schema, integer_schema, string_schema};
        let overrides = described_object_schema(
            "Each override must be at least 1 and at most the caller's [work_driver] limit. \
             Unset budgets inherit the driver's defaults.",
            vec![
                (
                    "max_iterations",
                    integer_schema("Upper bound of driver rounds."),
                ),
                (
                    "max_parallel_workers",
                    integer_schema("Workers running at the same time."),
                ),
                (
                    "max_attempts_per_worker",
                    integer_schema("Attempts per worker task."),
                ),
                (
                    "stall_iterations",
                    integer_schema("Rounds without progress before the run stops."),
                ),
                ("token_budget", integer_schema("Token budget of the run.")),
                (
                    "wall_budget_secs",
                    integer_schema("Wall-clock budget of the run in seconds."),
                ),
            ],
            &[],
        );
        let frozen_scope = described_object_schema(
            "Frozen, human-approved plan scope. The frozen plan_revision must \
             match the current sealed plan revision, otherwise the enqueue \
             fails closed.",
            vec![
                (
                    "plan_revision",
                    integer_schema("Sealed plan revision the scope was approved against."),
                ),
                (
                    "scope_summary",
                    string_schema("Free-text scope summary as approved."),
                ),
            ],
            &["plan_revision", "scope_summary"],
        );
        let plan_target = described_object_schema(
            "Unbound current plan to drive without a goal. Supply its exact approved revision. Do not mix with goal_id, expected_goal_revision or plan_id.",
            vec![
                ("plan_id", string_schema("Id of the unbound current plan.")),
                (
                    "plan_revision",
                    integer_schema("Exact plan revision shown during approval."),
                ),
            ],
            &["plan_id", "plan_revision"],
        );
        described_object_schema(
            "Starts a durable WorkDriver run on the current active goal or an unbound current plan. Supply goal_id or plan_target. Returns the job id.",
            vec![
                ("goal_id", string_schema("Id of the active goal to drive.")),
                ("plan_target", plan_target),
                (
                    "reviewed_plan_digest",
                    string_schema("Exact typed snapshot digest of the reviewed independent plan."),
                ),
                (
                    "expected_goal_revision",
                    integer_schema("Exact goal revision shown during approval."),
                ),
                (
                    "plan_id",
                    string_schema("Plan to drive against; default: the goal's bound plan."),
                ),
                ("hosted_review", described_object_schema(
                    "Optional single purpose-specific hosted model operation on journal-only revisions of this frozen goal. No grant to act or learn.",
                    vec![
                        ("purpose", string_schema("Exactly review_command_history_v1, encode_command_evidence_v1, encode_goal_history_v1 or encode_plan_history_v1.")),
                        ("asset", string_schema("Exact consuming Agent artifact digest.")),
                        ("release", string_schema("Approved compiled model release digest.")),
                        ("partition", string_schema("Exact execution partition digest; required for each encode_* purpose, omit for review_command_history_v1.")),
                        ("through_revision", integer_schema("Last job revision, 2 through 129 inclusive.")),
                    ], &["purpose", "asset", "release", "through_revision"],
                )),
                ("frozen_scope", frozen_scope),
                ("overrides", overrides),
            ],
            &[],
        )
    }
}

/// Arguments of `work_driver.status`.
#[derive(Debug, Default, Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverStatusArgs {
    /// Job id returned by `work_driver.enqueue`.
    #[serde(default)]
    pub job_id: Option<String>,
}

impl harw_operations::FromRawArgs for WorkDriverStatusArgs {
    /// No command surface (see module docs).
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(no_command_surface("work_driver.status"))
    }
}

/// Arguments of `work_driver.stop`.
#[derive(Debug, Default, Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverStopArgs {
    /// Job id returned by `work_driver.enqueue`.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Optional cancellation reason.
    #[serde(default)]
    pub reason: Option<String>,
}

impl harw_operations::FromRawArgs for WorkDriverStopArgs {
    /// No command surface (see module docs).
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(no_command_surface("work_driver.stop"))
    }
}

fn no_command_surface(name: &str) -> OpError {
    OpError::NotAvailable(format!(
        "`{name}` has no command surface; it is a model tool of WorkDriver orchestrators"
    ))
}

// ── Payload and state sidecar ────────────────────────────────────────────────

/// Typed input of a WorkDriver job (`StoredJob::input`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverJobInput {
    /// [`WORK_DRIVER_INPUT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The goal to drive.
    pub goal_id: String,
    /// The plan to drive against, if any.
    pub plan_id: Option<String>,
    /// Runtime-observed plan revision at admission. New plan-bound jobs always
    /// pin it; legacy jobs may only have a caller-supplied frozen approval pin.
    /// A supplied `frozen_scope` must match this observed revision. Runtime
    /// capture is not itself proof of human approval or additional authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_revision: Option<u64>,
    /// Runtime-captured snapshot identity, never accepted from enqueue arguments.
    /// Missing on legacy inputs; grants no execution rights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_plan: Option<AdmittedPlanBaseline>,
    /// Explicit runtime-captured source collection; absent preserves legacy jobs.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_prerequisites"
    )]
    pub prerequisites: Option<Vec<harw_plan_bridge::source_collection::SourceCollectionContract>>,
    /// Registry role of the orchestrator that enqueued the run.
    pub orchestrator_role: String,
    /// Principal id that requested the run.
    pub requested_by: String,
    /// Effective settings: the caller's spec narrowed by the overrides.
    pub spec: WorkDriverSpec,
    /// Frozen plan/TODO scope confirmed at approval time (h23 gap 1): the
    /// approved scope as an opaque snapshot; never silently changed after
    /// enqueue. Absent for jobs admitted before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_scope: Option<FrozenPlanScope>,
    /// The enqueuing caller's tenant scope (H12), if any. Stamped by
    /// `work_driver.enqueue` from [`OpContext::tenant`]; absent for an
    /// unscoped (single-user) caller and for a job admitted before this
    /// field existed (old job input JSON still loads via
    /// `#[serde(default)]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<TenantId>,
}

/// Identity of a plan-only WorkDriver target fixed at approval time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverPlanTarget {
    pub plan_id: String,
    pub plan_revision: u64,
}

/// The durable input of a plan-only WorkDriver run. Its target carries no goal,
/// and its pinned snapshot stays immutable while job-local evidence advances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverPlanJobInput {
    pub schema_version: u32,
    pub target: WorkDriverPlanTarget,
    pub admitted_plan: AdmittedPlanBaseline,
    pub frozen_scope: FrozenPlanScope,
    pub orchestrator_role: String,
    pub requested_by: String,
    pub spec: WorkDriverSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<TenantId>,
}

impl WorkDriverPlanJobInput {
    fn validate_descriptor(&self) -> Result<(), String> {
        if self.schema_version != WORK_DRIVER_INPUT_SCHEMA_VERSION
            || self.admitted_plan.schema_version != 1
            || self.target.plan_id.trim().is_empty()
            || self.target.plan_revision != self.frozen_scope.plan_revision
            || self.target.plan_id != self.admitted_plan.plan_id
            || self.target.plan_revision != self.admitted_plan.plan_revision
        {
            return Err("plan-only WorkDriver baseline does not match the approved target".into());
        }
        Ok(())
    }

    /// Checks the current plan against the exact admitted snapshot.
    /// Job-local evidence does not require changing the shared snapshot.
    ///
    /// # Errors
    /// Fails if the target has changed, been bound to a goal, or is no longer
    /// visible in its original tenant.
    pub fn validate_snapshot(&self, plan: &Plan) -> Result<(), String> {
        self.validate_descriptor()?;
        if plan.goal_id.is_some() || plan.tenant != self.tenant {
            return Err("plan-only target is no longer unbound in its admitted tenant".into());
        }
        let baseline = AdmittedPlanBaseline::capture(plan).map_err(|error| error.to_string())?;
        if baseline != self.admitted_plan {
            return Err("plan changed after approval; approve its current revision".into());
        }
        Ok(())
    }
}

/// Decoded target of a durable WorkDriver job. Existing goal and goal-plus-plan
/// jobs continue to use their original payload without a `target` field.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum WorkDriverRunInput {
    Goal(WorkDriverJobInput),
    Plan(WorkDriverPlanJobInput),
}

impl WorkDriverRunInput {
    /// Decodes the legacy goal input or the explicit plan-only target.
    ///
    /// # Errors
    /// Returns invalid data for a malformed payload, wrong job kind, or a
    /// plan descriptor whose ownership differs from the admitted job.
    pub fn from_job(record: &StoredJob) -> io::Result<Self> {
        let contained = contained_run(record)?;
        let record = contained.as_ref();
        if record.input.get("target").is_none() {
            return WorkDriverJobInput::from_job(record).map(Self::Goal);
        }
        if !is_work_driver_job(record) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a WorkDriver job",
            ));
        }
        let input: WorkDriverPlanJobInput = serde_json::from_value(driver_payload(record)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        input
            .validate_descriptor()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if input
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != record.scope.tenant())
            || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == &input.requested_by)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "plan-only job scope mismatch",
            ));
        }
        Ok(Self::Plan(input))
    }
}

fn deserialize_prerequisites<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<harw_plan_bridge::source_collection::SourceCollectionContract>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let contracts =
        Vec::<harw_plan_bridge::source_collection::SourceCollectionContract>::deserialize(
            deserializer,
        )?;
    if contracts.is_empty() || contracts.len() > 64 {
        return Err(serde::de::Error::custom(
            "prerequisites must contain 1..=64 contracts",
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    if contracts
        .iter()
        .any(|contract| !ids.insert(&contract.node_id))
    {
        return Err(serde::de::Error::custom("duplicate prerequisite node"));
    }
    Ok(Some(contracts))
}

/// Immutable identity of the exact plan observed at admission.
///
/// Only digests are retained: no plan or model text is duplicated into the job.
/// Version 1 hashes the complete typed Plan JSON (including progress). Its
/// structs, ordered vectors and scalar fields contain no unordered maps.
/// A serialization change across upgrades may require re-enqueueing. This is
/// a snapshot guard, not a receipt, authorization or execution-time lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmittedPlanBaseline {
    /// Digest representation version; unsupported versions fail closed.
    pub schema_version: u32,
    /// Exact selected plan identity.
    pub plan_id: String,
    /// Exact observed revision.
    pub plan_revision: u64,
    /// Domain-separated digest of the full typed snapshot.
    pub snapshot_digest: harw_types::ContentDigest,
}

impl AdmittedPlanBaseline {
    /// Captures a trusted store snapshot. This value alone grants no authority.
    ///
    /// # Errors
    /// Returns serialization failures rather than admitting an unchecked plan.
    pub fn capture(plan: &harw_plan::Plan) -> serde_json::Result<Self> {
        let mut bytes = b"harw/work-driver/admitted-plan/v1\0".to_vec();
        serde_json::to_writer(&mut bytes, plan)?;
        Ok(Self {
            schema_version: 1,
            plan_id: plan.id.as_str().to_owned(),
            plan_revision: plan.revision.value(),
            snapshot_digest: harw_types::ContentDigest::of(&bytes),
        })
    }
}

// This is an evidence read. Never substitute its result for a current plan in
// worker validation, progress reconciliation, or authorization of effects.
fn pinned_graph(
    plans: &dyn PlanStore,
    work_id: &WorkId,
    baseline: &AdmittedPlanBaseline,
) -> Option<Plan> {
    if baseline.schema_version != 1 {
        return None;
    }
    let admission = harw_plan::parent_progress::ParentAdmission {
        parent_work_id: work_id.as_str().to_owned(),
        plan_id: harw_plan::PlanId::parse(&baseline.plan_id).ok()?,
        revision: harw_plan::RevisionId::new(baseline.plan_revision),
        snapshot_digest: baseline.snapshot_digest,
    };
    let plan = plans.admission_snapshot(&admission).ok()?;
    let verified = AdmittedPlanBaseline::capture(&plan).ok()?;
    (verified == *baseline).then_some(plan)
}

/// Check the active plan, exact contents and catalog confirmation under one
/// store lock. A graph revision alone does not pin the approval metadata.
/// The empty batch never writes a plan event or performs a job operation.
/// This is a prerequisite, not a grant. Repeat it against the appropriate
/// tenant view before use, including after a worker restart.
#[must_use]
pub fn confirmed_work_plan(plans: &dyn PlanStore, plan: &Plan) -> bool {
    let Ok(expected) = AdmittedPlanBaseline::capture(plan) else {
        return false;
    };
    plans.apply_snapshot_checked(
        &plan.id,
        Vec::new(),
        "runtime:work-driver",
        plan.revision,
        &|current, meta| {
            if meta.archived
                || meta.approval != harw_plan::PlanApproval::Confirmed
                || AdmittedPlanBaseline::capture(current).ok().as_ref() != Some(&expected)
            {
                return Err(PlanError::PlanNotFound);
            }
            Ok(())
        },
        &|| Ok(()),
    ).is_ok_and(|checked| checked.revision == plan.revision && checked.events.is_empty())
}

// Only offer a frozen start when the same durable history check used by
// admission succeeds. Enqueue always repeats this check after user approval.
fn can_pin_graph(ctx: &OpContext, work_id: &WorkId, plan: &Plan) -> bool {
    let Some(store) = ctx.plan_store() else {
        return false;
    };
    let plans = ScopedPlanStore::new(store.as_ref(), ctx.tenant().cloned());
    confirmed_work_plan(&plans, plan) && AdmittedPlanBaseline::capture(plan)
        .ok()
        .and_then(|baseline| pinned_graph(&plans, work_id, &baseline))
        .is_some()
}

fn unavailable_graph() -> OpError {
    OpError::NotAvailable("approved plan history unavailable for this job".to_owned())
}

/// Read the exact graph of a stored frozen job for a trusted operator review.
/// The host supplies its normal launch ownership check. No operation, model
/// output, status sidecar or diagnostic receives the private graph. All
/// missing, denied, malformed and unreadable cases have the same outcome.
pub fn owned_frozen_plan_for_review(
    ctx: &OpContext,
    work_id: &WorkId,
    matches_launch: impl Fn(&WorkId) -> bool,
) -> Option<Plan> {
    let principal = crate::plan::require_principal(ctx).ok()?;
    let caller = ctx.service::<Arc<WorkDriverCaller>>()?;
    let workspace = ctx.sandbox().workspace();
    if principal.kind() != PrincipalKind::Human
        || principal.tier() < harw_types::PermissionTier::Operator
        || !ctx
            .sandbox()
            .permissions()
            .contains(Permission::ReadWorkspace)
        || ctx.plan_config()?.require_enabled().is_err()
    {
        return None;
    }
    let jobs = ctx.service::<Arc<JobStore>>()?;
    let record = crate::job_tenant::get_bound_workspace_job(ctx, jobs, work_id).ok()?;
    if &record.job.id != work_id
        || !launch_pin_current(jobs, &record)
        || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
        || !matches_launch(work_id)
    {
        return None;
    }
    let store = ctx.plan_store()?;
    let plans = ScopedPlanStore::new(store.as_ref(), ctx.tenant().cloned());
    let plan = match WorkDriverRunInput::from_job(&record).ok()? {
        WorkDriverRunInput::Plan(input) => {
            if input.orchestrator_role != caller.role
                || input.requested_by != principal.id()
                || &plan_proposal_id(workspace, &input.target).ok()? != work_id
            {
                return None;
            }
            let plan = pinned_graph(&plans, work_id, &input.admitted_plan)?;
            input.validate_snapshot(&plan).ok()?;
            plan
        }
        WorkDriverRunInput::Goal(input) => {
            let baseline = input.admitted_plan.as_ref()?;
            if input.schema_version != WORK_DRIVER_INPUT_SCHEMA_VERSION
                || input.orchestrator_role != caller.role
                || input.requested_by != principal.id()
                || input.tenant.as_ref() != ctx.tenant()
                || input.plan_id.as_ref() != Some(&baseline.plan_id)
                || input.plan_revision != Some(baseline.plan_revision)
                || input.frozen_scope.as_ref()?.plan_revision != baseline.plan_revision
            {
                return None;
            }
            let plan = pinned_graph(&plans, work_id, baseline)?;
            if plan
                .goal_id
                .as_deref()
                .is_some_and(|id| id != input.goal_id)
            {
                return None;
            }
            plan
        }
    };
    if plan
        .tenant
        .as_ref()
        .is_some_and(|tenant| tenant != workspace.tenant())
        || !matches_launch(work_id)
    {
        return None;
    }
    Some(plan)
}

/// Frozen approval summary. The adjacent admitted baseline pins the exact
/// graph, independently retrievable via the Plan store's committed history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenPlanScope {
    /// Sealed plan revision the scope was approved against.
    pub plan_revision: u64,
    /// Free-text scope summary as approved (node ids/step list description).
    pub scope_summary: String,
}

impl WorkDriverJobInput {
    /// Decodes the input of a stored WorkDriver job.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidData`] for a job of another kind or an input
    /// that does not match the schema.
    pub fn from_job(record: &StoredJob) -> io::Result<Self> {
        let contained = contained_run(record)?;
        let record = contained.as_ref();
        if !is_work_driver_job(record) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("job {} is not a {WORK_DRIVER_JOB_KIND} job", record.job.id),
            ));
        }
        let input: Self = serde_json::from_value(driver_payload(record)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        input
            .validate_prerequisites_binding()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(input)
    }

    /// Checks immutable descriptor binding, not authority or current plan state.
    pub fn validate_prerequisites_binding(&self) -> Result<(), String> {
        let Some(contracts) = &self.prerequisites else {
            return Ok(());
        };
        let baseline = self
            .admitted_plan
            .as_ref()
            .ok_or("prerequisites require an admitted plan")?;
        if baseline.schema_version != 1
            || contracts.is_empty()
            || contracts.len() > 64
            || self.plan_id.as_deref() != Some(baseline.plan_id.as_str())
            || self.plan_revision != Some(baseline.plan_revision)
        {
            return Err("prerequisite baseline binding mismatch".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        for contract in contracts {
            contract.validate()?;
            if contract.plan_id != baseline.plan_id
                || contract.plan_revision != baseline.plan_revision
                || contract.admission_digest != baseline.snapshot_digest
                || !ids.insert(&contract.node_id)
            {
                return Err("prerequisite contract differs from immutable admission".into());
            }
        }
        Ok(())
    }
}

/// Token usage of a run, as published by the job worker.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkDriverUsage {
    /// Tokens used over all workers.
    pub tokens_used: u64,
    /// Prompt-cache hit ratio over all workers (`0.0..=1.0`), if known.
    #[serde(default)]
    pub cache_hit_ratio: Option<f32>,
    /// Consecutive rounds without a newly met criterion.
    #[serde(default)]
    pub iterations_without_progress: u32,
}

/// Evidence-backed plan work verified during this particular WorkDriver job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverPlanProgress {
    #[serde(default)]
    pub verified_nodes: BTreeSet<TaskId>,
}

/// Round state of a WorkDriver job (state sidecar, written by the job worker).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkDriverState {
    /// [`WORK_DRIVER_STATE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The job this state belongs to.
    pub work_id: WorkId,
    /// Current round (from `0`).
    pub iteration: u32,
    /// Every worker of the current wave.
    #[serde(default)]
    pub workers: Vec<WorkerState>,
    /// Central verification of the current wave.
    #[serde(default)]
    pub verification: VerificationState,
    /// Usage so far.
    #[serde(default)]
    pub usage: WorkDriverUsage,
    /// Actual parallel worker count this run, if narrowed by the provider
    /// below `spec.max_parallel_workers` (e.g. a rate-limited provider cap).
    /// `None` means the configured limit was not narrowed down.
    #[serde(default)]
    pub effective_parallel: Option<u32>,
    /// Count of HTTP 429 (rate limited) responses seen so far this run.
    #[serde(default)]
    pub rate_limited: u32,
    /// The judge's latest verdict, if one was obtained.
    #[serde(default)]
    pub last_judge: Option<JudgeVerdict>,
    /// Rationale lines of the latest driver decision.
    #[serde(default)]
    pub last_rationale: Vec<String>,
    /// Verification of independent plan work. Goal runs and old sidecars omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_progress: Option<WorkDriverPlanProgress>,
    /// Lease that parked this checkpoint for an operator decision. A round
    /// snapshot alone cannot authorize continuation of a personal launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_lease_epoch: Option<u64>,
    /// Full private question for the operator. The completion can be clipped.
    /// Old checkpoints only retain the workers' individual blockers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_question: Option<String>,
    /// When the worker last wrote this state.
    pub updated_at: Timestamp,
}

/// Path of the state sidecar of `work_id` below `store`'s job root.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] for an id that is not a safe path segment.
pub fn state_sidecar_path(store: &JobStore, work_id: &WorkId) -> io::Result<PathBuf> {
    let id = work_id.as_str();
    let safe = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !safe {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "work id is not a safe path segment",
        ));
    }
    Ok(store
        .root()
        .join(WORK_DRIVER_STATE_DIR)
        .join(format!("{id}.json")))
}

/// Reads the state sidecar; `Ok(None)` if the worker has not written one.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] (unsafe id), [`io::ErrorKind::InvalidData`]
/// (symlink, not a regular file, undecodable), other read errors unchanged.
pub fn read_state_sidecar(
    store: &JobStore,
    work_id: &WorkId,
) -> io::Result<Option<WorkDriverState>> {
    state_sidecar_path(store, work_id)?;
    decode_state_sidecar(
        store
            .read_work_driver_state(work_id)
            .map_err(io::Error::other)?,
    )
}

fn decode_state_sidecar(bytes: Option<Vec<u8>>) -> io::Result<Option<WorkDriverState>> {
    bytes
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .transpose()
}

/// Reads a checkpoint only for the current live claim; the returned data
/// remains state, never authority. Blocking; use a blocking worker.
///
/// # Errors
/// Lease, decoding and I/O failures.
pub fn read_claimed_state_sidecar(
    store: &JobStore,
    token: &LeaseToken,
) -> io::Result<Option<WorkDriverState>> {
    state_sidecar_path(store, &token.work_id)?;
    decode_state_sidecar(
        store
            .read_claimed_work_driver_state(token)
            .map_err(io::Error::other)?,
    )
}

/// Publishes the state under a live job claim, with a final lease deadline
/// check after temp sync and before atomic rename, followed by directory sync.
/// Keeps the existing JSON layout. No cross-store/side-effect transaction or
/// same-claim checkpoint CAS is implied. Blocking; use a blocking worker.
///
/// # Errors
/// Mismatched state/token IDs, revoked/expired lease, serialization or I/O errors.
pub fn write_state_sidecar(
    store: &JobStore,
    token: &LeaseToken,
    state: &WorkDriverState,
) -> io::Result<()> {
    state_sidecar_path(store, &state.work_id)?;
    if state.work_id != token.work_id
        || state
            .paused_lease_epoch
            .is_some_and(|epoch| epoch != token.epoch)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state does not belong to this claim",
        ));
    }
    let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
    store
        .write_work_driver_state(token, &bytes)
        .map_err(io::Error::other)
}

/// `true` for a job of kind [`WORK_DRIVER_JOB_KIND`], also inside a valid
/// released-source envelope.
#[must_use]
pub fn is_work_driver_job(record: &StoredJob) -> bool {
    effective_job(record).is_ok_and(|(record, _)| {
        matches!(&record.job.kind, JobKind::Custom(kind) if kind == WORK_DRIVER_JOB_KIND)
    })
}

// ── Worker report tool ───────────────────────────────────────────────────────

/// Holds the last valid [`WorkerReport`] of one worker turn.
///
/// # Description
/// The job worker creates one slot per WorkDriver worker turn, registers a
/// [`WorkerReportToolProvider`] over it for exactly that turn and reads it
/// with [`Self::take`] once the turn has ended. The last valid report of the
/// turn wins; a rejected report never reaches the slot.
///
/// # Concurrency
/// `Send + Sync`; a poisoned lock is recovered (the stored value is a plain
/// report, it cannot be half-written).
#[derive(Debug, Default)]
pub struct WorkerReportSlot {
    last: std::sync::Mutex<Option<harw_plan_bridge::WorkerReport>>,
}

impl WorkerReportSlot {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the last valid report, leaving the slot empty.
    #[must_use]
    pub fn take(&self) -> Option<harw_plan_bridge::WorkerReport> {
        match self.last.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn store(&self, report: harw_plan_bridge::WorkerReport) {
        match self.last.lock() {
            Ok(mut guard) => *guard = Some(report),
            Err(poisoned) => *poisoned.into_inner() = Some(report),
        }
    }
}

/// The tool `work_driver.report` ([`harw_plan_bridge::WORK_DRIVER_REPORT_TOOL`])
/// for one WorkDriver worker turn (R18 D-E, contract §8).
///
/// # Description
/// Registered by the job worker **only** for WorkDriver worker turns; no
/// registry profile and no operation registry carries it. A call is checked
/// with `WorkerReport` deserialization (`deny_unknown_fields`; a top-level
/// `null` counts as absent) and [`harw_plan_bridge::WorkerReport::validate`]
/// against the goal's criteria count. A rejected call returns a tool error
/// naming the rule, so the worker can correct it, and is not recorded.
/// The tool has no side effect beyond the slot.
#[derive(Debug, Clone)]
pub struct WorkerReportToolProvider {
    slot: Arc<WorkerReportSlot>,
    criteria_total: usize,
}

impl WorkerReportToolProvider {
    /// The provider over `slot` for a goal with `criteria_total` acceptance
    /// criteria.
    #[must_use]
    pub fn new(slot: Arc<WorkerReportSlot>, criteria_total: usize) -> Self {
        Self {
            slot,
            criteria_total,
        }
    }
}

impl harw_extension_api::ToolProvider for WorkerReportToolProvider {
    fn tools(&self) -> Vec<harw_tools::ToolSpec> {
        vec![worker_report_tool_spec(self.criteria_total)]
    }

    fn executor(&self, name: &harw_tools::ToolName) -> Option<Arc<dyn harw_tools::ToolExecutor>> {
        (name.as_str() == harw_plan_bridge::WORK_DRIVER_REPORT_TOOL).then(|| {
            Arc::new(WorkerReportExecutor {
                slot: Arc::clone(&self.slot),
                criteria_total: self.criteria_total,
            }) as Arc<dyn harw_tools::ToolExecutor>
        })
    }
}

struct WorkerReportExecutor {
    slot: Arc<WorkerReportSlot>,
    criteria_total: usize,
}

impl harw_tools::ToolExecutor for WorkerReportExecutor {
    fn execute<'a>(
        &'a self,
        _context: &'a harw_tools::ToolExecutionContext,
        call: &'a harw_tools::ToolCall,
    ) -> harw_tools::ToolExecutorFuture<'a> {
        let arguments = call.arguments.clone();
        Box::pin(async move {
            Ok(record_worker_report(
                &self.slot,
                self.criteria_total,
                arguments,
            ))
        })
    }
}

/// Core of `work_driver.report` (testable without a sandbox context).
fn record_worker_report(
    slot: &WorkerReportSlot,
    criteria_total: usize,
    arguments: serde_json::Value,
) -> harw_tools::ToolOutput {
    let arguments = match arguments {
        serde_json::Value::Object(mut map) => {
            map.retain(|_, value| !value.is_null());
            serde_json::Value::Object(map)
        }
        other => other,
    };
    let report: harw_plan_bridge::WorkerReport = match serde_json::from_value(arguments) {
        Ok(report) => report,
        Err(error) => {
            return harw_tools::ToolOutput::error(format!(
                "{}: invalid arguments ({error}); nothing was recorded",
                harw_plan_bridge::WORK_DRIVER_REPORT_TOOL
            ));
        }
    };
    if let Err(error) = report.validate(criteria_total) {
        return harw_tools::ToolOutput::error(format!("{error}; nothing was recorded"));
    }
    let status = report.status;
    slot.store(report);
    harw_tools::ToolOutput::text(format!(
        "report recorded (status {}). End your turn now; a later valid report replaces this one.",
        match status {
            harw_plan_bridge::WorkerReportStatus::Done => "done",
            harw_plan_bridge::WorkerReportStatus::Partial => "partial",
            harw_plan_bridge::WorkerReportStatus::Blocked => "blocked",
            harw_plan_bridge::WorkerReportStatus::Failed => "failed",
        }
    ))
}

/// Tool spec of `work_driver.report`; the shape of
/// [`harw_plan_bridge::WorkerReport::input_schema`]. Not `strict`: optional
/// fields stay optional instead of becoming nullable.
fn worker_report_tool_spec(criteria_total: usize) -> harw_tools::ToolSpec {
    use harw_tools::{AdditionalProperties, FunctionToolSpec, JsonSchema, JsonSchemaType};
    let typed = |schema_type: JsonSchemaType, description: &str| JsonSchema {
        schema_type: Some(schema_type),
        description: Some(description.to_owned()),
        ..JsonSchema::default()
    };
    let array_of = |items: JsonSchema, description: &str| JsonSchema {
        items: Some(Box::new(items)),
        ..typed(JsonSchemaType::Array, description)
    };
    let mut status = typed(
        JsonSchemaType::String,
        "done: scope finished, waiting for the central verification; partial: can be \
         continued; blocked: needs a human decision (name it in `blockers`); failed: hard \
         failure.",
    );
    status.enum_values = Some(
        ["done", "partial", "blocked", "failed"]
            .into_iter()
            .map(serde_json::Value::from)
            .collect(),
    );
    let mut properties = std::collections::BTreeMap::new();
    properties.insert("status".to_owned(), status);
    properties.insert(
        "criteria_addressed".to_owned(),
        array_of(
            typed(JsonSchemaType::Integer, "Criterion index."),
            "Indices of the acceptance criteria you worked on (as listed in your task).",
        ),
    );
    properties.insert(
        "changed_paths".to_owned(),
        array_of(
            typed(JsonSchemaType::String, "Workspace-relative path."),
            "Files you changed, workspace-relative with `/`; no absolute paths, no `..`.",
        ),
    );
    properties.insert(
        "summary".to_owned(),
        typed(
            JsonSchemaType::String,
            "Short summary of what you did; must not be empty.",
        ),
    );
    properties.insert(
        "blockers".to_owned(),
        array_of(
            typed(JsonSchemaType::String, "One open question or obstacle."),
            "Open decisions or obstacles; required (non-empty) for status `blocked`.",
        ),
    );
    let parameters = JsonSchema {
        schema_type: Some(JsonSchemaType::Object),
        properties: Some(properties),
        required: Some(vec!["status".to_owned(), "summary".to_owned()]),
        additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
        ..JsonSchema::default()
    };
    harw_tools::ToolSpec::Function(FunctionToolSpec {
        name: harw_tools::ToolName::new(harw_plan_bridge::WORK_DRIVER_REPORT_TOOL),
        description: format!(
            "Report the outcome of your WorkDriver turn. Call it once at the end of every turn; \
             the last valid call wins, a text status line is not read. The goal has \
             {criteria_total} acceptance criteria (indices 0..{criteria_total}). An invalid \
             report is rejected with the reason and not recorded."
        ),
        parameters,
        strict: false,
    })
}

// ── Narrowing ────────────────────────────────────────────────────────────────

/// Narrows `base` by `overrides`; never widens.
///
/// # Errors
/// [`OpError::InvalidArguments`] for a zero value, a value larger than the
/// caller's limit, or a `stall_iterations` above the effective
/// `max_iterations`.
pub fn narrow_spec(
    base: &WorkDriverSpec,
    overrides: &WorkDriverOverrides,
) -> Result<WorkDriverSpec, OpError> {
    let max_iterations = narrow_u32(
        "max_iterations",
        base.max_iterations,
        overrides.max_iterations,
    )?;
    let max_parallel_workers = narrow_u32(
        "max_parallel_workers",
        base.max_parallel_workers,
        overrides.max_parallel_workers,
    )?;
    let max_attempts_per_worker = narrow_u32(
        "max_attempts_per_worker",
        base.max_attempts_per_worker,
        overrides.max_attempts_per_worker,
    )?;
    let stall_iterations = match overrides.stall_iterations {
        None => base.stall_iterations.min(max_iterations),
        Some(requested) => {
            let stall = narrow_u32("stall_iterations", base.stall_iterations, Some(requested))?;
            if stall > max_iterations {
                return Err(OpError::InvalidArguments(format!(
                    "overrides.stall_iterations = {stall} exceeds the effective \
                     max_iterations = {max_iterations}"
                )));
            }
            stall
        }
    };
    let (tokens, seconds) = effective_run_budgets(base);
    check_budget("token_budget", tokens, overrides.token_budget)?;
    check_budget("wall_budget_secs", seconds, overrides.wall_budget_secs)?;
    Ok(WorkDriverSpec {
        max_iterations,
        max_parallel_workers,
        max_attempts_per_worker,
        stall_iterations,
        worker_role: base.worker_role.clone(),
        judge_role: base.judge_role.clone(),
        verify: base.verify.clone(),
        token_budget: overrides.token_budget.or(base.token_budget),
        wall_budget_secs: overrides.wall_budget_secs.or(base.wall_budget_secs),
    })
}

fn narrow_u32(field: &str, base: u32, requested: Option<u32>) -> Result<u32, OpError> {
    match requested {
        None => Ok(base),
        Some(0) => Err(OpError::InvalidArguments(format!(
            "overrides.{field} must be at least 1"
        ))),
        Some(value) if value > base => Err(widening(field, value, base)),
        Some(value) => Ok(value),
    }
}

// Use the worker's defaults for validation and display. Keep omitted budgets unset on disk.
fn effective_run_budgets(spec: &WorkDriverSpec) -> (u64, u64) {
    let defaults = WorkDriveLimits::default();
    let seconds = u64::try_from(defaults.wall_budget.whole_seconds()).unwrap_or(0);
    (
        spec.token_budget.unwrap_or(defaults.token_budget),
        spec.wall_budget_secs.unwrap_or(seconds),
    )
}

fn check_budget(field: &str, limit: u64, requested: Option<u64>) -> Result<(), OpError> {
    match requested {
        Some(0) => Err(OpError::InvalidArguments(format!(
            "overrides.{field} must be at least 1"
        ))),
        Some(value) if value > limit => Err(widening(field, value, limit)),
        _ => Ok(()),
    }
}

fn widening(field: &str, value: impl std::fmt::Display, limit: impl std::fmt::Display) -> OpError {
    OpError::InvalidArguments(format!(
        "overrides.{field} = {value} would widen the caller's limit {limit}; \
         overrides may only lower limits"
    ))
}

// ── Operations ───────────────────────────────────────────────────────────────

/// Starts a durable WorkDriver run on the current, active goal.
///
/// # Order (fail closed)
/// 1. [`WorkDriverCaller`] in the context — else `NotAvailable`, before any
///    store access.
/// 2. Arguments: `goal_id` present, `plan_id` well-formed, overrides narrow.
/// 3. Job store, `[tools.plan]` enabled, goal store, principal.
/// 4. The goal is the current goal and `Active`; a bound plan must match.
/// 5. No other non-terminal WorkDriver job on the same goal.
/// 6. Admit a `Ready` job of kind [`WORK_DRIVER_JOB_KIND`].
///
/// # Returns
/// The job id (text and `data.job_id`).
///
/// # Errors
/// - [`OpError::NotAvailable`]: no caller spec, no job/goal store, tool
///   disabled, no principal.
/// - [`OpError::InvalidArguments`]: missing/unknown goal, inactive goal,
///   plan mismatch, widening override.
/// - [`OpError::Execution`]: store failures, an already active run.
#[operation(
    name = "work_driver.enqueue",
    summary = "Startet einen dauerhaften WorkDriver-Lauf für das aktive Ziel oder einen eigenständigen Plan.",
    domain = "execution",
    permission = "operator",
    model_tool(approval = "always"),
    // Startet dauerhafte Arbeit (Worker, Verifikation, Budget): immer
    // bestätigungspflichtig, identisch zur ModelTool-Fläche.
    web(path = "/api/work-driver/enqueue", method = "post", approval = "always")
)]
async fn work_driver_enqueue(
    ctx: &OpContext,
    args: WorkDriverEnqueueArgs,
) -> Result<OpOutput, OpError> {
    // ── Gate: only orchestrators whose IR has [work_driver] ─────────────────
    let caller = ctx.service::<Arc<WorkDriverCaller>>().ok_or_else(|| {
        OpError::NotAvailable(
            "work_driver.enqueue is only available to agents whose definition has a \
             [work_driver] section"
                .to_owned(),
        )
    })?;

    let spec = narrow_spec(&caller.spec, &args.overrides.clone().unwrap_or_default())?;

    let ordinary = ctx.service::<Arc<JobStore>>();
    let hosted = ctx.service::<Arc<HostedWorkEnqueueStore>>();
    let unavailable = || OpError::NotAvailable("hosted WorkDriver admission is unavailable".into());
    match (ordinary, hosted) {
        (Some(jobs), None) => enqueue_with_store(ctx,args,caller,jobs,spec,None),
        (None, Some(hosted)) => {
            let principal = crate::plan::require_principal(ctx)?;
            if !hosted.matches(ctx, principal) || args.hosted_review.is_none()
                || args.plan_target.is_some() || args.reviewed_plan_digest.is_some()
                || args.goal_id.is_none() || args.expected_goal_revision.is_none()
                || args.plan_id.is_none() || args.frozen_scope.as_ref()
                    .is_none_or(|scope| scope.scope_summary.trim().is_empty())
            { return Err(unavailable()); }
            // Compare the entire typed request as decoded from the original
            // approved ToolCall, including all optional narrowing overrides.
            let expected = args.clone();
            harw_core::turn_loop::work_turn::with_hosted_enqueue_review(
                ctx.session_id(),ctx.turn_id(),ctx.sandbox(),principal,
                |original| serde_json::from_value::<WorkDriverEnqueueArgs>(original.clone())
                    .is_ok_and(|decoded| decoded == expected),
                |gate| enqueue_with_store(ctx,args,caller,&hosted.jobs,spec,Some(gate)),
            ).ok_or_else(unavailable)?
        }
        (Some(_), Some(_)) => Err(unavailable()), // no fallback on ambiguous mount
        (None,None) => Err(OpError::NotAvailable("durable job store is not configured".to_owned())),
    }
}

fn enqueue_with_store(ctx:&OpContext, args:WorkDriverEnqueueArgs, caller:&WorkDriverCaller,
    jobs:&Arc<JobStore>, spec:WorkDriverSpec,
    hosted:Option<&harw_core::turn_loop::work_turn::HostedEnqueueReview<'_>>)
    -> Result<OpOutput,OpError> {
    let config = harw_operations::require_service!(ctx.plan_config(), "Goal-Store");
    config.require_enabled().map_err(|error| {
        OpError::NotAvailable(format!(
            "goal tooling is not usable ({error}); enable it with `[tools.plan] enabled = true`"
        ))
    })?;
    let principal = crate::plan::require_principal(ctx)?;
    if args.hosted_review.is_some()
        && (args.plan_target.is_some() || args.reviewed_plan_digest.is_some()
            || args.goal_id.is_none() || args.expected_goal_revision.is_none()
            || args.plan_id.is_none() || args.frozen_scope.is_none() || ctx.tenant().is_none())
    {
        return Err(OpError::InvalidArguments("hosted review needs a scoped, exact Goal and frozen Plan".into()));
    }
    if let Some(target) = args.plan_target.clone() {
        if args.goal_id.is_some() || args.expected_goal_revision.is_some() || args.plan_id.is_some()
        {
            return Err(OpError::InvalidArguments(
                "plan_target cannot be combined with goal_id, expected_goal_revision or plan_id"
                    .to_owned(),
            ));
        }
        return admit_plan_only(ctx, jobs, caller, principal, spec, target, &args);
    }
    if args.reviewed_plan_digest.is_some() {
        return Err(OpError::InvalidArguments(
            "reviewed_plan_digest requires plan_target".to_owned(),
        ));
    }
    let goal_id = args
        .goal_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| OpError::InvalidArguments("goal_id or plan_target is required".to_owned()))?
        .to_owned();
    // An explicitly supplied but invalid plan cannot select a planless run.
    let requested_plan = args.plan_id.as_deref().map(crate::plan::parse_plan_id).transpose()?;
    let goals_handle = harw_operations::require_service!(ctx.goal_store(), "Goal-Store");
    // H12: a scoped caller only sees goals of its own tenant; a foreign
    // goal behaves like "no goal" (same error as an unknown goal id), same
    // scope rule as `goal.rs`. An unscoped (single-user) caller keeps
    // seeing untenanted goals unchanged.
    let scoped = ScopedGoalStore::new(goals_handle.as_ref(), ctx.tenant().cloned());
    let goals: &dyn GoalStore = &scoped;

    // ── Goal: current, matching, Active ──────────────────────────────────────
    let goal = match goals.current() {
        Ok(goal) => goal,
        Err(PlanError::GoalNotFound) => {
            return Err(OpError::InvalidArguments(format!(
                "unknown goal `{goal_id}`: no goal is set"
            )));
        }
        Err(error) => return Err(OpError::Execution(format!("goal store: {error}"))),
    };
    if goal.id.as_str() != goal_id {
        return Err(OpError::InvalidArguments(format!(
            "unknown goal `{goal_id}`: the current goal is `{}`",
            goal.id
        )));
    }
    if goal.status != GoalStatus::Active {
        return Err(OpError::InvalidArguments(format!(
            "goal `{goal_id}` is {:?}; only an Active goal can be driven",
            goal.status
        )));
    }
    if let Some(expected) = args.expected_goal_revision {
        if goal.revision != expected
            || goal
                .tenant
                .as_ref()
                .is_some_and(|tenant| tenant != ctx.sandbox().workspace().tenant())
        {
            return Err(OpError::InvalidArguments(
                "goal revision changed after approval; review the current goal".to_owned(),
            ));
        }
        if requested_plan.as_ref() != goal.plan_id.as_ref()
            || requested_plan.is_some() != args.frozen_scope.is_some()
        {
            return Err(OpError::InvalidArguments(
                "goal's approved plan binding changed; review its current binding".to_owned(),
            ));
        }
    }
    let plan_id = match (requested_plan, goal.plan_id.as_ref()) {
        (Some(requested), Some(bound)) if requested.as_str() != bound.as_str() => {
            return Err(OpError::InvalidArguments(format!(
                "goal `{goal_id}` is bound to plan `{}`, not `{}`",
                bound.as_str(),
                requested.as_str()
            )));
        }
        (Some(requested), _) => Some(requested.as_str().to_owned()),
        (None, bound) => bound.map(|plan| plan.as_str().to_owned()),
    };
    if plan_id.is_none() && goal.acceptance_criteria.is_empty() {
        return Err(OpError::InvalidArguments(
            "No admitted plan or Goal criteria. Request an explicit planning decision and bind the confirmed revision before starting.".into(),
        ));
    }
    if goal.plan_id.is_some() != goal.plan_revision.is_some() {
        return Err(OpError::InvalidArguments(
            "incomplete goal binding; bind the confirmed plan at its current revision and review the start again".into(),
        ));
    }
    if requires_collection_plan(&goal) {
        return Err(OpError::InvalidArguments(
            "CollectSources requires a read-only Research or Explore plan node and cannot verify a Goal criterion or invariant. Review the Goal, create or revise the plan through planning, confirm it and bind both revisions before starting.".into(),
        ));
    }

    if let Some(existing) = active_run_for_goal(ctx, jobs, &goal_id)? {
        // An invisible run still excludes a second driver. Only an authorized
        // reader may receive its ID and a suggestion to stop it.
        if load_driver_job(ctx, jobs, Some(existing.as_str())).is_err() {
            return Err(OpError::Execution(format!(
                "goal `{goal_id}` already has an active WorkDriver run"
            )));
        }
        return Err(OpError::Execution(format!(
            "goal `{goal_id}` is already driven by job `{existing}`; stop it first \
             (work_driver.stop)"
        )));
    }

    // ── Frozen scope validation (h23 gap 1) ──────────────────────────────────
    // A caller-supplied frozen scope proves which revision the human approved.
    // If the plan has moved on since the approval, the enqueue fails closed;
    // the caller must re-approve against the current sealed revision.
    let frozen_scope = args.frozen_scope.clone();
    // Fallible current() refreshes FilePlanStore's WAL. revision() alone is
    // advisory and cannot identify the snapshot that was actually admitted.
    let mut prerequisites = None;
    let admitted_plan = if let Some(selected) = plan_id.as_deref() {
        if active_run_for_plan(ctx, jobs, selected, true)?.is_some() {
            return Err(OpError::Execution(
                "selected plan already has an active independent WorkDriver run".to_owned(),
            ));
        }
        let handle = ctx
            .plan_store()
            .ok_or_else(|| OpError::NotAvailable("plan store is not configured".to_owned()))?;
        let plans = ScopedPlanStore::new(handle.as_ref(), ctx.tenant().cloned());
        let plan = plans
            .current()
            .map_err(|error| OpError::Execution(format!("plan store: {error}")))?;
        if plan.id.as_str() != selected
            || plan.tenant != goal.tenant
            || (goal.plan_id.is_none() && plan.goal_id.is_none())
            || plan.goal_id.as_deref().is_some_and(|id| id != goal_id)
            || goal
                .plan_revision
                .is_some_and(|revision| revision != plan.revision)
        {
            return Err(OpError::InvalidArguments(
                "selected plan or goal binding changed; review and re-bind before enqueue"
                    .to_owned(),
            ));
        }
        let baseline = AdmittedPlanBaseline::capture(&plan)
            .map_err(|error| OpError::Execution(format!("plan baseline: {error}")))?;
        let captured = harw_plan_bridge::source_collection::SourceCollectionContract::capture_all(
            &plan,
            baseline.snapshot_digest,
        )
        .map_err(|error| OpError::InvalidArguments(format!("source collection: {error}")))?;
        if !captured.is_empty() {
            if goal.plan_id.as_ref() != Some(&plan.id)
                || goal.plan_revision != Some(plan.revision)
                || plan.goal_id.as_deref() != Some(goal.id.as_str())
                || plan.tenant != goal.tenant
            {
                return Err(OpError::InvalidArguments(
                    "source collection requires an exact reciprocal goal/plan binding; bind the selected revision before enqueue".to_owned(),
                ));
            }
            prerequisites = Some(captured);
        }
        Some(baseline)
    } else {
        None
    };
    let plan_revision = admitted_plan.as_ref().map(|plan| plan.plan_revision);
    if let Some(scope) = &frozen_scope {
        let current_revision = plan_revision.ok_or_else(|| {
            OpError::NotAvailable("frozen scope requires a bound plan".to_owned())
        })?;
        if scope.plan_revision != current_revision {
            return Err(OpError::InvalidArguments(format!(
                "plan revision changed after approval: frozen scope is revision {}, but the \
                 current sealed revision is {current_revision}; re-approve the scope",
                scope.plan_revision
            )));
        }
    }

    // ── Admission ────────────────────────────────────────────────────────────
    let input = WorkDriverJobInput {
        schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
        goal_id: goal_id.clone(),
        plan_id,
        plan_revision,
        admitted_plan,
        prerequisites,
        orchestrator_role: caller.role.clone(),
        requested_by: principal.id().to_owned(),
        spec,
        frozen_scope,
        tenant: ctx.tenant().cloned(),
    };
    input
        .validate_prerequisites_binding()
        .map_err(OpError::InvalidArguments)?;
    let mut record = admission_record(ctx, principal, &input.spec, &input)?;
    {
        let current = goals
            .current()
            .map_err(|error| OpError::Execution(error.to_string()))?;
        if current.id != goal.id
            || current.revision != goal.revision
            || current.tenant != goal.tenant
            || current.plan_id != goal.plan_id
            || current.plan_revision != goal.plan_revision
            || current.status != GoalStatus::Active
        {
            return Err(OpError::InvalidArguments(
                "goal changed before admission; review the current goal".to_owned(),
            ));
        }
    }
    if let Some(revision) = args.expected_goal_revision {
        let plan = input.plan_id.as_deref().zip(input.plan_revision);
        record.job.id = proposal_id(ctx.sandbox().workspace(), &goal_id, revision, plan)?;
    }
    if input.frozen_scope.is_some() || input.admitted_plan.is_some() {
        let baseline = input.admitted_plan.as_ref().ok_or_else(unavailable_graph)?;
        let handle = ctx.plan_store().ok_or_else(unavailable_graph)?;
        let plans = ScopedPlanStore::new(handle.as_ref(), ctx.tenant().cloned());
        if input.frozen_scope.is_some() {
            pinned_graph(&plans, &record.job.id, baseline).ok_or_else(unavailable_graph)?;
        }
        let live = plans.current().map_err(|_| unavailable_graph())?;
        if AdmittedPlanBaseline::capture(&live).ok().as_ref() != Some(baseline)
            || !confirmed_work_plan(&plans, &live)
            || live
                .tenant
                .as_ref()
                .is_some_and(|tenant| tenant != record.scope.tenant())
        {
            return Err(unavailable_graph());
        }
    }
    let work_id = record.job.id.clone();
    let admitted = if let Some(gate) = hosted {
        // The small hosted lane is direct Goal work only. Do not silently
        // strip a launch, personal execution, collection or Memory release.
        let unavailable = || OpError::NotAvailable("hosted WorkDriver admission is unavailable".into());
        if input.prerequisites.is_some() || REQUIRED_LAUNCH.try_with(|_| true).unwrap_or(false)
            || ctx.service::<Arc<WorkDriverLaunchScope>>().is_some()
        { return Err(unavailable()); }
        if let Some(home) = ctx.service::<Arc<harw_home::ResolvedHomeContext>>()
            && released_sources_of(home, ctx.session_id().as_str()).map_err(|_| unavailable())?.is_some()
        { return Err(unavailable()); }
        if !gate.still_current() { return Err(unavailable()); }
        // The earlier exact Goal/Plan readbacks remain separate source
        // contracts; do not claim a cross-store atomic transaction here.
        jobs.admit_direct_work_driver_checked_report(&record, || gate.take_publication())
            .map_err(|failure| hosted_enqueue_failure(jobs, &record, failure.stage))?;
        record
    } else { admit_driver_job(ctx, jobs, record, Some(&goal))? };
    harw_core::turn_loop::work_turn::observe_enqueue(
        ctx.session_id(),
        ctx.turn_id(),
        ctx.sandbox(),
        principal,
        |arguments| ApprovedWork::capture(ctx, arguments, admitted, &input, goal.revision, Arc::clone(jobs)),
    );

    Ok(OpOutput {
        text: format!(
            "WorkDriver job {work_id} admitted for goal `{goal_id}` (max {} rounds, {} parallel \
             workers). {}",
            input.spec.max_iterations, input.spec.max_parallel_workers,
            if hosted.is_some() { "The host owns lifecycle observation." }
            else { "Observe it with work_driver.status." }
        ),
        data: Some(serde_json::json!({
            "job_id": work_id.as_str(),
            "kind": WORK_DRIVER_JOB_KIND,
            "input": &input,
        })),
    })
}

// Only the original checked admission attempt can ask about its own request.
// Never disclose a colliding row's scope/input/state or recreate ApprovedWork.
// The local readback is a visibility observation, not a crash-durability proof.
fn hosted_enqueue_failure(
    jobs: &JobStore, expected: &StoredJob, stage: CheckedCreateStage,
) -> OpError {
    let boundary = match stage {
        CheckedCreateStage::BeforeLink => "no link attempted by this invocation",
        CheckedCreateStage::PredicateRefused => "final check refused; no link attempted",
        CheckedCreateStage::LinkOutcomeUnknown => "link outcome unknown",
        CheckedCreateStage::LinkedNotSynced => "final name linked; directory sync unconfirmed",
        CheckedCreateStage::Synced => "directory sync succeeded; unlock unconfirmed",
    };
    let visible = matches!(stage, CheckedCreateStage::LinkOutcomeUnknown |
        CheckedCreateStage::LinkedNotSynced | CheckedCreateStage::Synced)
        && jobs.get(&expected.job.id).is_ok_and(|row| {
            row.job.id == expected.job.id
                && row.scope == expected.scope
                && row.input == expected.input
                && row.job.kind == expected.job.kind
                && row.job.budget == expected.job.budget
                && row.job.retry == expected.job.retry
                && row.job.created_at == expected.job.created_at
                && row.submitted_at == expected.submitted_at
        });
    let observation = if visible { "; exact request visible (not an additional durability receipt)" }
        else { "" };
    OpError::NotAvailable(format!(
        "Hosted WorkDriver admission for {}: {boundary}{observation}; no successful tool result. Do not resubmit automatically.",
        expected.job.id,
    ))
}

fn admit_plan_only(
    ctx: &OpContext,
    jobs: &JobStore,
    caller: &WorkDriverCaller,
    principal: &Principal,
    spec: WorkDriverSpec,
    mut target: WorkDriverPlanTarget,
    args: &WorkDriverEnqueueArgs,
) -> Result<OpOutput, OpError> {
    target.plan_id = crate::plan::parse_plan_id(target.plan_id.trim())?
        .as_str()
        .to_owned();
    let frozen_scope = args.frozen_scope.clone().ok_or_else(|| {
        OpError::InvalidArguments(
            "plan_target requires frozen_scope for the approved plan revision".to_owned(),
        )
    })?;
    if frozen_scope.plan_revision != target.plan_revision {
        return Err(OpError::InvalidArguments(
            "plan_target and frozen_scope revisions differ".to_owned(),
        ));
    }
    let plans = harw_operations::require_service!(ctx.plan_store(), "Plan-Store");
    let plans = ScopedPlanStore::new(plans.as_ref(), ctx.tenant().cloned());
    let plan = plans
        .current()
        .map_err(|error| OpError::Execution(format!("plan store: {error}")))?;
    if plan.id.as_str() != target.plan_id
        || plan.revision.value() != target.plan_revision
        || !plan_is_unbound(ctx, &plan)?
    {
        return Err(OpError::InvalidArguments(
            "selected plan changed after approval or is bound to an active goal".to_owned(),
        ));
    }
    if !plan_has_authorized_work(ctx, &plan) {
        return Err(OpError::InvalidArguments(
            "selected plan has no eligible Ready work inside the inherited write scope".to_owned(),
        ));
    }
    if active_run_for_plan(ctx, jobs, &target.plan_id, false)?.is_some() {
        return Err(OpError::Execution(
            "selected plan already has an active WorkDriver run".to_owned(),
        ));
    }
    let admitted_plan = AdmittedPlanBaseline::capture(&plan)
        .map_err(|error| OpError::Execution(format!("plan baseline: {error}")))?;
    if args
        .reviewed_plan_digest
        .as_ref()
        .is_some_and(|digest| digest != &admitted_plan.snapshot_digest)
    {
        return Err(OpError::InvalidArguments(
            "selected plan snapshot changed after review".to_owned(),
        ));
    }
    let input = WorkDriverPlanJobInput {
        schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
        admitted_plan,
        target,
        frozen_scope,
        orchestrator_role: caller.role.clone(),
        requested_by: principal.id().to_owned(),
        spec,
        tenant: plan.tenant.clone(),
    };
    let mut record = admission_record(ctx, principal, &input.spec, &input)?;
    let id = plan_proposal_id(ctx.sandbox().workspace(), &input.target)?;
    record.job.id = id.clone();
    pinned_graph(&plans, &id, &input.admitted_plan).ok_or_else(unavailable_graph)?;
    let current = plans
        .current()
        .map_err(|error| OpError::Execution(format!("plan store: {error}")))?;
    input
        .validate_snapshot(&current)
        .map_err(OpError::InvalidArguments)?;
    if !plan_is_unbound(ctx, &current)? || !confirmed_work_plan(&plans, &current) {
        return Err(OpError::InvalidArguments(
            "plan is no longer confirmed, current and independent".to_owned(),
        ));
    }
    admit_driver_job(ctx, jobs, record, None)?;
    Ok(OpOutput {
        text: format!(
            "WorkDriver job {id} admitted for plan `{}` revision {}. Observe it with work_driver.status.",
            input.target.plan_id, input.target.plan_revision,
        ),
        data: Some(serde_json::json!({
            "job_id": id.as_str(),
            "kind": WORK_DRIVER_JOB_KIND,
            "input": &input,
        })),
    })
}

fn plan_is_unbound(ctx: &OpContext, plan: &Plan) -> Result<bool, OpError> {
    if plan.goal_id.is_some()
        || plan
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != ctx.sandbox().workspace().tenant())
    {
        return Ok(false);
    }
    let goals = harw_operations::require_service!(ctx.goal_store(), "Goal-Store");
    let goals = ScopedGoalStore::new(goals.as_ref(), ctx.tenant().cloned());
    match goals.current() {
        Ok(goal) => {
            Ok(goal.status != GoalStatus::Active || goal.plan_id.as_ref() != Some(&plan.id))
        }
        Err(PlanError::GoalNotFound) => Ok(true),
        Err(error) => Err(OpError::Execution(format!("goal store: {error}"))),
    }
}

/// Selects eligible plan-only starting nodes whose dependencies are satisfied
/// in the original snapshot. Draft nodes still need the normal transition to Ready.
#[must_use]
pub fn work_driver_plan_only_ready_nodes(plan: &Plan) -> Vec<&PlanNode> {
    harw_plan::graph::ready_nodes(plan)
        .into_iter()
        .filter(|node| work_driver_plan_only_node_supported(node))
        .collect()
}

/// Checks whether a node can be handled without a goal or workspace-wide writes.
/// The caller checks dependencies and its inherited authority independently.
#[must_use]
pub fn work_driver_plan_only_node_supported(node: &PlanNode) -> bool {
    node.status == PlanNodeStatus::Ready
        && node.assignment.is_none()
        && matches!(
            node.kind,
            PlanNodeKind::Coding | PlanNodeKind::Integration | PlanNodeKind::Docs
        )
        && !node.write_scope.is_empty()
        && node
            .write_scope
            .iter()
            .all(|scope| matches!(scope, PathOrSymbol::Path(_)))
        && node_write_scope(node).is_some()
}

/// Selects the steps that a member of a team can work on without tools. Unlike
/// [`work_driver_plan_only_ready_nodes`] it admits no step that writes, and it
/// starts nothing.
#[must_use]
pub fn work_driver_team_ready_nodes(plan: &Plan) -> Vec<&PlanNode> {
    harw_plan::graph::ready_nodes(plan)
        .into_iter()
        .filter(|node| work_driver_team_node_supported(node))
        .collect()
}

/// Checks whether a node is a free, read-only step for a team member. The
/// caller checks dependencies and every grant independently.
#[must_use]
pub fn work_driver_team_node_supported(node: &PlanNode) -> bool {
    node.status == PlanNodeStatus::Ready
        && node.assignment.is_none()
        && matches!(
            node.kind,
            PlanNodeKind::Analysis | PlanNodeKind::Verification
        )
        && node.write_scope.is_empty()
}

fn node_write_scope(node: &PlanNode) -> Option<FileWriteScope> {
    FileWriteScope::exact_files(node.write_scope.iter().map(PathOrSymbol::as_str)).ok()
}

fn plan_has_authorized_work(ctx: &OpContext, plan: &Plan) -> bool {
    let sandbox = ctx.sandbox();
    sandbox.permissions().contains(Permission::WriteWorkspace)
        && work_driver_plan_only_ready_nodes(plan)
            .into_iter()
            .any(|node| {
                node_write_scope(node)
                    .is_some_and(|scope| scope.is_subset_of(sandbox.write_scope()))
            })
}

fn plan_proposal_id(
    workspace: &WorkspaceBinding,
    target: &WorkDriverPlanTarget,
) -> Result<WorkId, OpError> {
    let mut bytes = b"harw/work-driver/approved-plan-proposal/v1\0".to_vec();
    serde_json::to_writer(
        &mut bytes,
        &(workspace.tenant(), workspace.workspace(), target),
    )
    .map_err(|error| OpError::Execution(error.to_string()))?;
    Ok(WorkId::from_str(format!(
        "work-driver-{}",
        harw_types::ContentDigest::of(&bytes)
    )))
}

/// Read-only snapshot for an operator approval request. The executor checks
/// the same goal and plan revisions again after the operator's response.
#[derive(Debug)]
pub struct WorkDriverProposal {
    pub id: WorkId,
    pub arguments: serde_json::Value,
}

/// Looks for startable goal and independent plan targets in the trusted root's
/// planning stores. Blocking store reads must run off the UI thread.
///
/// # Errors
/// Returns storage failures and invalid context errors.
pub fn proposed_starts(ctx: &OpContext) -> Result<Vec<WorkDriverProposal>, OpError> {
    if !ctx
        .plan_config()
        .is_some_and(|config| config.require_enabled().is_ok())
        || ctx.service::<Arc<WorkDriverCaller>>().is_none()
    {
        return Ok(Vec::new());
    }
    let principal = crate::plan::require_principal(ctx)?;
    if principal.kind() != PrincipalKind::Human
        || principal.tier() < harw_types::PermissionTier::Operator
    {
        return Ok(Vec::new());
    }
    let Some(jobs) = ctx.service::<Arc<JobStore>>() else {
        return Ok(Vec::new());
    };
    Ok([
        proposed_goal_start(ctx, jobs)?,
        proposed_plan_start(ctx, jobs)?,
    ]
    .into_iter()
    .flatten()
    .collect())
}

// A source-collection effect can only be witnessed by the plan's parent
// progress owner. A workspace worker cannot produce that proof from a Goal.
fn requires_collection_plan(goal: &harw_plan::Goal) -> bool {
    goal.acceptance_criteria.iter().flat_map(|item| &item.verification)
        .chain(goal.invariants.iter().flat_map(|item| &item.verification))
        .any(|step| matches!(step, VerificationStep::CollectSources { .. }))
}

fn proposed_goal_start(
    ctx: &OpContext,
    jobs: &JobStore,
) -> Result<Option<WorkDriverProposal>, OpError> {
    let Some(goals) = ctx.goal_store() else {
        return Ok(None);
    };
    let goals = ScopedGoalStore::new(goals.as_ref(), ctx.tenant().cloned());
    let goal = match goals.current() {
        Ok(goal) if goal.status == GoalStatus::Active => goal,
        Ok(_) | Err(PlanError::GoalNotFound) => return Ok(None),
        Err(error) => return Err(OpError::Execution(error.to_string())),
    };
    let workspace = ctx.sandbox().workspace();
    if goal
        .tenant
        .as_ref()
        .is_some_and(|tenant| tenant != workspace.tenant())
    {
        return Ok(None);
    }
    if requires_collection_plan(&goal) {
        return Ok(None);
    }
    let selected = match &goal.plan_id {
        None if goal.acceptance_criteria.is_empty() || goal.plan_revision.is_some() => return Ok(None),
        None => None,
        Some(id) => {
            let Some(plans) = ctx.plan_store() else {
                return Ok(None);
            };
            let plans = ScopedPlanStore::new(plans.as_ref(), ctx.tenant().cloned());
            let plan = match plans.current() {
                Ok(plan) => plan,
                Err(PlanError::PlanNotFound) => return Ok(None),
                Err(error) => return Err(OpError::Execution(error.to_string())),
            };
            if plan.id != *id
                || plan.tenant != goal.tenant
                || plan
                    .tenant
                    .as_ref()
                    .is_some_and(|tenant| tenant != workspace.tenant())
                || goal.plan_revision != Some(plan.revision)
                || plan
                    .goal_id
                    .as_deref()
                    .is_some_and(|id| id != goal.id.as_str())
                || harw_plan::graph::ready_nodes(&plan).is_empty()
                || active_run_for_plan(ctx, jobs, id.as_str(), true)?.is_some()
            {
                return Ok(None);
            }
            Some(plan)
        }
    };
    let plan = selected
        .as_ref()
        .map(|plan| (plan.id.as_str(), plan.revision.value()));
    let id = proposal_id(workspace, goal.id.as_str(), goal.revision, plan)?;
    match jobs.get(&id) {
        Ok(_) => return Ok(None),
        Err(SessionStoreError::JobNotFound { .. }) => {}
        Err(error) => return Err(OpError::Execution(error.to_string())),
    }
    if active_run_for_goal(ctx, jobs, goal.id.as_str())?.is_some()
        || completed_goal_evidence(ctx, jobs, &goals, &goal, plan)?
        || selected
            .as_ref()
            .is_some_and(|plan| !can_pin_graph(ctx, &id, plan))
    {
        return Ok(None);
    }
    let frozen_scope = plan.map(|(plan_id, plan_revision)| FrozenPlanScope {
        plan_revision,
        scope_summary: format!("Ready work in plan {plan_id} at revision {plan_revision}"),
    });
    Ok(Some(WorkDriverProposal {
        id,
        arguments: serde_json::json!({
            "goal_id": goal.id.as_str(),
            "expected_goal_revision": goal.revision,
            "plan_id": plan.map(|(id, _)| id),
            "frozen_scope": frozen_scope,
        }),
    }))
}

// Yield preceding revisions only as long as every history entry agrees
// with its corresponding piece of evidence in the sealed snapshot.
fn prior_driver_revisions<'a>(
    goal: &'a harw_plan::Goal,
    history: &'a [harw_plan::goal::GoalEvent],
) -> impl Iterator<Item = u64> + 'a {
    const DRIVER: &str = "runtime:work-driver";
    let mut revision = goal.revision;
    history
        .iter()
        .rev()
        .zip(goal.evidence.iter().rev())
        .map_while(move |(event, item)| {
            let harw_plan::goal::GoalAction::AttachEvidence { evidence } = &event.action else {
                return None;
            };
            if event.revision != revision
                || revision <= 1
                || event.actor != DRIVER
                || evidence.actor != DRIVER
                || item.kind != evidence.kind
                || item.locator != evidence.locator
                || item.actor != evidence.actor
                || item.digest != evidence.digest
                || item.attached_at != evidence.attached_at
            {
                return None;
            }
            revision -= 1;
            Some(revision)
        })
}

/// Recheck the approved TUI Goal against the worker's pinned store before
/// the first effect. The deterministic job ID includes the scope, Goal
/// revision and Plan binding. Only a resumed claim can already have
/// attached evidence. The host still checks launch ownership separately.
#[must_use]
pub fn prepared_goal_is_current(record: &StoredJob, store: &dyn GoalStore) -> bool {
    if !has_admitted_launch(record) {
        return false;
    }
    let Ok(input) = WorkDriverJobInput::from_job(record) else {
        return false;
    };
    let goals = ScopedGoalStore::new(store, input.tenant.clone());
    let Ok(goal) = goals.current() else {
        return false;
    };
    if goal.status != GoalStatus::Active
        || goal.id.as_str() != input.goal_id
        || goal.plan_id.is_some() != goal.plan_revision.is_some()
        || requires_collection_plan(&goal)
        || goal
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != record.scope.tenant())
        || goal.plan_id.as_ref().map(|plan| plan.as_str()) != input.plan_id.as_deref()
        || goal.plan_revision.map(|revision| revision.value()) != input.plan_revision
    {
        return false;
    }
    let matches = |revision| {
        scoped_proposal_id(
            record.scope.tenant(),
            record.scope.workspace(),
            &input.goal_id,
            revision,
            input.plan_id.as_deref().zip(input.plan_revision),
        )
        .is_ok_and(|id| id == record.job.id)
    };
    matches(goal.revision)
        || (record.lease_epoch > 1
            && goals
                .history(None)
                .is_ok_and(|history| prior_driver_revisions(&goal, &history).any(matches)))
}

// Verification can advance an active Goal by several revisions. Only an
// exact, successful proposal for that evidence suffix suppresses discovery.
// The user still decides achievement. Explicit enqueue is unchanged.
fn completed_goal_evidence(
    ctx: &OpContext,
    jobs: &JobStore,
    goals: &dyn GoalStore,
    goal: &harw_plan::goal::Goal,
    plan: Option<(&str, u64)>,
) -> Result<bool, OpError> {
    const DRIVER: &str = "runtime:work-driver";
    if !goal
        .evidence
        .last()
        .is_some_and(|item| item.actor == DRIVER)
    {
        return Ok(false);
    }
    let history = goals
        .history(None)
        .map_err(|error| OpError::Execution(error.to_string()))?;
    let mut revisions = prior_driver_revisions(goal, &history);
    let id = loop {
        let Some(revision) = revisions.next() else {
            return Ok(false);
        };
        let id = proposal_id(ctx.sandbox().workspace(), goal.id.as_str(), revision, plan)?;
        // Stop at the nearest admission, even if a different attempt before
        // it also wrote evidence. Never skip past a failure or a foreign job.
        match jobs.get(&id) {
            Ok(_) => break id,
            Err(SessionStoreError::JobNotFound { .. }) => {}
            Err(error) => return Err(OpError::Execution(error.to_string())),
        }
    };
    let Ok(record) = load_driver_job(ctx, jobs, Some(id.as_str())) else {
        return Ok(false);
    };
    let Some(JobOutcome::Succeeded { result }) = record
        .completion
        .as_ref()
        .map(|completion| &completion.outcome)
    else {
        return Ok(false);
    };
    let Ok(input) = WorkDriverJobInput::from_job(&record) else {
        return Ok(false);
    };
    let principal = crate::plan::require_principal(ctx)?;
    Ok(record.job.state == JobState::Completed
        && matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
        && input.requested_by == principal.id()
        && input.tenant.as_ref() == ctx.tenant()
        && input.goal_id == goal.id.as_str()
        && input.plan_id.as_deref() == plan.map(|(id, _)| id)
        && input.plan_revision == plan.map(|(_, revision)| revision)
        && result["source"] == "work-driver"
        && result["job_id"] == id.as_str()
        && result["goal_id"] == goal.id.as_str()
        && result["goal_revision"] == goal.revision
        && result
            .pointer("/proposal/status")
            .and_then(serde_json::Value::as_str)
            == Some("achieved"))
}

fn proposed_plan_start(
    ctx: &OpContext,
    jobs: &JobStore,
) -> Result<Option<WorkDriverProposal>, OpError> {
    Ok(current_plan_for_start(ctx)?
        .map(|plan| plan_start_for_snapshot(ctx, jobs, &plan))
        .transpose()?
        .flatten())
}

fn current_plan_for_start(ctx: &OpContext) -> Result<Option<Plan>, OpError> {
    let Some(plans) = ctx.plan_store() else {
        return Ok(None);
    };
    let plans = ScopedPlanStore::new(plans.as_ref(), ctx.tenant().cloned());
    match plans.current() {
        Ok(plan) => Ok(Some(plan)),
        Err(PlanError::PlanNotFound) => Ok(None),
        Err(error) => Err(OpError::Execution(format!("plan store: {error}"))),
    }
}

fn plan_start_for_snapshot(
    ctx: &OpContext,
    jobs: &JobStore,
    plan: &Plan,
) -> Result<Option<WorkDriverProposal>, OpError> {
    if !plan_is_unbound(ctx, plan)?
        || !plan_has_authorized_work(ctx, plan)
        || active_run_for_plan(ctx, jobs, plan.id.as_str(), false)?.is_some()
    {
        return Ok(None);
    }
    let target = WorkDriverPlanTarget {
        plan_id: plan.id.as_str().to_owned(),
        plan_revision: plan.revision.value(),
    };
    let id = plan_proposal_id(ctx.sandbox().workspace(), &target)?;
    match jobs.get(&id) {
        Ok(_) => return Ok(None),
        Err(SessionStoreError::JobNotFound { .. }) => {}
        Err(error) => return Err(OpError::Execution(error.to_string())),
    }
    if !can_pin_graph(ctx, &id, plan) {
        return Ok(None);
    }
    let scope = FrozenPlanScope {
        plan_revision: target.plan_revision,
        scope_summary: format!(
            "Ready work in independent plan {} at revision {}",
            target.plan_id, target.plan_revision,
        ),
    };
    Ok(Some(WorkDriverProposal {
        id,
        arguments: serde_json::json!({ "plan_target": target, "frozen_scope": scope }),
    }))
}

/// Recheck the approved TUI proposal immediately before preparing a detached
/// launch. A stale selection must not reserve a workspace in the profile ledger.
/// This read does not grant authority to enqueue or launch a worker.
#[must_use]
pub fn frozen_start_is_current(
    ctx: &OpContext,
    work_id: &WorkId,
    arguments: &serde_json::Value,
) -> bool {
    let Ok(args) = serde_json::from_value::<WorkDriverEnqueueArgs>(arguments.clone()) else {
        return false;
    };
    if let Some(digest) = args.reviewed_plan_digest {
        let (Some(scope), Some(target)) = (args.frozen_scope, args.plan_target) else {
            return false;
        };
        return target.plan_revision == scope.plan_revision
            && review_plan_start(ctx, &target.plan_id, target.plan_revision)
                .ok()
                .flatten()
                .is_some_and(|review| &review.work_id == work_id && review.graph_digest == digest);
    }
    // An unbound Goal has no frozen graph. Its exact revision and arguments
    // must still match a proposal the operator can start right now.
    proposed_starts(ctx).is_ok_and(|starts| {
        starts
            .iter()
            .any(|start| &start.id == work_id && &start.arguments == arguments)
    })
}

/// Exact executable plan preview for a local operator reviewing `plan.exit`.
pub struct WorkDriverPlanReview {
    /// Deterministic job identity shared with automatic discovery.
    pub work_id: WorkId,
    /// Digest of the full typed snapshot.
    pub graph_digest: harw_types::ContentDigest,
    /// Execution scope shown in the operator dialog.
    pub graph_review: String,
}

/// Resolves only the requested current graph in the trusted root's Work scope.
///
/// # Errors
/// Returns plan or job storage errors and invalid operator context.
pub fn review_plan_start(
    ctx: &OpContext,
    plan_id: &str,
    plan_revision: u64,
) -> Result<Option<WorkDriverPlanReview>, OpError> {
    let Some(caller) = ctx.service::<Arc<WorkDriverCaller>>() else {
        return Ok(None);
    };
    if !ctx
        .plan_config()
        .is_some_and(|config| config.require_enabled().is_ok())
    {
        return Ok(None);
    }
    let principal = crate::plan::require_principal(ctx)?;
    if principal.kind() != PrincipalKind::Human
        || principal.tier() < harw_types::PermissionTier::Operator
    {
        return Ok(None);
    }
    let Some(jobs) = ctx.service::<Arc<JobStore>>() else {
        return Ok(None);
    };
    let Some(plan) = current_plan_for_start(ctx)? else {
        return Ok(None);
    };
    if plan.id.as_str() != plan_id || plan.revision.value() != plan_revision {
        return Ok(None);
    }
    let Some(proposal) = plan_start_for_snapshot(ctx, jobs, &plan)? else {
        return Ok(None);
    };
    let baseline = AdmittedPlanBaseline::capture(&plan)
        .map_err(|error| OpError::Execution(format!("plan baseline: {error}")))?;
    let mut graph_review = crate::plan_catalog::render_confirm_markdown(&plan, None);
    if !caller.spec.verify.is_empty() {
        graph_review.push_str("\n## WorkDriver verification commands\n\n");
        for command in &caller.spec.verify {
            graph_review.push_str(&format!("- {command}\n"));
        }
    }
    for node in &plan.nodes {
        if !node.forbidden_scope.is_empty() {
            let paths = node
                .forbidden_scope
                .iter()
                .map(PathOrSymbol::as_str)
                .collect::<Vec<_>>();
            graph_review.push_str(&format!(
                "\n- {} · Forbidden: {}\n",
                node.id,
                paths.join(", ")
            ));
        }
        for criterion in &node.acceptance_criteria {
            for step in &criterion.verification {
                match step {
                    VerificationStep::Command { cmd, expect_exit } => {
                        graph_review.push_str(&format!(
                            "\n- {} · Run {cmd} (exit {expect_exit})\n",
                            node.id
                        ));
                    }
                    VerificationStep::Artifact { path } => {
                        graph_review
                            .push_str(&format!("\n- {} · Verify artifact {path}\n", node.id));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(Some(WorkDriverPlanReview {
        work_id: proposal.id,
        graph_digest: baseline.snapshot_digest,
        graph_review,
    }))
}

fn proposal_id(
    workspace: &WorkspaceBinding,
    goal_id: &str,
    revision: u64,
    plan: Option<(&str, u64)>,
) -> Result<WorkId, OpError> {
    scoped_proposal_id(
        workspace.tenant(),
        workspace.workspace(),
        goal_id,
        revision,
        plan,
    )
}

fn scoped_proposal_id(
    tenant: &TenantId,
    workspace: &harw_types::WorkspaceId,
    goal_id: &str,
    revision: u64,
    plan: Option<(&str, u64)>,
) -> Result<WorkId, OpError> {
    let mut bytes = b"harw/work-driver/approved-proposal/v1\0".to_vec();
    serde_json::to_writer(&mut bytes, &(tenant, workspace, goal_id, revision, plan))
        .map_err(|error| OpError::Execution(error.to_string()))?;
    Ok(WorkId::from_str(format!(
        "work-driver-{}",
        harw_types::ContentDigest::of(&bytes),
    )))
}

/// Builds the `Ready` job record for `input`.
fn admission_record(
    ctx: &OpContext,
    principal: &Principal,
    spec: &WorkDriverSpec,
    input: &impl Serialize,
) -> Result<StoredJob, OpError> {
    let now = Timestamp::now();
    let budget = Budget {
        max_tokens: spec.token_budget,
        max_wall: spec
            .wall_budget_secs
            .map(|secs| SignedDuration::from_secs(i64::try_from(secs).unwrap_or(i64::MAX))),
        max_tool_calls: None,
    };
    let mut job = Job::new(
        WorkId::new(),
        JobKind::Custom(WORK_DRIVER_JOB_KIND.to_owned()),
        budget,
        RetryPolicy {
            max_attempts: WORK_DRIVER_MAX_ATTEMPTS,
            base_delay: SignedDuration::from_secs(30),
            factor: 2.0,
            max_delay: SignedDuration::from_secs(300),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now)
        .map_err(|error| OpError::Execution(format!("work_driver job: {error}")))?;
    let binding = ctx.sandbox().workspace();
    let payload = serde_json::to_value(input)
        .map_err(|error| OpError::Execution(format!("work_driver payload: {error}")))?;
    Ok(StoredJob {
        job,
        scope: JobScope::new(
            binding.tenant().clone(),
            binding.workspace().clone(),
            ApprovalActor::Operator {
                id: principal.id().to_owned(),
            },
        ),
        input: payload,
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

/// The id of a non-terminal WorkDriver job on `goal_id`, if any.
///
/// `goal_id` alone carries no tenant qualification (H12): without a tenant
/// check a scoped caller could be blocked by a same-named foreign goal.
/// An unscoped caller still checks all tenants. This is a duplicate check.
/// The caller must pass the ID through `load_driver_job` before disclosure.
fn active_run_for_goal(
    ctx: &OpContext,
    jobs: &JobStore,
    goal_id: &str,
) -> Result<Option<WorkId>, OpError> {
    active_work_driver(ctx, jobs, |record| {
        record
            .input
            .get("goal_id")
            .and_then(serde_json::Value::as_str)
            == Some(goal_id)
    })
}

fn active_run_for_plan(
    ctx: &OpContext,
    jobs: &JobStore,
    plan_id: &str,
    independent_only: bool,
) -> Result<Option<WorkId>, OpError> {
    let workspace = ctx.sandbox().workspace();
    active_work_driver(ctx, jobs, |record| {
        record.scope.tenant() == workspace.tenant()
            && record.scope.workspace() == workspace.workspace()
            && (record
                .input
                .pointer("/target/plan_id")
                .and_then(serde_json::Value::as_str)
                == Some(plan_id)
                || (!independent_only
                    && record
                        .input
                        .get("plan_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(plan_id)))
    })
}

fn active_work_driver(
    ctx: &OpContext,
    jobs: &JobStore,
    matches: impl Fn(&StoredJob) -> bool,
) -> Result<Option<WorkId>, OpError> {
    let mut query = JobListQuery {
        states: Some(vec![
            JobState::Pending,
            JobState::Ready,
            JobState::Running,
            JobState::Blocked,
        ]),
        holder: None,
        limit: ACTIVE_SCAN_PAGE,
        cursor: None,
    };
    loop {
        let page = jobs
            .list(&query)
            .map_err(|error| OpError::Execution(format!("could not list jobs: {error}")))?;
        for record in &page.jobs {
            let visible = crate::job_tenant::admits_job(ctx, record);
            // A malformed envelope runs nothing and blocks nothing.
            let Ok((run, _)) = effective_job(record) else {
                continue;
            };
            if is_work_driver_job(&run) && visible && matches(&run) {
                return Ok(Some(record.job.id.clone()));
            }
        }
        match page.next_cursor {
            Some(cursor) => query.cursor = Some(cursor),
            None => return Ok(None),
        }
    }
}

/// Loads a WorkDriver job in the caller's bound tenant and workspace for status or stop.
///
/// # Errors
/// `InvalidArguments` for a missing/malformed id, an unknown (or foreign
/// tenant's) job and a job of another kind; `Execution` for store failures.
fn load_driver_job(
    ctx: &OpContext,
    jobs: &JobStore,
    raw: Option<&str>,
) -> Result<StoredJob, OpError> {
    let raw = raw
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| OpError::InvalidArguments("job_id is required".to_owned()))?;
    let work_id = WorkId::try_from_str(raw)
        .map_err(|_| OpError::InvalidArguments(format!("malformed job id `{raw}`")))?;
    let record = match crate::job_tenant::get_bound_workspace_job(ctx, jobs, &work_id) {
        Ok(record) => record,
        Err(SessionStoreError::JobNotFound { .. }) => {
            return Err(OpError::InvalidArguments(format!(
                "unknown work_driver job `{raw}`"
            )));
        }
        Err(error) => {
            return Err(OpError::Execution(format!(
                "could not read job `{raw}`: {error}"
            )));
        }
    };
    if !is_work_driver_job(&record) {
        return Err(OpError::InvalidArguments(format!(
            "job `{raw}` is not a work_driver job"
        )));
    }
    if record.job.id != work_id || !launch_visible(ctx, jobs, &record) {
        return Err(OpError::InvalidArguments(format!(
            "unknown work_driver job `{raw}`"
        )));
    }
    Ok(record)
}

/// Compact host-side activity for an already admitted WorkDriver job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkDriverActivity {
    pub work_id: WorkId,
    pub state: JobState,
    pub round: Option<u32>,
    /// Observed wave limit when the worker narrowed its configured maximum.
    pub effective_parallel: Option<NonZeroU32>,
    pub verification: Option<&'static str>,
    pub work_scope: Option<String>,
    pub reason: Option<String>,
}

/// Loads activity for the human's own WorkDriver jobs in the bound workspace.
/// The trusted local host supplies the same principal and workspace it used
/// for the session. This is a blocking store read, with no operation surface.
/// Active jobs take precedence over the most recent terminal job.
///
/// # Errors
/// Returns a store error when the job list could not be read. An unreadable or
/// stale checkpoint leaves the admitted job state visible on its own.
pub fn latest_owned_activity(
    jobs: &JobStore,
    principal: &Principal,
    workspace: &WorkspaceBinding,
) -> Result<Option<WorkDriverActivity>, SessionStoreError> {
    latest_owned_activity_matching(jobs, principal, workspace, |_| true)
}

/// Loads the same scoped activity, further restricted by the trusted local
/// host's durable launch authority for each job.
///
/// # Errors
/// Returns a store error when the job list could not be read.
pub fn latest_owned_activity_matching(
    jobs: &JobStore,
    principal: &Principal,
    workspace: &WorkspaceBinding,
    matches_launch: impl Fn(&WorkId) -> bool,
) -> Result<Option<WorkDriverActivity>, SessionStoreError> {
    if principal.kind() != PrincipalKind::Human {
        return Ok(None);
    }
    let mut query = JobListQuery {
        states: None,
        holder: None,
        limit: ACTIVE_SCAN_PAGE,
        cursor: None,
    };
    let mut selected: Option<StoredJob> = None;
    loop {
        let page = jobs.list(&query)?;
        for record in page.jobs {
            if !is_work_driver_job(&record)
                || record.scope.tenant() != workspace.tenant()
                || record.scope.workspace() != workspace.workspace()
                || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
            {
                continue;
            }
            if selected
                .as_ref()
                .is_none_or(|current| activity_sort_key(&record) > activity_sort_key(current))
                && matches_launch(&record.job.id)
                && launch_pin_current(jobs, &record)
            {
                selected = Some(record);
            }
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        query.cursor = Some(cursor);
    }
    Ok(selected
        .as_ref()
        .map(|record| project_activity(jobs, record)))
}

fn activity_sort_key(record: &StoredJob) -> (bool, Timestamp) {
    (activity_is_active(record.job.state), record.job.updated_at)
}

fn activity_is_active(state: JobState) -> bool {
    matches!(
        state,
        JobState::Pending | JobState::Ready | JobState::Running | JobState::Blocked
    )
}

/// Remaining original wall allowance, including elapsed queue time.
#[must_use]
pub fn remaining_wall_at(record: &StoredJob, now: Timestamp) -> std::time::Duration {
    let wall = record
        .job
        .budget
        .max_wall
        .unwrap_or(DEFAULT_WORK_DRIVER_WALL);
    let elapsed = now.duration_since(record.submitted_at);
    std::time::Duration::try_from(wall.saturating_sub(elapsed.max(record.job.usage.wall))).unwrap_or_default()
}

/// Check the same budget at launch, after settling usage and in the status view.
/// A positive result grants no model route, worker authority or resume decision.
///
/// # Errors
/// Returns a static, displayable reason if starting cannot fit the admission.
pub fn start_budget_at(record: &StoredJob, now: Timestamp) -> Result<(), &'static str> {
    let left = remaining_wall_at(record, now);
    let budget = &record.job.budget;
    let usage = &record.job.usage;
    if now < record.submitted_at || usage.wall.is_negative() || left.is_zero() {
        return Err("WorkDriver cannot start within the approved wall budget.");
    }
    if budget.max_tokens.is_some_and(|max| usage.tokens >= max) {
        return Err("WorkDriver token budget exhausted.");
    }
    if budget.max_tool_calls.is_some_and(|max| usage.tool_calls >= max) {
        return Err("WorkDriver tool-call budget exhausted.");
    }
    if record.not_before > now
        && std::time::Duration::try_from(record.not_before.duration_since(now))
            .map_or(true, |delay| delay >= left)
    {
        return Err("WorkDriver backoff leaves no time for an approved claim.");
    }
    Ok(())
}

fn project_activity(jobs: &JobStore, record: &StoredJob) -> WorkDriverActivity {
    let state = record.job.state;
    let checkpoint = if matches!(state, JobState::Pending | JobState::Ready) {
        None
    } else {
        read_state_sidecar(jobs, &record.job.id).ok().flatten()
    };
    let checkpoint = checkpoint.filter(|checkpoint| {
        checkpoint.work_id == record.job.id
            && checkpoint.schema_version == WORK_DRIVER_STATE_SCHEMA_VERSION
            && (state != JobState::Running || checkpoint.updated_at >= record.job.updated_at)
    });
    let reason = record
        .completion
        .as_ref()
        .and_then(|completion| match &completion.outcome {
            JobOutcome::Blocked { reason }
            | JobOutcome::Failed { reason }
            | JobOutcome::Cancelled { reason } => Some(reason.chars().take(240).collect()),
            JobOutcome::Succeeded { .. } => None,
        }).or_else(|| {
            if state != JobState::Ready { return None; }
            start_budget_at(record, Timestamp::now()).err().map(str::to_owned)
        });
    WorkDriverActivity {
        work_id: record.job.id.clone(),
        state,
        round: checkpoint.as_ref().map(|checkpoint| checkpoint.iteration),
        effective_parallel: checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.effective_parallel)
            .and_then(NonZeroU32::new),
        verification: checkpoint
            .as_ref()
            .map(|checkpoint| match &checkpoint.verification {
                VerificationState::NotRun => "verification pending",
                VerificationState::Passed => "verification passed",
                VerificationState::Failed { .. } => "verification failed",
            }),
        work_scope: checkpoint.as_ref().and_then(|checkpoint| {
            checkpoint
                .workers
                .iter()
                .find(|worker| {
                    worker.last_result.as_ref().is_none_or(|result| {
                        !matches!(&result.outcome, harw_plan_bridge::WorkerOutcome::Done)
                    })
                })
                .map(|worker| worker.scope.id.chars().take(80).collect())
        }),
        reason,
    }
}

impl WorkDriverActivity {
    /// A fast refresh cadence is only needed while a job is still active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        activity_is_active(self.state)
    }

    #[must_use]
    pub fn is_blocked(&self) -> bool {
        self.state == JobState::Blocked
    }

    #[must_use]
    pub fn state_label(&self) -> &'static str {
        match self.state {
            JobState::Pending => "pending",
            JobState::Ready if self.reason.is_some() => "start blocked",
            JobState::Ready => "waiting for worker",
            JobState::Running => "running",
            JobState::Completed => "job completed, check goal separately",
            JobState::Blocked => "blocked",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

/// Reports a WorkDriver job: job state, round, workers, verification, usage
/// and the judge's latest verdict.
///
/// # Errors
/// - [`OpError::NotAvailable`]: no job store.
/// - [`OpError::InvalidArguments`]: missing, unknown or foreign job id.
/// - [`OpError::Execution`]: store or sidecar read failure.
#[operation(
    name = "work_driver.status",
    summary = "Zeigt Runde, Worker, Verifikation, Verbrauch und letztes Bewerter-Urteil eines WorkDriver-Laufs.",
    domain = "execution",
    permission = "observer",
    model_tool(readonly, approval = "none"),
    // Reines Lesen von Job-Datensatz und Zustands-Sidecar, keine Mutation.
    web(path = "/api/work-driver/status", method = "get", approval = "none")
)]
async fn work_driver_status(
    ctx: &OpContext,
    args: WorkDriverStatusArgs,
) -> Result<OpOutput, OpError> {
    let jobs = ctx
        .service::<Arc<JobStore>>()
        .ok_or_else(|| OpError::NotAvailable("durable job store is not configured".to_owned()))?;
    let record = load_driver_job(ctx, jobs, args.job_id.as_deref())?;
    let hidden = || OpError::NotAvailable("WorkDriver status unavailable".into());
    observations::reader_current(ctx, jobs, &record).ok_or_else(hidden)?;
    let input = WorkDriverRunInput::from_job(&record).ok();
    let state = read_state_sidecar(jobs, &record.job.id)
        .map_err(|_| OpError::Execution("could not read the work_driver state".to_owned()))?;
    if state.as_ref().is_some_and(|state| {
        state.work_id != record.job.id || state.schema_version != WORK_DRIVER_STATE_SCHEMA_VERSION
    }) {
        return Err(OpError::Execution(
            "incompatible work_driver state".to_owned(),
        ));
    }
    let mut output = render_status(&record, input.as_ref(), state.as_ref());
    // This historical view never promotes a checkpoint or terminal state.
    if let Some(report) = observations::review(ctx, &record.job.id)
        && jobs.get(&record.job.id).is_ok_and(|fresh| fresh == record)
    {
        output.text.push_str(&format!(
            "\nHistorical command expectations: {} met, {} violated, {} conflicting, {} unknown. Current effect unconfirmed.",
            report.met, report.violated, report.conflicting, report.unknown));
        if let Some(data) = &mut output.data {
            data["historical_command_expectations"] = serde_json::json!(report);
        }
    } else if let Some(data) = &mut output.data {
        data["historical_command_expectations"] = serde_json::json!({"state":"unknown"});
    }
    observations::reader_current(ctx, jobs, &record).ok_or_else(hidden)?;
    Ok(output)
}

/// Allow-list only. A raw lease contains a nonce and outcome details may
/// contain untrusted worker output or the operator's cancellation reason.
#[derive(Serialize)]
struct DriverLifecycle {
    lease_state: &'static str,
    lease_expires_at: Option<Timestamp>,
    attempts: u32,
    max_attempts: u32,
    current_attempt: Option<u32>,
    terminal_reason: Option<&'static str>,
    startup_recovery: &'static str,
    start_blocked: Option<&'static str>,
    waiting_until: Option<Timestamp>,
}

fn driver_lifecycle(record: &StoredJob, now: Timestamp) -> DriverLifecycle {
    let job = &record.job;
    let lease = record.lease.as_ref().filter(|lease| {
        job.state == JobState::Running
            && record.completion.is_none()
            && record.cancellation.is_none()
            && lease.work_id == job.id
            && lease.epoch != 0
            && lease.epoch == record.lease_epoch
    });
    let lease_state = match lease {
        Some(lease) if lease.is_expired(now) => "expired",
        Some(_) => "unexpired",
        None if job.state == JobState::Running || record.lease.is_some() => "unknown",
        None => "none",
    };
    // Only the local launcher can check the original operator, prepared
    // workspace, profile and routing. A proposal id alone grants no rights.
    let proposal = job
        .id
        .as_str()
        .strip_prefix("work-driver-")
        .is_some_and(|raw| {
            raw.parse::<harw_types::ContentDigest>()
                .is_ok_and(|digest| digest.to_string() == raw)
        });
    let ready = job.state == JobState::Ready;
    let start_blocked = ready.then(|| start_budget_at(record, now).err()).flatten();
    let waiting_until = (ready && start_blocked.is_none() && record.not_before > now)
        .then_some(record.not_before);
    let startup_recovery = if !ready || !proposal || start_blocked.is_some() {
        "ineligible"
    } else if record.lease.is_some()
        || record.lease_epoch != 0
        || job.attempts != 0
        || record.completion.is_some()
        || record.cancellation.is_some()
    {
        "unknown"
    } else {
        "requires_launcher_check"
    };
    DriverLifecycle {
        lease_state,
        lease_expires_at: lease.map(|lease| lease.expires_at),
        attempts: job.attempts,
        max_attempts: job.retry.max_attempts,
        // Claiming a job leaves its recorded failure count unchanged.
        current_attempt: lease.and_then(|_| job.attempts.checked_add(1)),
        terminal_reason: terminal_reason(record),
        startup_recovery,
        start_blocked,
        waiting_until,
    }
}

fn terminal_reason(record: &StoredJob) -> Option<&'static str> {
    let disposition = record.disposition();
    if !disposition.is_final() {
        return None;
    }
    let outcome = record.completion.as_ref().map(|done| &done.outcome);
    let actor = record
        .cancellation
        .as_ref()
        .map(|cancel| &cancel.cancelled_by);
    match (outcome, actor) {
        (Some(JobOutcome::Cancelled { .. }), Some(ApprovalActor::Operator { id }))
            if id == "work_driver.stop" =>
        {
            Some("stopped")
        }
        // Keep this exact store marker pinned by the reconciliation test.
        (Some(JobOutcome::Failed { reason }), None)
            if record.job.attempts >= record.job.retry.max_attempts
                && reason == "worker lease expired and retry budget is exhausted" =>
        {
            Some("lease_expired_exhausted")
        }
        _ => Some(disposition.as_str()),
    }
}

/// The limits a run actually works under, with the budget defaults applied.
/// One value feeds the status text and `data`, so the two cannot differ.
#[derive(Serialize)]
struct EffectiveLimits {
    max_iterations: u32,
    max_parallel_workers: u32,
    max_attempts_per_worker: u32,
    stall_iterations: u32,
    token_budget: u64,
    wall_budget_secs: u64,
}

fn effective_limits(spec: &WorkDriverSpec) -> EffectiveLimits {
    let (token_budget, wall_budget_secs) = effective_run_budgets(spec);
    EffectiveLimits {
        max_iterations: spec.max_iterations,
        max_parallel_workers: spec.max_parallel_workers,
        max_attempts_per_worker: spec.max_attempts_per_worker,
        stall_iterations: spec.stall_iterations,
        token_budget,
        wall_budget_secs,
    }
}

/// Label of a worker without a result. The checkpoint alone does not show that
/// it still runs: only a job with a live lease can have a running worker.
fn unreported_worker_label(job_state: JobState, lease_state: &str) -> String {
    match (job_state, lease_state) {
        (JobState::Running, "unexpired") => "running".to_owned(),
        (JobState::Running, "expired") => "state unknown (lease expired)".to_owned(),
        (JobState::Running, _) => "state unknown (lease unknown)".to_owned(),
        _ => format!("no result recorded (job {job_state:?})"),
    }
}

fn render_status(
    record: &StoredJob,
    input: Option<&WorkDriverRunInput>,
    state: Option<&WorkDriverState>,
) -> OpOutput {
    let lifecycle = driver_lifecycle(record, Timestamp::now());
    let mut lines = vec![
        format!("WorkDriver job {} — {:?}", record.job.id, record.job.state),
        format!(
            "lease {}, recorded failed attempts {}/{}, startup recovery: {}",
            lifecycle.lease_state,
            lifecycle.attempts,
            lifecycle.max_attempts,
            lifecycle.startup_recovery
        ),
    ];
    if let (Some(attempt), Some(expiry)) = (lifecycle.current_attempt, lifecycle.lease_expires_at) {
        lines.push(format!(
            "claimed attempt {attempt}, lease deadline {expiry}"
        ));
    }
    if let Some(reason) = lifecycle.start_blocked {
        lines.push(format!("Start blocked. {reason} Review the admission before restarting."));
    } else if let Some(until) = lifecycle.waiting_until {
        lines.push(format!("Waiting for the earliest admitted start at {until}."));
    }
    if record.job.state == JobState::Completed {
        lines.push("Only the job ended. Check the Goal and its evidence separately.".into());
    }
    if let Some(reason) = lifecycle.terminal_reason {
        lines.push(format!("terminal reason: {reason}"));
    }
    // Undecodable input means unknown limits, never the defaults.
    let limits = input
        .map(|input| match input {
            WorkDriverRunInput::Goal(input) => &input.spec,
            WorkDriverRunInput::Plan(input) => &input.spec,
        })
        .map(effective_limits);
    if let (Some(input), Some(limits)) = (input, &limits) {
        let (target, role) = match input {
            WorkDriverRunInput::Goal(input) => (
                format!(
                    "goal `{}`{}",
                    input.goal_id,
                    input
                        .plan_id
                        .as_deref()
                        .map(|plan| format!(" (plan `{plan}`)"))
                        .unwrap_or_default()
                ),
                &input.orchestrator_role,
            ),
            WorkDriverRunInput::Plan(input) => (
                format!(
                    "plan `{}` revision {}",
                    input.target.plan_id, input.target.plan_revision
                ),
                &input.orchestrator_role,
            ),
        };
        lines.push(format!(
            "{target}, orchestrator `{role}`, limits: {} rounds, {} parallel, {} attempts/worker, stall after {} rounds",
            limits.max_iterations,
            limits.max_parallel_workers,
            limits.max_attempts_per_worker,
            limits.stall_iterations,
        ));
        lines.push(format!(
            "run budgets: {} tokens, {} seconds",
            limits.token_budget, limits.wall_budget_secs
        ));
    }
    let cache_hit_ratio = state.and_then(|state| {
        state
            .usage
            .cache_hit_ratio
            .or_else(|| mean_cache_hit_ratio(&state.workers))
    });
    match state {
        None => lines.push("no driver round recorded yet".to_owned()),
        Some(state) => {
            lines.push(format!("iteration {}", state.iteration));
            if let Some(progress) = &state.plan_progress {
                lines.push(format!(
                    "verified plan nodes: {}",
                    progress.verified_nodes.len()
                ));
            }
            lines.push(format!("workers ({}):", state.workers.len()));
            for worker in &state.workers {
                let outcome = worker.last_result.as_ref().map_or_else(
                    || unreported_worker_label(record.job.state, lifecycle.lease_state),
                    |result| outcome_label(&result.outcome),
                );
                // Continuation chain of this worker inside the run, not the
                // failed claims of the durable job reported above.
                let attempts = limits.as_ref().map_or_else(
                    || worker.attempts.to_string(),
                    |limits| format!("{}/{}", worker.attempts, limits.max_attempts_per_worker),
                );
                lines.push(format!(
                    "  {} scope `{}` [{}] worker attempts {attempts} — {outcome}",
                    worker.worker_id,
                    worker.scope.id,
                    worker.scope.owned_paths.join(", "),
                ));
            }
            lines.push(format!(
                "verification: {}",
                verification_label(&state.verification)
            ));
            lines.push(format!(
                "usage: {} tokens, cache hit ratio {}",
                state.usage.tokens_used,
                cache_hit_ratio.map_or_else(|| "unknown".to_owned(), |ratio| format!("{ratio:.2}"))
            ));
            if let Some(parallel) = state.effective_parallel {
                lines.push(format!("parallel: {parallel} (provider-capped)"));
            }
            if state.rate_limited > 0 {
                lines.push(format!("rate limited: {}×", state.rate_limited));
            }
            match &state.last_judge {
                None => lines.push("judge: no verdict".to_owned()),
                Some(verdict) => lines.push(format!(
                    "judge: {} — {}",
                    if verdict.passed {
                        "passed"
                    } else {
                        "not passed"
                    },
                    verdict.comment
                )),
            }
        }
    }
    let mut data = serde_json::json!({
        "job_id": record.job.id.as_str(),
        "job_state": record.job.state,
        "lifecycle": lifecycle,
        "input": input,
        "effective_limits": limits,
        "iteration": state.map(|state| state.iteration),
        "workers": state.map(|state| &state.workers),
        "verification": state.map(|state| &state.verification),
        "usage": state.map(|state| serde_json::json!({
            "tokens_used": state.usage.tokens_used,
            "cache_hit_ratio": cache_hit_ratio,
            "iterations_without_progress": state.usage.iterations_without_progress,
        })),
        "effective_parallel": state.and_then(|state| state.effective_parallel),
        "rate_limited": state.map(|state| state.rate_limited),
        "last_judge": state.and_then(|state| state.last_judge.as_ref()),
        "updated_at": state.map(|state| state.updated_at),
    });
    if let Some(progress) = state.and_then(|state| state.plan_progress.as_ref()) {
        data["plan_progress"] = serde_json::json!(progress);
    }
    OpOutput {
        text: lines.join("\n"),
        data: Some(data),
    }
}

fn mean_cache_hit_ratio(workers: &[WorkerState]) -> Option<f32> {
    let known: Vec<f32> = workers
        .iter()
        .filter_map(|worker| worker.cache_hit_ratio)
        .collect();
    if known.is_empty() {
        return None;
    }
    let count = u16::try_from(known.len()).map_or(f32::from(u16::MAX), f32::from);
    Some(known.iter().sum::<f32>() / count)
}

fn outcome_label(outcome: &harw_plan_bridge::WorkerOutcome) -> String {
    use harw_plan_bridge::WorkerOutcome;
    match outcome {
        WorkerOutcome::Done => "done".to_owned(),
        WorkerOutcome::Partial => "partial".to_owned(),
        WorkerOutcome::Blocked { reason } => format!("blocked: {reason}"),
        WorkerOutcome::Failed { reason } => format!("failed: {reason}"),
    }
}

fn verification_label(state: &VerificationState) -> String {
    match state {
        VerificationState::NotRun => "not run".to_owned(),
        VerificationState::Passed => "passed".to_owned(),
        VerificationState::Failed { failing } => {
            format!("failed ({} failing: {})", failing.len(), failing.join("; "))
        }
    }
}

/// Stops a WorkDriver job through [`JobStore::cancel_or_deny_blocked`].
/// A running driver loses its lease. A driver already waiting for input
/// cannot be resumed by a delayed approval.
///
/// # Errors
/// - [`OpError::NotAvailable`]: no job store.
/// - [`OpError::InvalidArguments`]: missing, unknown, foreign or non-driver
///   job id.
/// - [`OpError::Execution`]: the store refuses the cancellation (e.g. the job
///   is already terminal).
#[operation(
    name = "work_driver.stop",
    summary = "Bricht einen WorkDriver-Lauf über den dauerhaften Job-Abbruch ab.",
    domain = "execution",
    permission = "operator",
    model_tool(approval = "always"),
    // Irreversibel (Cancelled ist terminal): bestätigungspflichtig wie `stop`.
    web(path = "/api/work-driver/stop", method = "post", approval = "always")
)]
async fn work_driver_stop(ctx: &OpContext, args: WorkDriverStopArgs) -> Result<OpOutput, OpError> {
    let jobs = ctx
        .service::<Arc<JobStore>>()
        .ok_or_else(|| OpError::NotAvailable("durable job store is not configured".to_owned()))?;
    let record = load_driver_job(ctx, jobs, args.job_id.as_deref())?;
    let reason = args
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or(DEFAULT_STOP_REASON);
    let transition = jobs
        .cancel_or_deny_blocked(
            &record.job.id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                // Same authority source as `/cancel`: the approval gate of
                // this operation is the operator's decision.
                cancelled_by: ApprovalActor::Operator {
                    id: "work_driver.stop".to_owned(),
                },
                reason: reason.to_owned(),
            },
        )
        .map_err(|error| {
            OpError::Execution(format!(
                "could not stop work_driver job `{}`: {error}",
                record.job.id
            ))
        })?;
    Ok(OpOutput {
        text: format!(
            "Stopped WorkDriver job {} (was {:?}, revision {}).",
            transition.work_id, transition.previous_state, transition.revision
        ),
        data: Some(serde_json::json!({
            "job_id": transition.work_id.as_str(),
            "previous_state": transition.previous_state,
            "revision": transition.revision,
        })),
    })
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::context::ServiceMap;
    use harw_operations::{OpInput, Operation};
    use harw_plan::goal::{Goal, GoalAction, GoalId};
    use harw_plan::{InMemoryGoalStore, PlanToolConfig};
    use harw_plan_bridge::{WorkScope, WorkerOutcome, WorkerResultSummary};
    use harw_types::{
        IngressSurface, PermissionTier, PrincipalKind, SessionId, TenantId, TurnId, WorkspaceId,
    };
    use time::OffsetDateTime;

    #[tokio::test]
    async fn hosted_enqueue_failure_never_confuses_visible_row_with_durable_result() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let output = run_model(&WorkDriverEnqueueOperation, &fx.ctx,
            serde_json::json!({"goal_id": GOAL})).await.map_err(ctx("enqueue"))?;
        let row = fx.jobs.get(&job_id_of(&output)?).map_err(ctx("job"))?;
        let render = |stage, expected: &StoredJob| {
            match hosted_enqueue_failure(&fx.jobs, expected, stage) {
                OpError::NotAvailable(message) => message,
                _ => String::new(),
            }
        };
        let refused = render(CheckedCreateStage::PredicateRefused, &row);
        assert!(refused.contains("final check refused; no link attempted"));
        let uncertain = render(CheckedCreateStage::LinkedNotSynced, &row);
        assert!(uncertain.contains("directory sync unconfirmed"));
        assert!(uncertain.contains("exact request visible"));
        assert!(!uncertain.contains("durably published"));
        let mut wrong = row.clone();
        wrong.input["different_override"] = serde_json::json!(true);
        let different = render(CheckedCreateStage::LinkedNotSynced, &wrong);
        assert!(!different.contains("exact request visible"));
        wrong = row.clone();
        wrong.scope = JobScope::new(
            TenantId::from_str("another-tenant"),
            WorkspaceId::from_str("ws"),
            row.scope.submitter().clone(),
        );
        assert!(!render(CheckedCreateStage::LinkedNotSynced, &wrong).contains("exact request visible"));
        let link_unknown = render(CheckedCreateStage::LinkOutcomeUnknown, &row);
        assert!(link_unknown.contains("link outcome unknown"));
        let durable = render(CheckedCreateStage::Synced, &row);
        assert!(durable.contains("directory sync succeeded"));
        assert!(durable.contains("no successful tool result"));
        for message in [refused, uncertain, different, durable] {
            assert!(message.contains("Do not resubmit automatically"));
        }
        assert_eq!(fx.jobs.get(&row.job.id).map_err(ctx("unchanged"))?, row);
        Ok(())
    }

    #[test]
    fn hosted_history_is_opt_in_exact_and_bounded() -> TestResult {
        let asset = ContentDigest::of(b"agent");
        let release = ContentDigest::of(b"build");
        let parse = |v| serde_json::from_value::<WorkDriverEnqueueArgs>(v);
        let wire = serde_json::json!({"hosted_review":{
            "purpose":"review_command_history_v1","asset":asset,"release":release,"through_revision":3
        }});
        let grant = parse(wire.clone()).map_err(ctx("review"))?.hosted_review
            .ok_or(TestError::Missing("purpose"))?;
        assert!(grant.permits(asset.as_bytes(), release.as_bytes(), 3));
        assert!(!grant.permits(asset.as_bytes(), release.as_bytes(), 4));
        assert!(!grant.permits(release.as_bytes(), asset.as_bytes(), 2));
        assert!(parse(serde_json::json!({})).map_err(ctx("legacy"))?.hosted_review.is_none());
        assert!(parse(serde_json::json!({"hosted_review":null})).is_err());
        for v in [serde_json::json!(1), serde_json::json!(130), serde_json::json!("3")] {
            let mut other = wire.clone();
            other["hosted_review"]["through_revision"] = v;
            assert!(parse(other).is_err());
        }
        let mut encoder = wire.clone();
        encoder["hosted_review"]["purpose"] = serde_json::json!("encode_command_evidence_v1");
        assert!(parse(encoder.clone()).is_err());
        let partition=ContentDigest::of(b"partition");
        encoder["hosted_review"]["partition"]=serde_json::json!(partition);
        let encoded=parse(encoder.clone()).map_err(ctx("encoder"))?.hosted_review
            .ok_or(TestError::Missing("encoder purpose"))?;
        assert!(!encoded.permits(asset.as_bytes(),release.as_bytes(),3));
        assert!(encoded.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),3));
        assert!(!encoded.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),4));
        for (purpose,goal) in [("encode_goal_history_v1",true),("encode_plan_history_v1",false)] {
            let mut next=encoder.clone();
            next["hosted_review"]["purpose"]=serde_json::json!(purpose);
            let grant=parse(next.clone()).map_err(ctx("history encoder"))?.hosted_review
                .ok_or(TestError::Missing("history encoder purpose"))?;
            assert_eq!(grant.permits_goal_history(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),3),goal);
            assert_eq!(grant.permits_plan_history(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),3),!goal);
            assert!(!grant.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),3));
            next["hosted_review"].as_object_mut().unwrap().remove("partition");
            assert!(parse(next).is_err());
        }
        encoder["hosted_review"]["partition"]=serde_json::Value::Null;
        assert!(parse(encoder).is_err());
        let mut other = wire;
        other["hosted_review"]["purpose"] = serde_json::json!("learn");
        assert!(parse(other).is_err());
        Ok(())
    }

    const GOAL: &str = "g-1";

    fn spec() -> WorkDriverSpec {
        WorkDriverSpec {
            max_iterations: 8,
            max_parallel_workers: 4,
            max_attempts_per_worker: 4,
            stall_iterations: 2,
            worker_role: "executor".to_owned(),
            judge_role: Some("evaluator".to_owned()),
            verify: vec!["cargo test".to_owned()],
            token_budget: Some(1_000_000),
            wall_budget_secs: None,
        }
    }

    fn goal(status: GoalStatus) -> Goal {
        Goal {
            id: GoalId::new(GOAL),
            revision: 0,
            statement: "the driver works".to_owned(),
            non_goals: Vec::new(),
            invariants: Vec::new(),
            acceptance_criteria: Vec::new(),
            constraints: Vec::new(),
            open_questions: Vec::new(),
            status,
            plan_id: None,
            plan_revision: None,
            evidence: Vec::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            tenant: None,
        }
    }

    fn actionable_goal(status: GoalStatus) -> Goal {
        let mut target = goal(status);
        target.acceptance_criteria.push(harw_plan::Criterion {
            description: "Result file".into(),
            verification: vec![VerificationStep::Artifact { path: "result.txt".into() }],
        });
        target
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        ctx: OpContext,
        jobs: Arc<JobStore>,
    }

    /// Context with job store, goal store (goal in `status`), enabled plan
    /// tooling, a model principal and — if `caller` — the WorkDriver caller.
    fn fixture(caller: bool, status: GoalStatus) -> TestResult<Fixture> {
        fixture_with(
            caller.then(|| WorkDriverCaller {
                role: "work-orchestrator".to_owned(),
                spec: spec(),
            }),
            status,
        )
    }

    /// Like [`fixture`], with an explicit caller service (or none).
    fn fixture_with(caller: Option<WorkDriverCaller>, status: GoalStatus) -> TestResult<Fixture> {
        fixture_with_plan(caller, status, None)
    }

    fn fixture_with_plan(
        caller: Option<WorkDriverCaller>,
        status: GoalStatus,
        plans: Option<Arc<dyn PlanStore>>,
    ) -> TestResult<Fixture> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir_all(dir.path().join("ws")).map_err(ctx("workspace"))?;
        let registry = WorkspaceRegistry::build(
            dir.path(),
            [WorkspaceRegistration {
                tenant: TenantId::from_str("test-tenant"),
                workspace: WorkspaceId::from_str("ws"),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("workspace registry"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("test-tenant"),
                &WorkspaceId::from_str("ws"),
            )
            .map_err(ctx("resolve workspace"))?;
        let sandbox = SandboxSpec::from_resolved(binding, PermissionSet::empty());

        let goals: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        goals
            .apply(GoalAction::Set { goal: actionable_goal(status) }, "human:test")
            .map_err(ctx("set goal"))?;
        let jobs = Arc::new(JobStore::new(&dir.path().join("state")));

        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&jobs));
        services.insert(goals);
        if let Some(plans) = plans {
            services.insert(plans);
        }
        services.insert(PlanToolConfig::enabled_defaults());
        services.insert(Principal::trusted_ingress(
            PrincipalKind::Model,
            "model:orchestrator",
            IngressSurface::Cli,
            PermissionTier::Operator,
        ));
        if let Some(caller) = caller {
            services.insert(Arc::new(caller));
        }
        Ok(Fixture {
            _dir: dir,
            ctx: OpContext::new(SessionId::new(), TurnId::new(), sandbox, services),
            jobs,
        })
    }

    /// Like [`fixture`], but the goal belongs to `goal_tenant` (H12) and the
    /// returned context is itself scoped to `caller_tenant` — used to test
    /// tenant stamping and cross-tenant isolation of `work_driver.enqueue`.
    fn fixture_scoped(
        status: GoalStatus,
        goal_tenant: Option<&str>,
        caller_tenant: Option<&str>,
    ) -> TestResult<Fixture> {
        fixture_scoped_with_plan(status, goal_tenant, caller_tenant, None)
    }

    fn fixture_scoped_with_plan(
        status: GoalStatus,
        goal_tenant: Option<&str>,
        caller_tenant: Option<&str>,
        plans: Option<Arc<dyn PlanStore>>,
    ) -> TestResult<Fixture> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir_all(dir.path().join("ws")).map_err(ctx("workspace"))?;
        let registry = WorkspaceRegistry::build(
            dir.path(),
            [WorkspaceRegistration {
                tenant: TenantId::from_str("test-tenant"),
                workspace: WorkspaceId::from_str("ws"),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("workspace registry"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("test-tenant"),
                &WorkspaceId::from_str("ws"),
            )
            .map_err(ctx("resolve workspace"))?;
        let sandbox = SandboxSpec::from_resolved(binding, PermissionSet::empty());

        let goals: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        let mut owned_goal = actionable_goal(status);
        owned_goal.tenant = goal_tenant.map(TenantId::from_str);
        goals
            .apply(GoalAction::Set { goal: owned_goal }, "human:test")
            .map_err(ctx("set goal"))?;
        let jobs = Arc::new(JobStore::new(&dir.path().join("state")));

        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&jobs));
        services.insert(goals);
        if let Some(plans) = plans {
            services.insert(plans);
        }
        services.insert(PlanToolConfig::enabled_defaults());
        services.insert(Principal::trusted_ingress(
            PrincipalKind::Model,
            "model:orchestrator",
            IngressSurface::Cli,
            PermissionTier::Operator,
        ));
        services.insert(Arc::new(WorkDriverCaller {
            role: "work-orchestrator".to_owned(),
            spec: spec(),
        }));
        let op_ctx = OpContext::new(SessionId::new(), TurnId::new(), sandbox, services);
        let op_ctx = match caller_tenant {
            Some(tenant) => op_ctx.with_tenant(TenantId::from_str(tenant)),
            None => op_ctx,
        };
        Ok(Fixture {
            _dir: dir,
            ctx: op_ctx,
            jobs,
        })
    }

    async fn run_model(
        op: &dyn Operation,
        ctx: &OpContext,
        args: serde_json::Value,
    ) -> Result<OpOutput, OpError> {
        op.run(ctx, OpInput::model_tool(args)).await
    }

    fn job_id_of(output: &OpOutput) -> TestResult<WorkId> {
        output
            .data
            .as_ref()
            .and_then(|data| data.get("job_id"))
            .and_then(serde_json::Value::as_str)
            .map(WorkId::from_str)
            .ok_or(TestError::Missing("data.job_id"))
    }

    /// `[work_driver]` orchestrator definition text (DSL §8.3), compiled by
    /// [`compiled_executable_ir`] below.
    const DRIVER_DEFINITION: &str = r#"schema = "harwness.agent/v1"
id = "acme.agent.driver@1"
version = "1.0.0"
role = "child-orchestrator"
specialization = "driver"

[spawn]
max_depth = 2

[delegation]
targets = ["executor", "critic"]

[lifecycle]
max_attempts = 3

[verification]
commands = ["cargo test"]

[work_driver]
worker_role = "executor"
judge_role = "critic"
"#;

    /// Compiles [`DRIVER_DEFINITION`] into an [`AgentIr`], the same
    /// `compile_agent` path `harw-agent-dsl/tests/work_driver.rs` uses.
    fn compiled_ir() -> TestResult<AgentIr> {
        use harw_agent_dsl::diagnostics::SourceFile;
        use harw_agent_dsl::ids::DefinitionId;
        use harw_agent_dsl::layers::DefinitionLayer;
        use harw_agent_dsl::lower_v2::{LowerSources, compile_agent};

        let files = [SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/driver/definition.toml",
            DRIVER_DEFINITION,
        )];
        let target = DefinitionId::parse("acme.agent.driver@1").map_err(ctx("parse target id"))?;
        compile_agent(
            &target,
            &LowerSources::new(&files),
            OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| TestError::Unexpected(diagnostics.to_string()))
    }

    /// Same definition without the `[work_driver]` table.
    fn compiled_ir_without_work_driver() -> TestResult<AgentIr> {
        use harw_agent_dsl::diagnostics::SourceFile;
        use harw_agent_dsl::ids::DefinitionId;
        use harw_agent_dsl::layers::DefinitionLayer;
        use harw_agent_dsl::lower_v2::{LowerSources, compile_agent};

        let text = DRIVER_DEFINITION.replace(
            "[work_driver]\nworker_role = \"executor\"\njudge_role = \"critic\"\n",
            "",
        );
        let files = [SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/driver/definition.toml",
            &text,
        )];
        let target = DefinitionId::parse("acme.agent.driver@1").map_err(ctx("parse target id"))?;
        compile_agent(
            &target,
            &LowerSources::new(&files),
            OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| TestError::Unexpected(diagnostics.to_string()))
    }

    #[test]
    fn from_executable_mirrors_from_ir_with_a_work_driver_section() -> TestResult {
        use harw_agent_dsl::executable::ExecutableAgentIr;

        let agent_ir = compiled_ir()?;
        assert!(
            agent_ir.work_driver.is_some(),
            "fixture must have [work_driver]"
        );
        let executable_ir = ExecutableAgentIr::from(&agent_ir);

        let from_ir = WorkDriverCaller::from_ir("driver", &agent_ir)
            .ok_or(TestError::Missing("WorkDriverCaller::from_ir"))?;
        let from_executable = WorkDriverCaller::from_executable("driver", &executable_ir)
            .ok_or(TestError::Missing("WorkDriverCaller::from_executable"))?;
        assert_eq!(from_ir, from_executable);
        assert_eq!(from_executable.role, "driver");
        assert_eq!(from_executable.spec.worker_role, "executor");
        assert_eq!(from_executable.spec.judge_role, Some("critic".to_owned()));
        Ok(())
    }

    #[test]
    fn from_executable_is_none_without_a_work_driver_section() -> TestResult {
        use harw_agent_dsl::executable::ExecutableAgentIr;

        let agent_ir = compiled_ir_without_work_driver()?;
        assert!(
            agent_ir.work_driver.is_none(),
            "fixture must lack [work_driver]"
        );
        let executable_ir = ExecutableAgentIr::from(&agent_ir);

        assert!(WorkDriverCaller::from_ir("driver", &agent_ir).is_none());
        assert!(WorkDriverCaller::from_executable("driver", &executable_ir).is_none());
        Ok(())
    }

    #[test]
    fn from_spec_underlies_both_constructors() {
        assert_eq!(WorkDriverCaller::from_spec("r", None), None);
        let caller =
            WorkDriverCaller::from_spec("r", Some(&spec())).expect("Some spec must build a caller");
        assert_eq!(caller.role, "r");
        assert_eq!(caller.spec, spec());
    }

    #[test]
    fn job_kind_matches_the_runtime_literal() {
        // Mirror of `harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND`.
        assert_eq!(WORK_DRIVER_JOB_KIND, "work_driver");
    }

    #[test]
    fn operation_names_match_the_capability_catalog() {
        use harw_registry_defaults::capability_catalog::{
            WORK_DRIVER_ENQUEUE_TOOL, WORK_DRIVER_STATUS_TOOL, WORK_DRIVER_STOP_TOOL,
        };
        assert_eq!(
            WorkDriverEnqueueOperation.meta().name,
            WORK_DRIVER_ENQUEUE_TOOL
        );
        assert_eq!(
            WorkDriverStatusOperation.meta().name,
            WORK_DRIVER_STATUS_TOOL
        );
        assert_eq!(WorkDriverStopOperation.meta().name, WORK_DRIVER_STOP_TOOL);
    }

    #[test]
    fn no_operation_has_a_command_surface() {
        use harw_operations::Surface;
        for op in [
            &WorkDriverEnqueueOperation as &dyn Operation,
            &WorkDriverStatusOperation,
            &WorkDriverStopOperation,
        ] {
            assert!(
                !op.meta()
                    .surfaces
                    .iter()
                    .any(|surface| matches!(surface, Surface::Command { .. })),
                "{} must not have a command surface",
                op.meta().name
            );
        }
    }

    #[tokio::test]
    async fn enqueue_is_refused_on_the_model_surface_without_a_work_driver_caller() -> TestResult {
        let fx = fixture(false, GoalStatus::Active)?;
        let result = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await;
        match result {
            Err(OpError::NotAvailable(message)) => assert!(message.contains("[work_driver]")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable, got {other:?}"
                )));
            }
        }
        let page = fx
            .jobs
            .list(&JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(page.jobs.is_empty(), "no job may be admitted");
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_admits_a_ready_job_with_the_narrowed_spec() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({
                "goal_id": GOAL,
                "overrides": { "max_iterations": 3, "token_budget": 5000, "wall_budget_secs": 600 }
            }),
        )
        .await
        .map_err(ctx("enqueue"))?;
        let work_id = job_id_of(&output)?;
        let record = fx.jobs.get(&work_id).map_err(ctx("get job"))?;
        assert!(is_work_driver_job(&record));
        assert_eq!(record.job.state, JobState::Ready);
        let input = WorkDriverJobInput::from_job(&record).map_err(ctx("decode input"))?;
        assert_eq!(input.goal_id, GOAL);
        assert_eq!(input.orchestrator_role, "work-orchestrator");
        assert_eq!(input.spec.max_iterations, 3);
        assert_eq!(input.spec.max_parallel_workers, 4);
        assert_eq!(input.spec.stall_iterations, 2);
        assert_eq!(input.spec.token_budget, Some(5000));
        assert_eq!(input.spec.wall_budget_secs, Some(600));
        assert_eq!(record.job.budget.max_tokens, Some(5000));
        assert_eq!(
            record.job.budget.max_wall,
            Some(SignedDuration::from_secs(600))
        );

        // A second run on the same goal is refused while the first is active.
        let second = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await;
        assert!(
            matches!(second, Err(OpError::Execution(ref message)) if message.contains(work_id.as_str())),
            "expected an active-run refusal, got {second:?}"
        );
        Ok(())
    }

    async fn direct_pause(
        fx: &Fixture,
        work: &WorkId,
        checkpoint: Option<&[u8]>,
        allowed: bool,
    ) -> TestResult {
        use harw_session_store::{ClaimRequest, CompleteRequest};

        let jobs = &fx.jobs;
        let admitted = jobs.get(work).map_err(ctx("direct job"))?;
        assert!(work.as_str().starts_with("work-driver-"));
        assert!(!has_admitted_launch(&admitted));
        assert!(
            !jobs
                .has_work_driver_launch_metadata(work)
                .map_err(ctx("metadata"))?
        );
        let claim = jobs
            .claim(
                work,
                &ClaimRequest {
                    worker_id: "direct-worker".into(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("direct claim"))?;
        if let Some(bytes) = checkpoint {
            jobs.write_work_driver_state(&claim.token, bytes)
                .map_err(ctx("driver state"))?;
        }
        jobs.complete(
            work,
            &CompleteRequest {
                token: claim.token,
                completed_at: Timestamp::now(),
                outcome: JobOutcome::Blocked {
                    reason: "Which version?".into(),
                },
            },
        )
        .map_err(ctx("direct pause"))?;
        let blocked = jobs.get(work).map_err(ctx("blocked job"))?;
        // The generic profile listing still withholds ambiguous proposal IDs.
        assert!(
            !jobs
                .is_ordinary_profile_job(&blocked)
                .map_err(ctx("visibility"))?
        );
        if allowed {
            assert!(matches!(jobs.work_driver_pause(&blocked), Ok(None)));
            // Losing both launch files cannot turn a pinned job into a direct
            // job. The presence of either marker is sufficient, even if null.
            for field in [ADMITTED_LAUNCH, "personal_execution"] {
                let mut marked = blocked.clone();
                marked.input[field] = serde_json::Value::Null;
                assert!(jobs.work_driver_pause(&marked).is_err());
            }
            let mut lost = blocked.clone();
            lost.input[ADMITTED_LAUNCH] = serde_json::json!(ContentDigest::of(b"lost launch"));
            assert!(jobs.work_driver_pause(&lost).is_err());
        } else {
            assert!(jobs.work_driver_pause(&blocked).is_err());
        }
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(jobs));
        services.insert(crate::job_authority::JobMutationScope::TenantVisible);
        services.insert(Principal::trusted_ingress(
            PrincipalKind::Human,
            "human:owner",
            IngressSurface::Cli,
            PermissionTier::Operator,
        ));
        let owner = OpContext::new(
            SessionId::new(),
            TurnId::new(),
            fx.ctx.sandbox().clone(),
            services,
        );
        let answer = crate::approve::ApproveOperation
            .run(
                &owner,
                OpInput::command(
                    "/approve",
                    vec![work.as_str().to_owned(), "Version 15".into()],
                ),
            )
            .await;
        let after = jobs.get(work).map_err(ctx("read decision"))?;
        let approval = jobs.get_approval(work).map_err(ctx("read release"))?;
        if allowed {
            answer.map_err(ctx("approve bare direct Work ID"))?;
            assert_eq!(after.job.state, JobState::Ready);
            assert_eq!(approval.and_then(|a| a.note).as_deref(), Some("Version 15"));
        } else {
            assert!(answer.is_err());
            assert_eq!(after, blocked);
            assert!(approval.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_goal_proposal_accepts_bare_approval_only_for_unmarked_state() -> TestResult {
        for case in [
            "setup", "round", "epoch", "question", "foreign", "bad", "damaged",
        ] {
            let fx = fixture(true, GoalStatus::Active)?;
            let revision = fx
                .ctx
                .goal_store()
                .ok_or(TestError::Missing("goals"))?
                .current()
                .map_err(ctx("goal revision"))?
                .revision;
            let output = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({ "goal_id": GOAL, "expected_goal_revision": revision }),
            )
            .await
            .map_err(ctx("direct enqueue"))?;
            let work = job_id_of(&output)?;
            let mut state = serde_json::json!({
                "schema_version": WORK_DRIVER_STATE_SCHEMA_VERSION,
                "work_id": work,
                "iteration": 1,
                "updated_at": Timestamp::now(),
            });
            match case {
                "epoch" => state["paused_lease_epoch"] = serde_json::json!(1),
                "question" => state["paused_question"] = serde_json::json!("private"),
                "foreign" => state["work_id"] = serde_json::json!("another-work"),
                "bad" => state["workers"] = serde_json::json!("invalid"),
                _ => {}
            }
            let bytes = serde_json::to_vec(&state).map_err(ctx("checkpoint"))?;
            let checkpoint = match case {
                "setup" => None,
                "damaged" => Some(b"{".as_slice()),
                _ => Some(bytes.as_slice()),
            };
            direct_pause(&fx, &work, checkpoint, matches!(case, "setup" | "round")).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn empty_goal_requires_planning_before_a_direct_start() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let goals = fx.ctx.goal_store().ok_or(TestError::Missing("goal store"))?;
        goals.apply(GoalAction::Set { goal: goal(GoalStatus::Active) }, "human:test")
            .map_err(ctx("empty goal"))?;
        let result = run_model(&WorkDriverEnqueueOperation, &fx.ctx,
            serde_json::json!({"goal_id": GOAL})).await;
        assert!(matches!(result, Err(OpError::InvalidArguments(message))
            if message.contains("planning decision")));
        assert!(fx.jobs.list(&JobListQuery::default()).map_err(ctx("jobs"))?.jobs.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn status_keeps_budget_refusal_distinct_from_wait_and_completion() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let output = run_model(&WorkDriverEnqueueOperation, &fx.ctx,
            serde_json::json!({"goal_id": GOAL})).await.map_err(ctx("enqueue"))?;
        let mut row = fx.jobs.get(&job_id_of(&output)?).map_err(ctx("job"))?;
        let now = row.submitted_at;
        row.not_before = now.checked_add(SignedDuration::from_secs(2)).map_err(ctx("wait"))?;
        let wait = driver_lifecycle(&row, now);
        assert_eq!(wait.waiting_until, Some(row.not_before));
        assert!(wait.start_blocked.is_none());
        row.job.budget.max_tokens = Some(1);
        row.job.usage.tokens = 1;
        let spent = driver_lifecycle(&row, now);
        assert!(spent.waiting_until.is_none());
        assert!(spent.start_blocked.is_some());
        assert_eq!(project_activity(&fx.jobs, &row).state_label(), "start blocked");
        assert!(render_status(&row, None, None).text.contains("Start blocked"));
        assert_eq!(row.job.state, JobState::Ready);
        row.job.state = JobState::Completed;
        assert!(render_status(&row, None, None).text.contains("Check the Goal"));
        Ok(())
    }

    #[tokio::test]
    async fn planless_collection_never_starts_or_creates_its_own_plan() -> TestResult {
        use harw_plan::{Criterion, InMemoryPlanStore};
        for invariant in [false, true] {
            let plans = Arc::new(InMemoryPlanStore::new());
            let fx = fixture_with_plan(
                Some(WorkDriverCaller { role: "driver".into(), spec: spec() }),
                GoalStatus::Active,
                Some(plans.clone()),
            )?;
            let goals = fx.ctx.goal_store().ok_or(TestError::Missing("goal store"))?;
            let verification = vec![VerificationStep::CollectSources {
                sources: vec!["docs/a.md".into()],
            }];
            let action = if invariant {
                GoalAction::AddInvariant {
                    invariant: harw_plan::goal::Invariant {
                        id: "coverage".into(),
                        statement: "scope".into(),
                        verification,
                    },
                }
            } else {
                GoalAction::AddCriterion {
                    criterion: Criterion { description: "scope".into(), verification },
                }
            };
            let event = goals.apply(action, "human:owner").map_err(ctx("goal contract"))?;
            let result = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({"goal_id": GOAL, "expected_goal_revision": event.revision}),
            ).await;
            assert!(matches!(result, Err(OpError::InvalidArguments(message)) if message.contains("CollectSources")));
            assert!(plans.list_plans().map_err(ctx("plans"))?.is_empty());
            assert_eq!(goals.current().map_err(ctx("goal"))?.revision, event.revision);
            assert!(fx.jobs.list(&JobListQuery::default()).map_err(ctx("jobs"))?.jobs.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unbound_goal_cannot_adopt_an_ambient_or_unconfirmed_plan() -> TestResult {
        use harw_plan::{InMemoryPlanStore, PlanAction, PlanApproval, PlanId};
        let plans = Arc::new(InMemoryPlanStore::new());
        let fx = fixture_with_plan(
            Some(WorkDriverCaller { role: "driver".into(), spec: spec() }),
            GoalStatus::Active,
            Some(plans.clone()),
        )?;
        let id = PlanId::new("ambient");
        let args = serde_json::json!({"goal_id": GOAL, "plan_id": id.as_str()});
        for invalid in ["", "   "] {
            let result = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({"goal_id": GOAL, "plan_id": invalid}),
            ).await;
            assert!(matches!(result, Err(OpError::InvalidArguments(_))));
        }
        plans.apply(PlanAction::Create {
            plan_id: id.clone(), goal: "independent".into(),
        }, "human:owner").map_err(ctx("create"))?;
        assert!(matches!(
            run_model(&WorkDriverEnqueueOperation, &fx.ctx, args.clone()).await,
            Err(OpError::InvalidArguments(_))
        ));
        plans.apply(PlanAction::BindGoal { goal_id: GOAL.into() }, "human:owner")
            .map_err(ctx("bind"))?;
        let approved = plans.current().map_err(ctx("plan"))?;
        assert!(confirmed_work_plan(plans.as_ref(), &approved));
        let mut edited = approved.clone();
        edited.goal_statement.push_str(" changed");
        assert!(!confirmed_work_plan(plans.as_ref(), &edited));
        plans.set_approval(&id, PlanApproval::Proposed, "human:owner").map_err(ctx("revoke"))?;
        assert_eq!(plans.revision(), approved.revision);
        assert!(!confirmed_work_plan(plans.as_ref(), &approved));
        assert!(matches!(
            run_model(&WorkDriverEnqueueOperation, &fx.ctx, args.clone()).await,
            Err(OpError::NotAvailable(_))
        ));
        assert!(fx.jobs.list(&JobListQuery::default()).map_err(ctx("jobs"))?.jobs.is_empty());
        plans.set_approval(&id, PlanApproval::Confirmed, "human:owner").map_err(ctx("confirm"))?;
        let output = run_model(&WorkDriverEnqueueOperation, &fx.ctx, args).await.map_err(ctx("admit"))?;
        let row = fx.jobs.get(&job_id_of(&output)?).map_err(ctx("job"))?;
        let input = WorkDriverJobInput::from_job(&row).map_err(ctx("input"))?;
        assert_eq!(input.plan_revision, Some(approved.revision.value()));
        assert_eq!(plans.revision(), approved.revision);
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_captures_fresh_plan_baseline_not_advisory_revision() -> TestResult {
        use harw_plan::{FilePlanStore, PlanAction, PlanId};
        let dir = tempfile::tempdir().map_err(ctx("plan dir"))?;
        let plans = Arc::new(FilePlanStore::new(dir.path()).map_err(ctx("plan store"))?);
        let id = PlanId::new("p-baseline");
        plans
            .apply(
                PlanAction::Create {
                    plan_id: id.clone(),
                    goal: "private objective".to_owned(),
                },
                "test",
            )
            .map_err(ctx("create"))?;
        let old_revision = plans.revision();
        // A second writer advances WAL without refreshing the first instance's cache.
        let other = FilePlanStore::new(dir.path()).map_err(ctx("second store"))?;
        other
            .apply(
                PlanAction::BindGoal {
                    goal_id: GOAL.to_owned(),
                },
                "test",
            )
            .map_err(ctx("bind goal"))?;
        assert_eq!(plans.revision(), old_revision);
        let expected = other.current().map_err(ctx("fresh snapshot"))?;
        let fx = fixture_with_plan(
            Some(WorkDriverCaller {
                role: "driver".to_owned(),
                spec: spec(),
            }),
            GoalStatus::Active,
            Some(plans),
        )?;
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL, "plan_id": id.as_str() }),
        )
        .await
        .map_err(ctx("enqueue"))?;
        let record = fx.jobs.get(&job_id_of(&output)?).map_err(ctx("job"))?;
        let input = WorkDriverJobInput::from_job(&record).map_err(ctx("input"))?;
        assert_eq!(input.plan_revision, Some(expected.revision.value()));
        let expected_baseline = AdmittedPlanBaseline::capture(&expected).map_err(ctx("capture"))?;
        assert_eq!(input.admitted_plan, Some(expected_baseline.clone()));
        let roundtrip: harw_plan::Plan =
            serde_json::from_slice(&serde_json::to_vec(&expected).map_err(ctx("serialize"))?)
                .map_err(ctx("deserialize"))?;
        assert_eq!(
            AdmittedPlanBaseline::capture(&roundtrip).map_err(ctx("recapture"))?,
            expected_baseline
        );
        assert!(!record.input.to_string().contains("private objective"));
        Ok(())
    }

    #[tokio::test]
    async fn only_exact_success_suppresses_evidence_only_goal_reproposals() -> TestResult {
        use harw_plan::{Criterion, EvidenceKind, EvidenceRef, FileGoalStore};
        use harw_session_store::{ClaimRequest, CompleteRequest};

        for (success, reported_revision) in [(true, 3_u64), (false, 3), (true, 2)] {
            let fx = fixture(true, GoalStatus::Active)?;
            let root = tempfile::tempdir().map_err(ctx("goals"))?;
            let open = || -> TestResult<OpContext> {
                let store = FileGoalStore::new(root.path()).map_err(ctx("goal store"))?;
                let goals: Arc<dyn GoalStore> = Arc::new(store.with_live_reads());
                let mut services = ServiceMap::new();
                services.insert(goals);
                let plans: Arc<dyn PlanStore> = Arc::new(harw_plan::InMemoryPlanStore::new());
                services.insert(plans);
                services.insert(Arc::clone(&fx.jobs));
                services.insert(PlanToolConfig::enabled_defaults());
                services.insert(Principal::trusted_ingress(
                    PrincipalKind::Human,
                    "human:owner",
                    IngressSurface::Tui,
                    PermissionTier::Operator,
                ));
                services.insert(Arc::new(WorkDriverCaller {
                    role: "driver".into(),
                    spec: spec(),
                }));
                Ok(OpContext::new(
                    SessionId::new(),
                    TurnId::new(),
                    fx.ctx.sandbox().clone(),
                    services,
                ))
            };
            let session = open()?;
            let mut active = goal(GoalStatus::Active);
            active.acceptance_criteria.push(Criterion {
                description: "Proof".into(),
                verification: vec![VerificationStep::Artifact {
                    path: "proof.txt".into(),
                }],
            });
            let writer = FileGoalStore::new(root.path()).map_err(ctx("writer"))?;
            writer
                .apply(GoalAction::Set { goal: active }, "human:owner")
                .map_err(ctx("set"))?;
            let start = proposed_starts(&session)
                .map_err(ctx("discover"))?
                .pop()
                .ok_or(TestError::Missing("goal proposal"))?;
            assert!(start.arguments["frozen_scope"].is_null());
            assert!(frozen_start_is_current(
                &session,
                &start.id,
                &start.arguments
            ));
            let id = start.id;
            let output = run_model(&WorkDriverEnqueueOperation, &session, start.arguments)
                .await
                .map_err(ctx("admit"))?;
            assert_eq!(job_id_of(&output)?, id);
            let claim = fx
                .jobs
                .claim(
                    &id,
                    &ClaimRequest {
                        worker_id: "driver".into(),
                        lease_ttl: SignedDuration::from_secs(60),
                        now: Timestamp::now(),
                    },
                )
                .map_err(ctx("claim"))?;
            let mut prepared = fx.jobs.get(&id).map_err(ctx("claimed"))?;
            assert!(!has_admitted_launch(&prepared));
            prepared.input[ADMITTED_LAUNCH] = serde_json::json!(ContentDigest::of(b"prepared"));
            assert!(prepared_goal_is_current(&prepared, &writer));
            let original_scope = prepared.scope.clone();
            prepared.scope = JobScope::new(
                original_scope.tenant().clone(),
                WorkspaceId::from_str("other-workspace"),
                original_scope.submitter().clone(),
            );
            assert!(!prepared_goal_is_current(&prepared, &writer));
            prepared.scope = original_scope;
            for locator in ["proof.txt", "result.txt"] {
                writer
                    .apply(
                        GoalAction::AttachEvidence {
                            evidence: EvidenceRef {
                                kind: EvidenceKind::Diff,
                                locator: locator.into(),
                                attached_at: OffsetDateTime::UNIX_EPOCH,
                                actor: "runtime:work-driver".into(),
                                digest: None,
                            },
                        },
                        "runtime:work-driver",
                    )
                    .map_err(ctx("worker evidence"))?;
            }
            assert!(
                proposed_starts(&session)
                    .map_err(ctx("running"))?
                    .is_empty()
            );
            // The first claim must match exactly. A later claim can recover
            // from its own evidence writes without a second approval.
            assert!(!prepared_goal_is_current(&prepared, &writer));
            prepared.lease_epoch = 2;
            assert!(prepared_goal_is_current(&prepared, &writer));
            let outcome = if success {
                JobOutcome::Succeeded {
                    result: serde_json::json!({
                        "source": "work-driver", "job_id": id.as_str(), "goal_id": GOAL,
                        "goal_revision": reported_revision, "proposal": {"status": "achieved"},
                    }),
                }
            } else {
                JobOutcome::Failed {
                    reason: "verification failed".into(),
                }
            };
            fx.jobs
                .complete(
                    &id,
                    &CompleteRequest {
                        token: claim.token,
                        completed_at: Timestamp::now(),
                        outcome,
                    },
                )
                .map_err(ctx("complete"))?;
            let reopened = open()?;
            for reader in [&session, &reopened] {
                let offers = proposed_starts(reader).map_err(ctx("after completion"))?;
                assert_eq!(offers.is_empty(), success && reported_revision == 3);
                for command in ["show", "check"] {
                    let output = crate::goal::GoalOperation
                        .run(reader, OpInput::command("/goal", vec![command.to_owned()]))
                        .await
                        .map_err(ctx("goal command"))?;
                    let text = output.text;
                    assert!(text.contains("g-1 [active]"), "{text}");
                    assert!(text.contains("Revision 3"), "{text}");
                    assert!(
                        text.contains("Coverage: 100 % (1 von 1 Kriterien belegt)"),
                        "{text}"
                    );
                }
            }
            writer
                .apply(
                    GoalAction::Refine {
                        patch: harw_plan::goal::GoalPatch {
                            statement: Some("review a different result".into()),
                            ..Default::default()
                        },
                    },
                    "human:owner",
                )
                .map_err(ctx("edit"))?;
            assert!(!prepared_goal_is_current(&prepared, &writer));
            let revised = proposed_starts(&session)
                .map_err(ctx("revised"))?
                .pop()
                .ok_or(TestError::Missing("revised goal"))?;
            assert_ne!(revised.id, id);
            assert_eq!(revised.arguments["expected_goal_revision"], 4);
            writer
                .apply(
                    GoalAction::AddCriterion {
                        criterion: Criterion {
                            description: "Additional requirement".into(),
                            verification: Vec::new(),
                        },
                    },
                    "human:owner",
                )
                .map_err(ctx("edited during approval"))?;
            assert!(!frozen_start_is_current(
                &session,
                &revised.id,
                &revised.arguments,
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn frozen_review_requires_job_owner_and_launch_after_archival() -> TestResult {
        use harw_plan::{FilePlanStore, PlanAction, PlanId};
        let fx = fixture(true, GoalStatus::Active)?;
        let goals = fx
            .ctx
            .goal_store()
            .ok_or(TestError::Missing("goal store"))?;
        let dir = tempfile::tempdir().map_err(ctx("plan dir"))?;
        let plans: Arc<dyn PlanStore> =
            Arc::new(FilePlanStore::new(dir.path()).map_err(ctx("plan store"))?);
        let temporary: Arc<dyn PlanStore> = Arc::new(harw_plan::InMemoryPlanStore::new());
        let id = PlanId::new("frozen-review");
        for action in [
            PlanAction::Create {
                plan_id: id.clone(),
                goal: "private objective".into(),
            },
            PlanAction::AddNode {
                node: harw_plan::testing::base_node("writer"),
            },
            PlanAction::SetStatus {
                id: TaskId::new("writer"),
                status: PlanNodeStatus::Ready,
                reason: None,
            },
        ] {
            temporary
                .apply(action.clone(), "test")
                .map_err(ctx("temporary plan"))?;
            plans.apply(action, "test").map_err(ctx("plan"))?;
        }
        let context = |owner: &'static str, selected: &Arc<dyn PlanStore>| {
            let mut services = ServiceMap::new();
            services.insert(Arc::clone(&fx.jobs));
            services.insert(Arc::clone(&goals));
            services.insert(Arc::clone(selected));
            services.insert(PlanToolConfig::enabled_defaults());
            services.insert(Principal::trusted_ingress(
                PrincipalKind::Human,
                owner,
                IngressSurface::Cli,
                PermissionTier::Operator,
            ));
            services.insert(Arc::new(WorkDriverCaller {
                role: "driver".into(),
                spec: spec(),
            }));
            let sandbox = SandboxSpec::from_resolved(
                fx.ctx.sandbox().workspace().clone(),
                PermissionSet::from_policy([Permission::ReadWorkspace, Permission::WriteWorkspace]),
            );
            OpContext::new(SessionId::new(), TurnId::new(), sandbox, services)
        };
        let owner = context("human:owner", &plans);
        let volatile = context("human:owner", &temporary);
        let proposal = proposed_starts(&owner)
            .map_err(ctx("discover"))?
            .pop()
            .ok_or(TestError::Missing("plan proposal"))?;
        assert!(frozen_start_is_current(
            &owner,
            &proposal.id,
            &proposal.arguments
        ));
        assert!(
            proposed_starts(&volatile)
                .map_err(ctx("volatile starts"))?
                .is_empty()
        );
        assert!(
            review_plan_start(&volatile, id.as_str(), 3)
                .map_err(ctx("volatile review"))?
                .is_none()
        );
        assert!(!frozen_start_is_current(
            &volatile,
            &proposal.id,
            &proposal.arguments
        ));
        let review = review_plan_start(&owner, id.as_str(), 3)
            .map_err(ctx("review"))?
            .ok_or(TestError::Missing("plan review"))?;
        let mut args = proposal.arguments;
        args["reviewed_plan_digest"] = serde_json::json!(harw_types::ContentDigest::of(b"stale"));
        assert!(!frozen_start_is_current(&owner, &proposal.id, &args));
        args["reviewed_plan_digest"] = serde_json::json!(review.graph_digest);
        assert!(frozen_start_is_current(&owner, &proposal.id, &args));
        let output = run_model(&WorkDriverEnqueueOperation, &owner, args.clone())
            .await
            .map_err(ctx("enqueue"))?;
        let work = job_id_of(&output)?;
        assert_eq!(work, proposal.id);
        assert!(!frozen_start_is_current(&owner, &work, &args));
        let job = fx.jobs.get(&work).map_err(ctx("job"))?;
        assert!(!job.input.to_string().contains("private objective"));
        // This is a genuine standalone plan admission with a deterministic
        // proposal ID but no detached launch. Setup may pause before round one.
        direct_pause(&fx, &work, None, true).await?;
        plans.archive_plan(&id, "test").map_err(ctx("archive"))?;
        assert!(owned_frozen_plan_for_review(&owner, &work, |_| false).is_none());
        let other = context("human:other", &plans);
        assert!(owned_frozen_plan_for_review(&other, &work, |_| true).is_none());
        let graph = owned_frozen_plan_for_review(&owner, &work, |id| id == &work)
            .ok_or(TestError::Missing("approved graph"))?;
        assert_eq!(graph.goal_statement, "private objective");
        assert!(plans.current().is_err());

        // The same preflight applies to a goal-bound plan. Clear the active
        // run first so the independent run guard cannot hide a bad proposal.
        run_model(
            &WorkDriverStopOperation,
            &owner,
            serde_json::json!({"job_id": work.as_str()}),
        )
        .await
        .map_err(ctx("stop"))?;
        plans.switch_plan(&id, "test").map_err(ctx("activate"))?;
        goals
            .apply(
                GoalAction::BindPlan {
                    plan_id: id,
                    revision: plans.revision(),
                },
                "test",
            )
            .map_err(ctx("bind plan"))?;
        let bound = proposed_starts(&owner)
            .map_err(ctx("discover bound plan"))?
            .pop()
            .ok_or(TestError::Missing("goal proposal"))?;
        assert_eq!(bound.arguments["goal_id"], GOAL);
        assert!(frozen_start_is_current(&owner, &bound.id, &bound.arguments));
        let selected = plans.current().map_err(ctx("current"))?;
        plans.set_approval(&selected.id, harw_plan::PlanApproval::Proposed, "test")
            .map_err(ctx("withdraw catalog approval"))?;
        assert_eq!(plans.revision(), selected.revision);
        assert!(!frozen_start_is_current(&owner, &bound.id, &bound.arguments));
        plans.set_approval(&selected.id, harw_plan::PlanApproval::Confirmed, "test")
            .map_err(ctx("restore catalog approval"))?;
        assert!(frozen_start_is_current(&owner, &bound.id, &bound.arguments));
        assert!(
            proposed_starts(&volatile)
                .map_err(ctx("volatile goal"))?
                .is_empty()
        );
        plans
            .apply(PlanAction::Inspect, "test")
            .map_err(ctx("advance"))?;
        assert!(!frozen_start_is_current(
            &owner,
            &bound.id,
            &bound.arguments
        ));
        Ok(())
    }

    #[tokio::test]
    async fn collection_enqueue_requires_reciprocal_binding_and_captures_contract() -> TestResult {
        use harw_plan::{Criterion, InMemoryPlanStore, PlanAction, PlanId, VerificationStep};
        let plans = Arc::new(InMemoryPlanStore::new());
        let id = PlanId::new("collection-plan");
        plans
            .apply(
                PlanAction::Create {
                    plan_id: id.clone(),
                    goal: "collect docs".into(),
                },
                "test",
            )
            .map_err(ctx("create"))?;
        let mut node = harw_plan::testing::base_node("collect");
        node.kind = harw_plan::PlanNodeKind::Research;
        node.write_scope.clear();
        node.read_scope = vec![harw_plan::ids::PathOrSymbol::Path("docs/a.md".into())];
        node.acceptance_criteria = vec![Criterion {
            description: "exact source coverage".into(),
            verification: vec![VerificationStep::CollectSources {
                sources: vec!["docs/a.md".into()],
            }],
        }];
        plans
            .apply(PlanAction::AddNode { node }, "test")
            .map_err(ctx("add"))?;
        plans
            .apply(
                PlanAction::BindGoal {
                    goal_id: GOAL.into(),
                },
                "test",
            )
            .map_err(ctx("bind goal"))?;
        let fx = fixture_with_plan(
            Some(WorkDriverCaller {
                role: "driver".into(),
                spec: spec(),
            }),
            GoalStatus::Active,
            Some(plans.clone()),
        )?;
        let args = serde_json::json!({"goal_id":GOAL,"plan_id":id.as_str()});
        assert!(
            matches!(run_model(&WorkDriverEnqueueOperation, &fx.ctx, args.clone()).await,
            Err(OpError::InvalidArguments(message)) if message.contains("reciprocal"))
        );
        fx.ctx
            .goal_store()
            .ok_or(TestError::Missing("goal store"))?
            .apply(
                GoalAction::BindPlan {
                    plan_id: id,
                    revision: plans.revision(),
                },
                "test",
            )
            .map_err(ctx("bind plan"))?;
        let output = run_model(&WorkDriverEnqueueOperation, &fx.ctx, args)
            .await
            .map_err(ctx("enqueue"))?;
        let record = fx.jobs.get(&job_id_of(&output)?).map_err(ctx("job"))?;
        let input = WorkDriverJobInput::from_job(&record).map_err(ctx("input"))?;
        let contracts = input
            .prerequisites
            .as_ref()
            .ok_or(TestError::Missing("contracts"))?;
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].required_sources(), vec!["docs/a.md"]);
        let mut forged = input;
        forged.admitted_plan = None;
        assert!(forged.validate_prerequisites_binding().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_rejects_wrong_plan_and_foreign_goal_binding() -> TestResult {
        use harw_plan::{InMemoryPlanStore, PlanAction, PlanId};
        let plans = Arc::new(InMemoryPlanStore::new());
        plans
            .apply(
                PlanAction::Create {
                    plan_id: PlanId::new("p-baseline"),
                    goal: "objective".to_owned(),
                },
                "test",
            )
            .map_err(ctx("create"))?;
        plans
            .apply(
                PlanAction::BindGoal {
                    goal_id: "foreign-goal".to_owned(),
                },
                "test",
            )
            .map_err(ctx("bind"))?;
        let fx = fixture_with_plan(
            Some(WorkDriverCaller {
                role: "driver".to_owned(),
                spec: spec(),
            }),
            GoalStatus::Active,
            Some(plans),
        )?;
        for selected in ["p-other", "p-baseline"] {
            let result = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({ "goal_id": GOAL, "plan_id": selected }),
            )
            .await;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{result:?}"
            );
        }
        assert!(
            fx.jobs
                .list(&JobListQuery::default())
                .map_err(ctx("list"))?
                .jobs
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_baseline_cannot_capture_foreign_tenant_plan() -> TestResult {
        use harw_plan::{InMemoryPlanStore, PlanId};
        let plans = Arc::new(InMemoryPlanStore::new());
        plans
            .create_for_tenant(
                PlanId::new("p-foreign"),
                "foreign".to_owned(),
                Some(TenantId::from_str("tenant-b")),
                "test",
            )
            .map_err(ctx("create foreign"))?;
        let fx = fixture_scoped_with_plan(
            GoalStatus::Active,
            Some("tenant-a"),
            Some("tenant-a"),
            Some(plans),
        )?;
        let result = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL, "plan_id": "p-foreign" }),
        )
        .await;
        assert!(matches!(result, Err(OpError::Execution(_))), "{result:?}");
        assert!(
            fx.jobs
                .list(&JobListQuery::default())
                .map_err(ctx("list"))?
                .jobs
                .is_empty()
        );
        Ok(())
    }

    /// h23 gap 1: without a plan store, a frozen scope cannot be validated
    /// and the enqueue fails closed (NotAvailable, no job admitted).
    #[tokio::test]
    async fn enqueue_with_frozen_scope_requires_a_plan_store() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let result = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({
                "goal_id": GOAL,
                "frozen_scope": {
                    "plan_revision": 1,
                    "scope_summary": "h24 test scope"
                }
            }),
        )
        .await;
        match result {
            Err(OpError::NotAvailable(_)) => {}
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable, got {other:?}"
                )));
            }
        }
        let page = fx
            .jobs
            .list(&JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(page.jobs.is_empty(), "no job may be admitted");
        Ok(())
    }

    /// h23 gap 1: the frozen scope is persisted unchanged on the admitted
    /// job input, together with the mirrored `plan_revision`.
    #[tokio::test]
    async fn frozen_scope_fields_survive_roundtrip_via_serde() -> TestResult {
        let scope = FrozenPlanScope {
            plan_revision: 174,
            scope_summary: "h7+h9 nodes".to_owned(),
        };
        let input = WorkDriverJobInput {
            schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
            goal_id: "g-1".to_owned(),
            plan_id: None,
            plan_revision: Some(scope.plan_revision),
            admitted_plan: None,
            prerequisites: None,
            orchestrator_role: "work-orchestrator".to_owned(),
            requested_by: "model:orchestrator".to_owned(),
            spec: spec(),
            frozen_scope: Some(scope.clone()),
            tenant: None,
        };
        // Old inputs without the new fields must still load (serde defaults).
        let legacy = serde_json::to_value(WorkDriverJobInput {
            schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
            goal_id: "g-1".to_owned(),
            plan_id: None,
            plan_revision: None,
            admitted_plan: None,
            prerequisites: None,
            orchestrator_role: "work-orchestrator".to_owned(),
            requested_by: "model:orchestrator".to_owned(),
            spec: spec(),
            frozen_scope: None,
            tenant: None,
        })
        .map_err(ctx("encode legacy input"))?;
        let legacy_input: WorkDriverJobInput =
            serde_json::from_value(legacy).map_err(ctx("parse legacy input"))?;
        assert_eq!(legacy_input.plan_revision, None);
        assert_eq!(legacy_input.frozen_scope, None);
        // New input roundtrips with both fields intact.
        let encoded = serde_json::to_value(&input).map_err(ctx("encode input"))?;
        assert_eq!(encoded["plan_revision"], 174);
        assert_eq!(encoded["frozen_scope"]["scope_summary"], "h7+h9 nodes");
        let decoded: WorkDriverJobInput =
            serde_json::from_value(encoded).map_err(ctx("decode input"))?;
        assert_eq!(decoded.frozen_scope, Some(scope));
        assert_eq!(decoded.plan_revision, Some(174));
        for invalid in [serde_json::Value::Null, serde_json::json!([])] {
            let mut bad = serde_json::to_value(&input).map_err(ctx("encode bad input"))?;
            bad["prerequisites"] = invalid;
            assert!(serde_json::from_value::<WorkDriverJobInput>(bad).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn widening_overrides_are_invalid_arguments() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        for overrides in [
            serde_json::json!({ "max_iterations": 9 }),
            serde_json::json!({ "max_parallel_workers": 5 }),
            serde_json::json!({ "max_attempts_per_worker": 5 }),
            serde_json::json!({ "stall_iterations": 3 }),
            serde_json::json!({ "token_budget": 1_000_001 }),
            serde_json::json!({ "max_iterations": 0 }),
            serde_json::json!({ "max_iterations": 1, "stall_iterations": 2 }),
            // Roles and verification commands are not overridable at all.
            serde_json::json!({ "worker_role": "root" }),
        ] {
            let result = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({ "goal_id": GOAL, "overrides": overrides }),
            )
            .await;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{overrides}: expected InvalidArguments, got {result:?}"
            );
        }
        let page = fx
            .jobs
            .list(&JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(page.jobs.is_empty(), "no job may be admitted");
        Ok(())
    }

    #[tokio::test]
    async fn unset_budgets_reject_wider_goal_and_plan_overrides_before_admission() -> TestResult {
        let fx = fixture_with(Some(WorkDriverCaller::for_uia(None)), GoalStatus::Active)?;
        for (field, value) in [
            ("token_budget", 2_000_001),
            ("wall_budget_secs", 14_401),
            ("token_budget", 0),
            ("wall_budget_secs", 0),
        ] {
            for mut args in [
                serde_json::json!({ "goal_id": GOAL }),
                serde_json::json!({
                    "plan_target": { "plan_id": "p-review", "plan_revision": 7 },
                    "frozen_scope": { "plan_revision": 7, "scope_summary": "Update docs/guide.md" }
                }),
            ] {
                args["overrides"] = serde_json::json!({ (field): value });
                let result = run_model(&WorkDriverEnqueueOperation, &fx.ctx, args).await;
                assert!(
                    matches!(&result, Err(OpError::InvalidArguments(msg)) if msg.contains(field)),
                    "{field} = {value}: {result:?}"
                );
            }
        }
        let page = fx
            .jobs
            .list(&JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(page.jobs.is_empty());

        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({
                "goal_id": GOAL,
                "overrides": { "token_budget": 2_000_000, "wall_budget_secs": 14_400 }
            }),
        )
        .await
        .map_err(ctx("admit at inherited limits"))?;
        let work_id = job_id_of(&output)?;
        let record = fx.jobs.get(&work_id).map_err(ctx("get job"))?;
        assert_eq!(record.job.budget.max_tokens, Some(2_000_000));
        assert_eq!(
            record.job.budget.max_wall,
            Some(SignedDuration::from_secs(14_400))
        );
        Ok(())
    }

    #[test]
    fn explicit_budgets_above_defaults_remain_the_callers_limits() -> TestResult {
        let base = WorkDriverSpec {
            token_budget: Some(3_000_000),
            wall_budget_secs: Some(21_600),
            ..spec()
        };
        let unchanged = narrow_spec(&base, &WorkDriverOverrides::default()).map_err(ctx("id"))?;
        assert_eq!(unchanged, base);

        let mut overrides = WorkDriverOverrides {
            token_budget: Some(2_500_000),
            wall_budget_secs: Some(18_000),
            ..WorkDriverOverrides::default()
        };
        let narrowed = narrow_spec(&base, &overrides).map_err(ctx("narrow configured limits"))?;
        assert_eq!(narrowed.token_budget, overrides.token_budget);
        assert_eq!(narrowed.wall_budget_secs, overrides.wall_budget_secs);
        overrides.token_budget = Some(3_000_001);
        assert!(matches!(
            narrow_spec(&base, &overrides),
            Err(OpError::InvalidArguments(_))
        ));
        overrides.token_budget = None;
        overrides.wall_budget_secs = Some(21_601);
        assert!(matches!(
            narrow_spec(&base, &overrides),
            Err(OpError::InvalidArguments(_))
        ));
        Ok(())
    }

    #[test]
    fn narrowing_lowers_and_clamps_stall_but_never_widens() -> TestResult {
        let narrowed = narrow_spec(
            &spec(),
            &WorkDriverOverrides {
                max_iterations: Some(1),
                ..WorkDriverOverrides::default()
            },
        )
        .map_err(ctx("narrow"))?;
        assert_eq!(narrowed.max_iterations, 1);
        assert_eq!(
            narrowed.stall_iterations, 1,
            "stall follows max_iterations down"
        );
        assert_eq!(narrowed.worker_role, "executor");

        let unchanged = narrow_spec(&spec(), &WorkDriverOverrides::default()).map_err(ctx("id"))?;
        assert_eq!(unchanged, spec());

        let bounded = narrow_spec(
            &spec(),
            &WorkDriverOverrides {
                wall_budget_secs: Some(60),
                ..WorkDriverOverrides::default()
            },
        )
        .map_err(ctx("narrow inherited wall budget"))?;
        assert_eq!(bounded.wall_budget_secs, Some(60));
        Ok(())
    }

    #[tokio::test]
    async fn an_inactive_goal_is_refused() -> TestResult {
        for status in [GoalStatus::Draft, GoalStatus::Blocked] {
            let fx = fixture(true, status)?;
            let result = run_model(
                &WorkDriverEnqueueOperation,
                &fx.ctx,
                serde_json::json!({ "goal_id": GOAL }),
            )
            .await;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(ref message)) if message.contains("Active")),
                "{status:?}: expected InvalidArguments, got {result:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_goal_is_refused() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let result = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": "other-goal" }),
        )
        .await;
        assert!(
            matches!(result, Err(OpError::InvalidArguments(ref message)) if message.contains("unknown goal")),
            "expected InvalidArguments, got {result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn status_of_an_unknown_job_is_an_error() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let result = run_model(
            &WorkDriverStatusOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": "no-such-job" }),
        )
        .await;
        assert!(
            matches!(result, Err(OpError::InvalidArguments(ref message)) if message.contains("unknown")),
            "expected InvalidArguments, got {result:?}"
        );
        let missing = run_model(&WorkDriverStatusOperation, &fx.ctx, serde_json::Value::Null).await;
        assert!(matches!(missing, Err(OpError::InvalidArguments(_))));
        Ok(())
    }

    #[tokio::test]
    async fn status_and_stop_hide_jobs_outside_the_bound_tenant_or_workspace() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        for (tenant, workspace) in [("other", "ws"), ("test-tenant", "elsewhere")] {
            let id = format!("job-{tenant}-{workspace}");
            let mut record = foreign_active_job(&id, tenant, GOAL);
            record.scope = JobScope::new(
                TenantId::from_str(tenant),
                WorkspaceId::from_str(workspace),
                record.scope.submitter().clone(),
            );
            fx.jobs.admit(&record).map_err(ctx("admit foreign job"))?;
            let before = fx.jobs.get(&record.job.id).map_err(ctx("before"))?;
            let operations: [&dyn Operation; 2] =
                [&WorkDriverStatusOperation, &WorkDriverStopOperation];
            for operation in operations {
                let result =
                    run_model(operation, &fx.ctx, serde_json::json!({ "job_id": id })).await;
                assert!(matches!(result, Err(OpError::InvalidArguments(message))
                    if message == format!("unknown work_driver job `{id}`")));
            }
            assert_eq!(fx.jobs.get(&record.job.id).map_err(ctx("after"))?, before);
        }
        Ok(())
    }

    #[tokio::test]
    async fn plan_status_distinguishes_expired_claim_from_terminal_failure() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let args: WorkDriverEnqueueArgs = serde_json::from_value(serde_json::json!({
            "plan_target": { "plan_id": "p-review", "plan_revision": 7 },
            "frozen_scope": { "plan_revision": 7, "scope_summary": "Update docs/guide.md" }
        }))
        .map_err(ctx("decode guide example"))?;
        let target = args.plan_target.ok_or(TestError::Missing("plan_target"))?;
        let id = plan_proposal_id(fx.ctx.sandbox().workspace(), &target).map_err(ctx("id"))?;
        let principal = crate::plan::require_principal(&fx.ctx).map_err(ctx("principal"))?;
        let input = WorkDriverPlanJobInput {
            schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
            target,
            frozen_scope: args
                .frozen_scope
                .ok_or(TestError::Missing("frozen_scope"))?,
            admitted_plan: AdmittedPlanBaseline {
                schema_version: 1,
                plan_id: "p-review".to_owned(),
                plan_revision: 7,
                snapshot_digest: harw_types::ContentDigest::of(b"test plan"),
            },
            orchestrator_role: "driver".to_owned(),
            requested_by: principal.id().to_owned(),
            spec: spec(),
            tenant: None,
        };
        let mut record = admission_record(&fx.ctx, principal, &input.spec, &input)
            .map_err(ctx("plan record"))?;
        record.job.id = id.clone();
        fx.jobs.admit(&record).map_err(ctx("admit plan"))?;
        let query = serde_json::json!({ "job_id": id.as_str() });
        let ready = run_model(&WorkDriverStatusOperation, &fx.ctx, query.clone())
            .await
            .map_err(ctx("ready plan"))?;
        assert!(ready.text.contains("1000000 tokens, 14400 seconds"));
        let data = ready.data.ok_or(TestError::Missing("status"))?;
        assert_eq!(data["input"]["target"]["plan_revision"], 7);
        assert_eq!(
            data["effective_limits"],
            serde_json::json!({
                "max_iterations": 8,
                "max_parallel_workers": 4,
                "max_attempts_per_worker": 4,
                "stall_iterations": 2,
                "token_budget": 1_000_000,
                "wall_budget_secs": 14400,
            })
        );
        assert_eq!(
            data["lifecycle"]["startup_recovery"],
            "requires_launcher_check"
        );
        assert!(!data["lifecycle"].to_string().contains("docs/guide.md"));

        let claim = fx
            .jobs
            .claim(
                &id,
                &harw_session_store::ClaimRequest {
                    worker_id: "private-holder".to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim plan"))?;
        let running = fx.jobs.get(&id).map_err(ctx("running plan"))?;
        let expired = driver_lifecycle(&running, claim.lease.expires_at);
        assert_eq!(expired.lease_state, "expired");
        assert_eq!(expired.terminal_reason, None);
        assert_eq!(expired.startup_recovery, "ineligible");
        assert_eq!(running.job.state, JobState::Running);
        assert_eq!(
            unreported_worker_label(running.job.state, expired.lease_state),
            "state unknown (lease expired)"
        );
        let undecoded = render_status(&running, None, None);
        assert!(!undecoded.text.contains("limits:"));
        let data = undecoded.data.ok_or(TestError::Missing("status"))?;
        assert!(data["effective_limits"].is_null());

        let mut stale = running;
        stale.lease_epoch += 1;
        let unknown = driver_lifecycle(&stale, claim.lease.acquired_at);
        assert_eq!(unknown.lease_state, "unknown");
        assert_eq!(unknown.lease_expires_at, None);
        assert_eq!(unknown.current_attempt, None);

        fx.jobs
            .reconcile_expired(claim.lease.expires_at, 10, None)
            .map_err(ctx("reconcile plan"))?;
        let failed = run_model(&WorkDriverStatusOperation, &fx.ctx, query)
            .await
            .map_err(ctx("failed plan"))?;
        let data = failed.data.ok_or(TestError::Missing("status"))?;
        let lifecycle = &data["lifecycle"];
        assert_eq!(lifecycle["attempts"], 1);
        assert_eq!(lifecycle["max_attempts"], 1);
        assert_eq!(lifecycle["lease_state"], "none");
        assert_eq!(lifecycle["terminal_reason"], "lease_expired_exhausted");
        assert_eq!(lifecycle["startup_recovery"], "ineligible");
        assert!(!failed.text.contains("retry budget"));
        assert!(!data.to_string().contains("retry budget"));
        Ok(())
    }

    #[tokio::test]
    async fn status_reports_the_state_sidecar_and_stop_cancels() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue"))?;
        let work_id = job_id_of(&output)?;

        let before = run_model(
            &WorkDriverStatusOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": work_id.as_str() }),
        )
        .await
        .map_err(ctx("status before a round"))?;
        assert!(before.text.contains("no driver round recorded yet"));
        let data = before.data.ok_or(TestError::Missing("status"))?;
        assert_eq!(data["input"]["goal_id"], GOAL);
        assert_eq!(data["lifecycle"]["lease_state"], "none");
        assert_eq!(data["lifecycle"]["startup_recovery"], "ineligible");

        let claim = fx
            .jobs
            .claim(
                &work_id,
                &harw_session_store::ClaimRequest {
                    worker_id: "sidecar-test".to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim sidecar writer"))?;
        let state = WorkDriverState {
            schema_version: WORK_DRIVER_STATE_SCHEMA_VERSION,
            work_id: work_id.clone(),
            iteration: 2,
            workers: vec![
                WorkerState {
                    worker_id: "w-1".to_owned(),
                    scope: WorkScope {
                        id: "scope-a".to_owned(),
                        summary: "a".to_owned(),
                        owned_paths: vec!["src/a.rs".to_owned()],
                        criteria: vec![0],
                    },
                    attempts: 1,
                    last_result: Some(WorkerResultSummary {
                        outcome: WorkerOutcome::Done,
                        summary: "done".to_owned(),
                        artifacts: Vec::new(),
                        suggested_next: None,
                        criteria_addressed: Vec::new(),
                    }),
                    context_tokens_used: 1000,
                    cache_hit_ratio: Some(0.5),
                },
                WorkerState {
                    worker_id: "w-2".to_owned(),
                    scope: WorkScope {
                        id: "scope-b".to_owned(),
                        summary: "b".to_owned(),
                        owned_paths: vec!["src/b.rs".to_owned()],
                        criteria: vec![1],
                    },
                    attempts: 1,
                    last_result: None,
                    context_tokens_used: 0,
                    cache_hit_ratio: None,
                },
            ],
            verification: VerificationState::Failed {
                failing: vec!["test a".to_owned()],
            },
            usage: WorkDriverUsage {
                tokens_used: 1234,
                cache_hit_ratio: None,
                iterations_without_progress: 0,
            },
            effective_parallel: Some(3),
            rate_limited: 2,
            last_judge: Some(JudgeVerdict {
                passed: false,
                comment: "criterion 0 open".to_owned(),
                missing: vec!["x".to_owned()],
            }),
            last_rationale: Vec::new(),
            plan_progress: None,
            paused_lease_epoch: None,
            paused_question: None,
            updated_at: Timestamp::now(),
        };
        write_state_sidecar(&fx.jobs, &claim.token, &state).map_err(ctx("write sidecar"))?;
        let read_back = read_state_sidecar(&fx.jobs, &work_id).map_err(ctx("read sidecar"))?;
        assert_eq!(read_back.as_ref(), Some(&state));
        let stored = fx.jobs.get(&work_id).map_err(ctx("read WorkDriver job"))?;
        let activity = project_activity(&fx.jobs, &stored);
        assert_eq!(activity.round, Some(2));
        assert_eq!(activity.effective_parallel.map(NonZeroU32::get), Some(3));
        assert_eq!(activity.verification, Some("verification failed"));

        let after = run_model(
            &WorkDriverStatusOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": work_id.as_str() }),
        )
        .await
        .map_err(ctx("status after a round"))?;
        let data = after.data.ok_or(TestError::Missing("status"))?;
        assert_eq!(data["workers"][0]["worker_id"], "w-1");
        assert_eq!(data["lifecycle"]["lease_state"], "unexpired");
        // Publishing the checkpoint renewed the original lease. Status must
        // report that persisted deadline without renewing the lease again.
        let lease = stored.lease.as_ref().ok_or(TestError::Missing("lease"))?;
        assert!(lease.matches_token(&claim.token));
        assert_eq!(
            data["lifecycle"]["lease_expires_at"],
            serde_json::json!(lease.expires_at)
        );
        assert_eq!(data["lifecycle"]["attempts"], 0);
        assert_eq!(data["lifecycle"]["current_attempt"], 1);
        assert!(data["lifecycle"]["terminal_reason"].is_null());
        for private in [claim.token.nonce.as_str(), "sidecar-test"] {
            assert!(!data.to_string().contains(private));
            assert!(!after.text.contains(private));
        }
        assert_eq!(
            fx.jobs.get(&work_id).map_err(ctx("read after status"))?,
            stored
        );
        for needle in [
            "iteration 2",
            "w-1",
            "scope-a",
            "failed (1 failing",
            "1234 tokens",
            "0.50",
            "not passed",
            "parallel: 3 (provider-capped)",
            "rate limited: 2×",
        ] {
            assert!(
                after.text.contains(needle),
                "{needle} missing in:\n{}",
                after.text
            );
        }
        let pending = after.text.lines().find(|line| line.contains("w-2 scope"));
        assert!(
            pending.is_some_and(|line| line.ends_with("worker attempts 1/4 — running")),
            "unexpected w-2 line in:\n{}",
            after.text
        );

        let stopped = run_model(
            &WorkDriverStopOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": work_id.as_str(), "reason": "private stop note" }),
        )
        .await
        .map_err(ctx("stop"))?;
        assert!(stopped.text.contains("Stopped"));
        let record = fx.jobs.get(&work_id).map_err(ctx("get"))?;
        assert_eq!(record.job.state, JobState::Cancelled);
        let status = run_model(
            &WorkDriverStatusOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": work_id.as_str() }),
        )
        .await
        .map_err(ctx("status after stop"))?;
        let data = status.data.ok_or(TestError::Missing("status"))?;
        assert_eq!(data["lifecycle"]["terminal_reason"], "stopped");
        assert_eq!(data["lifecycle"]["startup_recovery"], "ineligible");
        assert!(!data.to_string().contains("private stop note"));
        assert!(!status.text.contains("private stop note"));
        let pending = status.text.lines().find(|line| line.contains("w-2 scope"));
        assert!(
            pending.is_some_and(|line| line.ends_with("— no result recorded (job Cancelled)")),
            "unexpected w-2 line in:\n{}",
            status.text
        );

        // A detached worker can miss any in-process cancellation signal.
        // Its old token must remain fenced even after reopening the store.
        let root = fx
            .jobs
            .root()
            .parent()
            .ok_or(TestError::Missing("store root"))?;
        let reopened = JobStore::new(root);
        assert!(matches!(
            reopened.renew(&harw_session_store::RenewalRequest {
                token: claim.token.clone(),
                now: Timestamp::now(),
            }),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        let mut late = state.clone();
        late.iteration += 1;
        assert!(write_state_sidecar(&reopened, &claim.token, &late).is_err());
        assert_eq!(
            read_state_sidecar(&reopened, &work_id).map_err(ctx("retained checkpoint"))?,
            Some(state)
        );
        assert!(matches!(
            reopened.complete(
                &work_id,
                &harw_session_store::CompleteRequest {
                    token: claim.token,
                    completed_at: Timestamp::now(),
                    outcome: JobOutcome::Blocked {
                        reason: "late question".into(),
                    },
                },
            ),
            Err(SessionStoreError::JobAlreadyTerminal { .. })
        ));
        assert_eq!(
            reopened.get(&work_id).map_err(ctx("after late worker"))?,
            record
        );

        // Once stopped, a new run on the same goal may start.
        run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue after stop"))?;
        Ok(())
    }

    #[tokio::test]
    async fn stop_after_worker_escalation_fences_a_delayed_approval() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let admitted = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue"))?;
        let id = job_id_of(&admitted)?;
        let claim = fx
            .jobs
            .claim(
                &id,
                &harw_session_store::ClaimRequest {
                    worker_id: "driver".into(),
                    now: Timestamp::now(),
                    lease_ttl: SignedDuration::from_secs(60),
                },
            )
            .map_err(ctx("claim"))?;
        fx.jobs
            .complete(
                &id,
                &harw_session_store::CompleteRequest {
                    token: claim.token,
                    completed_at: Timestamp::now(),
                    outcome: JobOutcome::Blocked {
                        reason: "operator input".into(),
                    },
                },
            )
            .map_err(ctx("park"))?;
        let blocked = fx.jobs.get(&id).map_err(ctx("blocked"))?;
        let query = serde_json::json!({ "job_id": id.as_str() });
        let result = run_model(&WorkDriverStopOperation, &fx.ctx, query.clone())
            .await
            .map_err(ctx("stop parked driver"))?;
        let data = result.data.ok_or(TestError::Missing("stop result"))?;
        assert_eq!(data["previous_state"], serde_json::json!(JobState::Blocked));
        let stopped = fx.jobs.get(&id).map_err(ctx("stopped"))?;
        assert_eq!(stopped.revision, blocked.revision + 1);
        assert_eq!(stopped.job.state, JobState::Cancelled);
        assert_eq!(terminal_reason(&stopped), Some("stopped"));
        assert!(matches!(
            fx.jobs.unblock(
                &id,
                Timestamp::now(),
                stopped.scope.submitter().clone(),
                None
            ),
            Err(SessionStoreError::JobNotBlocked { .. })
        ));
        assert!(matches!(
            run_model(&WorkDriverStopOperation, &fx.ctx, query).await,
            Err(OpError::Execution(_))
        ));
        assert_eq!(
            fx.jobs.get(&id).map_err(ctx("after delayed approval"))?,
            stopped
        );
        Ok(())
    }

    #[tokio::test]
    async fn stop_refuses_a_job_of_another_kind() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let now = Timestamp::now();
        let job = Job::new(
            WorkId::from_str("plain-job"),
            JobKind::Worker,
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        fx.jobs
            .admit(&StoredJob {
                job,
                scope: JobScope::new(
                    TenantId::from_str("test-tenant"),
                    WorkspaceId::from_str("ws"),
                    ApprovalActor::Operator { id: "t".to_owned() },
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
            .map_err(ctx("admit"))?;
        let result = run_model(
            &WorkDriverStopOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": "plain-job" }),
        )
        .await;
        assert!(
            matches!(result, Err(OpError::InvalidArguments(ref message)) if message.contains("not a work_driver job")),
            "expected InvalidArguments, got {result:?}"
        );
        let record = fx
            .jobs
            .get(&WorkId::from_str("plain-job"))
            .map_err(ctx("get"))?;
        assert_eq!(record.job.state, JobState::Pending, "foreign job untouched");
        Ok(())
    }

    // ── New fields (effective_parallel, rate_limited, tenant) ──────────────

    #[test]
    fn old_sidecar_json_without_the_new_fields_still_loads() -> TestResult {
        // A sidecar as `write_state_sidecar` would have written it before
        // `effective_parallel` and `rate_limited` existed: build a current
        // state and strip the two new keys back out.
        let full = WorkDriverState {
            schema_version: WORK_DRIVER_STATE_SCHEMA_VERSION,
            work_id: WorkId::from_str("w-old"),
            iteration: 1,
            workers: Vec::new(),
            verification: VerificationState::NotRun,
            usage: WorkDriverUsage::default(),
            effective_parallel: Some(5),
            rate_limited: 3,
            last_judge: None,
            last_rationale: Vec::new(),
            plan_progress: None,
            paused_lease_epoch: None,
            paused_question: None,
            updated_at: Timestamp::now(),
        };
        let mut value = serde_json::to_value(&full).map_err(ctx("serialize"))?;
        let object = value.as_object_mut().ok_or_else(|| {
            TestError::Unexpected("state did not serialize to an object".to_owned())
        })?;
        object.remove("effective_parallel");
        object.remove("rate_limited");

        let decoded: WorkDriverState =
            serde_json::from_value(value).map_err(ctx("decode old-shaped sidecar JSON"))?;
        assert_eq!(decoded.work_id, full.work_id);
        assert_eq!(decoded.iteration, 1);
        assert_eq!(decoded.paused_lease_epoch, None);
        assert_eq!(decoded.paused_question, None);
        assert_eq!(
            decoded.effective_parallel, None,
            "old sidecars have no cap on record"
        );
        assert_eq!(decoded.rate_limited, 0, "old sidecars saw no 429 counter");
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_records_the_callers_tenant() -> TestResult {
        let fx = fixture_scoped(GoalStatus::Active, Some("tenant-a"), Some("tenant-a"))?;
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue as tenant-a"))?;
        let work_id = job_id_of(&output)?;
        let record = fx.jobs.get(&work_id).map_err(ctx("get job"))?;
        let input = WorkDriverJobInput::from_job(&record).map_err(ctx("decode input"))?;
        assert_eq!(input.tenant, Some(TenantId::from_str("tenant-a")));

        // An unscoped caller on an untenanted goal stamps no tenant.
        let unscoped = fixture_scoped(GoalStatus::Active, None, None)?;
        let unscoped_output = run_model(
            &WorkDriverEnqueueOperation,
            &unscoped.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue unscoped"))?;
        let unscoped_work_id = job_id_of(&unscoped_output)?;
        let unscoped_record = unscoped
            .jobs
            .get(&unscoped_work_id)
            .map_err(ctx("get job"))?;
        let unscoped_input =
            WorkDriverJobInput::from_job(&unscoped_record).map_err(ctx("decode input"))?;
        assert_eq!(unscoped_input.tenant, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_scoped_caller_cannot_enqueue_on_a_foreign_tenants_goal() -> TestResult {
        // Reference: the same goal id, but no goal exists at all for an
        // unrelated tenant — this is the "unknown goal" error shape.
        let missing = fixture_scoped(GoalStatus::Active, None, Some("tenant-b"))?;
        let reference = run_model(
            &WorkDriverEnqueueOperation,
            &missing.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await;

        // A goal that belongs to tenant-a, approached by a tenant-b caller.
        let foreign = fixture_scoped(GoalStatus::Active, Some("tenant-a"), Some("tenant-b"))?;
        let result = run_model(
            &WorkDriverEnqueueOperation,
            &foreign.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await;

        assert!(
            matches!(result, Err(OpError::InvalidArguments(ref message)) if message.contains("unknown goal")),
            "expected InvalidArguments(unknown goal), got {result:?}"
        );
        assert_eq!(
            format!("{result:?}"),
            format!("{reference:?}"),
            "a foreign goal must fail exactly like a missing one"
        );
        let page = foreign
            .jobs
            .list(&JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(
            page.jobs.is_empty(),
            "no job may be admitted against a foreign goal"
        );
        Ok(())
    }

    /// A `Ready` work_driver job for `tenant` driving `goal_id`, admitted
    /// directly into a `JobStore` (bypassing `work_driver.enqueue` itself) —
    /// used to simulate a foreign tenant's already-active run.
    fn foreign_active_job(id: &str, tenant: &str, goal_id: &str) -> StoredJob {
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::from_str(id),
            JobKind::Custom(WORK_DRIVER_JOB_KIND.to_owned()),
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        job.state = JobState::Ready;
        StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str(tenant),
                WorkspaceId::from_str("ws"),
                ApprovalActor::Operator {
                    id: "test-operator".to_owned(),
                },
            ),
            input: serde_json::json!({ "goal_id": goal_id }),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        }
    }

    #[test]
    fn hosted_work_only_accepts_the_first_unchanged_durable_claim() -> TestResult {
        use harw_session_store::job_store::{ClaimRequest, RenewalRequest};
        let fx = fixture(true, GoalStatus::Active)?;
        let ready = foreign_active_job("direct-work", "test-tenant", GOAL);
        fx.jobs.admit(&ready).map_err(ctx("admit"))?;
        let request = ClaimRequest {
            worker_id: "worker".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        let claim = fx
            .jobs
            .claim_exact(&ready, &request)
            .map_err(ctx("claim"))?;
        let read = || fx.jobs.get(&ready.job.id).map_err(ctx("claim read"));
        let first = read()?;
        let admits =
            |row: &StoredJob| approved_work::first_claim(&ready, row, &claim, Timestamp::now());
        assert!(admits(&first));
        assert!(!approved_work::first_claim(
            &ready,
            &first,
            &claim,
            claim.lease.expires_at
        ));
        let mut changed = first.clone();
        changed.input["goal_id"] = serde_json::json!("other");
        assert!(!admits(&changed));
        fx.jobs
            .renew(&RenewalRequest {
                token: claim.token.clone(),
                now: Timestamp::now(),
            })
            .map_err(ctx("renew"))?;
        assert!(!admits(&read()?));
        assert_eq!(read()?.job.state, JobState::Running);
        Ok(())
    }

    #[test]
    fn activity_only_projects_jobs_allowed_by_the_local_launch_authority() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            "test-operator",
            IngressSurface::Tui,
            PermissionTier::Operator,
        );
        let workspace = fx.ctx.sandbox().workspace();
        let ordinary = foreign_active_job("ordinary-activity", workspace.tenant().as_str(), GOAL);
        let mut personal =
            foreign_active_job("personal-activity", workspace.tenant().as_str(), GOAL);
        personal.job.updated_at = ordinary
            .job
            .updated_at
            .checked_add(SignedDuration::from_secs(1))
            .map_err(ctx("activity timestamps"))?;
        fx.jobs.admit(&ordinary).map_err(ctx("ordinary job"))?;
        fx.jobs.admit(&personal).map_err(ctx("personal job"))?;

        let latest = latest_owned_activity(&fx.jobs, &principal, workspace)
            .map_err(ctx("unfiltered activity"))?
            .ok_or(TestError::Missing("unfiltered activity"))?;
        assert_eq!(latest.work_id, personal.job.id);
        let filtered = latest_owned_activity_matching(&fx.jobs, &principal, workspace, |id| {
            id == &ordinary.job.id
        })
        .map_err(ctx("ordinary activity"))?
        .ok_or(TestError::Missing("ordinary activity"))?;
        assert_eq!(filtered.work_id, ordinary.job.id);
        assert!(
            latest_owned_activity_matching(&fx.jobs, &principal, workspace, |_| false)
                .map_err(ctx("empty activity"))?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_runs_keep_exclusion_but_only_disclose_visible_ids() -> TestResult {
        for plan in [false, true] {
            for hidden in [false, true] {
                let fx = fixture(true, GoalStatus::Active)?;
                let workspace = fx.ctx.sandbox().workspace();
                let target = WorkDriverPlanTarget {
                    plan_id: "p-duplicate".to_owned(),
                    plan_revision: 3,
                };
                let id = if plan {
                    plan_proposal_id(workspace, &target)
                } else {
                    proposal_id(workspace, GOAL, 1, None)
                }
                .map_err(ctx("proposal ID"))?;
                let mut existing =
                    foreign_active_job(id.as_str(), workspace.tenant().as_str(), GOAL);
                let mut args = serde_json::json!({ "goal_id": GOAL });
                if plan {
                    // A Goal must not start a second driver on an independent Plan.
                    args["plan_id"] = serde_json::json!(target.plan_id);
                    existing.input = serde_json::json!({ "target": target });
                }
                let competing = existing.clone();
                if hidden {
                    // Same tenant and workspace, but the prepared launch was lost.
                    existing.input[ADMITTED_LAUNCH] =
                        serde_json::json!(ContentDigest::of(b"missing launch"));
                }
                fx.jobs.admit(&existing).map_err(ctx("existing job"))?;
                assert_eq!(
                    load_driver_job(&fx.ctx, &fx.jobs, Some(id.as_str())).is_err(),
                    hidden
                );

                let result = run_model(&WorkDriverEnqueueOperation, &fx.ctx, args).await;
                let Err(OpError::Execution(message)) = result else {
                    return Err(TestError::Missing("active run conflict"));
                };
                // Plan conflicts have always used a generic message.
                assert_eq!(message.contains(id.as_str()), !hidden && !plan);
                assert_eq!(message.contains("work_driver.stop"), !hidden && !plan);

                // Race past discovery into the shared atomic admission path.
                let Err(OpError::Execution(message)) =
                    admit_driver_job(&fx.ctx, &fx.jobs, competing, None)
                else {
                    return Err(TestError::Missing("duplicate proposal conflict"));
                };
                assert_eq!(message.contains(id.as_str()), !hidden);
                let page = fx
                    .jobs
                    .list(&JobListQuery::default())
                    .map_err(ctx("jobs"))?;
                assert_eq!(page.jobs, vec![existing]);
            }
        }
        Ok(())
    }

    /// H12 regression for the active-run guard: a same-named goal of a
    /// foreign tenant must neither block a scoped caller's own run nor leak
    /// the foreign job's id — the same rule `load_driver_job` already
    /// applies to single-job reads (see module docs, `Job kind and payload`).
    #[tokio::test]
    async fn a_same_named_goal_of_a_foreign_tenant_does_not_block_or_leak() -> TestResult {
        // tenant-a already drives its own goal `GOAL`, admitted directly
        // (not through `enqueue`, which would itself be scoped to tenant-a).
        let fx = fixture_scoped(GoalStatus::Active, Some("tenant-b"), Some("tenant-b"))?;
        let foreign_id = "job-tenant-a-active-run";
        fx.jobs
            .admit(&foreign_active_job(foreign_id, "tenant-a", GOAL))
            .map_err(ctx("admit tenant-a's active run"))?;

        // tenant-b's own, unrelated goal happens to share the same id.
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue must not be blocked by a foreign tenant's run"))?;

        let rendered = format!("{output:?}");
        assert!(
            !rendered.contains(foreign_id),
            "response must not leak the foreign tenant's job id: {rendered}"
        );
        Ok(())
    }

    /// An unscoped caller still cannot start a second driver for this goal.
    /// The other tenant's ID is outside the bound workspace of status/stop.
    #[tokio::test]
    async fn an_unscoped_caller_is_still_blocked_by_any_tenants_active_run() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let existing_id = "job-tenant-x-active-run";
        fx.jobs
            .admit(&foreign_active_job(existing_id, "tenant-x", GOAL))
            .map_err(ctx("admit tenant-x's active run"))?;

        let result = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await;
        assert!(
            matches!(result, Err(OpError::Execution(ref message))
                if message.contains("active WorkDriver run")
                    && !message.contains(existing_id)
                    && !message.contains("work_driver.stop")),
            "expected an active-run refusal without a foreign ID, got {result:?}"
        );
        Ok(())
    }

    // ── work_driver.report (R18 D-E) ─────────────────────────────────────

    use harw_plan_bridge::{WORK_DRIVER_REPORT_TOOL, WorkerReport, WorkerReportStatus};

    fn recorded_text(output: &harw_tools::ToolOutput) -> TestResult<&str> {
        match output {
            harw_tools::ToolOutput::Text { content } => Ok(content.as_str()),
            other => Err(TestError::Unexpected(format!(
                "expected a recorded report, got {other:?}"
            ))),
        }
    }

    fn rejection(output: &harw_tools::ToolOutput) -> TestResult<&str> {
        match output {
            harw_tools::ToolOutput::Error { message } => Ok(message.as_str()),
            other => Err(TestError::Unexpected(format!(
                "expected a tool error, got {other:?}"
            ))),
        }
    }

    /// WD-01: a valid report call is recorded and becomes exactly
    /// `WorkerReport::into_summary`.
    #[test]
    fn wd01_a_valid_report_is_recorded_and_summarised() -> TestResult {
        let slot = WorkerReportSlot::new();
        let arguments = serde_json::json!({
            "status": "done",
            "criteria_addressed": [1, 0],
            "changed_paths": ["src/a.rs"],
            "summary": "a fertig",
        });
        let output = record_worker_report(&slot, 2, arguments.clone());
        assert!(recorded_text(&output)?.contains("status done"));
        let report = slot.take().ok_or(TestError::Missing("recorded report"))?;
        let expected: WorkerReport = serde_json::from_value(arguments).map_err(ctx("decode"))?;
        assert_eq!(report, expected);
        let summary = report.into_summary();
        assert_eq!(summary.outcome, harw_plan_bridge::WorkerOutcome::Done);
        assert_eq!(summary.artifacts, vec!["src/a.rs".to_owned()]);
        assert_eq!(summary.criteria_addressed, vec![0, 1]);
        assert!(slot.take().is_none(), "take empties the slot");
        Ok(())
    }

    /// WD-03: an invalid report is a tool error to the worker and is not
    /// recorded.
    #[test]
    fn wd03_an_invalid_report_is_a_tool_error_and_not_counted() -> TestResult {
        let slot = WorkerReportSlot::new();
        for (arguments, needle) in [
            (
                serde_json::json!({ "status": "blocked", "summary": "s" }),
                "blocker",
            ),
            (
                serde_json::json!({ "status": "done", "summary": "s", "criteria_addressed": [2] }),
                "out of range",
            ),
            (
                serde_json::json!({ "status": "done", "summary": "s", "changed_paths": ["../x"] }),
                "../x",
            ),
            (
                serde_json::json!({ "status": "done", "summary": " " }),
                "summary is empty",
            ),
            (
                serde_json::json!({ "status": "done", "summary": "s", "outcome": "done" }),
                "invalid arguments",
            ),
            (
                serde_json::json!({ "status": "finished", "summary": "s" }),
                "invalid arguments",
            ),
            (serde_json::json!("done"), "invalid arguments"),
        ] {
            let output = record_worker_report(&slot, 2, arguments.clone());
            let message = rejection(&output)?;
            assert!(message.contains(needle), "{arguments}: {message}");
            assert!(message.contains("nothing was recorded"), "{message}");
            assert!(slot.take().is_none(), "{arguments} must not be recorded");
        }
        Ok(())
    }

    /// WD-04: the last valid report of the turn wins; a later invalid one
    /// does not replace it. A top-level `null` counts as absent.
    #[test]
    fn wd04_the_last_valid_report_of_the_turn_wins() -> TestResult {
        let slot = WorkerReportSlot::new();
        recorded_text(&record_worker_report(
            &slot,
            1,
            serde_json::json!({ "status": "partial", "summary": "erst halb" }),
        ))?;
        recorded_text(&record_worker_report(
            &slot,
            1,
            serde_json::json!({ "status": "done", "summary": "fertig", "blockers": null }),
        ))?;
        rejection(&record_worker_report(
            &slot,
            1,
            serde_json::json!({ "status": "failed", "summary": "" }),
        ))?;
        let report = slot.take().ok_or(TestError::Missing("recorded report"))?;
        assert_eq!(report.status, WorkerReportStatus::Done);
        assert_eq!(report.summary, "fertig");
        Ok(())
    }

    #[test]
    fn the_report_tool_serves_exactly_one_non_strict_tool() -> TestResult {
        use harw_extension_api::ToolProvider as _;
        let provider = WorkerReportToolProvider::new(Arc::new(WorkerReportSlot::new()), 3);
        let tools = provider.tools();
        let [harw_tools::ToolSpec::Function(spec)] = tools.as_slice() else {
            return Err(TestError::Unexpected(format!("{tools:?}")));
        };
        assert_eq!(spec.name.as_str(), WORK_DRIVER_REPORT_TOOL);
        assert!(!spec.strict);
        assert!(spec.description.contains("3 acceptance criteria"));
        assert_eq!(
            spec.parameters.required,
            Some(vec!["status".to_owned(), "summary".to_owned()])
        );
        let schema = serde_json::to_value(&spec.parameters).map_err(ctx("schema"))?;
        let reference = WorkerReport::input_schema();
        let keys = |value: &serde_json::Value| -> std::collections::BTreeSet<String> {
            value["properties"]
                .as_object()
                .map(|map| map.keys().cloned().collect())
                .unwrap_or_default()
        };
        assert_eq!(keys(&schema), keys(&reference));
        assert_eq!(
            schema["properties"]["status"]["enum"],
            reference["properties"]["status"]["enum"]
        );
        assert!(
            provider
                .executor(&harw_tools::ToolName::new(WORK_DRIVER_REPORT_TOOL))
                .is_some()
        );
        assert!(
            provider
                .executor(&harw_tools::ToolName::new("work_driver.enqueue"))
                .is_none()
        );
        Ok(())
    }

    /// WD-05: `work_driver.report` is offered by no registry profile and by no
    /// operation — only the job worker registers it, for WorkDriver worker
    /// turns.
    #[test]
    fn wd05_the_report_tool_is_not_offered_outside_work_driver_workers() {
        use harw_registry_defaults::profile::RegistryProfile;
        for profile in RegistryProfile::ALL {
            assert!(
                !profile
                    .registered_tool_names()
                    .contains(&WORK_DRIVER_REPORT_TOOL),
                "{profile:?} must not carry {WORK_DRIVER_REPORT_TOOL}"
            );
        }
        let mut registry = harw_operations::registry::OperationRegistry::new();
        crate::register_all(&mut registry);
        let _registered = crate::register_work_driver_tools(
            &mut registry,
            &harw_plan::PlanToolConfig::enabled_defaults(),
        );
        assert!(registry.find_by_name(WORK_DRIVER_REPORT_TOOL).is_none());
    }

    // ── UIA caller (R18 F6) ──────────────────────────────────────────────

    #[test]
    fn the_uia_caller_uses_its_own_section_or_the_default_spec() {
        let default = WorkDriverCaller::for_uia(None);
        assert_eq!(default.role, UIA_WORK_DRIVER_ROLE);
        assert_eq!(default.spec, WorkDriverCaller::uia_default_spec());
        assert_eq!(
            default.spec.worker_role,
            harw_plan_bridge::DEFAULT_WORKER_ROLE
        );
        assert!(default.spec.stall_iterations <= default.spec.max_iterations);
        let configured = WorkDriverCaller::for_uia(Some(&spec()));
        assert_eq!(configured.spec, spec());
        assert_eq!(configured.role, UIA_WORK_DRIVER_ROLE);
    }

    /// WD-06: the UIA's `work_driver.enqueue` requires approval on every
    /// surface and admits a job with the UIA caller spec.
    #[tokio::test]
    async fn wd06_uia_enqueue_requires_approval_and_uses_the_uia_spec() -> TestResult {
        use harw_operations::{ApprovalPolicy, Surface};
        let surfaces = &WorkDriverEnqueueOperation.meta().surfaces;
        assert!(
            surfaces.iter().any(|surface| matches!(
                surface,
                Surface::ModelTool {
                    approval: ApprovalPolicy::Always,
                    ..
                }
            )),
            "model surface must always ask: {surfaces:?}"
        );
        assert!(
            !surfaces.iter().any(|surface| matches!(
                surface,
                Surface::ModelTool {
                    approval: ApprovalPolicy::None,
                    ..
                }
            )),
            "no model surface may skip the approval"
        );

        let fx = fixture_with(Some(WorkDriverCaller::for_uia(None)), GoalStatus::Active)?;
        let output = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({ "goal_id": GOAL }),
        )
        .await
        .map_err(ctx("enqueue as the UIA"))?;
        let work_id = job_id_of(&output)?;
        let record = fx.jobs.get(&work_id).map_err(ctx("get job"))?;
        let input = WorkDriverJobInput::from_job(&record).map_err(ctx("decode input"))?;
        assert_eq!(input.orchestrator_role, UIA_WORK_DRIVER_ROLE);
        assert_eq!(input.spec, WorkDriverCaller::uia_default_spec());
        assert_eq!(record.job.budget.max_tokens, None);
        assert_eq!(record.job.budget.max_wall, None);
        let status = run_model(
            &WorkDriverStatusOperation,
            &fx.ctx,
            serde_json::json!({ "job_id": work_id.as_str() }),
        )
        .await
        .map_err(ctx("status with inherited budgets"))?;
        assert!(status.text.contains("2000000 tokens, 14400 seconds"));

        // Overrides narrow the UIA spec like any other caller's.
        let widened = run_model(
            &WorkDriverEnqueueOperation,
            &fx.ctx,
            serde_json::json!({
                "goal_id": GOAL,
                "overrides": { "max_iterations": WorkDriverSpec::DEFAULT_MAX_ITERATIONS + 1 }
            }),
        )
        .await;
        assert!(
            matches!(widened, Err(OpError::InvalidArguments(_))),
            "{widened:?}"
        );
        Ok(())
    }

    #[test]
    fn team_steps_are_ready_unassigned_and_read_only() {
        use harw_plan::testing::{base_node, base_plan, task_ids};

        let step = |id: &str, kind| PlanNode {
            kind,
            status: PlanNodeStatus::Ready,
            write_scope: Vec::new(),
            ..base_node(id)
        };
        let mut done = step("done", PlanNodeKind::Coding);
        done.status = PlanNodeStatus::Completed;
        let mut analysis = step("analysis", PlanNodeKind::Analysis);
        analysis.dependencies = task_ids(["done"]);
        let verification = step("verification", PlanNodeKind::Verification);
        let mut draft = step("draft", PlanNodeKind::Analysis);
        draft.status = PlanNodeStatus::Draft;
        let mut waiting = step("waiting", PlanNodeKind::Analysis);
        waiting.dependencies = task_ids(["analysis"]);
        let mut assigned = step("assigned", PlanNodeKind::Analysis);
        assigned.assignment = Some(harw_plan::Assignment {
            worker: "worker".to_owned(),
            attempt: 1,
            job: None,
        });
        let mut writing = step("writing", PlanNodeKind::Analysis);
        writing.write_scope = harw_plan::testing::scopes(["src/lib.rs"]);
        let mut plan = base_plan();
        plan.nodes = vec![
            done,
            analysis,
            verification,
            draft,
            waiting,
            assigned,
            writing,
            step("coding", PlanNodeKind::Coding),
        ];
        let ready: Vec<_> = work_driver_team_ready_nodes(&plan)
            .into_iter()
            .map(|node| node.id.clone())
            .collect();
        assert_eq!(ready, task_ids(["analysis", "verification"]));
        assert!(work_driver_plan_only_ready_nodes(&plan).is_empty());
    }

    // -- Released project memory ---------------------------------------------

    use crate::memory_job::released_fixture::Released;
    use crate::memory_job::{RELEASED_SOURCE_JOB_KIND, is_released_source_kind};

    /// A context of the reading project with the profile ledger, an active
    /// goal and `principal`. `host` adds the launch filter of a local host.
    fn reading_context(
        released: &Released,
        jobs: &Arc<JobStore>,
        principal: PrincipalKind,
        host: bool,
    ) -> TestResult<OpContext> {
        let goals: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        goals
            .apply(
                GoalAction::Set {
                    goal: actionable_goal(GoalStatus::Active),
                },
                "human:test",
            )
            .map_err(ctx("set goal"))?;
        let sandbox = crate::knowledge_test_support::op_context(ServiceMap::new())?
            .sandbox()
            .clone();
        let sandbox = SandboxSpec::from_resolved(
            sandbox.workspace().clone(), PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let mut services = ServiceMap::new();
        services.insert(released.context()?);
        services.insert(Arc::clone(jobs));
        services.insert(goals);
        services.insert(PlanToolConfig::enabled_defaults());
        services.insert(Principal::trusted_ingress(
            principal,
            "test-operator",
            IngressSurface::Cli,
            PermissionTier::Operator,
        ));
        services.insert(Arc::new(WorkDriverCaller {
            role: "work-orchestrator".to_owned(),
            spec: spec(),
        }));
        if host {
            services.insert(Arc::new(WorkDriverLaunchScope::new(
                sandbox.workspace().clone(),
                Arc::new(|_, _| true),
            )));
        }
        Ok(OpContext::new(
            SessionId::new(),
            TurnId::new(),
            sandbox,
            services,
        ))
    }

    #[tokio::test]
    async fn a_reading_session_starts_a_wrapped_run_that_stays_observable() -> TestResult {
        let released = Released::new()?;
        let jobs = released.jobs();
        let op = reading_context(&released, &jobs, PrincipalKind::Model, false)?;
        released.read(&released.source.record, op.session_id().as_str())?;
        let enqueue = serde_json::json!({ "goal_id": GOAL });
        let output = run_model(&WorkDriverEnqueueOperation, &op, enqueue.clone())
            .await
            .map_err(ctx("enqueue"))?;
        let id = job_id_of(&output)?;
        let stored = jobs.get(&id).map_err(ctx("job"))?;
        assert!(is_released_source_kind(&stored.job.kind));
        assert!(is_work_driver_job(&stored));
        assert!(!has_admitted_launch(&stored));
        assert!(admitted_launch_matches(&stored, None));
        let input = WorkDriverJobInput::from_job(&stored).map_err(ctx("input"))?;
        assert_eq!(input.goal_id, GOAL);
        assert!(matches!(
            WorkDriverRunInput::from_job(&stored),
            Ok(WorkDriverRunInput::Goal(_))
        ));

        let again = run_model(&WorkDriverEnqueueOperation, &op, enqueue).await;
        assert!(matches!(again, Err(OpError::Execution(_))), "{again:?}");
        let by_id = serde_json::json!({ "job_id": id.as_str() });
        let status = run_model(&WorkDriverStatusOperation, &op, by_id.clone())
            .await
            .map_err(ctx("status"))?;
        let data = status.data.ok_or(TestError::Missing("status"))?;
        assert_eq!(data["input"]["goal_id"], GOAL);
        run_model(&WorkDriverStopOperation, &op, by_id)
            .await
            .map_err(ctx("stop"))?;
        assert_eq!(
            jobs.get(&id).map_err(ctx("stopped job"))?.job.state,
            JobState::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn released_status_requires_the_original_session_and_current_reader_epoch() -> TestResult {
        let released = Released::new()?;
        let jobs = released.jobs();
        let original = reading_context(&released, &jobs, PrincipalKind::Model, false)?;
        let other = reading_context(&released, &jobs, PrincipalKind::Model, false)?;
        for session in [&original, &other] {
            released.read(&released.source.record, session.session_id().as_str())?;
        }
        let reply = run_model(&WorkDriverEnqueueOperation, &original,
            serde_json::json!({"goal_id": GOAL})).await.map_err(ctx("enqueue"))?;
        let id = job_id_of(&reply)?;
        let row = jobs.get(&id).map_err(ctx("job"))?;
        assert!(observations::reader_current(&original, &jobs, &row).is_some());
        assert!(observations::reader_current(&other, &jobs, &row).is_none());
        let mut changed = row.clone();
        changed.input["driver_origin"] = serde_json::Value::Null;
        assert!(effective_job(&changed).is_err());
        let mut revoked = row.clone();
        revoked.input["sources"][0]["epoch"] = serde_json::json!(u64::MAX);
        assert!(observations::reader_current(&original, &jobs, &revoked).is_none());
        let by_id = serde_json::json!({"job_id":id.as_str()});
        assert!(run_model(&WorkDriverStatusOperation, &other, by_id.clone()).await.is_err());
        released.deselect(&released.source.record.id)?;
        assert!(run_model(&WorkDriverStatusOperation, &original, by_id).await.is_err());
        Ok(())
    }

    #[test]
    fn a_session_without_released_reads_admits_the_plain_run() -> TestResult {
        let released = Released::new()?;
        let jobs = released.jobs();
        let op = reading_context(&released, &jobs, PrincipalKind::Model, false)?;
        let record = foreign_active_job("plain-run", "test-tenant", GOAL);
        admit_driver_job(&op, &jobs, record.clone(), None).map_err(ctx("admit"))?;
        assert_eq!(jobs.get(&record.job.id).map_err(ctx("job"))?, record);
        Ok(())
    }

    #[test]
    fn an_ended_release_admits_nothing() -> TestResult {
        let released = Released::new()?;
        let jobs = released.jobs();
        // The reader entry outlives the choice of the source.
        released.deselect(&released.source.record.id)?;
        let op = reading_context(&released, &jobs, PrincipalKind::Model, false)?;
        released.read(&released.source.record, op.session_id().as_str())?;
        let record = foreign_active_job("ended-run", "test-tenant", GOAL);
        let refused = admit_driver_job(&op, &jobs, record.clone(), None);
        assert!(
            matches!(refused, Err(OpError::NotAvailable(_))),
            "{refused:?}"
        );
        assert!(jobs.get(&record.job.id).is_err());
        Ok(())
    }

    #[test]
    fn a_prepared_launch_is_pinned_inside_and_a_personal_one_is_never_wrapped() -> TestResult {
        for (binding, wrapped) in [(vec![7_u8; 32], true), (vec![7_u8; 64], false)] {
            let released = Released::new()?;
            let jobs = released.jobs();
            let op = reading_context(&released, &jobs, PrincipalKind::Human, true)?;
            released.read(&released.source.record, op.session_id().as_str())?;
            let id = proposal_id(op.sandbox().workspace(), GOAL, 1, None)
                .map_err(ctx("proposal ID"))?;
            let launches = jobs
                .root()
                .join(harw_session_store::job_store::WORK_DRIVER_LAUNCHES);
            std::fs::create_dir_all(&launches).map_err(ctx("launches"))?;
            std::fs::write(launches.join(format!("{}.json", id.as_str())), &binding)
                .map_err(ctx("launch binding"))?;

            let record = foreign_active_job(id.as_str(), "test-tenant", GOAL);
            let admitted = admit_driver_job(&op, &jobs, record, None);
            if wrapped {
                admitted.map_err(ctx("admit"))?;
                let stored = jobs.get(&id).map_err(ctx("job"))?;
                assert!(is_released_source_kind(&stored.job.kind));
                assert!(stored.input.get(ADMITTED_LAUNCH).is_none());
                assert!(has_admitted_launch(&stored));
                assert!(admitted_launch_matches(
                    &stored,
                    Some(ContentDigest::of(&binding))
                ));
                assert!(!admitted_launch_matches(&stored, None));
            } else {
                assert!(
                    matches!(admitted, Err(OpError::NotAvailable(_))),
                    "{admitted:?}"
                );
                assert!(jobs.get(&id).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn a_malformed_envelope_is_no_work_driver_job() -> TestResult {
        let fx = fixture(true, GoalStatus::Active)?;
        let mut record = foreign_active_job("malformed", "test-tenant", GOAL);
        record.job.kind = JobKind::Custom(RELEASED_SOURCE_JOB_KIND.to_owned());
        assert!(!is_work_driver_job(&record));
        assert!(has_admitted_launch(&record));
        assert!(!admitted_launch_matches(&record, None));
        for error in [
            WorkDriverJobInput::from_job(&record).err(),
            WorkDriverRunInput::from_job(&record).err(),
        ] {
            let error = error.ok_or(TestError::Missing("refused input"))?;
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                crate::memory_job::JobMemoryError::Malformed.to_string()
            );
        }
        fx.jobs.admit(&record).map_err(ctx("admit"))?;
        assert_eq!(
            active_run_for_goal(&fx.ctx, &fx.jobs, GOAL).map_err(ctx("scan"))?,
            None
        );
        Ok(())
    }
}
