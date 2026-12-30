//! Host-only preflight for a typed plan task. No selection by prompt text.
//! An eligible branch is a request to the controller, never an approval.
use super::*;
use harw_agent_dsl::ir_v2::NetworkMode;
use harw_authority::{EgressTarget, NetworkScope, SandboxSpec, is_public_dns_name};
use harw_job_core::SandboxReport;
use harw_plan::{PlanNode, VerificationStep};
use harw_plan_bridge::source_collection::{SourceCollectionContract, validate_source_path};
use harw_registry_defaults::{authority::{ToolNeeds, tool_needs}, capability_catalog::{self, CapabilityClass}};
use harw_tools::ExecutionPlacement;

/// Missing from PlanNode: the exact operation, its owner-bound call and
/// the assigned compiled pair. Neither free-form instructions nor a tool's
/// risk category can fill these fields.
#[derive(Clone, PartialEq, Eq)]
pub enum Action {
    ReadFile(String),
    ViewImage(String),
    WriteFile(String),
    EditFile(String),
    /// The command remains in the pinned plan. Never put it in a receipt.
    VerifyCommand { criterion: usize, step: usize },
    /// Exact public DNS name only. The call digest binds the full request.
    FetchHost(String),
}

impl Action {
    fn operation(&self) -> Operation {
        match self {
            Self::ReadFile(_) => Operation::ReadFile,
            Self::ViewImage(_) => Operation::ViewImage,
            Self::WriteFile(_) => Operation::WriteFile,
            Self::EditFile(_) => Operation::EditFile,
            Self::VerifyCommand { .. } => Operation::ExecuteProcess,
            Self::FetchHost(_) => Operation::FetchHost,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AssignedPair {
    pub leader: String,
    pub leader_snapshot: SnapshotId,
    pub worker: String,
    pub worker_snapshot: SnapshotId,
}

/// Each branch is a conjunction. The owner explicitly supplies the
/// alternatives and their order. Only an exact typed kind can condition one.
#[derive(Clone, PartialEq, Eq)]
pub struct Branch {
    pub when: Option<PlanNodeKind>,
    pub all: Vec<Action>,
    pub assigned: AssignedPair,
    pub request: ContentDigest,
}

pub enum PlanDemand {
    /// The existing collection broker owns this action and its receipts.
    Collection(SourceCollectionContract),
    Alternatives(Vec<TaskCapabilityRequirements>),
}

/// Successful lookup requires agreement between both existing catalogues.
/// This is deliberately a closed subset, without a generic permission map.
pub(super) fn descriptor(op: Operation) -> Result<(&'static str, Permission), Reason> {
    let tool = op.tool();
    let row = capability_catalog::lookup(tool).ok_or(Reason::Unavailable)?;
    // This selector supports exactly one sandbox permission per operation.
    // A compound descriptor requires its own complete selector contract.
    let ToolNeeds::Sandbox { all } = tool_needs(tool) else {
        return Err(Reason::UnsupportedMinimum);
    };
    let &[permission] = all.as_slice() else {
        return Err(Reason::UnsupportedMinimum);
    };
    let valid = matches!((row.class, permission, op),
        (CapabilityClass::Read, Permission::ReadWorkspace, Operation::ReadFile | Operation::ViewImage)
        | (CapabilityClass::Write, Permission::WriteWorkspace, Operation::WriteFile | Operation::EditFile)
        | (CapabilityClass::Shell, Permission::ExecuteProcess, Operation::ExecuteProcess)
        | (CapabilityClass::Network, Permission::NetworkAccess, Operation::FetchHost));
    if !valid {
        return Err(Reason::UnsupportedMinimum);
    }
    Ok((row.provider.id, permission))
}

fn exact_path(node: &PlanNode, path: &str, write: bool) -> Result<(), Reason> {
    validate_source_path(path).map_err(|_| Reason::ClarifyScope)?;
    let scope = if write { &node.write_scope } else { &node.read_scope };
    if !scope.iter().any(|p| matches!(p, PathOrSymbol::Path(s) if s == path))
        || node.forbidden_scope.iter().any(|p| ScopeMatcher::contains(p.as_str(), path))
        || (write && !node.read_scope.is_empty()
            && !node.read_scope.iter().any(|p| ScopeMatcher::contains(p.as_str(), path)))
    {
        return Err(Reason::ClarifyScope);
    }
    Ok(())
}

fn validate_branch(node: &PlanNode, branch: &Branch) -> Result<FileWriteScope, Reason> {
    if branch.all.is_empty() {
        return Err(Reason::ClarifyOperation);
    }
    for scope in node.read_scope.iter().chain(&node.write_scope).chain(&node.forbidden_scope) {
        if !matches!(scope, PathOrSymbol::Path(_)) || validate_source_path(scope.as_str()).is_err() {
            return Err(Reason::ClarifyScope);
        }
    }
    let mut writes = BTreeSet::new();
    for action in &branch.all {
        descriptor(action.operation())?;
        match action {
            Action::ReadFile(path) | Action::ViewImage(path) => exact_path(node, path, false)?,
            Action::WriteFile(path) | Action::EditFile(path) => {
                if !matches!(node.kind, PlanNodeKind::Coding | PlanNodeKind::Integration | PlanNodeKind::Docs) {
                    return Err(Reason::ClarifyOperation);
                }
                exact_path(node, path, true)?;
                writes.insert(path.clone());
            }
            Action::VerifyCommand { criterion, step } => {
                let verification = node.acceptance_criteria.get(*criterion)
                    .and_then(|c| c.verification.get(*step));
                if !matches!(verification, Some(VerificationStep::Command { cmd, .. }) if !cmd.trim().is_empty()) {
                    return Err(Reason::ClarifyOperation);
                }
            }
            Action::FetchHost(host) => {
                if !is_public_dns_name(host) || host != &host.trim().to_ascii_lowercase()
                    || host.ends_with('.') || host.split('.').any(|part| {
                        part.starts_with('-') || part.ends_with('-')
                    })
                {
                    return Err(Reason::ClarifyScope);
                }
            }
        }
    }
    FileWriteScope::exact_files(writes).map_err(|_| Reason::ClarifyScope)
}

impl TaskCapabilityRequirements {
    /// Read the real task before admission or re-resolve it after assignment.
    /// A changed plan needs a new pin and an independently rechecked grant.
    pub fn from_plan_task(
        view: &View<'_>,
        task: &TaskId,
        alternatives: Option<&[Branch]>,
    ) -> Result<PlanDemand, Reason> {
        let pin = TaskPin::capture(view.binding.clone(), view.tenant, view.plan, view.meta, task)
            .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
        let node = pin.resolve(view.binding, view.tenant, view.plan, view.meta)
            .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
        if view.meta.approval != PlanApproval::Confirmed
            || !matches!((node.status, node.assignment.is_some()),
                (PlanNodeStatus::Ready, false) | (PlanNodeStatus::InProgress, true))
            || matches!(node.kind, PlanNodeKind::Composite)
        {
            return Err(Reason::StalePlan);
        }
        if node.status == PlanNodeStatus::Ready
            && !harw_plan::graph::ready_nodes(view.plan).iter().any(|n| n.id == node.id)
        {
            return Err(Reason::StalePlan);
        }
        check_goal(view, view.goal.map(|g| (&g.id, g.revision)))?;
        if node.acceptance_criteria.iter().flat_map(|c| &c.verification)
            .any(|step| matches!(step, VerificationStep::CollectSources { .. }))
        {
            if alternatives.is_some() {
                return Err(Reason::ClarifyOperation);
            }
            let digest = harw_plan::parent_progress::snapshot_digest(view.plan)
                .map_err(|_| Reason::StalePlan)?;
            let contracts = SourceCollectionContract::capture_all(view.plan, digest)
                .map_err(|_| Reason::ClarifyScope)?;
            let selected = contracts.into_iter().find(|c| c.node_id == task.as_str())
                .ok_or(Reason::ClarifyOperation)?;
            return Ok(PlanDemand::Collection(selected));
        }
        // PlanJobBridge::matches_admission accepts only its JOB_KINDS.
        // Collection above is the separate read-only admission route.
        if !matches!(node.kind, PlanNodeKind::Coding | PlanNodeKind::Integration
            | PlanNodeKind::Verification | PlanNodeKind::Docs)
        {
            return Err(Reason::Unavailable);
        }
        let mut out = Vec::new();
        for branch in alternatives.ok_or(Reason::ClarifyOperation)? {
            if branch.when.is_some_and(|kind| kind != node.kind) {
                continue;
            }
            let files = validate_branch(node, branch)?;
            let operation = branch.all.first().ok_or(Reason::ClarifyOperation)?.operation();
            out.push(Self {
                pin: pin.clone(), task: task.clone(), tenant: view.tenant.clone(),
                binding: view.binding.clone(), goal: view.goal.map(|g| (g.id.clone(), g.revision)),
                operation, files, branch: Some(branch.clone()), declaration: None,
            });
        }
        if out.is_empty() {
            return Err(Reason::ClarifyOperation);
        }
        Ok(PlanDemand::Alternatives(out))
    }

    pub fn selected_branch(&self) -> Option<&Branch> { self.branch.as_ref() }

    pub(super) fn required(&self) -> BTreeSet<Operation> {
        self.branch.as_ref().map_or_else(|| BTreeSet::from([self.operation]),
            |b| b.all.iter().map(Action::operation).collect())
    }

    pub(super) fn network(&self) -> NetworkScope {
        NetworkScope::from_targets(self.branch.iter().flat_map(|b| &b.all).filter_map(|a| {
            if let Action::FetchHost(host) = a {
                Some(EgressTarget::Host(host.clone()))
            } else { None }
        }))
    }
}

/// Trusted host projection for one proposed parent and worker.
/// The same worker name under another leader can have a different registry.
pub struct WorkerOffer<'a> {
    pub pair: &'a AssignedPair,
    pub visible: &'a DelegationTargets,
    pub registry: &'a harw_extension_api::ExtensionRegistry,
}

/// The capability question before a session or approval exists. The
/// controller still owns visibility, policy, grant and capacity checks.
pub struct Preflight<'a> {
    pub view: &'a View<'a>,
    pub roster: &'a AgentRoster,
    pub leader_offers: &'a DelegationTargets,
    pub worker_offers: &'a [WorkerOffer<'a>],
    pub group: TargetGroup,
    pub named_leader: Option<&'a str>,
}

