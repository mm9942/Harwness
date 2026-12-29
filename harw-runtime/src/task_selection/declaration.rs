//! Optional v1 companion to a host-owned Ready snapshot. Never accepted
//! from tool arguments, model output or a worker's purported permissions.
use super::*;
use super::scoped::{Action, AssignedPair, Branch, PlanDemand, Admission};
use harw_agent_dsl::executable::ReferencedSnapshotId;
use harw_plan::{PlanNode, VerificationStep};
use serde::{Deserialize, Serialize};

/// Scope entries are ceilings. The owner specifies the actual operation
/// and the index into the pinned typed field. Never parse an objective.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Need {
    ReadFile { read: u16 },
    ViewImage { read: u16 },
    WriteFile { write: u16 },
    EditFile { write: u16 },
    VerifyCommand { criterion: u16, step: u16 },
    FetchHost { host: String },
}

fn path(scope: &[PathOrSymbol], index: u16) -> Result<String, Reason> {
    match scope.get(usize::from(index)) {
        Some(PathOrSymbol::Path(value)) => Ok(value.clone()),
        _ => Err(Reason::ClarifyScope),
    }
}

impl Need {
    fn project(&self, node: &PlanNode) -> Result<Action, Reason> {
        Ok(match self {
            Self::ReadFile { read } => Action::ReadFile(path(&node.read_scope, *read)?),
            Self::ViewImage { read } => Action::ViewImage(path(&node.read_scope, *read)?),
            Self::WriteFile { write } => Action::WriteFile(path(&node.write_scope, *write)?),
            Self::EditFile { write } => Action::EditFile(path(&node.write_scope, *write)?),
            Self::VerifyCommand { criterion, step } => Action::VerifyCommand {
                criterion: usize::from(*criterion), step: usize::from(*step),
            },
            Self::FetchHost { host } => Action::FetchHost(host.clone()),
        })
    }
}

/// Independently selected compiled pair and complete call commitment.
/// These come from the authenticated controller, never the declaration.
pub struct OwnerCall<'a> {
    pub assigned: &'a AssignedPair,
    pub request: &'a ContentDigest,
}

/// Keep the expected commitment in the trusted owner record. A digest
/// accompanying its own untrusted bytes proves no provenance.
pub struct Stored<'a> {
    pub bytes: &'a [u8],
    pub expected: &'a ContentDigest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    version: u16,
    ready: ContentDigest,
    leader: String,
    leader_snapshot: ReferencedSnapshotId,
    worker: String,
    worker_snapshot: ReferencedSnapshotId,
    request: ContentDigest,
    all: Vec<Need>,
}

fn ready<'a>(view: &View<'a>, task: &TaskId) -> Result<(&'a PlanNode, ContentDigest), Reason> {
    let pin = TaskPin::capture(view.binding.clone(), view.tenant, view.plan, view.meta, task)
        .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
    let node = pin.resolve(view.binding, view.tenant, view.plan, view.meta)
        .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
    if node.status != PlanNodeStatus::Ready || node.assignment.is_some()
        || view.meta.approval != PlanApproval::Confirmed
    {
        return Err(Reason::StalePlan);
    }
    check_goal(view, view.goal.map(|g| (&g.id, g.revision)))?;
    let plan = harw_plan::parent_progress::snapshot_digest(view.plan)
        .map_err(|_| Reason::StalePlan)?;
    // Only the commitment leaves this function. The full goal binds its
    // identity, revision, constraints and evidence even under a reused ID.
    let bytes = serde_json::to_vec(&(
        "harw/task-requirements/v1", view.binding, view.tenant, &view.plan.id,
        view.plan.revision, view.meta, plan, task, view.goal,
    )).map_err(|_| Reason::StalePlan)?;
    Ok((node, ContentDigest::of(&bytes)))
}

fn lower(
    view: &View<'_>, node: &PlanNode, call: &OwnerCall<'_>, all: &[Need],
) -> Result<TaskCapabilityRequirements, Reason> {
    let branch = Branch {
        when: Some(node.kind),
        all: all.iter().map(|n| n.project(node)).collect::<Result<_, _>>()?,
        assigned: call.assigned.clone(),
        request: call.request.clone(),
    };
    one(view, &node.id, &branch)
}

fn one(
    view: &View<'_>, task: &TaskId, branch: &Branch,
) -> Result<TaskCapabilityRequirements, Reason> {
    match TaskCapabilityRequirements::from_plan_task(view, task, Some(std::slice::from_ref(branch)))? {
        PlanDemand::Alternatives(mut tasks) if tasks.len() == 1 =>
            tasks.pop().ok_or(Reason::ClarifyOperation),
        _ => Err(Reason::ClarifyOperation),
    }
}

