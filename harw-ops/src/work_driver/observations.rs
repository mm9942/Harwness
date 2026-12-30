//! Historical observations from the central verifier. Never feed these into
//! goal acceptance, execution authority or a new revision's evidence set.
use super::*;
use harw_job_runtime::AttemptId;
use harw_plan::Goal;
use harw_plan_bridge::native_work_state::{HistoricalCheck, project_command_history};
use harw_plan_bridge::verify_exec::{NativeExpectation, RetainedProcessDisposition};
use harw_plan_bridge::verify_exec::{StepReport, VerifyOutcome, native_command_step_digest};
use harw_session_store::job_store::DriverObservation;

use crate::memory_job::{ReleasedSourceWork, is_released_source_kind};
use harw_plan::{PlanApproval, PlanMeta, task_pin::TaskPin};

/// The only supported purpose here is inspection in the enqueuing session.
/// Store no raw session identifier, transcript, output or learning authority.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReaderOrigin {
    reader: ContentDigest,
    goal: Option<GoalPin>,
}

pub(crate) fn decode_origin<'de, D: serde::Deserializer<'de>>(d: D)
    -> Result<Option<ReaderOrigin>, D::Error>
{
    ReaderOrigin::deserialize(d).map(Some)
}

fn reader_binding(ctx: &OpContext, jobs: &JobStore, row: &StoredJob, work: &ReleasedSourceWork,
    goal: Option<&GoalPin>) -> Option<ContentDigest>
{
    let principal = crate::plan::require_principal(ctx).ok()?;
    let scope = crate::project_memory::resolve(ctx).ok()??;
    if !scope.owns_ledger(jobs) || !ctx.sandbox().permissions().contains(Permission::ReadWorkspace)
        || work.work_kind != WORK_DRIVER_JOB_KIND { return None; }
    scope.check_current().ok()?;
    let (reader, sources) = released_sources_of(scope.home(), ctx.session_id().as_str()).ok()??;
    if reader != work.reader || sources.len() != work.sources.len()
        || !sources.iter().all(|source| work.sources.contains(source))
    { return None; }
    let bytes = serde_json::to_vec(&("harw.work-driver.reader/v1", ctx.session_id(), principal,
        ctx.tenant(), &row.job.id, &row.scope, row.submitted_at, &work.reader, &work.sources,
        &work.input, goal)).ok()?;
    scope.check_current().ok()?;
    Some(ContentDigest::of(&bytes))
}

pub(super) fn stamp_reader(ctx: &OpContext, jobs: &JobStore, row: &mut StoredJob,
    original: Option<&Goal>) -> Option<()>
{
    let (_, Some(work)) = effective_job(row).ok()? else { return None };
    if work.driver_origin.is_some() { return None; }
    let goal = match original {
        Some(g) => Some(GoalPin { id: g.id.as_str().into(), revision: g.revision, contract: contract(g)? }),
        None => None,
    };
    let reader = reader_binding(ctx, jobs, row, &work, goal.as_ref())?;
    row.input["driver_origin"] = serde_json::to_value(ReaderOrigin { reader, goal }).ok()?;
    reader_current(ctx, jobs, row)
}

pub(super) fn reader_current(ctx: &OpContext, jobs: &JobStore, row: &StoredJob) -> Option<()> {
    if !is_released_source_kind(&row.job.kind) { return Some(()); }
    let (_, Some(work)) = effective_job(row).ok()? else { return None };
    let origin = work.driver_origin.as_ref()?;
    (origin.reader == reader_binding(ctx, jobs, row, &work, origin.goal.as_ref())?).then_some(())
}