/// Only selection can create this borrowed witness. It is not an admission.
pub struct Selected<'a>(&'a TaskCapabilityRequirements);

impl<'a> Selected<'a> {
    pub fn task(&self) -> &'a TaskCapabilityRequirements { self.0 }
}

pub fn select<'a>(
    input: &Preflight<'_>,
    requirements: &'a [TaskCapabilityRequirements],
) -> Result<Selected<'a>, Reason> {
    if input.group != TargetGroup::Orchestrator { return Err(Reason::WrongRole); }
    let first = requirements.first().ok_or(Reason::ClarifyOperation)?;
    if requirements.iter().any(|r| r.pin != first.pin || r.goal != first.goal) {
        return Err(Reason::StalePlan);
    }
    let mut last = Reason::Unavailable;
    for task in requirements {
        let node = task.resolve(input.view)?;
        if node.status != PlanNodeStatus::Ready { return Err(Reason::WrongAttempt); }
        let pair = &task.branch.as_ref().ok_or(Reason::ClarifyOperation)?.assigned;
        if input.named_leader.is_some_and(|name| name != pair.leader.as_str()) {
            last = Reason::WrongAssignment;
            continue;
        }
        let result = (|| {
            let leader = compiled_name(input.roster, input.leader_offers, &pair.leader,
                &pair.leader_snapshot, AgentRoleId::ChildOrchestrator)?;
            let mut offers = input.worker_offers.iter().filter(|o|
                o.pair.leader == pair.leader && o.pair.worker == pair.worker);
            let offer = offers.next().ok_or(Reason::NotVisible)?;
            if offers.next().is_some() { return Err(Reason::WrongAssignment); }
            if offer.pair != pair { return Err(Reason::WrongSnapshot); }
            let worker = compiled_name(input.roster, offer.visible, &pair.worker,
                &pair.worker_snapshot, AgentRoleId::Worker)?;
            for op in check_pair(task, leader, worker)? {
                provider(offer.registry, op)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => return Ok(Selected(task)),
            Err(reason) => last = reason,
        }
    }
    Err(last)
}

pub(super) fn check_pair(
    task: &TaskCapabilityRequirements,
    leader: &RosterEntry,
    worker: &RosterEntry,
) -> Result<BTreeSet<Operation>, Reason> {
    if !can_spawn(leader.role, worker.role)
        || !leader.ir.spawn.delegation_targets.as_ref()
            .is_some_and(|targets| targets.contains(&worker.name))
    {
        return Err(Reason::NotDeclared);
    }
    if !leader.required_tools.is_empty() || leader.required_permissions.iter().next().is_some() {
        return Err(Reason::UnsupportedMinimum);
    }
    let mut required = task.required();
    for minimum in &worker.required_tools {
        if required.iter().any(|op| op.tool() == minimum.as_str()) { continue; }
        // Retain the legacy writer's declared startup floor. A scoped
        // branch must explicitly cover every minimum and its scope.
        if task.branch.is_none() && minimum == "fs.write" {
            required.insert(Operation::WriteFile);
        } else if task.branch.is_none() && minimum == "fs.edit" {
            required.insert(Operation::EditFile);
        } else {
            return Err(Reason::UnsupportedMinimum);
        }
    }
    let mut covered = BTreeSet::new();
    for op in &required {
        let tool = op.tool();
        covered.insert(descriptor(*op)?.1);
        if !owns(worker, tool) { return Err(Reason::Unavailable); }
        if !owns(leader, tool) && !leader.ir.spawn.pass_on_tools.iter().any(|s| s == tool) {
            return Err(Reason::NotDelegable);
        }
    }
    if !worker.required_permissions.iter().all(|p| covered.contains(&p)) {
        return Err(Reason::UnsupportedMinimum);
    }
    if required.contains(&Operation::FetchHost) {
        let network = &worker.ir.permissions.network;
        if network.mode != NetworkMode::Allowlist || !network.tools.iter().any(|t| t == "web.fetch")
            || !task.network().is_subset_of(&NetworkScope::from_hosts(network.hosts.clone()))
        {
            return Err(Reason::NotAuthorized);
        }
    }
    Ok(required)
}


/// Host result for exactly one request. Only the enforcing owner can
/// establish file-read isolation, endpoint/redirect policy and argument
/// binding. Neither a ToolSpec nor a sandbox permission proves those.
pub enum ScopeEvidence<'a> {
    Unknown,
    Denied,
    Checked {
        admission: &'a Admission<'a>,
        audience: &'a Route,
        requirement: &'a TaskCapabilityRequirements,
        request: &'a ContentDigest,
        report: &'a SandboxReport,
        valid_until: Timestamp,
    },
}