/// Produce exactly one explicit branch after Ready. A different branch
/// needs its own owner commitment and independent authorization.
pub fn declare(
    view: &View<'_>, task: &TaskId, call: &OwnerCall<'_>, all: &[Need],
) -> Result<Vec<u8>, Reason> {
    let (node, ready) = ready(view, task)?;
    lower(view, node, call, all)?;
    let pair = call.assigned;
    serde_json::to_vec(&Declaration {
        version: 1, ready, leader: pair.leader.clone(), worker: pair.worker.clone(),
        leader_snapshot: ReferencedSnapshotId::from_computed(&pair.leader_snapshot),
        worker_snapshot: ReferencedSnapshotId::from_computed(&pair.worker_snapshot),
        request: call.request.clone(), all: all.to_vec(),
    }).map_err(|_| Reason::InvalidDeclaration)
}

/// Resolve immediately before scoped::select. No fallback to the legacy
/// writer path. Native collection contracts stay with their existing broker.
pub fn prepare(
    view: &View<'_>, task: &TaskId, record: Option<Stored<'_>>, call: Option<&OwnerCall<'_>>,
) -> Result<PlanDemand, Reason> {
    let (node, current) = ready(view, task)?;
    if node.acceptance_criteria.iter().flat_map(|c| &c.verification)
        .any(|step| matches!(step, VerificationStep::CollectSources { .. }))
    {
        if record.is_some() || call.is_some() { return Err(Reason::ClarifyOperation); }
        return TaskCapabilityRequirements::from_plan_task(view, task, None);
    }
    let stored = record.ok_or(Reason::MissingDeclaration)?;
    let id = ContentDigest::of(stored.bytes);
    if &id != stored.expected { return Err(Reason::InvalidDeclaration); }
    let data: Declaration = serde_json::from_slice(stored.bytes)
        .map_err(|_| Reason::InvalidDeclaration)?;
    if data.version != 1 { return Err(Reason::InvalidDeclaration); }
    if data.ready != current { return Err(Reason::StalePlan); }
    let call = call.ok_or(Reason::WrongAssignment)?;
    if &data.request != call.request { return Err(Reason::WrongAudience); }
    let pair = call.assigned;
    if data.leader != pair.leader || data.worker != pair.worker {
        return Err(Reason::WrongAssignment);
    }
    if data.leader_snapshot.confirm(&pair.leader_snapshot).is_none()
        || data.worker_snapshot.confirm(&pair.worker_snapshot).is_none()
    {
        return Err(Reason::WrongSnapshot);
    }
    let mut task = lower(view, node, call, &data.all)?;
    task.declaration = Some((id, current));
    Ok(PlanDemand::Alternatives(vec![task]))
}

/// Check the stored declaration again against the retained ready view.
/// A new goal revision may only advance its plan pointer and timestamps
/// here. Changed evidence, instructions or constraints need re-selection.
pub(super) fn check_transition(
    selected: &TaskCapabilityRequirements, before: &View<'_>, after: &View<'_>,
) -> Result<(), Reason> {
    let (_, expected) = selected.declaration.as_ref().ok_or(Reason::MissingDeclaration)?;
    if &ready(before, &selected.task)?.1 != expected {
        return Err(Reason::StalePlan);
    }
    match (before.goal, after.goal) {
        (None, None) => Ok(()),
        (Some(old), Some(new)) if new.revision > old.revision => {
            let mut normalized = new.clone();
            normalized.revision = old.revision;
            normalized.plan_revision = old.plan_revision;
            normalized.updated_at = old.updated_at;
            if serde_json::to_vec(&normalized).map_err(|_| Reason::StaleGoal)?
                != serde_json::to_vec(old).map_err(|_| Reason::StaleGoal)?
            {
                return Err(Reason::StaleGoal);
            }
            Ok(())
        }
        _ => Err(Reason::StaleGoal),
    }
}

pub(super) fn check_executor(route: &Route, executor: Option<&Instance>) -> Result<(), Reason> {
    if executor.ok_or(Reason::MissingExecutor)? != &route.worker {
        return Err(Reason::WrongAssignment);
    }
    Ok(())
}

/// Re-project only the selected branch. Require a current controller
/// observation of the actual executor including turn, handoff and snapshot.
/// Admission::validate still checks the exact transition and live lease.
/// No execution surface accepts this result as a grant.
pub fn assigned(
    admission: &Admission<'_>, current: &Current<'_>, executor: Option<&Instance>,
) -> Result<TaskCapabilityRequirements, Reason> {
    check_choice(current)?;
    let input = admission.selected.task();
    let id = input.declaration.as_ref().ok_or(Reason::MissingDeclaration)?;
    let branch = input.selected_branch().ok_or(Reason::ClarifyOperation)?;
    check_executor(current.route, executor)?;
    let mut task = one(&current.view, &input.task, branch)?;
    check_assignment(&task, current)?;
    task.declaration = Some(id.clone());
    admission.validate(&task, current)?;
    Ok(task)
}