/// Structural projection for JobStore. A release must independently be live
/// at the CLI producer and the inspecting operation before and after access.
pub fn effective_driver(row: &StoredJob) -> Option<StoredJob> {
    let (inner, wrapper) = effective_job(row).ok()?;
    if !matches!(&inner.job.kind, JobKind::Custom(name) if name == WORK_DRIVER_JOB_KIND) {
        return None;
    }
    let input = WorkDriverRunInput::from_job(row).ok()?;
    if let Some(work) = wrapper {
        let WorkDriverRunInput::Goal(input) = input else { return None };
        let pin = work.driver_origin?.goal?;
        let plan = input.admitted_plan.as_ref()?;
        if input.schema_version != WORK_DRIVER_INPUT_SCHEMA_VERSION
            || pin.revision == 0 || pin.id != input.goal_id
            || input.tenant.as_ref() != Some(row.scope.tenant())
            || input.plan_id.as_ref() != Some(&plan.plan_id)
            || input.plan_revision != Some(plan.plan_revision)
            || input.prerequisites.is_some()
            || !matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == &input.requested_by)
        { return None; }
    }
    Some(inner.into_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalPin {
    id: String,
    revision: u64,
    contract: ContentDigest,
}

fn contract(goal: &Goal) -> Option<ContentDigest> {
    // Binding and evidence revisions can advance. The original objective,
    // boundaries and ordered obligations must still be exactly the same.
    let bytes = serde_json::to_vec(&("harw.driver.goal/v1", &goal.id, goal.created_at,
        &goal.tenant, &goal.statement, &goal.non_goals, &goal.invariants,
        &goal.acceptance_criteria, &goal.constraints, &goal.open_questions)).ok()?;
    Some(ContentDigest::of(&bytes))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind { Criterion, Invariant, Node }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Obligation {
    kind: Kind,
    task: Option<TaskId>,
    criterion: usize,
    step: usize,
    command: ContentDigest,
    expected: i32,
}

/// Captured twice from the live gate. No deserialization from task arguments.
#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    goal: Option<GoalPin>,
    plan: Option<AdmittedPlanBaseline>,
    obligations: Vec<Obligation>,
    released: Option<(GoalPin, Vec<Option<ContentDigest>>)>,
}

fn add(items: &mut Vec<Obligation>, kind: Kind, task: Option<&TaskId>, criterion: usize,
    checks: &[VerificationStep]) -> Option<()>
{
    for (step, check) in checks.iter().enumerate() {
        let VerificationStep::Command { expect_exit, .. } = check else { continue };
        if items.len() >= 512 { return None; }
        items.push(Obligation { kind: kind.clone(), task: task.cloned(), criterion, step,
            command: native_command_step_digest(check)?, expected: *expect_exit });
    }
    Some(())
}

impl Source {
    /// Stable direct Goal/Plan target commitment, independent of evidence-only
    /// Goal revisions. No released or Plan-only data is eligible. A different
    /// Goal objective, obligations or admitted Plan baseline requires another
    /// declaration; the caller must still check actual live source revisions.
    pub fn job_owned_target_commitment(&self) -> Option<ContentDigest> {
        if self.released.is_some() { return None; }
        let goal = self.goal.as_ref()?;
        let plan = self.plan.as_ref()?;
        Some(ContentDigest::of(&serde_json::to_vec(&(
            "harw.job-owned-command-target/v1", &goal.id, goal.contract, plan, &self.obligations,
        )).ok()?))
    }

    /// The caller checks the admitted job revision and the matching scope.
    /// A plan-only target has no Goal. Never manufacture one from plan prose.
    pub fn capture(goal: Option<&Goal>, plan: Option<&Plan>) -> Option<Self> {
        let mut obligations = Vec::new();
        let pin = if let Some(g) = goal {
            if let Some(p) = plan {
                if p.tenant != g.tenant
                    || p.goal_id.as_ref().is_some_and(|id| id != g.id.as_str())
                    || g.plan_id.as_ref().is_some_and(|id| *id != p.id)
                { return None; }
            }
            for (i, c) in g.acceptance_criteria.iter().enumerate() {
                // Node attribution needs one exact structural match and an
                // explicit reciprocal binding. Goal checks still stand alone.
                let task = if let Some(p) = plan.filter(|p| p.goal_id.as_deref() == Some(g.id.as_str())
                    && g.plan_id.as_ref() == Some(&p.id)) {
                    let key = serde_json::to_value(c).ok()?;
                    let mut matches = p.nodes.iter().flat_map(|node|
                        node.acceptance_criteria.iter().map(move |a| (&node.id, a)))
                        .filter(|(_, other)| serde_json::to_value(other).is_ok_and(|v| v == key));
                    let first = matches.next().map(|(id, _)| id);
                    first.filter(|_| matches.next().is_none())
                } else { None };
                add(&mut obligations, Kind::Criterion, task, i, &c.verification)?;
            }
            for (i, inv) in g.invariants.iter().enumerate() {
                add(&mut obligations, Kind::Invariant, None, i, &inv.verification)?;
            }
            Some(GoalPin { id: g.id.as_str().into(), revision: g.revision, contract: contract(g)? })
        } else {
            let p = plan?;
            if p.goal_id.is_some() { return None; }
            for node in &p.nodes {
                for (i, c) in node.acceptance_criteria.iter().enumerate() {
                    add(&mut obligations, Kind::Node, Some(&node.id), i, &c.verification)?;
                }
            }
            None
        };
        Some(Self { goal: pin, plan: plan.map(AdmittedPlanBaseline::capture).transpose().ok()?,
            obligations, released: None })
    }

    /// Only the worker can bind a live released observation. Resolve the
    /// job's immutable admission independently from the current plan tip.
    pub fn bind_live_release(self, row: &StoredJob, goal: &Goal, plan: &Plan,
        plans: &dyn PlanStore) -> Option<Self> {
        if goal.status != GoalStatus::Active || goal.plan_id.as_ref() != Some(&plan.id)
            || goal.plan_revision != Some(plan.revision)
            || Self::capture(Some(goal), Some(plan))? != self { return None; }
        let admitted = pinned_graph(plans, &row.job.id, self.plan.as_ref()?)?;
        let meta = plans.plan_meta(&plan.id).ok()?;
        self.bind_release(row, &admitted, meta)
    }

    /// Extend a captured source only with the authenticated released reader
    /// and an exact task on the same tenant's confirmed Plan. A project
    /// release authorizes neither a Dream episode nor cross-session learning.
    fn bind_release(mut self, row: &StoredJob, plan: &Plan, meta: PlanMeta) -> Option<Self> {
        effective_driver(row)?;
        let (_, Some(work)) = effective_job(row).ok()? else { return None };
        let origin = work.driver_origin?;
        let goal = self.goal.as_ref()?;
        if !same_goal(Some(goal), origin.goal.as_ref())
            || plan.goal_id.as_deref() != Some(goal.id.as_str())
            || plan.tenant.as_ref() != Some(row.scope.tenant())
            || meta.archived || meta.approval != PlanApproval::Confirmed
            || self.plan.as_ref()? != &AdmittedPlanBaseline::capture(plan).ok()?
        { return None; }
        let input = WorkDriverJobInput::from_job(row).ok()?;
        if self.plan != input.admitted_plan { return None; }
        let mut pins = Vec::with_capacity(self.obligations.len());
        for obligation in &self.obligations {
            let Some(task) = &obligation.task else { pins.push(None); continue };
            let pin = TaskPin::capture(origin.reader, row.scope.tenant(), plan, meta, task).ok()??;
            let node = pin.resolve(&origin.reader, row.scope.tenant(), plan, meta).ok()??;
            if &node.id != task { return None; }
            pins.push(Some(pin.commitment()?));
        }
        self.released = Some((origin.goal?, pins));
        Some(self)
    }

    fn task_commitment(&self, obligation: &Obligation) -> Option<Option<ContentDigest>> {
        let Some((_, pins)) = &self.released else { return Some(None) };
        let index = self.obligations.iter().position(|o| o == obligation)?;
        Some(Some((*pins.get(index)?)?))
    }

    fn unique(&self, digest: ContentDigest, task: Option<&TaskId>) -> Option<&Obligation> {
        let mut found = self.obligations.iter().filter(|o| o.command == digest
            && task.is_none_or(|t| o.kind == Kind::Node && o.task.as_ref() == Some(t)));
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    /// One live, workspace-checked prefix. A skipped or ambiguous check
    /// cannot produce a violation. No aggregate or summary is required.
    pub fn record(&self, steps: &[VerificationStep], report: &StepReport, task: Option<&TaskId>,
        round: u32, append: impl FnOnce(&[u8]) -> Result<(), String>) -> Result<(), String>
    {
        const INVALID: &str = "unbound verification command observation";
        let index = report.index;
        if !harw_plan::goal::coherent_command_expectations(steps)
            || serde_json::to_value(steps.get(index).ok_or(INVALID)?).map_err(|_| INVALID)?
                != serde_json::to_value(&report.step).map_err(|_| INVALID)?
        { return Err(INVALID.into()); }
        let terminal = report.verified_command_terminal().ok_or(INVALID)?;
        let observation = report.native_command_observation().ok_or(INVALID)?;
        let Some(obligation) = self.unique(observation.step, task) else { return Ok(()) };
        let proof = match &report.outcome {
            VerifyOutcome::Passed { evidence }
            | VerifyOutcome::Failed { evidence: Some(evidence), .. } => evidence,
            _ => return Err(INVALID.into()),
        };
        if proof.actor != "runtime:work-driver" || observation.actual_exit != terminal.code
            || obligation.expected != observation.expected_exit
        { return Err(INVALID.into()); }
        let Some(task_pin) = self.task_commitment(obligation) else { return Ok(()) };
        let event = Event { version: if task_pin.is_some() { 2 } else { 1 }, task_pin, goal: self.goal.clone(), plan: self.plan.clone(),
            obligation: obligation.clone(), selected: task.cloned(), round, index,
            job: terminal.job.clone(), attempt: terminal.attempt.clone(), actual: terminal.code,
            completion: terminal.completion_digest(), evidence: observation.evidence, truncated: observation.output_truncated };
        append(&serde_json::to_vec(&event).map_err(|_| INVALID)?)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_pin: Option<ContentDigest>,
    goal: Option<GoalPin>,
    plan: Option<AdmittedPlanBaseline>,
    obligation: Obligation,
    selected: Option<TaskId>,
    round: u32,
    index: usize,
    job: WorkId,
    attempt: AttemptId,
    actual: i32,
    completion: ContentDigest,
    evidence: ContentDigest,
    truncated: bool,
}

fn same_goal(current: Option<&GoalPin>, observed: Option<&GoalPin>) -> bool {
    match (current, observed) {
        (Some(c), Some(o)) => c.id == o.id && c.contract == o.contract && c.revision >= o.revision,
        (None, None) => true,
        _ => false,
    }
}

/// A historical count of distinct admitted command obligations. A later
/// pass never erases a violation. This cannot establish a current effect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub met: usize,
    pub violated: usize,
    pub unknown: usize,
    pub conflicting: usize,
    /// Original command order only. No raw text, paths or model-generated labels.
    pub checks: Vec<HistoricalCheck>,
    pub revision: Option<u64>,
    pub first_failure: Option<(u32, u64, usize, usize)>,
    pub first_source_revision: Option<u64>,
    pub original_goal: Option<String>,
    pub first_goal_revision: Option<u64>,
    pub first_observation: Option<ContentDigest>,
}

// Read the original pinned graph. A successor's current status, new task
// text or new criterion can never stand in for the recorded source.
fn project(history: &[DriverObservation], source: &Source, current: Option<&Plan>,
    mut original: impl FnMut(&AdmittedPlanBaseline) -> Option<Source>) -> Option<Summary>
{
    let mut seen = std::collections::BTreeSet::new();
    let mut observations = Vec::new();
    let mut result = Summary {
        revision: current.map(|p| p.revision.value()),
        original_goal: source.goal.as_ref().map(|g| g.id.clone()),
        ..Summary::default()
    };
    for saved in history {
        let e: Event = serde_json::from_slice(&saved.payload).ok()?;
        if e.version != (if source.released.is_some() { 2 } else { 1 })
            || source.released.as_ref().is_some_and(|(start, _)|
                !same_goal(e.goal.as_ref(), Some(start)))
            || e.task_pin != source.task_commitment(&e.obligation)?
            || e.attempt != harw_job_runtime::coordinator::attempt_id_for(&e.job, 1).ok()?
            || !same_goal(source.goal.as_ref(), e.goal.as_ref())
            || !seen.insert((e.job.as_str().to_owned(), e.attempt.as_str().to_owned()))
        { return None; }
        let pinned = match (&e.plan, current) {
            (Some(pin), Some(now)) if pin.plan_id == now.id.as_str()
                && pin.plan_revision <= now.revision.value() => original(pin)?,
            (None, None) => source.clone(),
            _ => return None,
        };
        if pinned.plan != e.plan || !same_goal(pinned.goal.as_ref(), e.goal.as_ref())
            || pinned.unique(e.obligation.command, e.selected.as_ref())? != &e.obligation
        { return None; }
        let index = source.obligations.iter().position(|o| o == &e.obligation)?;
        let met = e.actual == e.obligation.expected;
        if !met && result.first_failure.is_none() {
            result.first_failure = Some((saved.attempt, saved.epoch, e.obligation.criterion, e.obligation.step));
            result.first_source_revision = e.plan.as_ref().map(|p| p.plan_revision);
            result.first_goal_revision = e.goal.as_ref().map(|g| g.revision);
            result.first_observation = Some(saved.digest);
        }
        observations.push((index, if met { NativeExpectation::Met } else { NativeExpectation::Violated }));
    }
    result.checks = project_command_history(source.obligations.len(), observations).ok()?;
    for state in &result.checks {
        match state {
            HistoricalCheck::Met => result.met += 1,
            HistoricalCheck::Violated => result.violated += 1,
            HistoricalCheck::Unknown => result.unknown += 1,
            HistoricalCheck::Conflicting => result.conflicting += 1,
        }
    }
    Some(result)
}

fn recover(jobs: &JobStore, row: &StoredJob, goal: Option<&Goal>, plans: Option<&dyn PlanStore>)
    -> Option<Summary>
{
    let input = WorkDriverRunInput::from_job(row).ok()?;
    let (baseline, advances) = match &input {
        WorkDriverRunInput::Goal(input) => {
            let g = goal?;
            if g.id.as_str() != input.goal_id || g.tenant != input.tenant
                || input.plan_id.as_ref() != input.admitted_plan.as_ref().map(|p| &p.plan_id)
                || input.plan_revision != input.admitted_plan.as_ref().map(|p| p.plan_revision)
            { return None; }
            (input.admitted_plan.as_ref(), input.prerequisites.is_some())
        }
        WorkDriverRunInput::Plan(input) if goal.is_none() => (Some(&input.admitted_plan), false),
        WorkDriverRunInput::Plan(_) => return None,
    };
    let (admitted, current) = if let Some(base) = baseline {
        let store = plans?;
        let source = pinned_graph(store, &row.job.id, base)?;
        let now = store.current().ok()?;
        if now.id != source.id || now.created_at != source.created_at || now.tenant != source.tenant
            || now.goal_id != source.goal_id || now.revision.value() < base.plan_revision
            || (now.revision == source.revision && AdmittedPlanBaseline::capture(&now).ok()? != *base)
        { return None; }
        (Some(source), Some(now))
    } else { (None, None) };
    let mut source = Source::capture(goal, admitted.as_ref())?;
    let released = is_released_source_kind(&row.job.kind);
    let meta = if released {
        let original = admitted.as_ref()?;
        let now = current.as_ref()?;
        let g = goal?;
        if g.plan_id.as_ref() != Some(&now.id) || g.plan_revision != Some(now.revision) {
            return None;
        }
        let meta = plans?.plan_meta(&original.id).ok()?;
        source = source.bind_release(row, original, meta)?;
        Some(meta)
    } else { None };
    let history = jobs.effective_driver_observations(row, effective_driver).ok()?;
    let result = project(&history, &source, current.as_ref(), |pin| {
        let base = baseline?;
        if pin == base { return Some(source.clone()); }
        if !advances || pin.plan_id != base.plan_id || pin.plan_revision <= base.plan_revision {
            return None;
        }
        let historical = pinned_graph(plans?, &row.job.id, pin)?;
        Source::capture(goal, Some(&historical))
    })?;
    if let Some(plan) = current {
        if let Some(expected) = meta
            && plans?.plan_meta(&plan.id).ok()? != expected { return None; }
        let fresh = plans?.current().ok()?;
        if AdmittedPlanBaseline::capture(&fresh).ok()? != AdmittedPlanBaseline::capture(&plan).ok()? {
            return None;
        }
    }
    Some(result)
}

/// Restricted deterministic input for the exact direct claim. The caller
/// must independently verify its live owner and the actual Goal/Plan stores.
/// Do not import released data, another lease or a predecessor's verdict.
pub fn claimed_history(
    jobs: &JobStore, row: &StoredJob, token: &LeaseToken, goal: &Goal, plan: &Plan,
) -> Option<(Vec<HistoricalCheck>, ContentDigest)> {
    let checked=claimed_projection(jobs,row,token,goal,plan)?;
    Some((checked.checks,checked.digest))
}

#[derive(PartialEq,Eq)]
struct ClaimedProjection {
    checks:Vec<HistoricalCheck>,digest:ContentDigest,entries:Vec<DriverObservation>,
}

/// Same legacy direct-claim structural fence, now retaining the precise
/// journal rows for a separate, stronger retained-process projection.
fn claimed_projection(
    jobs: &JobStore, row: &StoredJob, token: &LeaseToken, goal: &Goal, plan: &Plan,
) -> Option<ClaimedProjection> {
    let lease = token.endpoint_commitment();
    let attempt = row.job.attempts.checked_add(1)?;
    let live = || row.job.id == token.work_id
        && row.admits_endpoint_attempt(attempt, token.epoch, lease, Timestamp::now())
        && row.lease.as_ref().is_some_and(|l| l.matches_token(token))
        && row.job.budget.check(&row.job.usage).is_ok()
        && launch_pin_current(jobs, row);
    if !live() || !matches!(&row.job.kind, JobKind::Custom(name) if name == WORK_DRIVER_JOB_KIND) {
        return None;
    }
    let input = WorkDriverJobInput::from_job(row).ok()?;
    let source = Source::capture(Some(goal), Some(plan))?;
    if input.schema_version != WORK_DRIVER_INPUT_SCHEMA_VERSION || input.prerequisites.is_some()
        || input.goal_id != goal.id.as_str() || goal.status != GoalStatus::Active
        || goal.tenant.as_ref() != Some(row.scope.tenant()) || input.tenant != goal.tenant
        || goal.plan_id.as_ref() != Some(&plan.id) || goal.plan_revision != Some(plan.revision)
        || plan.goal_id.as_deref() != Some(goal.id.as_str())
        || input.plan_id.as_deref() != Some(plan.id.as_str())
        || input.plan_revision != Some(plan.revision.value()) || input.admitted_plan != source.plan
        || !matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == &input.requested_by)
    { return None; }
    let entries = jobs.driver_observations(row).ok()?;
    let current: Vec<_> = entries.into_iter().filter(|e|
        e.epoch == token.epoch && e.attempt == attempt && e.lease == lease).collect();
    let summary = project(&current, &source, Some(plan), |pin|
        (Some(pin) == source.plan.as_ref()).then(|| source.clone()))?;
    let digests: Vec<_> = current.iter().map(|item| item.digest).collect();
    let bytes = serde_json::to_vec(&("harw.driver.claim-history/v1", &row.job.id, &row.scope,
        row.revision, attempt, token.epoch, lease, &source.goal, &source.plan, digests)).ok()?;
    if jobs.get(&token.work_id).ok()? != *row || !live() { return None; }
    Some(ClaimedProjection { checks:summary.checks,digest:ContentDigest::of(&bytes),entries:current })
}

pub(super) const LOCAL_ORIGIN: &str = "project_observation_origin";

/// The local command can validate the original launch but cannot access
/// the launcher or create another job with these rights.
pub struct LocalReviewScope(Arc<WorkDriverLaunchScope>);

impl LocalReviewScope {
    #[must_use]
    pub fn new(scope: Arc<WorkDriverLaunchScope>) -> Self { Self(scope) }
}

/// Freeze identity in the immutable input before the job is published.
/// This is an association only. Reuse requires a separate project approval.
pub(super) fn local_origin(ctx: &OpContext, jobs: &JobStore, row: &StoredJob, goal: &Goal)
    -> Option<ReaderOrigin>
{
    if row.input.get(LOCAL_ORIGIN).is_some() || !has_admitted_launch(row)
        || is_released_source_kind(&row.job.kind) || !host_owns_launch(ctx, jobs, row)
        || !jobs.is_ordinary_profile_job(row).ok()? || goal.status != GoalStatus::Active
    { return None; }
    let start = GoalPin { id: goal.id.as_str().into(), revision: goal.revision, contract: contract(goal)? };
    let (reader, _, _) = local_binding(ctx, jobs, row, goal, &start)?;
    Some(ReaderOrigin { reader, goal: Some(start) })
}

fn local_binding(ctx: &OpContext, jobs: &JobStore, row: &StoredJob, goal: &Goal, start: &GoalPin)
    -> Option<(ContentDigest, Source, Plan)>
{
    let principal = crate::plan::require_principal(ctx).ok()?;
    let scope = crate::project_memory::resolve_learnable(ctx).ok()??;
    let memory = &scope.home().memory;
    memory.recheck_pinned_policy().ok()?;
    let workspace = ctx.sandbox().workspace();
    let input = WorkDriverJobInput::from_job(row).ok()?;
    let base = input.admitted_plan.as_ref()?;
    if !scope.is_isolated() || !scope.owns_ledger(jobs)
        || principal.kind() != PrincipalKind::Human || principal.surface() != harw_types::IngressSurface::Tui
        || principal.tier() < harw_types::PermissionTier::Operator
        || !ctx.sandbox().permissions().contains(Permission::ReadWorkspace)
        || workspace.tenant().as_str() != "tui" || workspace.workspace().as_str() != "project"
        || workspace.canonical_root() != memory.project_root()
        || row.scope.tenant() != workspace.tenant() || row.scope.workspace() != workspace.workspace()
        || !matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == principal.id())
        || principal.id() != input.requested_by || input.prerequisites.is_some()
        || input.schema_version != WORK_DRIVER_INPUT_SCHEMA_VERSION
        || input.tenant.as_ref() != ctx.tenant() || goal.tenant != input.tenant
        || ctx.tenant().is_some_and(|tenant| tenant != workspace.tenant())
        || input.goal_id != start.id || input.plan_id.as_ref() != Some(&base.plan_id)
        || input.plan_revision != Some(base.plan_revision)
        || !has_admitted_launch(row) || !launch_pin_current(jobs, row)
        || !jobs.is_ordinary_profile_job(row).ok()?
    { return None; }
    let plans = ctx.plan_store()?;
    let store = ScopedPlanStore::new(plans.as_ref(), input.tenant.clone());
    let plan = pinned_graph(&store, &row.job.id, base)?;
    let live = store.current().ok()?;
    let meta = store.plan_meta(&plan.id).ok()?;
    if meta.archived || meta.approval != PlanApproval::Confirmed
        || AdmittedPlanBaseline::capture(&live).ok()?.ne(base)
        || goal.plan_id.as_ref() != Some(&plan.id) || goal.plan_revision != Some(plan.revision)
        || plan.goal_id.as_deref() != Some(start.id.as_str()) || plan.tenant != input.tenant
    { return None; }
    let source = Source::capture(Some(goal), Some(&plan))?;
    if !same_goal(source.goal.as_ref(), Some(start)) { return None; }
    let mut payload = row.input.clone();
    payload.as_object_mut()?.remove(LOCAL_ORIGIN);
    let bytes = serde_json::to_vec(&("harw.driver.local-project/v1", principal, ctx.session_id(),
        ctx.tenant(), workspace.canonical_root(), memory.project()?.as_str(), memory.part()?.as_str(),
        memory.policy_revision()?, &row.scope, &row.job.id, row.submitted_at, &payload, start)).ok()?;
    let binding = ContentDigest::of(&bytes);
    let pins = local_tasks(binding, row.scope.tenant(), &source, &plan, meta)?;
    let reader = ContentDigest::of(&serde_json::to_vec(&(binding, pins)).ok()?);
    scope.ensure_learnable(ctx.session_id().as_str()).ok()?;
    memory.recheck_pinned_policy().ok()?;
    Some((reader, source, plan))
}