pub(super) fn check_runtime(
    task: &TaskCapabilityRequirements,
    current: &Current<'_>,
    evidence: &ScopeEvidence<'_>,
    sandbox: &SandboxSpec,
) -> Result<(Timestamp, TaskPin), Reason> {
    let branch = task.branch.as_ref().ok_or(Reason::ClarifyOperation)?;
    match evidence {
        ScopeEvidence::Unknown => Err(Reason::Unavailable),
        ScopeEvidence::Denied => Err(Reason::NotAuthorized),
        ScopeEvidence::Checked { admission, audience, requirement, request, report, valid_until } => {
            if *audience != current.route || *requirement != task || *request != &branch.request {
                return Err(Reason::WrongAudience);
            }
            if *valid_until <= current.now { return Err(Reason::Expired); }
            if !report.overall().is_enforced() || sandbox.network_scope() != &task.network() {
                return Err(Reason::NotEnforced);
            }
            let lease_expiry = admission.validate(task, current)?;
            Ok(((*valid_until).min(lease_expiry), admission.selected.task().pin.clone()))
        }
    }
}

/// Match exactly one current provider and executor. No host escalation,
/// alias substitution, or gateway inference from missing placement.
pub(super) fn provider(
    registry: &harw_extension_api::ExtensionRegistry,
    op: Operation,
) -> Result<(), Reason> {
    if harw_core::session::tool_binding(registry, op.tool()) != harw_tools::discovery::Binding::Bound {
        return Err(Reason::Unavailable);
    }
    let name = ToolName::new(op.tool());
    let mut found = false;
    for provider in registry.tool_providers() {
        let specs = provider.tools();
        let mut matched = specs.iter().filter(|spec| spec.name() == op.tool());
        if matched.next().is_none() { continue; }
        if found || matched.next().is_some() || !provider.tool_source_is_current()
            || provider.activation_name(&name).is_some_and(|original| original != op.tool())
        {
            return Err(Reason::Unavailable);
        }
        let executor = provider.executor(&name).ok_or(Reason::Unavailable)?;
        match executor.placement() {
            Some(ExecutionPlacement::Sandbox) => {}
            None => return Err(Reason::Unavailable),
            Some(ExecutionPlacement::Host | ExecutionPlacement::Gateway { .. }) => {
                return Err(Reason::NotEnforced);
            }
        }
        found = true;
    }
    if found { Ok(()) } else { Err(Reason::Unavailable) }
}

