//! Read-only host contract for scoped, pinned plan assignments. No deserialization,
//! spawn, grant issuance, model routing or mutation is provided here.
//! The host resolves fresh policy and claim evidence at each boundary.

use std::collections::BTreeSet;

use harw_agent_dsl::{executable::SnapshotId, roles::{AgentRoleId, can_spawn}};
use harw_authority::{FileWriteScope, Permission, PermissionSet};
use harw_core::{delegation_visibility::role_label, session::AgentSession};
use harw_extension_api::{DelegationTargets, TargetGroup, ToolName};
use harw_plan::{
    Goal, GoalId, GoalStatus, PathOrSymbol, Plan, PlanApproval, PlanMeta,
    PlanNodeKind, PlanNodeStatus, ScopeMatcher, TaskId, task_pin::TaskPin,
};
use harw_registry_defaults::{AgentRoster, RosterEntry};
use harw_types::{ContentDigest, SessionId, TenantId, TurnId, WorkId};
use jiff::Timestamp;

pub(crate) mod assigned_child;
pub use assigned_child::AssignedChildReceipt;
pub mod scoped;
pub mod declaration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    MissingDeclaration, InvalidDeclaration, MissingExecutor,
    ClarifyOperation, ClarifyScope, StalePlan, StaleGoal, WrongAttempt,
    WrongAssignment, WrongRole, WrongSnapshot, NotVisible, NotDeclared,
    MissingGrant, WrongAudience, Revoked, Expired, Unavailable, NotDelegable,
    NotAuthorized, NotEffective, NotEnforced, UnsupportedMinimum,
}

/// An operation supplied by the task owner. A coding kind alone says
/// nothing about which operation is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    WriteFile,
    EditFile,
    ReadFile,
    ViewImage,
    ExecuteProcess,
    FetchHost,
}

impl Operation {
    pub fn tool(self) -> &'static str {
        match self {
            Self::WriteFile => "fs.write",
            Self::EditFile => "fs.edit",
            Self::ReadFile => "fs.read",
            Self::ViewImage => "fs.view_image",
            Self::ExecuteProcess => "shell.exec",
            Self::FetchHost => "web.fetch",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TaskCapabilityRequirements {
    pin: TaskPin,
    task: TaskId,
    tenant: TenantId,
    binding: ContentDigest,
    goal: Option<(GoalId, u64)>,
    operation: Operation,
    files: FileWriteScope,
    branch: Option<scoped::Branch>,
    /// Owner record digest and its authenticated Ready snapshot commitment.
    /// Included in full hosted receipt equality. Never an authority token.
    declaration: Option<(ContentDigest, ContentDigest)>,
}

/// Authorized *read* view of one current plan. Binding identifies the
/// project, owner and release generation, as required by TaskPin.
pub struct View<'a> {
    pub binding: &'a ContentDigest,
    pub tenant: &'a TenantId,
    pub plan: &'a Plan,
    pub meta: PlanMeta,
    pub goal: Option<&'a Goal>,
}

impl TaskCapabilityRequirements {
    /// Take exact requested files from a typed owner operation. The plan
    /// can only narrow this request. Unknown operations require clarification.
    pub fn capture(
        view: &View<'_>,
        task: &TaskId,
        operation: Option<Operation>,
        files: &[String],
    ) -> Result<Self, Reason> {
        let operation = operation.ok_or(Reason::ClarifyOperation)?;
        if !matches!(operation, Operation::WriteFile | Operation::EditFile) {
            return Err(Reason::ClarifyOperation);
        }
        if files.is_empty() {
            return Err(Reason::ClarifyScope);
        }
        let exact = FileWriteScope::exact_files(files.iter().cloned())
            .map_err(|_| Reason::ClarifyScope)?;
        let pin = TaskPin::capture(view.binding.clone(), view.tenant, view.plan, view.meta, task)
            .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
        let requirements = Self {
            pin,
            task: task.clone(),
            tenant: view.tenant.clone(),
            binding: view.binding.clone(),
            goal: view.goal.map(|g| (g.id.clone(), g.revision)),
            operation,
            files: exact,
            branch: None, declaration: None,
        };
        let node = requirements.resolve(view)?;
        // Symbols, patterns and implicit workspace writes are outside this
        // contract. Do not silently widen a symbol to its containing file.
        if node.write_scope.iter().chain(&node.read_scope).chain(&node.forbidden_scope)
            .any(|scope| !matches!(scope, PathOrSymbol::Path(_))
                || scope.as_str().contains(['*', '?', '[', ']', '{', '}'])
                || FileWriteScope::exact_files([scope.as_str()]).is_err())
        {
            return Err(Reason::ClarifyScope);
        }
        for path in files {
            if !node.write_scope.iter().any(|p| p.as_str() == path.as_str())
                || node.forbidden_scope.iter().any(|p| ScopeMatcher::contains(p.as_str(), path))
                || (!node.read_scope.is_empty()
                    && !node.read_scope.iter().any(|p| ScopeMatcher::contains(p.as_str(), path)))
            {
                return Err(Reason::ClarifyScope);
            }
        }
        Ok(requirements)
    }

