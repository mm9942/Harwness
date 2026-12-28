//! Text-free projection of the actual WorkDriver typed observations to the
//! existing 6×24 / 15-feature diagnostic model ABI. This is not a decision
//! engine or admission, and cannot authorize a command or completion.

use crate::work_driver::{VerificationState, WorkDriveInput, WorkerOutcome};
use harw_plan::goal::{Goal, GoalStatus};
use harw_plan::types::{EvidenceKind, Plan, PlanNodeKind, PlanNodeStatus, VerificationStep};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWorkPlanMode {
    /// Actual plan-bound WorkDriver entry point.
    Bound,
    /// Synthetic oracle mode only. No live plan-bound action is implied.
    UnboundDiagnostic,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWorkProjectionError {
    Denied,
    Unsupported,
    Inconsistent,
}
impl std::fmt::Display for NativeWorkProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for NativeWorkProjectionError {}

/// Exact trained input order, no criterion prose, command, path, evidence
/// locator/digest, user, tenant or worker ID. Counts describe observations
/// and stored statuses, not independent proof of task completion.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NativeWorkState {
    pub schema: &'static str,
    pub nodes: [[f32; 24]; 6],
    pub dependencies: [[f32; 6]; 6],
    pub present: [bool; 6],
    pub global: [f32; 15],
}