fn local_tasks(binding: ContentDigest, tenant: &TenantId, source: &Source, plan: &Plan, meta: PlanMeta)
    -> Option<Vec<Option<ContentDigest>>>
{
    let mut pins = Vec::new();
    for obligation in &source.obligations {
        let Some(id) = &obligation.task else { pins.push(None); continue };
        let digest = if plan.tenant.is_none() {
            TaskPin::isolated_local_commitment(binding, tenant, plan, meta, id).ok()??
        } else {
            let pin = TaskPin::capture(binding, tenant, plan, meta, id).ok()??;
            pin.resolve(&binding, tenant, plan, meta).ok()??;
            pin.commitment()?
        };
        pins.push(Some(digest));
    }
    pins.iter().any(Option::is_some).then_some(pins)
}

/// A bounded literal claim-versus-observation projection. The expected
/// value comes from the independently pinned original Goal/Plan obligation;
/// the normal exit comes from an independently checked retained completion.
/// No model is needed for this deterministic comparison. This carries no
/// command/output, identifiers, private learning authority, or current effect.
#[derive(Clone,Debug,PartialEq,Eq,Serialize)]
pub struct ExpectationProjection {
    subject:ContentDigest,
    subject_revision:ContentDigest,
    claim_record:ContentDigest,
    claim_revision:ContentDigest,
    observation_record:ContentDigest,
    observation_revision:ContentDigest,
    retained_completion:ContentDigest,
    expected_exit:i32,
    actual_exit:i32,
    output_truncated:bool,
    process_disposition:RetainedProcessDisposition,
    result:ExpectationVerdict,
}
#[derive(Clone,Debug,PartialEq,Eq,Serialize)]
#[serde(rename_all="snake_case")]
pub enum ExpectationVerdict { Met,Violated }