    fn resolve<'a>(&self, view: &View<'a>) -> Result<&'a harw_plan::PlanNode, Reason> {
        if self.tenant != *view.tenant || self.binding != *view.binding {
            return Err(Reason::StalePlan);
        }
        let node = self.pin.resolve(view.binding, view.tenant, view.plan, view.meta)
            .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
        if node.id != self.task || view.meta.approval != PlanApproval::Confirmed
            || (self.branch.is_none() && (node.status != PlanNodeStatus::InProgress
                || !matches!(node.kind, PlanNodeKind::Coding | PlanNodeKind::Integration | PlanNodeKind::Docs)))
            || !matches!(node.status, PlanNodeStatus::Ready | PlanNodeStatus::InProgress)
        {
            return Err(Reason::StalePlan);
        }
        check_goal(view, self.goal.as_ref().map(|(id, rev)| (id, *rev)))?;
        Ok(node)
    }
}

fn check_goal(view: &View<'_>, expected: Option<(&GoalId, u64)>) -> Result<(), Reason> {
    match (expected, view.goal, &view.plan.goal_id) {
        (None, None, None) => {}
        (Some((id, revision)), Some(g), Some(bound))
            if &g.id == id && g.id.as_str() == bound.as_str()
                && g.revision == revision && g.status == GoalStatus::Active
                && g.tenant.as_ref() == Some(view.tenant)
                && g.plan_id.as_ref() == Some(&view.plan.id)
                && g.plan_revision == Some(view.plan.revision) => {}
        _ => return Err(Reason::StaleGoal),
    }
    Ok(())
}

/// A selection is scoped to an existing instance, including its turn.
/// A specialization alone is insufficient.
#[derive(Clone, PartialEq, Eq)]
pub struct Instance {
    pub session: SessionId,
    pub turn: TurnId,
    pub handoff: harw_types::ToolCallId,
    pub name: String,
    pub snapshot: SnapshotId,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Route {
    pub root: SessionId,
    pub leader: Instance,
    pub worker: Instance,
    pub work: WorkId,
    /// Literal plan assignment attempt, independent of the JobStore counter.
    pub attempt: u32,
    /// Raw JobRow.attempts (failures). The live claim check uses one more.
    pub job_attempt: u32,
    pub epoch: u64,
}

pub enum Choice<'a> {
    Assigned,
    Named(&'a str),
    Continued(&'a Instance),
}

/// Independent observations from the current authenticated controller.
/// An approval cannot supply its own live audience or revocation status.
pub struct Current<'a> {
    pub view: View<'a>,
    pub roster: &'a AgentRoster,
    pub route: &'a Route,
    /// Fresh, session-filtered catalog projections from the trusted host.
    pub leaders: &'a DelegationTargets,
    pub workers: &'a DelegationTargets,
    pub group: TargetGroup,
    pub choice: Choice<'a>,
    /// Trusted observation time, never supplied by the model.
    pub now: Timestamp,
}

/// Construct only from a current grant lookup for this exact assignment.
/// No wire decoder, implicit policy default, or conversion from a plan.
pub struct GrantObservation<'a> {
    pub requirements: &'a TaskCapabilityRequirements,
    pub audience: &'a Route,
    pub expires: Timestamp,
    pub revoked: bool,
    pub delegable: &'a BTreeSet<Operation>,
    pub authorized: &'a BTreeSet<Operation>,
    pub permissions: &'a PermissionSet,
    pub files: &'a FileWriteScope,
    /// Explicit grant ceiling from policy, separate from the plan.
    pub network: Option<&'a harw_authority::NetworkScope>,
}