/// A host-only read of the original selection and a current JobStore record.
/// The caller resolves the immutable scope independently of the stored job.
/// No job payload, lease credential or owner identity enters the receipt.
pub struct Admission<'a> {
    pub selected: &'a Selected<'a>,
    pub before: &'a View<'a>,
    pub scope: &'a harw_job_core::JobScope,
    pub record: &'a harw_job_core::StoredJob,
    /// Supplied by the current authenticated lease owner, never the record.
    pub claim_proof: &'a ContentDigest,
}

pub(super) fn live_attempt(failures: u32) -> Result<u32, Reason> {
    failures.checked_add(1).ok_or(Reason::WrongAttempt)
}

/// Cross-check the bridge record against a fresh claim and the bound
/// workspace. This verifies continuity, never the identity of a worker
/// inferred from Assignment.worker or the right to run a particular tool.
pub fn verify_worker_claim(
    plan: &Plan, revision: harw_plan::RevisionId, task: &TaskId, assignment_attempt: u32,
    sandbox: &SandboxSpec, record: &harw_job_core::StoredJob,
    claim: &harw_job_core::JobClaim, input: &serde_json::Value, now: Timestamp,
) -> Result<PlanNodeKind, Reason> {
    use harw_plan_bridge::PlanJobBridge;
    let mut matches = plan.nodes.iter().filter(|node| &node.id == task);
    let node = matches.next().ok_or(Reason::StalePlan)?;
    if matches.next().is_some() || plan.revision != revision
        || node.status != PlanNodeStatus::InProgress
        || node.assignment.as_ref().map(|a| a.attempt) != Some(assignment_attempt)
        || PlanJobBridge::assigned_admission_id(node).as_ref() != Some(&claim.job.id)
        || !PlanJobBridge::matches_admission(plan, node, record)
        || &record.input != input
    {
        return Err(Reason::StalePlan);
    }
    if plan.tenant.as_ref() != Some(claim.scope.tenant())
        || record.scope != claim.scope || claim.scope.tenant() != sandbox.workspace().tenant()
        || claim.scope.workspace() != sandbox.workspace().workspace()
    {
        return Err(Reason::WrongAudience);
    }
    if record.job.id != claim.job.id || record.job.kind != claim.job.kind
        || record.job.budget != claim.job.budget || record.job.retry != claim.job.retry
        || !record.admits_endpoint_attempt(live_attempt(claim.job.attempts)?,
            claim.token.epoch, claim.token.endpoint_commitment(), now)
    {
        return Err(Reason::WrongAttempt);
    }
    Ok(node.kind)
}