impl ExpectationProjection {
    pub fn subject(&self)->ContentDigest { self.subject }
    pub fn subject_revision(&self)->ContentDigest { self.subject_revision }
    pub fn claim_record(&self)->ContentDigest { self.claim_record }
    pub fn claim_revision(&self)->ContentDigest { self.claim_revision }
    pub fn observation_record(&self)->ContentDigest { self.observation_record }
    pub fn observation_revision(&self)->ContentDigest { self.observation_revision }
    pub fn retained_completion(&self)->ContentDigest { self.retained_completion }
    pub fn expected_exit(&self)->i32 { self.expected_exit }
    pub fn actual_exit(&self)->i32 { self.actual_exit }
    pub fn process_disposition(&self)->RetainedProcessDisposition { self.process_disposition }
    pub fn result(&self)->&ExpectationVerdict { &self.result }
    pub fn output_truncated(&self)->bool { self.output_truncated }
}

/// Only constructs a projection from an already structurally checked event.
/// The caller below must also re-read the real retained process receipt;
/// this helper and the journal alone cannot authenticate a verifier.
fn expectation_projection(event:&Event,entry:&DriverObservation,
    process_disposition:RetainedProcessDisposition)->Option<ExpectationProjection> {
    if (event.actual==0)!=(process_disposition==RetainedProcessDisposition::Succeeded) { return None; }
    let subject=ContentDigest::of(&serde_json::to_vec(&("harw.driver.expectation.subject/v1",
        event.goal.as_ref().map(|g|&g.id),event.plan.as_ref().map(|p|&p.plan_id),
        &event.obligation.kind,&event.obligation.task,event.obligation.criterion,
        event.obligation.step)).ok()?);
    let subject_revision=ContentDigest::of(&serde_json::to_vec(&("harw.driver.expectation.subject-revision/v1",
        subject,&event.goal,&event.plan,&event.obligation)).ok()?);
    let claim_record=ContentDigest::of(&serde_json::to_vec(&("harw.driver.expectation.claim-record/v1",subject)).ok()?);
    let claim_revision=ContentDigest::of(&serde_json::to_vec(&("harw.driver.expectation.claim-revision/v1",
        claim_record,subject_revision,event.obligation.expected)).ok()?);
    let observation_revision=ContentDigest::of(&serde_json::to_vec(&("harw.driver.expectation.observation-revision/v1",
        entry.digest,entry.revision,entry.attempt,entry.epoch,entry.lease,event.completion)).ok()?);
    if entry.digest.as_bytes()==&[0;32] || event.completion.as_bytes()==&[0;32] { return None; }
    Some(ExpectationProjection {
        subject,subject_revision,claim_record,claim_revision,
        observation_record:entry.digest,observation_revision,retained_completion:event.completion,
        expected_exit:event.obligation.expected,actual_exit:event.actual,
        output_truncated:event.truncated,process_disposition,
        result:if event.actual==event.obligation.expected { ExpectationVerdict::Met } else { ExpectationVerdict::Violated },
    })
}