/// The two tool surfaces are measured separately. The leader never needs
/// to invoke the delegated operation. All entries here are upper bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ceiling {
    pub operation: Operation,
    pub required: bool,
    pub permission: Permission,
    pub provider_id: &'static str,
    pub available: bool,
    pub leader_own: bool,
    pub worker_own: bool,
    pub delegable: bool,
    pub authorized: bool,
    pub effective: bool,
    pub enforced: bool,
}

/// A receipt describes a completed observation only. No execution port
/// accepts one as a permit.
#[derive(Clone, PartialEq, Eq)]
pub struct Receipt {
    requirements: TaskCapabilityRequirements,
    route: Route,
    ceilings: Vec<Ceiling>,
    selection_pin: TaskPin,
    expires: Timestamp,
}

impl Receipt {
    pub fn request(&self) -> Option<&ContentDigest> {
        self.requirements.selected_branch().map(|branch| &branch.request)
    }

    pub fn route(&self) -> &Route { &self.route }
    pub fn ceilings(&self) -> &[Ceiling] { &self.ceilings }
    pub fn expires(&self) -> Timestamp { self.expires }
}

fn compiled<'a>(
    roster: &'a AgentRoster,
    visible: &DelegationTargets,
    actor: &Instance,
    role: AgentRoleId,
) -> Result<&'a RosterEntry, Reason> {
    compiled_name(roster, visible, &actor.name, &actor.snapshot, role)
}

fn compiled_name<'a>(
    roster: &'a AgentRoster,
    visible: &DelegationTargets,
    name: &str,
    snapshot: &SnapshotId,
    role: AgentRoleId,
) -> Result<&'a RosterEntry, Reason> {
    let entry = roster.entry(name).ok_or(Reason::WrongAssignment)?;
    let ir = roster.definitions().get(name).ok_or(Reason::WrongSnapshot)?;
    if entry.role != role || ir.role() != role {
        return Err(Reason::WrongRole);
    }
    if &ir.snapshot_id() != snapshot {
        return Err(Reason::WrongSnapshot);
    }
    let mut offers = visible.targets.iter().filter(|item| item.name == name);
    let offer = offers.next().ok_or(Reason::NotVisible)?;
    if visible.plan_mode || offers.next().is_some() || offer.role != role_label(role)
        || visible.unsuitable.iter().any(|item| item.name == name)
        || visible.is_withheld_by_plan_mode(name)
    {
        return Err(Reason::NotVisible);
    }
    Ok(entry)
}

fn check_instance(
    session: &AgentSession,
    actor: &Instance,
    parent: &SessionId,
    role: AgentRoleId,
) -> Result<(), Reason> {
    if session.id() != &actor.session || session.parent_session_id() != Some(parent)
        || session.current_turn() != Some(&actor.turn)
    {
        return Err(Reason::WrongAttempt);
    }
    if session.executable_snapshot_id() != Some(&actor.snapshot) {
        return Err(Reason::WrongSnapshot);
    }
    if session.spawn_context().map(|c| c.organizational_role) != Some(role) {
        return Err(Reason::WrongRole);
    }
    Ok(())
}

fn owns(entry: &RosterEntry, tool: &str) -> bool {
    entry.tools.iter().any(|s| s == tool)
        && !entry.ir.tools.forbidden.iter().any(|s| s == tool)
}

