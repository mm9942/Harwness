//! Typed owner-side observation. Only the two isolated views use the
//! harw.tiny.observations/v1 column order. No model mapping is implied.
use super::*;
use crate::work_driver::{BudgetUsageSnapshot, WorkDriveLimits};
use harw_agent_dsl::ir_v2::WorkDriverSpec;
use harw_plan::{EvidenceRef, PlanNode, RevisionId};
use std::num::NonZeroUsize;
use std::ops::Range;

/// Bit i records presence, including observed zero. The raw zero backing a
/// missing field is private. Rows have no reference back to their owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Row<const N: usize> {
    values: [u64; N],
    known: u8,
}

impl<const N: usize> Row<N> {
    fn new(fields: [Option<u64>; N]) -> Self {
        const { assert!(N <= u8::BITS as usize) };
        let mut row = Self { values: [0; N], known: 0 };
        for (i, value) in fields.into_iter().enumerate() {
            if let Some(value) = value {
                row.values[i] = value;
                row.known |= 1 << i;
            }
        }
        row
    }

    pub fn fields(&self) -> [Option<u64>; N] {
        std::array::from_fn(|i| (self.known & (1 << i) != 0).then_some(self.values[i]))
    }

    pub fn known_mask(&self) -> u8 {
        self.known
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct WorkView {
    resources: Row<4>,
    nodes: Vec<Row<7>>,
}

impl WorkView {
    /// Tokens used, token limit, configured parallelism, optional provider cap.
    pub fn resources(&self) -> &Row<4> {
        &self.resources
    }

    /// Prerequisites, declared read/write/forbidden counts, wave, attempt,
    /// job-reference presence. Only actual nodes, in original plan order.
    pub fn nodes(&self) -> &[Row<7>] {
        &self.nodes
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct JudgeView(Row<3>);

impl JudgeView {
    /// Goal refs, refs with digest field, exact Job ref count when knowable.
    /// No access to plan evidence, historical exits or the current verdict.
    pub fn evidence(&self) -> &Row<3> {
        &self.0
    }
}

fn goal_refs(refs: &[EvidenceRef]) -> JudgeView {
    let mut jobs = Some(0u64);
    let mut digests = 0u64;
    for evidence in refs {
        digests += u64::from(evidence.digest.is_some());
        match evidence.kind {
            EvidenceKind::Other => jobs = None,
            EvidenceKind::Job => jobs = jobs.map(|n| n + 1),
            EvidenceKind::Finding | EvidenceKind::CargoTest | EvidenceKind::Clippy
            | EvidenceKind::VerifiedCommand | EvidenceKind::Diff | EvidenceKind::TraceSpan
            | EvidenceKind::Manual => {}
        }
    }
    JudgeView(Row::new([Some(refs.len() as u64), Some(digests), jobs]))
}

fn node_fields(node: &PlanNode) -> Row<7> {
    let assignment = node.assignment.as_ref();
    Row::new([
        Some(node.dependencies.len() as u64),
        Some(node.read_scope.len() as u64),
        Some(node.write_scope.len() as u64),
        Some(node.forbidden_scope.len() as u64),
        node.wave.map(u64::from),
        assignment.map(|a| a.attempt).filter(|n| *n != 0).map(u64::from),
        assignment.map(|a| u64::from(a.job.is_some())),
    ])
}

/// Host diagnostics only. A recorded kind does not prove a successful effect.
/// Command ranges point into the single ordered journal, without duplicating
/// a command for the criterion on both its goal and corresponding plan node.
#[derive(Clone, PartialEq, Eq)]
pub struct SpecialistNode {
    pub evidence: Vec<EvidenceKind>,
    pub criterion_met: bool,
    pub commands: Range<usize>,
}

/// Non-wire, owner-side correlation snapshot. Only pass an isolated view to
/// a specialist. V1, freshness receipts, verification and outcome metadata
/// stay outside both views. All current rights still require a live owner.
#[derive(Clone, PartialEq)]
pub struct NativeWorkSpecialistInput {
    pub state: NativeWorkState,
    pub fence: NativeWorkFence,
    pub goal_revision: u64,
    pub plan_revision: RevisionId,
    pub goal_status: GoalStatus,
    pub node_known: [[bool; 24]; 6],
    pub global_known: [bool; 15],
    pub nodes: Vec<SpecialistNode>,
    pub checks: Vec<HistoricalCheck>,
    /// Reduction of exactly these ordered checks after report validation.
    pub command_history: Option<HistoricalCheck>,
    pub invariant_commands: Vec<Range<usize>>,
    pub verification: Option<bool>,
    pub judge: Option<bool>,
    pub iteration: u32,
    pub usage: BudgetUsageSnapshot,
    pub limits: WorkDriveLimits,
    pub elapsed: time::Duration,
    pub effective_parallel: Option<NonZeroUsize>,
    views: Option<(WorkView, JudgeView)>,
}

impl NativeWorkSpecialistInput {
    /// Reject impossible timestamps and unsupported driver limits before
    /// allocating an engine. This checks only immutable source facts. The
    /// full projection still needs live authorization and an exact journal.
    ///
    /// # Errors
    /// Returns Denied for future observations or Unsupported for limits
    /// outside the WorkDriver specification.
    pub fn check_source(
        input: &WorkDriveInput<'_>, plan: &Plan,
    ) -> Result<(), NativeWorkProjectionError> {
        use NativeWorkProjectionError::{Denied, Unsupported};
        let goal = input.goal;
        let limits = input.limits;
        if input.usage.started_at > input.now
            || goal.created_at > input.now || goal.updated_at > input.now
            || plan.created_at > input.now || plan.updated_at > input.now
            || goal.evidence.iter().any(|e| e.attached_at > input.now)
            || plan.nodes.iter().any(|node| {
                node.created_at > input.now || node.updated_at > input.now
                    || node.evidence.iter().any(|e| e.attached_at > input.now)
            })
        {
            return Err(Denied);
        }
        if limits.max_iterations > WorkDriverSpec::MAX_ITERATIONS
            || limits.max_attempts_per_worker > WorkDriverSpec::MAX_ATTEMPTS_PER_WORKER
            || limits.max_parallel_workers > WorkDriverSpec::MAX_PARALLEL_WORKERS as usize
            || !(1..=limits.max_iterations).contains(&limits.stall_iterations)
            || !limits.wall_budget.is_positive()
        {
            return Err(Unsupported);
        }
        Ok(())
    }

    pub fn work_view(&self) -> Option<&WorkView> {
        self.views.as_ref().map(|(work, _)| work)
    }

    pub fn judge_view(&self) -> Option<&JudgeView> {
        self.views.as_ref().map(|(_, judge)| judge)
    }
}

/// Project an admitted owner read. The caller must compare the original
/// fence AND journal to live owner reads in `current` and at handoff. This
/// function checks the exact source independently and re-evaluates the report.
/// It never issues authority or converts historical checks into a verdict.
pub fn project_specialist_input(
    input: &WorkDriveInput<'_>,
    plan: &Plan,
    fence: NativeWorkFence,
    checks: &[HistoricalCheck],
    mut current: impl FnMut(&Goal, &Plan) -> bool,
) -> Result<NativeWorkSpecialistInput, NativeWorkProjectionError> {
    use NativeWorkProjectionError::{Denied, Inconsistent};
    let state = project_native_work_state(input, plan, NativeWorkPlanMode::Bound, &mut current)?;
    let goal = input.goal;
    let limits = input.limits;
    if fence.scope == fence.lease
        || fence.scope.as_bytes() == &[0; 32]
        || fence.lease.as_bytes() == &[0; 32]
        || fence.source != exact_work_source_receipt(input, plan)?
    {
        return Err(Denied);
    }
    NativeWorkSpecialistInput::check_source(input, plan)?;
    let command_history = command_history_check(input, plan, checks)?;
    let mut offset = 0;
    let mut positions = |steps: &[VerificationStep]| {
        let start = offset;
        offset += steps.iter().filter(|s| matches!(s, VerificationStep::Command { .. })).count();
        start..offset
    };
    let mut node_known = [[false; 24]; 6];
    let mut nodes = Vec::with_capacity(plan.nodes.len());
    for (i, node) in plan.nodes.iter().enumerate() {
        let met = input.report.criteria_met.contains(&i);
        if met == input.report.criteria_open.contains(&i) {
            return Err(Inconsistent);
        }
        nodes.push(SpecialistNode {
            evidence: node.evidence.iter().map(|e| e.kind).collect(),
            criterion_met: met,
            commands: positions(&goal.acceptance_criteria[i].verification),
        });
        let worker = input.workers.iter().find(|w| w.scope.criteria.contains(&i));
        let mask = &mut node_known[i];
        mask.fill(true);
        // An unclassified ref can conceal the exact Diff or Manual count.
        mask[12..=13].fill(!node.evidence.iter().any(|e| e.kind == EvidenceKind::Other));
        mask[16] = worker.is_some();
        mask[17..=20].fill(worker.is_some_and(|w| w.last_result.is_some()));
        mask[21..=22].fill(worker.is_some());
    }
    let invariant_commands = goal.invariants.iter().map(|inv| positions(&inv.verification)).collect();
    if offset != checks.len() {
        return Err(Inconsistent);
    }
    let verification = match input.verification {
        VerificationState::NotRun => None,
        VerificationState::Passed => Some(true),
        VerificationState::Failed { .. } => Some(false),
    };
    let judge = input.judge.map(|j| j.passed);
    let mut global_known = [true; 15];
    global_known[10..=11].fill(verification.is_some());
    global_known[13..=14].fill(judge.is_some());
    let views = judge.is_none().then(|| {
        let work = WorkView {
            resources: Row::new([
                Some(input.usage.tokens_used),
                Some(limits.token_budget),
                Some(limits.max_parallel_workers as u64),
                input.effective_parallel.map(|p| p.get() as u64),
            ]),
            nodes: plan.nodes.iter().map(node_fields).collect(),
        };
        (work, goal_refs(&goal.evidence))
    });
    let result = NativeWorkSpecialistInput {
        state, fence, goal_revision: goal.revision, plan_revision: plan.revision,
        goal_status: goal.status, node_known, global_known, nodes,
        checks: checks.to_vec(), command_history, invariant_commands, verification, judge,
        iteration: input.iteration, usage: input.usage, limits,
        elapsed: input.now - input.usage.started_at,
        effective_parallel: input.effective_parallel, views,
    };
    if !current(goal, plan) {
        return Err(Denied);
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