/// Private local-review result. Only learning_source can construct it after
/// the actual retained command checks and live local scope readback.
/// No raw rows are made available through the slash command or to a model.
pub(crate) struct VerifiedLocalLearning {
    source:ContentDigest,
    summary:Summary,
    observations:Vec<ExpectationProjection>,
}
impl VerifiedLocalLearning {
    /// Bind the independently checked per-observation projection into the
    /// existing one-use review, rather than only the aggregate counts.
    pub(crate) fn commitment(&self)->Option<ContentDigest> {
        Some(ContentDigest::of(&serde_json::to_vec(&("harw.dream.local-evidence-projection/v2",
            self.source,&self.observations)).ok()?))
    }
    pub(crate) fn into_summary(self)->Summary { self.summary }
}

// Command expectation history only, without transferring any witness bytes.
// The authoritative origin is the local admission and the verified journal,
// never a caller-provided summary, event, task id or command.
pub(crate) fn learning_source(ctx: &OpContext, work: &WorkId) -> Option<VerifiedLocalLearning> {
    let scope = ctx.service::<LocalReviewScope>()?;
    let jobs = ctx.service::<Arc<JobStore>>()?;
    let load = || {
        let row = crate::job_tenant::get_bound_workspace_job(ctx, jobs, work).ok()?;
        if row.job.id != *work || !scope.0.admits(ctx, jobs, &row)
            || !matches!(&row.job.kind, JobKind::Custom(kind) if kind == WORK_DRIVER_JOB_KIND)
        { return None; }
        Some(row)
    };
    let row = load()?;
    let origin: ReaderOrigin = serde_json::from_value(row.input.get(LOCAL_ORIGIN)?.clone()).ok()?;
    let start = origin.goal.as_ref()?;
    let handle = ctx.goal_store()?;
    let goals = ScopedGoalStore::new(handle.as_ref(), ctx.tenant().cloned());
    let goal = goals.current().ok()?;
    let (reader, source, plan) = local_binding(ctx, jobs, &row, &goal, start)?;
    if reader != origin.reader { return None; }
    let entries = jobs.driver_observations(&row).ok()?;
    let (digest, summary) = project_local(&entries, &source, &plan, start, reader, &row)?;
    // A summary or even a correctly shaped stored event cannot replace
    // the independent process owner's exact retained result.
    let project = crate::project_memory::resolve_learnable(ctx).ok()??;
    let observations=retained_projections(&entries,&goal,&project.home().home,
        ctx.sandbox().workspace().canonical_root(),false)?;
    let now = goals.current().ok()?;
    if goal.revision != now.revision || load()? != row
        || local_binding(ctx, jobs, &row, &now, start)?.0 != reader
        || jobs.driver_observations(&row).ok()? != entries
    { return None; }
    Some(VerifiedLocalLearning { source:digest,summary,observations })
}

/// Actual process-owner read. No reconstructing missing output or asserting
/// a cause from a normal exit. The local Dream review remains criterion-only;
/// the separately admitted live Work path can include declared invariants.
fn retained_projection(event:&Event,entry:&DriverObservation,goal:&Goal,
    home:&std::path::Path,workspace:&std::path::Path,allow_invariants:bool)
    ->Option<ExpectationProjection> {
    let obligation=&event.obligation;
    let steps=match &obligation.kind {
        Kind::Criterion=>&goal.acceptance_criteria.get(obligation.criterion)?.verification,
        Kind::Invariant if allow_invariants=>&goal.invariants.get(obligation.criterion)?.verification,
        _=>return None,
    };
    let step=steps.get(obligation.step)?;
    let VerificationStep::Command { cmd,expect_exit }=step else { return None };
    if *expect_exit!=obligation.expected || native_command_step_digest(step)?!=obligation.command
    { return None; }
    let disposition=harw_plan_bridge::verify_exec::retained_command_disposition(
        home,workspace,cmd,&event.job,&event.attempt,event.actual,event.completion)?;
    expectation_projection(event,entry,disposition)
}

fn retained_projections(entries:&[DriverObservation],goal:&Goal,home:&std::path::Path,
    workspace:&std::path::Path,allow_invariants:bool)->Option<Vec<ExpectationProjection>> {
    entries.iter().map(|entry| {
        let event:Event=serde_json::from_slice(&entry.payload).ok()?;
        retained_projection(&event,entry,goal,home,workspace,allow_invariants)
    }).collect()
}

/// Read-only deterministic system signal. Distinct from legacy journal
/// history, which by itself cannot authenticate a retained process result.
/// No direct model forwarding, learning, job acceptance or mutation.
pub struct RetainedWorkProjection {
    digest:ContentDigest,observations:Vec<ExpectationProjection>,
}
impl RetainedWorkProjection {
    pub fn digest(&self)->ContentDigest { self.digest }
    pub fn observations(&self)->&[ExpectationProjection] { &self.observations }
}

/// The real live owner supplies its independently verified current Goal,
/// Plan, scope and issued claim. Actual process receipts are recovered from
/// the bound JobStore's own home and the caller's authorized workspace.
pub fn claimed_retained_expectations(jobs:&JobStore,row:&StoredJob,token:&LeaseToken,
    goal:&Goal,plan:&Plan,sandbox:&harw_authority::SandboxSpec)->Option<RetainedWorkProjection> {
    let workspace=sandbox.workspace();
    if !sandbox.permissions().contains(Permission::ReadWorkspace) || row.scope.tenant()!=workspace.tenant()
        || row.scope.workspace()!=workspace.workspace() { return None; }
    let before=claimed_projection(jobs,row,token,goal,plan)?;
    let observations=retained_projections(&before.entries,goal,jobs.root().parent()?,
        workspace.canonical_root(),true)?;
    if claimed_projection(jobs,row,token,goal,plan)?!=before { return None; }
    let digest=ContentDigest::of(&serde_json::to_vec(&("harw.driver.retained-expectations/v2",
        before.digest,&observations)).ok()?);
    Some(RetainedWorkProjection { digest,observations })
}

/// A separate model-facing observation plane. Keep the receipt and verified
/// per-record bindings on the owner side. This coverage snapshot has no
/// effect authority and cannot be substituted for retained_command_evidence.
pub struct RetainedCommandCoverage {
    digest: ContentDigest,
    input: harw_plan_bridge::native_work_state::command_evidence::CommandEvidenceInput,
    job_source: Option<harw_types::job_owned_review::JobOwnedReviewSource>,
}
impl RetainedCommandCoverage {
    pub fn digest(&self) -> ContentDigest { self.digest }
    /// Exact descriptor for a separate, prospective job-owned review.
    /// This does not grant a model call or authenticate an approval.
    pub fn job_source(&self) -> Option<&harw_types::job_owned_review::JobOwnedReviewSource> { self.job_source.as_ref() }
    pub fn input(&self) -> &harw_plan_bridge::native_work_state::command_evidence::CommandEvidenceInput {
        &self.input
    }
}

type CoverageRecord = (usize, bool, Option<ExpectationProjection>);