/// Use only on the host's actual admitted WorkDriver state. `current` must
/// validate the owner/tenant/session/job/plan binding and current grant or
/// fence. It is consulted before and after projection. This ABI intentionally
/// can't represent many real execution constraints: unsupported states abstain,
/// and deterministic WorkDriver + current independent evidence still decide.
/// Stale revisions are visible to the original synthetic diagnostic; a live
/// host must independently reject stale admission before model dispatch.
pub fn project_native_work_state(
    input: &WorkDriveInput<'_>,
    plan: &Plan,
    mode: NativeWorkPlanMode,
    mut current: impl FnMut(&Goal, &Plan) -> bool,
) -> Result<NativeWorkState, NativeWorkProjectionError> {
    use NativeWorkProjectionError::{Denied, Inconsistent, Unsupported};
    let goal = input.goal;
    if !current(goal, plan) {
        return Err(Denied);
    }
    let n = plan.nodes.len();
    if !(1..=6).contains(&n) || goal.acceptance_criteria.len() != n || input.workers.len() > 6 {
        return Err(Unsupported);
    }
    if plan.goal_id.as_deref() != Some(goal.id.as_str()) || plan.tenant != goal.tenant {
        return Err(Inconsistent);
    }
    match mode {
        NativeWorkPlanMode::Bound
            if goal.plan_id.as_ref() != Some(&plan.id) || goal.plan_revision.is_none() =>
        {
            return Err(Inconsistent);
        }
        NativeWorkPlanMode::UnboundDiagnostic
            if goal.plan_id.is_some() || goal.plan_revision.is_some() =>
        {
            return Err(Inconsistent);
        }
        _ => {}
    }
    let limits = input.limits;
    if limits.max_iterations == 0
        || limits.max_attempts_per_worker == 0
        || limits.token_budget == 0
        || limits.respawn_context_tokens == 0
        || limits.max_parallel_workers == 0
        || input
            .effective_parallel
            .is_some_and(|p| p.get() < limits.max_parallel_workers)
    {
        return Err(Unsupported);
    }
    if harw_plan::graph::topological_waves(plan).is_err() {
        return Err(Inconsistent);
    }
    let mut out = NativeWorkState {
        schema: "harw.work-state.advice-input/v1",
        nodes: [[0.; 24]; 6],
        dependencies: [[0.; 6]; 6],
        present: [false; 6],
        global: [0.; 15],
    };
    let mut criteria = Vec::with_capacity(n);
    for (i, node) in plan.nodes.iter().enumerate() {
        if !matches!(node.kind, PlanNodeKind::Coding | PlanNodeKind::Docs)
            || node.acceptance_criteria.len() != 1
        {
            return Err(Unsupported);
        }
        if plan.nodes[..i].iter().any(|other| other.id == node.id) {
            return Err(Inconsistent);
        }
        // Structural equality only inside the trusted process; no content is
        // returned. One exact positional criterion is the trained ABI.
        let criterion =
            serde_json::to_value(&goal.acceptance_criteria[i]).map_err(|_| Inconsistent)?;
        let node_criterion =
            serde_json::to_value(&node.acceptance_criteria[0]).map_err(|_| Inconsistent)?;
        if criterion != node_criterion || criteria.contains(&criterion) {
            return Err(Inconsistent);
        }
        criteria.push(criterion);
        out.present[i] = true;
        let row = &mut out.nodes[i];
        row[match node.status {
            PlanNodeStatus::Draft => 0,
            PlanNodeStatus::Ready => 1,
            PlanNodeStatus::InProgress => 2,
            PlanNodeStatus::Completed => 3,
            PlanNodeStatus::Invalidated => 4,
            PlanNodeStatus::Superseded => 5,
            PlanNodeStatus::Blocked => 6,
        }] = 1.0;
        row[7] = flag(node.kind == PlanNodeKind::Docs);
        row[8] = node.acceptance_criteria.len() as f32;
        let checks = &goal.acceptance_criteria[i].verification;
        row[9] = checks
            .iter()
            .filter(|v| matches!(v, VerificationStep::Manual { .. }))
            .count() as f32;
        row[10] = checks
            .iter()
            .filter(|v| matches!(v, VerificationStep::Artifact { .. }))
            .count() as f32;
        row[11] = node.evidence.len() as f32;
        row[12] = node
            .evidence
            .iter()
            .filter(|e| e.kind == EvidenceKind::Diff)
            .count() as f32;
        row[13] = node
            .evidence
            .iter()
            .filter(|e| e.kind == EvidenceKind::Manual)
            .count() as f32;
        row[14] = node.dependencies.len() as f32;
        row[15] = node.write_scope.len() as f32;
        for dependency in &node.dependencies {
            let j = plan
                .nodes
                .iter()
                .position(|p| &p.id == dependency)
                .ok_or(Inconsistent)?;
            if i == j || out.dependencies[i][j] != 0.0 {
                return Err(Inconsistent);
            }
            out.dependencies[i][j] = 1.0;
        }
    }
    let mut worker_ids = std::collections::BTreeSet::new();
    for worker in input.workers {
        if worker.scope.criteria.is_empty() || !worker_ids.insert(&worker.worker_id) {
            return Err(Inconsistent);
        }
        for &i in &worker.scope.criteria {
            if i >= n || out.nodes[i][23] != 0.0 {
                return Err(Inconsistent);
            }
            let row = &mut out.nodes[i];
            row[match worker.last_result.as_ref().map(|r| &r.outcome) {
                None => 16,
                Some(WorkerOutcome::Done) => 17,
                Some(WorkerOutcome::Partial) => 18,
                Some(WorkerOutcome::Failed { .. }) => 19,
                Some(WorkerOutcome::Blocked { .. }) => 20,
            }] = 1.0;
            row[21] = ratio(
                u64::from(worker.attempts),
                u64::from(limits.max_attempts_per_worker),
            );
            row[22] = ratio(worker.context_tokens_used, limits.respawn_context_tokens).min(2.0);
            row[23] = 1.0;
        }
    }
    let g = &mut out.global;
    g[0] = flag(mode == NativeWorkPlanMode::Bound);
    g[1] = flag(goal.plan_revision.is_none_or(|r| r == plan.revision));
    g[2] = flag(matches!(
        goal.status,
        GoalStatus::Achieved | GoalStatus::Abandoned | GoalStatus::Superseded
    ));
    g[3] = goal.invariants.len() as f32;
    g[4] = goal.evidence.len() as f32;
    g[5] = ratio(u64::from(input.iteration), u64::from(limits.max_iterations));
    g[6] = ratio(input.usage.tokens_used, limits.token_budget);
    g[7] = (limits.max_parallel_workers as f64 / 4.0) as f32;
    g[8] = (n as f64 / 6.0) as f32;
    g[match input.verification {
        VerificationState::NotRun => 9,
        VerificationState::Passed => 10,
        VerificationState::Failed { .. } => 11,
    }] = 1.0;
    g[match input.judge {
        None => 12,
        Some(j) if j.passed => 13,
        Some(_) => 14,
    }] = 1.0;
    if out
        .nodes
        .iter()
        .flatten()
        .chain(&out.global)
        .any(|x| !x.is_finite() || x.abs() > 1e5)
    {
        return Err(Unsupported);
    }
    if !current(goal, plan) {
        return Err(Denied);
    }
    Ok(out)
}