fn check_choice(current: &Current<'_>) -> Result<(), Reason> {
    let route = current.route;
    if [route.root.as_str(), route.leader.session.as_str(), route.worker.session.as_str(),
        route.leader.turn.as_str(), route.worker.turn.as_str(), route.work.as_str()]
        .iter().any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return Err(Reason::WrongAssignment);
    }
    if current.group != TargetGroup::Orchestrator {
        return Err(Reason::WrongRole);
    }
    if route.root == route.leader.session || route.leader.session == route.worker.session
        || route.root == route.worker.session
    {
        return Err(Reason::WrongAssignment);
    }
    match &current.choice {
        Choice::Assigned => Ok(()),
        Choice::Named(name) if *name == route.leader.name.as_str() => Ok(()),
        Choice::Continued(instance) if *instance == &route.leader => Ok(()),
        _ => Err(Reason::WrongAssignment),
    }
}


fn check_assignment(
    task: &TaskCapabilityRequirements,
    current: &Current<'_>,
) -> Result<(), Reason> {
    let node = task.resolve(&current.view)?;
    let route = current.route;
    if node.status != PlanNodeStatus::InProgress { return Err(Reason::WrongAttempt); }
    if let Some(branch) = task.selected_branch() {
        let pair = &branch.assigned;
        if pair.leader != route.leader.name || pair.worker != route.worker.name
            || pair.leader_snapshot != route.leader.snapshot
            || pair.worker_snapshot != route.worker.snapshot
        {
            return Err(Reason::WrongAssignment);
        }
    }
    let assignment = node.assignment.as_ref().ok_or(Reason::WrongAssignment)?;
    // The legacy bridge can record the admission actor here. Never use
    // that value as the executor unless the independently bound ID agrees.
    if assignment.worker.as_str() != route.worker.session.as_str()
        || assignment.job.as_deref() != Some(route.work.as_str())
        || assignment.attempt != route.attempt
    {
        return Err(Reason::WrongAttempt);
    }
    Ok(())
}

/// Every call receives fresh controller and grant observations. This
/// eligibility decision is advisory and deliberately has no start method.
pub fn eligible(
    task: &TaskCapabilityRequirements,
    current: &Current<'_>,
    grant: Option<&GrantObservation<'_>>,
) -> Result<Vec<Ceiling>, Reason> {
    check_choice(current)?;
    check_assignment(task, current)?;
    let route = current.route;
    let leader = compiled(current.roster, current.leaders, &route.leader,
        AgentRoleId::ChildOrchestrator)?;
    let worker = compiled(current.roster, current.workers, &route.worker, AgentRoleId::Worker)?;
    let required = scoped::check_pair(task, leader, worker)?;
    let grant = grant.ok_or(Reason::MissingGrant)?;
    if grant.audience != route || grant.requirements != task {
        return Err(Reason::WrongAudience);
    }
    if grant.revoked {
        return Err(Reason::Revoked);
    }
    if current.now >= grant.expires {
        return Err(Reason::Expired);
    }
    let mut ceilings = Vec::new();
    for operation in required {
        let tool = operation.tool();
        let (provider_id, permission) = scoped::descriptor(operation)?;
        let available = worker.tools.iter().any(|name| name == tool);
        let worker_own = owns(worker, tool);
        let leader_own = owns(leader, tool);
        let delegable = (leader_own || leader.ir.spawn.pass_on_tools.iter().any(|s| s == tool))
            && grant.delegable.contains(&operation);
        let authorized = grant.authorized.contains(&operation)
            && grant.permissions.contains(permission)
            && (operation != Operation::FetchHost
                || grant.network.is_some_and(|net| net == &task.network()))
            && grant.files == &task.files;
        if !available || !worker_own {
            return Err(Reason::Unavailable);
        }
        if !delegable {
            return Err(Reason::NotDelegable);
        }
        if !authorized {
            return Err(Reason::NotAuthorized);
        }
        ceilings.push(Ceiling {
            operation, permission, provider_id, required: true, available, leader_own, worker_own,
            delegable, authorized, effective: false, enforced: false,
        });
    }
    Ok(ceilings)
}