// The journal was already checked against the exact admitted direct claim.
// Preserve unavailable receipts rather than treating a claimed exit as proof.
fn coverage_records(entries: &[DriverObservation], source: &Source, goal: &Goal,
    home: &std::path::Path, workspace: &std::path::Path) -> Option<Vec<CoverageRecord>> {
    use harw_plan_bridge::native_work_state::command_evidence::MAX_RECORDS;
    if entries.len() > MAX_RECORDS { return None; }
    let mut records = Vec::with_capacity(entries.len());
    for entry in entries {
        let event: Event = serde_json::from_slice(&entry.payload).ok()?;
        let revision = event.goal.as_ref()?.revision;
        if revision == 0 || revision > goal.revision { return None; }
        let index = source.obligations.iter().position(|o| o == &event.obligation)?;
        let projection = retained_projection(&event, entry, goal, home, workspace, true);
        records.push((index, revision == goal.revision, projection));
    }
    Some(records)
}

/// Exact current claim coverage, separately versioned from V1 model advice.
/// Current and prior Goal revisions are distinct even with the same contract.
/// The independently reread retained process receipts, including unavailable
/// observations, are compared across the owner read. A successful check is
/// an observation window, not a transactional lock on the verifier store.
pub fn claimed_command_coverage(jobs: &JobStore, row: &StoredJob, token: &LeaseToken,
    goal: &Goal, plan: &Plan, sandbox: &harw_authority::SandboxSpec) -> Option<RetainedCommandCoverage> {
    use harw_plan_bridge::native_work_state::command_evidence::{
        CommandEvidenceInput, CommandObligationKind, CommandObservation, EvidenceEpoch,
    };
    let workspace = sandbox.workspace();
    if !sandbox.permissions().contains(Permission::ReadWorkspace)
        || row.scope.tenant() != workspace.tenant()
        || row.scope.workspace() != workspace.workspace()
    { return None; }
    let before = claimed_projection(jobs, row, token, goal, plan)?;
    let source = Source::capture(Some(goal), Some(plan))?;
    let kinds: Vec<_> = source.obligations.iter().map(|obligation| match &obligation.kind {
        Kind::Criterion => Some(CommandObligationKind::Criterion),
        Kind::Invariant => Some(CommandObligationKind::Invariant),
        Kind::Node => None,
    }).collect::<Option<_>>()?;
    let home = jobs.root().parent()?;
    let records = coverage_records(&before.entries, &source, goal, home, workspace.canonical_root())?;
    if claimed_projection(jobs, row, token, goal, plan)? != before
        || coverage_records(&before.entries, &source, goal, home, workspace.canonical_root())? != records
        || claimed_projection(jobs, row, token, goal, plan)? != before
    { return None; }
    let input = CommandEvidenceInput::from_observations(&kinds, records.iter().map(|(index, current, projection)| {
        let epoch = if *current { EvidenceEpoch::ExactGoalRevision } else { EvidenceEpoch::PriorGoalRevision };
        let observation = match projection {
            Some(p) => CommandObservation::Retained {
                expectation: match p.result() {
                    ExpectationVerdict::Met => NativeExpectation::Met,
                    ExpectationVerdict::Violated => NativeExpectation::Violated,
                },
                process: p.process_disposition(),
                output_truncated: p.output_truncated(),
            },
            None => CommandObservation::Unavailable,
        };
        (*index, epoch, observation)
    })).ok()?;
    let digest = ContentDigest::of(&serde_json::to_vec(&("harw.driver.command-coverage/v1",
        before.digest, &records, &input)).ok()?);
    // An unrepresentable job-owned descriptor must not alter the previous
    // hosted coverage path. It has no job-owned review source in that case.
    let job_source = (|| {
        let source = harw_types::job_owned_review::JobOwnedReviewSource {
        work: row.job.id.clone(), job_revision: row.revision,
        attempt: row.job.attempts.checked_add(1)?, epoch: token.epoch,
        lease_commitment: token.endpoint_commitment(),
        scope_commitment: jobs.job_owned_review_scope(row).ok()?,
        target_commitment: source.job_owned_target_commitment()?,
        goal_revision: goal.revision, plan_revision: plan.revision.value(),
        coverage_digest: digest, observations: u16::try_from(records.len()).ok()?,
        };
        source.valid().then_some(source)
    })();
    Some(RetainedCommandCoverage { digest, input, job_source })
}

fn project_local(entries: &[DriverObservation], source: &Source, plan: &Plan, start: &GoalPin,
    reader: ContentDigest, row: &StoredJob) -> Option<(ContentDigest, Summary)>
{
    let first = entries.first()?;
    if first.epoch != row.lease_epoch || first.lease.as_bytes() == &[0; 32] { return None; }
    for entry in entries {
        let event: Event = serde_json::from_slice(&entry.payload).ok()?;
        if entry.epoch != first.epoch || entry.attempt != first.attempt || entry.lease != first.lease
            || event.obligation.task.is_none() || !same_goal(event.goal.as_ref(), Some(start))
            || event.completion.as_bytes() == &[0; 32] || event.evidence.as_bytes() == &[0; 32]
            || event.job == row.job.id
        { return None; }
    }
    let summary = project(entries, source, Some(plan), |base|
        (source.plan.as_ref() == Some(base)).then(|| source.clone()))?;
    let links: Vec<_> = entries.iter().map(|e| e.digest).collect();
    let digest = ContentDigest::of(&serde_json::to_vec(&("harw.dream.local-history/v1",
        reader, &source.goal, &source.plan, &row.job.id, row.revision, first.epoch,
        first.attempt, first.lease, links)).ok()?);
    Some((digest, summary))
}

