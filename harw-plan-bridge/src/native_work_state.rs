//! Text-free projection of the actual WorkDriver typed observations to the
//! existing 6×24 / 15-feature diagnostic model ABI. This is not a decision
//! engine or admission, and cannot authorize a command or completion.

use crate::work_driver::{VerificationState, WorkDriveInput, WorkerOutcome};
use harw_plan::goal::{Goal, GoalStatus};
use harw_plan::types::{EvidenceKind, Plan, PlanNodeKind, PlanNodeStatus, VerificationStep};
use serde::Serialize;
pub mod command_evidence;
mod specialist;
pub use specialist::{
    JudgeView, NativeWorkSpecialistInput, Row, SpecialistNode, WorkView, project_specialist_input,
};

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
    let read = || {
        let row = jobs.get(&token.work_id).map_err(|_| Denied)?;
        let now = jiff::Timestamp::now();
        let lease = row.lease.as_ref().ok_or(Denied)?;
        let attempt = row.job.attempts.checked_add(1).ok_or(Denied)?;
        if row.scope != *scope
            || row.job.id != token.work_id
            || row.revision == 0 || row.revision == u64::MAX
            || attempt > row.job.retry.max_attempts
            || !row.admits_endpoint_attempt(attempt, token.epoch, token.endpoint_commitment(), now)
            || !lease.matches_token(token)
            || token.nonce.trim().is_empty() || lease.holder.trim().is_empty()
            || row.submitted_at > lease.acquired_at || row.not_before > lease.acquired_at
            || lease.acquired_at > lease.heartbeat_at || lease.heartbeat_at > now
            || lease.ttl <= jiff::SignedDuration::ZERO
            || lease.heartbeat_at.checked_add(lease.ttl).ok() != Some(lease.expires_at)
            || row.job.usage.wall.is_negative()
            || row.job.budget.check(&row.job.usage).is_err()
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
    // A renewal or usage post can leave both the endpoint token and
    // payload unchanged. Never mix revisions across the owner read.
    if before != after {
        return Err(Denied);
    }
    let lease = after.lease.as_ref().ok_or(Denied)?;
    // The local holder belongs to this lease only. It is not a hardware
    // identity. Bind the actual accounting record without exposing names,
    // a nonce, or private budgets in the diagnostic model's feature ABI.
    let owner =
        harw_types::ContentDigest::of_domain_stream("harwness.native-work-owner.v2", |writer| {
            serde_json::to_writer(writer, &(
                &after.scope, &after.job.id, &after.job.kind, &after.input,
                after.revision, after.job.attempts, &after.job.retry,
                &after.job.budget, &after.job.usage, after.submitted_at, after.not_before,
                &lease.holder, lease.epoch, lease.acquired_at, lease.heartbeat_at, lease.expires_at,
            ))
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

/// Command history alongside the current WorkState. The trained V1 global
/// verification slots are for one current aggregate, so this projection is
/// disjoint from the tensor. Never convert a past result into a current pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoricalCheck {
    #[default]
    Unknown,
    Met,
    Violated,
    /// Both exits were observed. No inferred remediation or causal claim.
    Conflicting,
}

/// Input indices are positions in the original admitted command list after
/// the caller has checked source revision, obligation and process ownership.
/// Duplicate expectations do not add votes. An out-of-range index invalidates
/// the projection rather than silently omitting an observation.
pub fn project_command_history(
    count: usize,
    observations: impl IntoIterator<Item = (usize, crate::verify_exec::NativeExpectation)>,
) -> Result<Vec<HistoricalCheck>, NativeWorkProjectionError> {
    use crate::verify_exec::NativeExpectation;
    use HistoricalCheck::{Conflicting, Met, Unknown, Violated};
    if count > 512 { return Err(NativeWorkProjectionError::Unsupported); }
    let mut result = vec![Unknown; count];
    for (index, observation) in observations {
        let state = result.get_mut(index).ok_or(NativeWorkProjectionError::Inconsistent)?;
        *state = match (*state, observation) {
            (Unknown | Met, NativeExpectation::Met) => Met,
            (Unknown | Violated, NativeExpectation::Violated) => Violated,
            (Conflicting, _) | (Met, NativeExpectation::Violated) | (Violated, NativeExpectation::Met) => Conflicting,
        };
    }
    Ok(result)
}

/// Reduce only the command positions of this exact, already authorized
/// Goal/Plan pair. The owner supplies the checks in admitted order from its
/// live journal and checks the journal commitment again at handoff. No
/// spec-only commands, plan-only goals or older snapshots may fill gaps.
/// A missing command list is distinct from a list of unknown outcomes.
/// This diagnostic never changes the verification slots of the trained ABI.
///
/// # Errors
/// Denies stale or inconsistent report, revision, order or expectation data.
pub fn command_history_check(
    input: &WorkDriveInput<'_>, plan: &Plan, checks: &[HistoricalCheck],
) -> Result<Option<HistoricalCheck>, NativeWorkProjectionError> {
    use HistoricalCheck::{Conflicting, Met, Unknown, Violated};
    use NativeWorkProjectionError::{Denied, Inconsistent, Unsupported};
    if checks.len() > 512 {
        return Err(Unsupported);
    }
    let goal = input.goal;
    if goal.status != GoalStatus::Active {
        return Err(Denied);
    }
    let current = harw_plan::goal::evaluate_goal_with_evidence(goal, Some(plan));
    let refreshed = WorkDriveInput { report: &current, ..*input };
    if exact_work_source_receipt(input, plan)? != exact_work_source_receipt(&refreshed, plan)? {
        return Err(Inconsistent);
    }
    let steps = goal.acceptance_criteria.iter().flat_map(|c| &c.verification)
        .chain(goal.invariants.iter().flat_map(|c| &c.verification))
        .filter(|step| matches!(step, VerificationStep::Command { .. }));
    let mut positions = std::collections::BTreeMap::new();
    let mut result = None;
    let mut count = 0;
    for (index, step) in steps.enumerate() {
        let VerificationStep::Command { cmd, expect_exit } = step else { return Err(Inconsistent) };
        let check = *checks.get(index).ok_or(Inconsistent)?;
        if cmd.trim().is_empty() || crate::verify_exec::native_command_step_digest(step).is_none() {
            return Err(Inconsistent);
        }
        // The journal attributes a command only when there is a unique
        // obligation. One execution can never certify two duplicate slots.
        if let Some((prior, previous)) = positions.insert(cmd.as_str(), (*expect_exit, check))
            && (prior != *expect_exit || previous != Unknown || check != Unknown)
        {
            return Err(Inconsistent);
        }
        count += 1;
        result = Some(match (result, check) {
            (Some(Conflicting), _) | (_, Conflicting) => Conflicting,
            (Some(Violated), _) | (_, Violated) => Violated,
            (Some(Unknown), _) | (_, Unknown) => Unknown,
            (None | Some(Met), Met) => Met,
        });
    }
    if count != checks.len() {
        return Err(Inconsistent);
    }
    Ok(result)
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use crate::verify_exec::NativeExpectation::{Met, Violated};

    #[test]
    fn history_preserves_missing_and_conflicting_checks_without_changing_current_state() {
        let output = project_command_history(3, [(0, Violated), (1, Met), (0, Met), (1, Met)]);
        assert_eq!(output, Ok(vec![HistoricalCheck::Conflicting, HistoricalCheck::Met, HistoricalCheck::Unknown]));
        assert_eq!(project_command_history(1, [(1, Met)]), Err(NativeWorkProjectionError::Inconsistent));
        assert_eq!(project_command_history(513, []), Err(NativeWorkProjectionError::Unsupported));
    }
}