/// Verify the actual admitted sessions and the tool surface. "Enforced"
/// describes the observed activation, provider and exact sandbox ceiling,
/// never a completed mutation, OS attestation or future permission.
pub fn observe(
    task: &TaskCapabilityRequirements,
    current: &Current<'_>,
    grant: &GrantObservation<'_>,
    evidence: &scoped::ScopeEvidence<'_>,
    assembly: &crate::assembly::RuntimeAssembly,
    leader: &AgentSession,
    worker: &AgentSession,
) -> Result<Receipt, Reason> {
    // Legacy eligibility cannot issue a fresh scoped graph receipt.
    if task.declaration.is_none() { return Err(Reason::MissingDeclaration); }
    let mut ceilings = eligible(task, current, Some(grant))?;
    let route = current.route;
    if assembly.root_session_id() != &route.root
        || !std::ptr::eq(assembly.agent_roster().as_ref(), current.roster)
    {
        return Err(Reason::WrongAssignment);
    }
    let controller = assembly.spawner().ok_or(Reason::NotVisible)?;
    let tree = controller.list_descendants_for(&route.root);
    let mut expires = grant.expires;
    for (instance, parent) in [
        (&route.leader, &route.root),
        (&route.worker, &route.leader.session),
    ] {
        let child = tree.iter().find(|c| c.child == instance.session)
            .ok_or(Reason::WrongAssignment)?;
        if &child.parent != parent || child.role != instance.name
            || child.handoff_call_id != instance.handoff || child.status.is_terminal()
        {
            return Err(Reason::WrongAttempt);
        }
        if child.lease_expires_at <= current.now {
            return Err(Reason::Expired);
        }
        expires = expires.min(child.lease_expires_at);
    }
    check_instance(leader, &route.leader, &route.root, AgentRoleId::ChildOrchestrator)?;
    check_instance(worker, &route.worker, &route.leader.session, AgentRoleId::Worker)?;
    let sandbox = &worker.spawn_context().ok_or(Reason::NotEnforced)?.sandbox;
    let parent = &leader.spawn_context().ok_or(Reason::NotEffective)?.sandbox;
    if leader.mode() == harw_core::InteractionMode::Plan
        || worker.mode() == harw_core::InteractionMode::Plan
        || sandbox.ensure_child_of(parent).is_err()
        || parent.ensure_child_of(assembly.sandbox()).is_err()
        || sandbox.workspace().canonical_root() != parent.workspace().canonical_root()
        || !task.files.is_subset_of(parent.write_scope())
        || ceilings.iter().any(|c| !sandbox.permissions().contains(c.permission))
        || sandbox.write_scope() != &task.files
    {
        return Err(Reason::NotEnforced);
    }
    // The legacy write-only minimum is advisory. It has no reviewed request
    // or admission pin and therefore never produces an enforcement receipt.
    let (valid_until, selection_pin) = scoped::check_runtime(task, current, evidence, sandbox)?;
    expires = expires.min(valid_until);
    let parent_tools = leader.capability_inventory();
    let worker_tools = worker.capability_inventory();
    for ceiling in &mut ceilings {
        use harw_tools::discovery::{Binding, Gate};
        let tool = ceiling.operation.tool();
        let name = ToolName::new(tool);
        if !parent_tools.iter().any(|row| row.name == tool
            && row.delegate_execution == Gate::CheckAtDispatch)
            || !worker_tools.iter().any(|row| row.name == tool
                && row.binding == Binding::Bound && row.invocation == Gate::CheckAtDispatch)
        {
            return Err(Reason::NotEffective);
        }
        if matches!(ceiling.operation, Operation::WriteFile | Operation::EditFile)
            && !sandbox.write_scope().is_workspace()
        {
            // The installed local fs writer refuses scoped publication.
            return Err(Reason::NotEnforced);
        }
        if !worker.activation().is_tool_enabled(&name)
            || (!ceiling.leader_own && leader.activation().is_tool_enabled(&name))
        {
            return Err(Reason::NotEffective);
        }
        ceiling.effective = true;
        scoped::provider(worker.registry(), ceiling.operation)?;
        ceiling.enforced = true;
    }
    Ok(Receipt {
        requirements: task.clone(),
        route: route.clone(),
        selection_pin,
        ceilings,
        expires,
    })
}

#[cfg(test)]
mod tests;