/// Restricted summary for the original requester. Neither command text, raw
/// output, verifier process IDs nor lease commitments leave this boundary.
pub fn review(ctx: &OpContext, work: &WorkId) -> Option<Summary> {
    let principal = crate::plan::require_principal(ctx).ok()?;
    if !ctx.sandbox().permissions().contains(Permission::ReadWorkspace)
        || ctx.plan_config()?.require_enabled().is_err()
    { return None; }
    let jobs = ctx.service::<Arc<JobStore>>()?;
    let row = load_driver_job(ctx, jobs, Some(work.as_str())).ok()?;
    let input = WorkDriverRunInput::from_job(&row).ok()?;
    let (owner, tenant, needs_goal) = match &input {
        WorkDriverRunInput::Goal(i) => (&i.requested_by, &i.tenant, true),
        WorkDriverRunInput::Plan(i) => (&i.requested_by, &i.tenant, false),
    };
    if owner != principal.id() || tenant.as_ref() != ctx.tenant()
        || !matches!(row.scope.submitter(), ApprovalActor::Operator { id } if id == owner)
        || !matches!(principal.kind(), PrincipalKind::Model | PrincipalKind::Human)
    { return None; }
    reader_current(ctx, jobs, &row)?;
    let goal_handle = ctx.goal_store();
    let goals = goal_handle.as_ref().map(|g| ScopedGoalStore::new(g.as_ref(), tenant.clone()));
    let goal = if needs_goal { Some(goals.as_ref()?.current().ok()?) } else { None };
    let plan_handle = ctx.plan_store();
    let plans = plan_handle.as_ref().map(|p| ScopedPlanStore::new(p.as_ref(), tenant.clone()));
    let summary = recover(jobs, &row, goal.as_ref(), plans.as_ref().map(|p| p as &dyn PlanStore))?;
    if let Some(goal) = goal {
        let fresh = goals.as_ref()?.current().ok()?;
        if goal.revision != fresh.revision || contract(&goal)? != contract(&fresh)? { return None; }
    }
    reader_current(ctx, jobs, &row)?;
    (load_driver_job(ctx, jobs, Some(work.as_str())).ok()? == row).then_some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_plan::{Criterion, FilePlanStore, GoalId, PlanAction, PlanId};
    use harw_types::WorkspaceId;

    // Restart at the durable boundary. These are stored event fixtures, not a
    // simulated running command. The process owner tests terminal production.
    #[test]
    fn successor_keeps_only_committed_expectations_without_a_worker_summary() -> TestResult {
        for (wrapped, expected, exit) in [
            (false, 0, None), (false, 0, Some(7)), (false, 0, Some(0)),
            (true, 0, None), (true, 0, Some(7)), (true, 0, Some(0)),
            (false, 7, Some(7)),
        ] {
            let home = tempfile::tempdir().map_err(ctx("home"))?;
            let dir = home.path().join("plans");
            let plans = FilePlanStore::new(&dir).map_err(ctx("plans"))?;
            let id = PlanId::new("source-plan");
            let tenant = TenantId::from_str("tenant");
            plans.create_for_tenant(id.clone(), "original".into(), Some(tenant.clone()), "test")
                .map_err(ctx("create plan"))?;
            let mut node = harw_plan::testing::base_node("first-node");
            node.acceptance_criteria.push(Criterion {
                description: "first".into(),
                verification: vec![VerificationStep::Command { cmd: "first".into(), expect_exit: expected }],
            });
            plans.apply(PlanAction::AddNode { node }, "test").map_err(ctx("node"))?;
            plans.apply(PlanAction::BindGoal { goal_id: "original".into() }, "test")
                .map_err(ctx("bind goal"))?;
            let plan = plans.current().map_err(ctx("snapshot"))?;
            let mut goal = Goal {
                id: GoalId::new("original"), revision: 3, statement: "original".into(),
                non_goals: vec![], invariants: vec![], constraints: vec![], open_questions: vec![],
                status: GoalStatus::Active, plan_id: Some(id.clone()), plan_revision: Some(plan.revision),
                evidence: vec![], created_at: time::OffsetDateTime::UNIX_EPOCH,
                updated_at: time::OffsetDateTime::UNIX_EPOCH, tenant: Some(tenant.clone()),
                acceptance_criteria: ["first", "remaining"].into_iter().map(|name| Criterion {
                    description: name.into(),
                    verification: vec![VerificationStep::Command { cmd: name.into(), expect_exit: if name == "first" { expected } else { 0 } }],
                }).collect(),
            };
            let source = Source::capture(Some(&goal), Some(&plan)).ok_or(TestError::Missing("pin"))?;
            let input = WorkDriverJobInput {
                schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
                goal_id: goal.id.as_str().into(), plan_id: Some(id.as_str().into()),
                plan_revision: Some(plan.revision.value()), admitted_plan: source.plan.clone(),
                prerequisites: None, orchestrator_role: "driver".into(), requested_by: "owner".into(),
                spec: WorkDriverSpec {
                    max_iterations: 2, max_parallel_workers: 1, max_attempts_per_worker: 1,
                    stall_iterations: 1, worker_role: "analyst".into(), judge_role: None,
                    verify: vec![], token_budget: Some(1000), wall_budget_secs: None,
                },
                frozen_scope: None, tenant: Some(tenant.clone()),
            };
            let jobs = JobStore::new(home.path());
            let work = WorkId::new();
            let now = Timestamp::now();
            let mut job = Job::new(work.clone(), JobKind::Custom(WORK_DRIVER_JOB_KIND.into()),
                Budget::unbounded(), RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0,
                    SignedDuration::ZERO).map_err(ctx("retry"))?, now);
            job.mark_ready(now).map_err(ctx("ready"))?;
            let owner = ApprovalActor::Operator { id: "owner".into() };
            let mut ready = StoredJob {
                job, input: serde_json::to_value(&input).map_err(ctx("input"))?,
                scope: JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("ws"), owner.clone()),
                submitted_at: now, not_before: now, lease: None, lease_epoch: 0, completion: None,
                cancellation: None, revision: 0, trace: None,
            };
            // Serialized boundary only. The reader/epoch regression uses the
            // actual session admission and revocation path independently.
            let source = if wrapped {
                use crate::memory_job::{ReleasedSourceRef, released_fixture::Released};
                let release = Released::new()?;
                let (part, project) = Released::ids(&release.source.record)?;
                ready = wrap_released_source(ready, release.reader()?,
                    vec![ReleasedSourceRef { project, part, epoch: 1 }]).map_err(ctx("wrapper"))?;
                assert!(effective_driver(&ready).is_none());
                ready.input["driver_origin"] = serde_json::to_value(ReaderOrigin {
                    reader: ContentDigest::of(b"fixture reader"), goal: source.goal.clone(),
                }).map_err(ctx("test origin"))?;
                let meta = plans.plan_meta(&plan.id).map_err(ctx("catalog"))?;
                assert!(source.clone().bind_release(&ready, &plan,
                    PlanMeta { archived: true, ..meta }).is_none());
                let mut stale_goal = goal.clone();
                stale_goal.plan_revision = Some(plan.revision.next());
                assert!(source.clone().bind_live_release(&ready, &stale_goal, &plan, &plans).is_none());
                let pinned = source.bind_live_release(&ready, &goal, &plan, &plans)
                    .ok_or(TestError::Missing("wrapped source"))?;
                let first = pinned.obligations.first().ok_or(TestError::Missing("first"))?;
                assert!(pinned.task_commitment(first).flatten().is_some());
                let other = pinned.obligations.get(1).ok_or(TestError::Missing("second"))?;
                assert!(pinned.task_commitment(other).is_none());
                pinned
            } else { source };
            jobs.admit(&ready).map_err(ctx("admit"))?;
            let claim = jobs.claim(&work, &harw_session_store::ClaimRequest {
                worker_id: "driver".into(), lease_ttl: SignedDuration::from_secs(60), now: Timestamp::now(),
            }).map_err(ctx("claim"))?;
            if let Some(actual) = exit {
                let child = WorkId::new();
                let event = Event {
                    version: if wrapped { 2 } else { 1 },
                    task_pin: source.task_commitment(source.obligations.first()
                        .ok_or(TestError::Missing("first"))?).flatten(),
                    goal: source.goal.clone(), plan: source.plan.clone(),
                    obligation: source.obligations.first().ok_or(TestError::Missing("first"))?.clone(),
                    selected: None, round: 1, index: 0,
                    attempt: harw_job_runtime::coordinator::attempt_id_for(&child, 1)
                        .map_err(ctx("process attempt"))?,
                    job: child, actual, completion: ContentDigest::of(b"test completion"),
                    evidence: ContentDigest::of(b"test exit evidence"), truncated: false,
                };
                jobs.append_effective_driver_observation(&claim.token,
                    &serde_json::to_vec(&event).map_err(ctx("serialize"))?, effective_driver, |_| Ok(()))
                    .map_err(ctx("durable observation"))?;
            }
            let live = jobs.get(&work).map_err(ctx("running"))?;
            let claimed = claimed_history(&jobs, &live, &claim.token, &goal, &plan);
            // Real retained-process recheck is stronger than the journal.
            // These seeded rows have no verifier process receipt.
            let registry=harw_authority::WorkspaceRegistry::build(home.path(),
                [harw_authority::WorkspaceRegistration {
                    tenant:tenant.clone(),workspace:WorkspaceId::from_str("ws"),
                    root:std::path::PathBuf::from("plans"),
                }]).map_err(ctx("fixture workspace"))?;
            let sandbox=harw_authority::SandboxSpec::from_resolved(
                registry.resolve(&tenant,&WorkspaceId::from_str("ws")).map_err(ctx("resolve workspace"))?,
                harw_authority::PermissionSet::from_policy([Permission::ReadWorkspace]));
            let retained=claimed_retained_expectations(&jobs,&live,&claim.token,&goal,&plan,&sandbox);
            if wrapped || exit.is_some() {
                assert!(retained.is_none());
            } else {
                let retained=retained.ok_or(TestError::Missing("empty verified projection"))?;
                assert!(retained.observations().is_empty());
                assert_ne!(retained.digest().as_bytes(),&[0;32]);
            }
            let coverage=claimed_command_coverage(&jobs,&live,&claim.token,&goal,&plan,&sandbox);
            if wrapped {
                assert!(coverage.is_none());
            } else {
                use harw_plan_bridge::native_work_state::command_evidence::{EvidenceCoverage, EvidenceRelation};
                let coverage=coverage.ok_or(TestError::Missing("command coverage"))?;
                let key = coverage.job_source().ok_or(TestError::Missing("job review source"))?;
                assert!(key.valid());
                assert_eq!(key.work, work);
                assert_eq!(key.job_revision, live.revision);
                assert_eq!(key.lease_commitment, claim.token.endpoint_commitment());
                assert_eq!(key.coverage_digest, coverage.digest());
                assert_eq!(key.scope_commitment, jobs.job_owned_review_scope(&live).map_err(ctx("scope commitment"))?);
                assert_eq!(Some(key.target_commitment), source.job_owned_target_commitment());
                let mut next_goal = goal.clone();
                next_goal.revision += 1;
                let next_source = Source::capture(Some(&next_goal),Some(&plan)).ok_or(TestError::Missing("next goal source"))?;
                assert_eq!(next_source.job_owned_target_commitment(), Some(key.target_commitment));
                next_goal.statement.push_str(" changed objective");
                let different = Source::capture(Some(&next_goal),Some(&plan)).ok_or(TestError::Missing("different target"))?;
                assert_ne!(different.job_owned_target_commitment(), Some(key.target_commitment));
                assert_eq!(key.observations, if exit.is_some() { 1 } else { 0 });
                let rows=coverage.input().rows();
                assert_eq!(rows.len(),2);
                // Even a claimed matching exit without a process receipt is
                // unavailable, not observed support or contradiction.
                assert_eq!(rows[0].current().coverage(),if exit.is_some() {
                    EvidenceCoverage::Unavailable } else { EvidenceCoverage::NoRecords });
                assert_eq!(rows[0].current().relation(),EvidenceRelation::NoVerifiedObservation);
                assert_eq!(rows[0].prior().coverage(),EvidenceCoverage::NoRecords);
                assert_eq!(rows[1].current().coverage(),EvidenceCoverage::NoRecords);
                assert_ne!(coverage.digest().as_bytes(),&[0;32]);
                // A later Goal revision with the same contract must keep
                // the old observations in the predecessor channel. The
                // fixture supplies the changed Goal to the claim reader;
                // it does not simulate a running owner or verifier.
                let mut later=goal.clone();
                later.revision+=1;
                let historical=claimed_command_coverage(&jobs,&live,&claim.token,&later,&plan,&sandbox)
                    .ok_or(TestError::Missing("prior command coverage"))?;
                let prior=historical.input().rows();
                assert_eq!(prior[0].current().coverage(),EvidenceCoverage::NoRecords);
                assert_eq!(prior[0].prior().coverage(),if exit.is_some() {
                    EvidenceCoverage::Unavailable } else { EvidenceCoverage::NoRecords });
                assert_ne!(coverage.digest(),historical.digest());
            }
            if wrapped {
                assert!(claimed.is_none());
            } else {
                let (checks, _) = claimed.ok_or(TestError::Missing("current history"))?;
                let first = match exit {
                    None => HistoricalCheck::Unknown,
                    Some(code) if code==expected => HistoricalCheck::Met,
                    Some(_) => HistoricalCheck::Violated,
                };
                assert_eq!(checks, [first, HistoricalCheck::Unknown]);
                // A seeded journal can test projection but cannot satisfy
                // the independent retained-process read in learning_source.
                let entries = jobs.driver_observations(&live).map_err(ctx("private history"))?;
                let start = source.goal.as_ref().ok_or(TestError::Missing("original"))?;
                let reader = ContentDigest::of(b"local owner");
                let local = project_local(&entries, &source, &plan, start, reader, &live);
                assert_eq!(local.is_some(), exit.is_some());
                if let Some(item) = entries.first() {
                    let event: Event = serde_json::from_slice(&item.payload).map_err(ctx("entry"))?;
                    // Synthetic journal fixtures exercise projection identity
                    // only. They are NOT independently verified local evidence.
                    let process=if event.actual==0 { RetainedProcessDisposition::Succeeded }
                        else { RetainedProcessDisposition::Failed };
                    let projection=expectation_projection(&event,item,process)
                        .ok_or(TestError::Missing("expectation projection"))?;
                    assert_eq!(projection.process_disposition(),process);
                    assert_eq!(projection.expected_exit,event.obligation.expected);
                    assert_eq!(projection.actual_exit,event.actual);
                    assert_eq!(projection.retained_completion,event.completion);
                    assert_eq!(projection.result,if event.actual==event.obligation.expected {
                        ExpectationVerdict::Met } else { ExpectationVerdict::Violated });
                    let mut rerecorded=(*item).clone();
                    rerecorded.digest=ContentDigest::of(b"synthetic new journal record");
                    rerecorded.revision+=1;
                    let other=expectation_projection(&event,&rerecorded,process)
                        .ok_or(TestError::Missing("new record projection"))?;
                    assert_eq!(other.subject,projection.subject);
                    assert_eq!(other.subject_revision,projection.subject_revision);
                    assert_eq!(other.claim_revision,projection.claim_revision);
                    assert_ne!(other.observation_record,projection.observation_record);
                    assert_ne!(other.observation_revision,projection.observation_revision);
                    // Re-versioning a journal row does not make the process
                    // independent; the same verifier completion remains.
                    assert_eq!(other.retained_completion,projection.retained_completion);
                    assert!(project_local(&[(*item).clone(),rerecorded],&source,&plan,start,reader,&live).is_none());
                    let mut later:Event=serde_json::from_slice(&item.payload).map_err(ctx("entry"))?;
                    if let Some(goal)=later.goal.as_mut() { goal.revision+=1; }
                    let changed=expectation_projection(&later,item,process)
                        .ok_or(TestError::Missing("changed subject revision"))?;
                    assert_eq!(changed.subject,projection.subject);
                    assert_ne!(changed.subject_revision,projection.subject_revision);
                    assert!(!harw_plan_bridge::verify_exec::retained_command_matches(
                        home.path(), home.path(), "first", &event.job, &event.attempt,
                        event.actual, event.completion,
                    ));
                    let mut wrong = live.clone();
                    wrong.lease_epoch += 1;
                    assert!(project_local(&entries, &source, &plan, start, reader, &wrong).is_none());
                }
                let mut other = claim.token.clone();
                other.epoch += 1;
                assert!(claimed_history(&jobs, &live, &other, &goal, &plan).is_none());
                assert!(claimed_command_coverage(&jobs,&live,&other,&goal,&plan,&sandbox).is_none());
            }
            jobs.cancel(&work, &CancelRequest { cancelled_by: owner, cancelled_at: Timestamp::now(),
                reason: "stop before summary".into() }).map_err(ctx("stop"))?;
            drop(jobs);
            plans.apply(PlanAction::Inspect, "test").map_err(ctx("successor"))?;
            drop(plans);
            let reopened = JobStore::new(home.path());
            let plans = FilePlanStore::new(&dir).map_err(ctx("open successor"))?;
            let row = reopened.get(&work).map_err(ctx("reload"))?;
            assert!(claimed_history(&reopened, &row, &claim.token, &goal, &plan).is_none());
            assert!(reopened.read_work_driver_state(&work).map_err(ctx("no summary"))?.is_none());
            goal.revision += 1;
            goal.plan_revision = Some(plans.revision());
            let view = recover(&reopened, &row, Some(&goal), Some(&plans))
                .ok_or(TestError::Missing("successor view"))?;
            assert_eq!(view.original_goal.as_deref(), Some("original"));
            assert_eq!(view.revision, Some(plan.revision.next().value()));
            let counts = (view.met, view.violated, view.unknown);
            match exit {
                Some(code) if code!=expected => {
                    assert_eq!(counts, (0, 1, 1));
                    assert_eq!(view.checks, [HistoricalCheck::Violated, HistoricalCheck::Unknown]);
                    assert_eq!(view.first_failure, Some((1, claim.token.epoch, 0, 0)));
                    assert_eq!(view.first_goal_revision, Some(3));
                    assert_eq!(view.first_source_revision, Some(plan.revision.value()));
                    assert!(view.first_observation.is_some());
                }
                Some(_) => { assert_eq!(counts, (1, 0, 1)); assert!(view.first_failure.is_none()); }
                None => { assert_eq!(counts, (0, 0, 2)); assert!(view.first_observation.is_none()); }
            }
            assert!(goal.evidence.is_empty());
            if exit.is_some() {
                goal.statement.push_str(" substituted");
                assert!(recover(&reopened, &row, Some(&goal), Some(&plans)).is_none());
            }
        }
        Ok(())
    }
}