impl Admission<'_> {
    pub(super) fn validate(
        &self,
        task: &TaskCapabilityRequirements,
        current: &Current<'_>,
    ) -> Result<Timestamp, Reason> {
        use harw_plan_bridge::PlanJobBridge;
        let selected = self.selected.task();
        let ready = selected.resolve(self.before)?;
        let running = task.resolve(&current.view)?;
        let plan = current.view.plan;
        let record = self.record;
        let route = current.route;
        declaration::check_transition(selected, self.before, &current.view)?;
        if selected.declaration != task.declaration
            || selected.branch != task.branch || selected.binding != task.binding
            || selected.tenant != task.tenant || selected.task != task.task
            || self.scope != &record.scope || self.scope.tenant() != current.view.tenant
        {
            return Err(Reason::WrongAudience);
        }
        if ready.status != PlanNodeStatus::Ready || ready.assignment.is_some()
            || running.status != PlanNodeStatus::InProgress
            || plan.parent_revision != Some(self.before.plan.revision)
            || record.input.get("plan_revision").and_then(|v| v.as_u64())
                != Some(self.before.plan.revision.value())
        {
            return Err(Reason::StalePlan);
        }
        // Accept one assignment transition only. In particular an edit of a
        // command at the same indices or a sibling evidence change is stale.
        let mut source = plan.clone();
        source.revision = self.before.plan.revision;
        source.parent_revision = self.before.plan.parent_revision;
        source.updated_at = self.before.plan.updated_at;
        let node = source.nodes.iter_mut().find(|n| n.id == ready.id)
            .ok_or(Reason::StalePlan)?;
        node.status = ready.status;
        node.assignment = None;
        node.updated_at = ready.updated_at;
        selected.pin.resolve(self.before.binding, self.before.tenant, &source, self.before.meta)
            .map_err(|_| Reason::StalePlan)?.ok_or(Reason::StalePlan)?;
        if PlanJobBridge::assigned_admission_id(running).as_ref() != Some(&route.work)
            || !PlanJobBridge::matches_admission(plan, running, record)
            || record.job.attempts != route.job_attempt
            || !record.admits_endpoint_attempt(live_attempt(route.job_attempt)?,
                route.epoch, self.claim_proof.clone(), current.now)
        {
            return Err(Reason::WrongAttempt);
        }
        Ok(record.lease.as_ref().ok_or(Reason::WrongAttempt)?.expires_at)
    }
}