/// Internal exact observation receipt, not a feature hash, evidence proof,
/// access grant or public identifier. Stream the complete typed WorkDriver
/// input to a domain-separated digest; no raw text is retained or sent to
/// an engine. The owner must read the actual current goal/plan/worker state
/// and independently validate its job lease and evidence authority. A caller
/// must not substitute a historical snapshot or a model-selected digest.
pub fn exact_work_source_receipt(
    input: &WorkDriveInput<'_>,
    plan: &Plan,
) -> Result<harw_types::ContentDigest, NativeWorkProjectionError> {
    use crate::work_driver::{BudgetUsageSnapshot, WorkDriveLimits};
    use NativeWorkProjectionError::{Denied, Inconsistent};
    use harw_plan::goal::GoalReport;
    // Exhaustive destructuring deliberately catches added fields: future
    // changes to the typed contract require an explicit receipt decision.
    let WorkDriveInput {
        goal,
        report,
        iteration,
        workers,
        scope_hints,
        usage,
        limits,
        verification,
        judge,
        worker_role,
        effective_parallel,
        now,
    } = input;
    if goal.revision == 0
        || plan.revision.value() == 0
        || goal.plan_id.as_ref() != Some(&plan.id)
        || goal.plan_revision != Some(plan.revision)
        || goal.tenant != plan.tenant
        || plan.goal_id.as_deref() != Some(goal.id.as_str())
    {
        return Err(Denied);
    }
    let GoalReport {
        criteria_met,
        criteria_open,
        invariants_violated,
        coverage,
        blocking_nodes,
        next_actions,
    } = report;
    if !coverage.is_finite()
        || workers
            .iter()
            .any(|w| w.cache_hit_ratio.is_some_and(|x| !x.is_finite()))
    {
        return Err(Inconsistent);
    }
    let BudgetUsageSnapshot {
        tokens_used,
        started_at,
        iterations_without_progress,
    } = usage;
    let WorkDriveLimits {
        max_iterations,
        max_attempts_per_worker,
        max_parallel_workers,
        token_budget,
        wall_budget,
        stall_iterations,
        respawn_context_tokens,
    } = limits;
    let clock = |t: time::OffsetDateTime| (t.unix_timestamp_nanos(), t.offset().whole_seconds());
    // Order and exact field coverage are versioned by the domain label.
    let value = (
        goal,
        plan,
        (
            criteria_met,
            criteria_open,
            invariants_violated,
            coverage.to_bits(),
            blocking_nodes,
            next_actions,
        ),
        iteration,
        workers,
        scope_hints,
        (tokens_used, clock(*started_at), iterations_without_progress),
        (
            max_iterations,
            max_attempts_per_worker,
            max_parallel_workers,
            token_budget,
            wall_budget.whole_nanoseconds(),
            stall_iterations,
            respawn_context_tokens,
        ),
        verification,
        judge,
        worker_role,
        effective_parallel,
        clock(*now),
    );
    harw_types::ContentDigest::of_domain_stream("harwness.native-work-source.v1", |writer| {
        serde_json::to_writer(writer, &value)
    })
    .map_err(|_| Inconsistent)
}

/// Internal correlation fences for one currently checked owner job and its
/// exact observation. None is a capability or a public identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NativeWorkFence {
    pub scope: harw_types::ContentDigest,
    pub lease: harw_types::ContentDigest,
    pub source: harw_types::ContentDigest,
}
impl std::fmt::Debug for NativeWorkFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeWorkFence { .. }")
    }
}

/// The host passes its actual admitted scope/token and independently checks
/// current owner/approval/launch authority using its existing gate. Read the
/// real durable record before and after an independently read current Goal
/// and Plan. No lease guard is retained or renewed; this is a read-only
/// observation, not a command, model dispatch or publication permission.
/// The owned round state stays immutable while preparing an observation.
/// Call again before and after model execution; stale receipt means abstain.
pub fn read_claimed_work_fence(
    jobs: &harw_session_store::JobStore,
    token: &harw_job_runtime::LeaseToken,
    scope: &harw_job_runtime::JobScope,
    input: &WorkDriveInput<'_>,
    plan: &Plan,
    mut authority: impl FnMut() -> bool,
    latest: impl FnOnce() -> Option<(Goal, Plan)>,
) -> Result<NativeWorkFence, NativeWorkProjectionError> {
    use NativeWorkProjectionError::Denied;
    use harw_job_runtime::JobState;
    let read = || {
        let row = jobs.get(&token.work_id).map_err(|_| Denied)?;
        if row.scope != *scope
            || row.job.state != JobState::Running
            || row.cancellation.is_some()
            || row.lease_epoch != token.epoch
            || row.lease.as_ref().is_none_or(|lease| {
                !lease.matches_token(token) || lease.is_expired(jiff::Timestamp::now())
            })
        {
            return Err(Denied);
        }
        Ok(row)
    };
    if !authority()
        || input
            .goal
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != scope.tenant())
    {
        return Err(Denied);
    }
    let before = read()?;
    let expected = exact_work_source_receipt(input, plan)?;
    let (goal, current_plan) = latest().ok_or(Denied)?;
    let report = harw_plan::goal::evaluate_goal_with_evidence(&goal, Some(&current_plan));
    let current = WorkDriveInput {
        goal: &goal,
        report: &report,
        ..*input
    };
    let source = exact_work_source_receipt(&current, &current_plan)?;
    if source != expected || !authority() {
        return Err(Denied);
    }
    let after = read()?;
    if before.input != after.input || before.scope != after.scope {
        return Err(Denied);
    }
    let owner =
        harw_types::ContentDigest::of_domain_stream("harwness.native-work-owner.v1", |writer| {
            serde_json::to_writer(writer, &(&after.scope, &token.work_id))
        })
        .map_err(|_| NativeWorkProjectionError::Inconsistent)?;
    Ok(NativeWorkFence {
        scope: owner,
        lease: token.endpoint_commitment(),
        source,
    })
}

fn flag(b: bool) -> f32 {
    if b { 1.0 } else { 0.0 }
}
fn ratio(a: u64, b: u64) -> f32 {
    (a as f64 / b as f64) as f32
}

#[cfg(test)]
mod lease_tests;
