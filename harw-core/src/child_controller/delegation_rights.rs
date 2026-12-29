//! Which targets a caller may start, and what a child gets from its parent.
//!
//! The target list ([`ManagedAgentSpawner::delegation_targets_for`]) and the
//! admission ([`ManagedAgentSpawner::admit_inner`]) ask the same two questions
//! here, so what a model is shown and what is admitted cannot drift apart:
//!
//! 1. **Granted?** ([`ManagedAgentSpawner::target_granted`]) The closed spawn
//!    matrix with the caller's expanded child-orchestrator grants, the
//!    `transfer_to_*` denials of the root session, and the workers the
//!    caller's own definition declares. A target that is not granted stays
//!    unobservable: one neutral refusal, no entry in any list.
//! 2. **Suitable?** ([`ManagedAgentSpawner::missing_requirement`] and the
//!    orchestration limits) Only for granted targets, with the reason named.
//!
//! The note of how a target was selected waits here between the turn loop
//! and the admission it belongs to.
//!
//! Temporary rights ([`crate::delegation_grants`]) enter both questions at the
//! same place: [`ManagedAgentSpawner::start_facts`] describes one start, and
//! the book answers what its grants add to it. Whether a right may be granted
//! at all is decided by [`ManagedAgentSpawner::checked_grant`], once for the
//! question to the user and again when the grant becomes active.

use super::{CheckedOutParent, ChildRecord, ManagedAgentSpawner};
use crate::activation::SessionActivation;
use crate::cancel::CancelReason;
use crate::delegation_grants::{
    CheckedGrant, DETACHED_WORK_TOOLS, GrantApproval, GrantCall, GrantRevocation, GrantSubject,
    StartFacts, display_name, question, widened_sandbox,
};
use crate::mode::InteractionMode;
use crate::session::{AgentSession, mode_activation};
use crate::session_manager::SessionManager;
use harw_agent_dsl::executable::ExecutableAgentIr;
use harw_agent_dsl::ir_v2::ANY_CHILD_ORCHESTRATOR;
use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{Permission, PermissionSet, SandboxSpec};
use harw_extension_api::{
    AgentSpawnError, GrantSummary, GrantView, MissingRights, SelectionRecord, TargetOrigin,
    UnsuitableTarget,
};
use harw_tools::ToolName;
use harw_types::background_result::{BackgroundResult, BackgroundSource};
use harw_types::{SessionId, ToolCallId};
use harw_untrusted_text::escape_line;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// Selection notes waiting for their admission; the oldest is dropped beyond
/// this. A turn starts far fewer children at once.
const SELECTION_NOTES_MAX: usize = 64;

/// Tools named in one [`tools_not_passed_on`] warning.
const LOST_TOOLS_NAMED_MAX: usize = 8;

/// Longest explanation a receiver gets for a right that was taken back.
const REVOKE_EXPLANATION_MAX_CHARS: usize = 300;

/// The answer without a grant policy, like the default of the trait.
const GRANTS_UNAVAILABLE: &str = "temporary rights are not available in this session";

/// The one answer for a foreign, ended or unknown id.
const NO_SUCH_GRANT: &str =
    "no open request, temporary right or running orchestrator of this session has this id";

/// The workers a caller's definition declares (`[delegation] targets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeclaredWorkers {
    /// No definition is known, or a user interface states none: the spawn
    /// matrix alone decides.
    SpawnMatrix,
    /// Exactly these. Empty means no workers.
    Only(Vec<String>),
}

impl DeclaredWorkers {
    /// The declaration of `definition`. Without a statement only a user
    /// interface keeps the spawn matrix; every other role gets no workers.
    pub(super) fn of(definition: &ExecutableAgentIr) -> Self {
        match definition.spawn_contract().delegation_targets() {
            None if definition.role() == AgentRoleId::UserInterface => Self::SpawnMatrix,
            declared => Self::Only(declared.unwrap_or_default().to_vec()),
        }
    }

    /// Whether the declaration names exactly `target`.
    fn names(&self, target: &str) -> bool {
        match self {
            Self::SpawnMatrix => false,
            Self::Only(names) => names.iter().any(|name| name == target),
        }
    }
}

/// The root session of a tree with the activations whose explicit
/// `transfer_to_*` denials reach every descendant.
struct RootDenials {
    root: SessionId,
    activations: Vec<SessionActivation>,
}

impl RootDenials {
    fn of_session(session: &AgentSession) -> Self {
        Self {
            root: session.id().clone(),
            activations: vec![
                session.activation().clone(),
                session.base_activation().clone(),
            ],
        }
    }

    fn of_checked_out(root: SessionId, view: CheckedOutParent) -> Self {
        Self {
            root,
            activations: vec![view.activation, view.base_activation],
        }
    }

    fn denies(&self, target: &str) -> bool {
        let handoff = ToolName::new(format!("{}{target}", crate::turn_loop::HANDOFF_PREFIX));
        self.activations
            .iter()
            .any(|activation| activation.explicitly_denies_tool(&handoff))
    }

    /// Whether one of the activations denies `tool` by name. Must be asked
    /// before the tool is added to a delegable set, which drops the denial.
    fn denies_tool(&self, tool: &str) -> bool {
        let tool = ToolName::new(tool);
        self.activations
            .iter()
            .any(|activation| activation.explicitly_denies_tool(&tool))
    }

    /// Whether the session itself may call `tool`, as far as its activations
    /// decide.
    fn enables_tool(&self, tool: &str) -> bool {
        let tool = ToolName::new(tool);
        self.activations
            .iter()
            .all(|activation| activation.is_tool_enabled(&tool))
    }
}

/// Everything [`ManagedAgentSpawner::target_granted`] needs of one caller.
pub(super) struct DelegationCaller {
    session: SessionId,
    role: AgentRoleId,
    /// Exact child orchestrators the caller may start; `*` is expanded.
    pub(super) child_orchestrators: Vec<String>,
    declared: DeclaredWorkers,
    /// `None` when the lineage cannot be resolved: nothing is granted then.
    root_denials: Option<RootDenials>,
    /// Workers a temporary right opens for the caller at the moment.
    opened: BTreeSet<String>,
}

/// What one target would get from its caller, temporary rights included.
pub(super) struct TargetRights<'a> {
    pub(super) delegable: &'a SessionActivation,
    pub(super) permissions: &'a PermissionSet,
    /// Why a temporary right does not help this target.
    pub(super) blocked: Option<&'a str>,
}

/// One start of a target, as temporary rights see it.
pub(super) struct HandOff<'a> {
    pub(super) target: &'a str,
    pub(super) target_role: AgentRoleId,
    /// The target is granted without a temporary right.
    pub(super) permanent: bool,
    /// What the caller may pass on for good.
    pub(super) delegable: &'a SessionActivation,
    pub(super) sandbox: &'a SandboxSpec,
    /// `sandbox` is the caller's own one. Only then it may be widened; a
    /// request for less stays as narrow as it is.
    pub(super) unchanged: bool,
}

/// What the temporary rights of one caller are cut to, whatever it starts.
pub(super) struct GrantScope {
    root: SessionId,
    root_sandbox: SandboxSpec,
    /// `None` with a published live mode: that one cuts the child itself.
    cut: Option<RuntimeCut>,
}

/// Mode and runtime switches of a session, for the rule of
/// [`AgentSession::delegable`].
struct RuntimeCut {
    mode: InteractionMode,
    activation: SessionActivation,
    base: SessionActivation,
}

impl RuntimeCut {
    fn allows(&self, tool: &str) -> bool {
        let name = ToolName::new(tool);
        let switched_off = if self.base.is_tool_enabled(&name) {
            !self.activation.is_tool_enabled(&name)
        } else {
            self.activation.explicitly_denies_tool(&name)
                && !self.base.explicitly_denies_tool(&name)
        };
        mode_activation(self.mode).is_tool_enabled(&name) && !switched_off
    }
}

/// An orchestrator whose missing rights are recorded, with everything it holds
/// apart from its mode.
pub(super) struct NeedBase {
    session: SessionId,
    role: String,
    delegable: SessionActivation,
    sandbox: SandboxSpec,
}

/// How a target was selected, waiting for the admission of that hand-off.
pub(super) struct SelectionNote {
    parent: SessionId,
    handoff_call_id: ToolCallId,
    record: SelectionRecord,
}

/// Whether a grant of `*` means anything in the hands of `role`.
pub(super) fn may_hold_any_child_orchestrator(role: AgentRoleId) -> bool {
    matches!(
        role,
        AgentRoleId::UserInterface | AgentRoleId::RootOrchestrator
    )
}

/// The names of all tools the registry of `session` serves.
fn served_tools(session: &AgentSession) -> BTreeSet<String> {
    session
        .registry()
        .tool_providers()
        .iter()
        .flat_map(|provider| provider.tools())
        .map(|spec| spec.name().to_owned())
        .collect()
}

/// Whether `role` can hold a temporary right.
fn may_receive_grants(role: AgentRoleId) -> bool {
    matches!(
        role,
        AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator
    )
}

/// Tools the child's definition admits and its registry serves, which its
/// parent may not pass on.
pub(super) fn lost_tools(
    child: &AgentSession,
    definition: &ExecutableAgentIr,
    delegable: &SessionActivation,
) -> BTreeSet<String> {
    let surface = definition.tool_surface();
    let served = served_tools(child);
    surface
        .admitted()
        .iter()
        .filter(|name| {
            !surface.forbidden().contains(name)
                && served.contains(name.as_str())
                && !delegable.is_tool_enabled(&ToolName::new(name.as_str()))
        })
        .cloned()
        .collect()
}

/// The warning about [`lost_tools`]. Names only, capped; `None` without a loss.
pub(super) fn tools_not_passed_on(lost: &BTreeSet<String>) -> Option<String> {
    if lost.is_empty() {
        return None;
    }
    let mut named: Vec<String> = lost.iter().take(LOST_TOOLS_NAMED_MAX).cloned().collect();
    let more = lost.len().saturating_sub(named.len());
    if more > 0 {
        named.push(format!("+{more}"));
    }
    Some(format!("tools_not_passed_on={}", named.join(",")))
}

/// Logs the selection of one admitted child. Never the task text.
pub(super) fn log_selection(child: &SessionId, record: &SelectionRecord) {
    let unsuitable: Vec<&str> = record
        .unsuitable
        .iter()
        .map(|target| target.name.as_str())
        .collect();
    tracing::info!(
        child = %child,
        agent = %record.agent,
        origin = record.origin.as_str(),
        reason = record.reason.as_str(),
        task_kind = record.task_kind.as_deref().unwrap_or_default(),
        matched_words = ?record.matched_words,
        next = record.next.as_deref().unwrap_or_default(),
        unsuitable = ?unsuitable,
        "agent.selection"
    );
}

impl ManagedAgentSpawner {
    /// The exact child orchestrators in `raw` for a holder of `holder_role`.
    ///
    /// `*` stands for every registered child orchestrator, but only for a
    /// user interface or a root orchestrator; for any other holder it grants
    /// nothing. It is never kept as a name.
    pub(super) fn expanded_child_orchestrators(
        &self,
        holder_role: AgentRoleId,
        raw: &[String],
    ) -> Vec<String> {
        let mut names: Vec<String> = raw
            .iter()
            .filter(|name| name.as_str() != ANY_CHILD_ORCHESTRATOR)
            .cloned()
            .collect();
        if names.len() < raw.len() && may_hold_any_child_orchestrator(holder_role) {
            for (name, definition) in &self.roles {
                if definition.organizational_role == AgentRoleId::ChildOrchestrator
                    && !names.contains(name)
                {
                    names.push(name.clone());
                }
            }
        }
        names
    }

    /// Whether `target` is one of the worker seats a user interface may start
    /// against the matrix ([`Self::with_uia_spawnable_roles`]).
    pub(super) fn is_uia_seat(
        &self,
        caller_role: AgentRoleId,
        target_role: AgentRoleId,
        target: &str,
    ) -> bool {
        caller_role == AgentRoleId::UserInterface
            && target_role == AgentRoleId::Worker
            && self.uia_spawnable_roles.contains(target)
    }

    /// Reads the grants of the session `caller`.
    ///
    /// # Concurrency
    /// The caller holds the manager lock and must not hold `active`.
    pub(super) fn delegation_caller(
        &self,
        manager: &SessionManager,
        caller: &SessionId,
        role: AgentRoleId,
        raw_child_orchestrators: &[String],
    ) -> DelegationCaller {
        let root_denials = self.root_denials(manager, caller);
        let opened = match &root_denials {
            Some(denials) if self.grant_policy.is_some() && may_receive_grants(role) => self
                .grants
                .opened_targets(&denials.root, caller, Instant::now()),
            _ => BTreeSet::new(),
        };
        DelegationCaller {
            session: caller.clone(),
            role,
            child_orchestrators: self.expanded_child_orchestrators(role, raw_child_orchestrators),
            declared: self.declared_workers(caller),
            root_denials,
            opened,
        }
    }

    /// The worker declaration of `caller`. A child is looked up by its
    /// recorded role; a root without a known definition keeps the matrix.
    fn declared_workers(&self, caller: &SessionId) -> DeclaredWorkers {
        let role = match self.active.lock() {
            Ok(active) => active
                .get(caller.as_str())
                .map(|record| record.role.clone()),
            // Unknown is not "undeclared": without the record no worker.
            Err(_) => return DeclaredWorkers::Only(Vec::new()),
        };
        match role {
            Some(role) => self.roles.get(&role).map_or_else(
                || DeclaredWorkers::Only(Vec::new()),
                |definition| {
                    definition
                        .registry_factory
                        .executable_agent_ir(&role)
                        .map_or(DeclaredWorkers::SpawnMatrix, DeclaredWorkers::of)
                },
            ),
            None => self
                .external_root_parent
                .as_ref()
                .filter(|root| &root.session_id == caller)
                .map_or(DeclaredWorkers::SpawnMatrix, |root| {
                    root.declared_workers.clone()
                }),
        }
    }

    /// Walks from `caller` up to the root of its tree, like
    /// [`Self::lineage_depth`]. `None` when a link is unknown.
    ///
    /// Only the root counts: an orchestrator in between may hide a target
    /// from its own model and still start it at runtime (the matrix game
    /// master and its seats).
    fn root_denials(&self, manager: &SessionManager, caller: &SessionId) -> Option<RootDenials> {
        const MAX_HOPS: u32 = 256;
        let mut cursor = caller.clone();
        for _ in 0..=MAX_HOPS {
            cursor = if let Ok(session) = manager.get(&cursor) {
                match session.parent_session_id() {
                    Some(parent) => parent.clone(),
                    None => return Some(RootDenials::of_session(session)),
                }
            } else if let Some(view) = self.checked_out_parent(&cursor) {
                match view.parent_session_id.clone() {
                    Some(parent) => parent,
                    None => return Some(RootDenials::of_checked_out(cursor, view)),
                }
            } else {
                return self
                    .external_root_parent
                    .as_ref()
                    .filter(|root| root.session_id == cursor)
                    .map(|root| RootDenials {
                        root: root.session_id.clone(),
                        activations: vec![root.activation.clone()],
                    });
            };
        }
        None
    }

    /// Whether `caller` may start `target` at all: for good, or because a
    /// temporary right opens this worker.
    ///
    /// A `false` must surface as the one neutral refusal and nowhere else.
    pub(super) fn target_granted(
        &self,
        caller: &DelegationCaller,
        target_role: AgentRoleId,
        target: &str,
    ) -> bool {
        self.permanently_granted(caller, target_role, target)
            || (caller.opened.contains(target) && self.openable(caller, target_role, target))
    }

    /// Whether a temporary right could open `target` for `caller`: a worker
    /// the matrix allows and the root does not deny. Seats of the user
    /// interface and orchestrators are never opened.
    fn openable(&self, caller: &DelegationCaller, target_role: AgentRoleId, target: &str) -> bool {
        target_role == AgentRoleId::Worker
            && self.spawn_permitted(
                caller.role,
                target_role,
                target,
                &caller.child_orchestrators,
            )
            && caller
                .root_denials
                .as_ref()
                .is_some_and(|denials| !denials.denies(target))
    }

    /// Whether `caller` may start `target` without a temporary right.
    ///
    /// 1. The spawn matrix with the expanded grants ([`Self::spawn_permitted`]).
    /// 2. No denial of the root session. If the caller is the root and its
    ///    own definition declares the worker, the denial only hides the
    ///    target from its model.
    /// 3. Workers only as declared; seats of the user interface are exempt.
    pub(super) fn permanently_granted(
        &self,
        caller: &DelegationCaller,
        target_role: AgentRoleId,
        target: &str,
    ) -> bool {
        if !self.spawn_permitted(
            caller.role,
            target_role,
            target,
            &caller.child_orchestrators,
        ) {
            return false;
        }
        let worker = matches!(target_role, AgentRoleId::Worker | AgentRoleId::UiaWorker);
        let Some(denials) = &caller.root_denials else {
            return false;
        };
        if denials.denies(target)
            && !(worker && denials.root == caller.session && caller.declared.names(target))
        {
            return false;
        }
        !worker
            || self.is_uia_seat(caller.role, target_role, target)
            || self.declaration_admits(&caller.declared, target)
    }

    /// Whether `declared` lets the worker `target` through: it is named, or
    /// it is a custom agent and the declaration names no custom agent itself
    /// (the rule of `delegate_wave`). An empty declaration admits nothing.
    fn declaration_admits(&self, declared: &DeclaredWorkers, target: &str) -> bool {
        let custom = |name: &str| {
            self.delegation_catalog
                .get(name)
                .is_some_and(|entry| entry.custom)
        };
        match declared {
            DeclaredWorkers::SpawnMatrix => true,
            DeclaredWorkers::Only(names) => {
                declared.names(target)
                    || (!declared.names("assigned-reader") && !names.is_empty()
                        && custom(target)
                        && !names.iter().any(|name| custom(name)))
            }
        }
    }

    pub(super) fn definition_of(&self, target: &str) -> Option<&ExecutableAgentIr> {
        self.roles
            .get(target)
            .and_then(|definition| definition.registry_factory.executable_agent_ir(target))
    }

    /// What the definition of `target` cannot start without: the catalog
    /// entry, or without one the tools its definition requires.
    fn target_requirements(&self, target: &str) -> (Vec<String>, BTreeSet<Permission>) {
        if let Some(entry) = self.delegation_catalog.get(target) {
            return (
                entry.required_tools.clone(),
                entry.required_permissions.clone(),
            );
        }
        let tools = self
            .definition_of(target)
            .and_then(ExecutableAgentIr::selection)
            .map(|selection| selection.requires.clone())
            .unwrap_or_default();
        (tools, BTreeSet::new())
    }

    /// The first requirement of `target` that its parent cannot provide.
    ///
    /// # Arguments
    /// - `delegable`: what the parent may pass on. With a published live mode
    ///   that is its base, so the mode is applied here as well.
    /// - `permissions`: the permissions the child would get.
    ///
    /// # Returns
    /// The reason, naming the tool or permission. `None` if nothing is
    /// missing.
    pub(super) fn missing_requirement(
        &self,
        target: &str,
        delegable: &SessionActivation,
        permissions: &PermissionSet,
    ) -> Option<String> {
        let (tools, required_permissions) = self.target_requirements(target);
        let live_mode = self.live_mode.current();
        let live_tools = live_mode.map(mode_activation);
        if let Some(tool) = tools.iter().find(|tool| {
            let name = ToolName::new(tool.as_str());
            !delegable.is_tool_enabled(&name)
                || live_tools
                    .as_ref()
                    .is_some_and(|mode| !mode.is_tool_enabled(&name))
        }) {
            return Some(format!("{tool} cannot be passed on"));
        }
        let live_permissions = live_mode.map(|mode| mode.permission_ceiling());
        required_permissions
            .iter()
            .find(|permission| {
                !permissions.contains(**permission)
                    || live_permissions
                        .as_ref()
                        .is_some_and(|mode| !mode.contains(**permission))
            })
            .map(|permission| format!("permission {permission:?} is not held"))
    }

    /// The first required tool the admitted child cannot call: its registry
    /// does not serve it, or its activation does not enable it.
    pub(super) fn uncallable_required_tool(
        &self,
        target: &str,
        child: &AgentSession,
    ) -> Option<String> {
        let (tools, _) = self.target_requirements(target);
        if tools.is_empty() {
            return None;
        }
        let served = served_tools(child);
        tools.into_iter().find(|tool| {
            use harw_tools::discovery::Binding;
            // Do not re-enter the spawner while holding the session-manager
            // lock. A generated edge must be resolved before the first turn.
            let missing = match crate::session::tool_binding(child.registry(), tool) {
                Binding::GeneratedPending => false,
                Binding::Bound => !served.contains(tool),
                _ => true,
            };
            tool == "py3.plan" || missing || !child.activation().is_tool_enabled(&ToolName::new(tool.as_str()))
        })
    }

    /// The admitted children in the form the orchestration limits count.
    pub(super) fn admitted_nodes<'a>(
        &self,
        active: &'a BTreeMap<String, ChildRecord>,
    ) -> Vec<crate::background_children::AdmittedNode<'a>> {
        active
            .values()
            .map(|record| crate::background_children::AdmittedNode {
                child: record.child.as_str(),
                parent: record.parent.as_str(),
                role_name: record.role.as_str(),
                organizational_role: self
                    .roles
                    .get(&record.role)
                    .map(|definition| definition.organizational_role),
            })
            .collect()
    }

    /// Why the granted `target` cannot start right now, or `None`.
    pub(super) fn target_unsuitable(
        &self,
        active: &BTreeMap<String, ChildRecord>,
        caller: &DelegationCaller,
        target_role: AgentRoleId,
        target: &str,
        rights: &TargetRights<'_>,
    ) -> Option<UnsuitableTarget> {
        crate::background_children::check_orchestration_admission(
            &self.admitted_nodes(active),
            caller.session.as_str(),
            caller.role,
            target_role,
            self.background.limits(),
        )
        .err()
        .map(|error| error.message)
        .or_else(|| rights.blocked.map(ToOwned::to_owned))
        .or_else(|| self.missing_requirement(target, rights.delegable, rights.permissions))
        .map(|reason| UnsuitableTarget {
            name: target.to_owned(),
            reason,
        })
    }

    /// Keeps `record` for the admission of the hand-off `handoff_call_id`.
    ///
    /// # Concurrency
    /// Leaf lock.
    pub(super) fn keep_selection_note(
        &self,
        parent: &SessionId,
        handoff_call_id: &ToolCallId,
        record: SelectionRecord,
    ) {
        let Ok(mut notes) = self.selection_notes.lock() else {
            tracing::warn!(parent = %parent, "agent_selection.lock_poisoned");
            return;
        };
        notes.retain(|note| &note.parent != parent || &note.handoff_call_id != handoff_call_id);
        while notes.len() >= SELECTION_NOTES_MAX {
            notes.pop_front();
        }
        notes.push_back(SelectionNote {
            parent: parent.clone(),
            handoff_call_id: handoff_call_id.clone(),
            record,
        });
    }

    /// Takes the note of this hand-off, so that a refused admission cannot
    /// leave it to a later one. A note about another agent is dropped, and
    /// the origin comes from the catalog, never from the note.
    pub(super) fn take_selection_note(
        &self,
        parent: &SessionId,
        handoff_call_id: &ToolCallId,
        role_name: &str,
    ) -> Option<SelectionRecord> {
        let note = {
            let mut notes = self.selection_notes.lock().ok()?;
            let position = notes.iter().position(|note| {
                &note.parent == parent && &note.handoff_call_id == handoff_call_id
            })?;
            notes.remove(position)?
        };
        let mut record = note.record;
        if record.agent != role_name {
            tracing::debug!(parent = %parent, "agent_selection.other_agent_admitted");
            return None;
        }
        record.origin = self
            .delegation_catalog
            .get(role_name)
            .map_or(TargetOrigin::default(), |entry| entry.origin);
        Some(record)
    }

    // ── Temporary rights: starting ──

    /// Tools the definition of `target` admits and does not forbid. Empty
    /// without a definition: what is not known is not admitted.
    fn admitted_tools(&self, target: &str) -> BTreeSet<String> {
        self.definition_of(target)
            .map(|definition| {
                let surface = definition.tool_surface();
                surface
                    .admitted()
                    .iter()
                    .filter(|name| !surface.forbidden().contains(name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Why `target` cannot start with a temporary right: it needs a tool whose
    /// work would outlive the right.
    fn detached_work_refusal(&self, target: &str) -> Option<String> {
        self.target_requirements(target)
            .0
            .into_iter()
            .find(|tool| DETACHED_WORK_TOOLS.contains(&tool.as_str()))
            .map(|tool| format!("it needs {tool}, which a temporary right never includes"))
    }

    /// Whether temporary rights matter for `caller` at the moment, and what
    /// they are cut to. `None` leaves every calculation as it is without
    /// them.
    ///
    /// # Concurrency
    /// The caller holds the manager lock and must not hold `active`.
    pub(super) fn grant_scope(
        &self,
        manager: &SessionManager,
        caller: &DelegationCaller,
        assigned: bool,
    ) -> Option<GrantScope> {
        self.grant_policy.as_ref()?;
        if !may_receive_grants(caller.role)
            || (!assigned && !self.grants.has_unspent(&caller.session, Instant::now()))
        {
            return None;
        }
        let root = caller.root_denials.as_ref()?.root.clone();
        let (_, root_sandbox) = self.parent_rights_ceiling(manager, &root)?;
        let cut = if self.live_mode.current().is_some() {
            None
        } else if let Ok(session) = manager.get(&caller.session) {
            Some(RuntimeCut {
                mode: session.mode(),
                activation: session.activation().clone(),
                base: session.base_activation().clone(),
            })
        } else {
            let view = self.checked_out_parent(&caller.session)?;
            Some(RuntimeCut {
                mode: view.mode,
                activation: view.activation,
                base: view.base_activation,
            })
        };
        Some(GrantScope {
            root,
            root_sandbox,
            cut,
        })
    }

    /// What the grants of `caller` are measured against for one start. The
    /// target list and the admission both build it here.
    ///
    /// # Returns
    /// `None` if no grant may count: not a worker, not openable, or a worker
    /// that starts without one and needs work a grant would take away.
    pub(super) fn start_facts<'a>(
        &'a self,
        scope: &'a GrantScope,
        caller: &'a DelegationCaller,
        handoff: &HandOff<'a>,
    ) -> Option<StartFacts<'a>> {
        let policy = self.grant_policy.as_ref()?;
        let denials = caller.root_denials.as_ref()?;
        if handoff.target_role != AgentRoleId::Worker
            || !(handoff.permanent || self.openable(caller, handoff.target_role, handoff.target))
        {
            return None;
        }
        let blocked = self.detached_work_refusal(handoff.target);
        if blocked.is_some()
            && handoff.permanent
            && self
                .missing_requirement(
                    handoff.target,
                    handoff.delegable,
                    handoff.sandbox.permissions(),
                )
                .is_none()
        {
            return None;
        }
        let mut tools = self.admitted_tools(handoff.target);
        tools.retain(|tool| {
            policy.permission_of(tool).is_some()
                && !denials.denies_tool(tool)
                && scope.cut.as_ref().is_none_or(|cut| cut.allows(tool))
        });
        Some(StartFacts {
            policy,
            receiver: &caller.session,
            root: &scope.root,
            worker: handoff.target,
            closed: !handoff.permanent,
            tools,
            required_permissions: self.target_requirements(handoff.target).1,
            delegable: handoff.delegable,
            sandbox: handoff.sandbox,
            root_sandbox: handoff.unchanged.then_some(&scope.root_sandbox),
            mode: scope.cut.as_ref().map(|cut| cut.mode),
            blocked,
        })
    }

    /// The rights ceiling of the admitted `child` below `parent`: that of the
    /// parent, plus the grants this very child was started with and that are
    /// still in force.
    ///
    /// # Concurrency
    /// The caller holds the manager lock and must not hold `active`.
    pub(super) fn child_rights_ceiling(
        &self,
        manager: &SessionManager,
        child: &SessionId,
        parent: &SessionId,
    ) -> Option<(SessionActivation, SandboxSpec)> {
        let (activation, sandbox) = self.parent_rights_ceiling(manager, parent)?;
        let Some(rights) = self.grants.worker_rights(child, Instant::now()) else {
            return Some((activation, sandbox));
        };
        let widened = self
            .root_for(child)
            .and_then(|root| self.parent_rights_ceiling(manager, &root))
            .and_then(|(_, root)| {
                widened_sandbox(&root, &sandbox, &rights.permissions, &rights.hosts)
            });
        Some((
            crate::delegation_grants::with_granted_tools(&activation, &rights.tools),
            widened.unwrap_or(sandbox),
        ))
    }

    // ── Temporary rights: missing rights ──

    /// The role of `session` if its missing rights are recorded: an admitted
    /// orchestrator that is still running. Never the root.
    ///
    /// # Concurrency
    /// The caller must not hold `active`.
    fn needing_role(&self, session: &SessionId) -> Option<String> {
        self.grant_policy.as_ref()?;
        let record = self.child_record(session)?;
        let role = self.roles.get(&record.role)?.organizational_role;
        (may_receive_grants(role) && !record.status.is_terminal()).then_some(record.role)
    }

    /// What `caller` holds, if its missing rights are recorded.
    ///
    /// # Concurrency
    /// The caller holds the manager lock and must not hold `active`.
    pub(super) fn need_base(
        &self,
        manager: &SessionManager,
        caller: &SessionId,
    ) -> Option<NeedBase> {
        let role = self.needing_role(caller)?;
        let (delegable, sandbox) = self.parent_rights(manager, caller, true)?;
        Some(NeedBase {
            session: caller.clone(),
            role,
            delegable,
            sandbox,
        })
    }

    /// Records that `target` is not granted to `session`. Whether the name
    /// exists must not make a difference here or for the caller.
    ///
    /// # Concurrency
    /// The caller must not hold `active`.
    pub(super) fn record_hidden_target(
        &self,
        session: &SessionId,
        call_id: &ToolCallId,
        target: &str,
    ) {
        let missing = MissingRights {
            target: target.to_owned(),
            target_not_granted: true,
            ..MissingRights::default()
        };
        self.record_need(session, Some(call_id), missing);
    }

    /// Records a missing right for `session`, if it is an orchestrator whose
    /// needs are recorded.
    pub(super) fn record_need(
        &self,
        session: &SessionId,
        call_id: Option<&ToolCallId>,
        mut missing: MissingRights,
    ) -> Option<String> {
        let policy = self.grant_policy.as_ref()?;
        let role = self.needing_role(session)?;
        missing
            .tools
            .retain(|tool| policy.permission_of(tool).is_some());
        if !missing.target_not_granted && missing.tools.is_empty() && missing.permissions.is_empty()
        {
            return None;
        }
        self.grants
            .record(session, &role, call_id, None, missing, Instant::now())
    }

    /// Records which rights for `tools` and `permissions` of `target` are
    /// missing for good. What only the mode or a runtime switch takes away is
    /// no missing right, and what no grant may contain is left out.
    ///
    /// # Concurrency
    /// Takes the leaf lock of the book only.
    pub(super) fn record_missing(
        &self,
        base: &NeedBase,
        call_id: &ToolCallId,
        child: Option<&SessionId>,
        target: &str,
        tools: impl IntoIterator<Item = String>,
        permissions: BTreeSet<Permission>,
    ) {
        let Some(policy) = &self.grant_policy else {
            return;
        };
        let held = base.sandbox.permissions();
        let mut missing = MissingRights {
            target: target.to_owned(),
            permissions,
            ..MissingRights::default()
        };
        for tool in tools {
            let Some(permission) = policy.permission_of(&tool) else {
                continue;
            };
            if !base
                .delegable
                .is_tool_enabled(&ToolName::new(tool.as_str()))
            {
                missing.permissions.insert(permission);
                missing.tools.insert(tool);
            }
        }
        missing
            .permissions
            .retain(|permission| !held.contains(*permission));
        if missing.tools.is_empty() && missing.permissions.is_empty() {
            return;
        }
        self.grants.record(
            &base.session,
            &base.role,
            Some(call_id),
            child,
            missing,
            Instant::now(),
        );
    }

    /// [`Self::record_missing`] for a refused start: everything `target`
    /// requires. Nothing is recorded if no temporary right could help.
    pub(super) fn record_missing_requirements(
        &self,
        base: &NeedBase,
        call_id: &ToolCallId,
        target: &str,
    ) {
        let Some(policy) = &self.grant_policy else {
            return;
        };
        let (tools, permissions) = self.target_requirements(target);
        let hopeless = tools.iter().any(|tool| {
            policy.permission_of(tool).is_none()
                && !base
                    .delegable
                    .is_tool_enabled(&ToolName::new(tool.as_str()))
        });
        if hopeless || self.detached_work_refusal(target).is_some() {
            return;
        }
        self.record_missing(base, call_id, None, target, tools, permissions);
    }

    // ── Temporary rights: granting ──

    /// Whether the root could use `tool` itself or have it used: it holds the
    /// tool, or an agent it may start has it or may pass it on.
    fn root_holds(&self, root: &DelegationCaller, denials: &RootDenials, tool: &str) -> bool {
        let is_tool = |name: &String| name == tool;
        (self
            .root_tools
            .get()
            .is_some_and(|names| names.contains(tool))
            && denials.enables_tool(tool))
            || self.roles.iter().any(|(name, role)| {
                self.permanently_granted(root, role.organizational_role, name)
                    && self.definition_of(name).is_some_and(|definition| {
                        let surface = definition.tool_surface();
                        (surface.admitted().iter().any(is_tool)
                            && !surface.forbidden().iter().any(is_tool))
                            || definition
                                .spawn_contract()
                                .pass_on_tools()
                                .iter()
                                .any(is_tool)
                    })
            })
    }

    /// The orchestrators between `giver` and the running `receiver`, from the
    /// top down.
    fn grant_path(&self, giver: &SessionId, receiver: &ChildRecord) -> Option<Vec<(SessionId, String)>> {
        let mut path = Vec::new();
        let mut cursor = receiver.parent.clone();
        let mut visited = BTreeSet::from([receiver.child.as_str().to_owned()]);
        for _ in 0..=self.limits.max_depth {
            if &cursor == giver {
                path.reverse();
                return Some(path);
            }
            if !visited.insert(cursor.as_str().to_owned()) {
                return None;
            }
            let record = self.child_record(&cursor)?;
            if record.child != cursor
                || record.status.is_terminal()
                || self.child_cancel_token(&cursor)?.is_cancelled()
                || !may_receive_grants(self.roles.get(&record.role)?.organizational_role)
            {
                return None;
            }
            path.push((record.child, record.role));
            cursor = record.parent;
        }
        None
    }

    /// Checks a call of `giver` against the tree as it is now. Asked before
    /// the user is, and again when the grant becomes active; the mode of the
    /// session makes no exception.
    ///
    /// # Returns
    /// The receiver and the rights it does not hold already.
    ///
    /// # Errors
    /// The first violated rule, for the model.
    fn checked_grant(
        &self,
        giver: &SessionId,
        call: &GrantCall,
        now: Instant,
    ) -> Result<CheckedGrant, String> {
        call.distribution.require_worker_only()?;
        let policy = self
            .grant_policy
            .as_ref()
            .ok_or_else(|| GRANTS_UNAVAILABLE.to_owned())?;
        let unknown = || NO_SUCH_GRANT.to_owned();
        let (receiver, recorded) = match call.subject() {
            GrantSubject::Request(id) => {
                let request = self.grants.open_request(id, now).ok_or_else(unknown)?;
                (request.session, Some(request.missing))
            }
            GrantSubject::Run(run) => (run.clone(), None),
        };
        if &receiver == giver || self.root_for(&receiver).as_ref() != Some(giver) {
            return Err(unknown());
        }
        let running = self.child_record(&receiver).ok_or_else(unknown)?;
        let role = self
            .roles
            .get(&running.role)
            .map(|definition| definition.organizational_role)
            .filter(|role| may_receive_grants(*role))
            .ok_or_else(|| "only an orchestrator can hold a temporary right".to_owned())?;
        if running.status.is_terminal()
            || self
                .child_cancel_token(&receiver)
                .is_none_or(|token| token.is_cancelled())
        {
            return Err("this orchestrator has already ended".to_owned());
        }
        if self.child_backend.is_some() {
            return Err(
                "this orchestrator runs outside this process and cannot hold a temporary right"
                    .to_owned(),
            );
        }
        let path = self.grant_path(giver, &running).ok_or_else(unknown)?;

        let manager = self
            .manager
            .lock()
            .map_err(|_| "session manager lock is poisoned".to_owned())?;
        let (root_role, root_grants) = self
            .root_assistant_grants(&manager, giver)
            .ok_or_else(|| "only the root assistant can give a temporary right".to_owned())?;
        let root = self.delegation_caller(&manager, giver, root_role, &root_grants);
        let caller = self.delegation_caller(&manager, &receiver, role, &[]);
        let own_denials = manager
            .get(&receiver)
            .map(RootDenials::of_session)
            .ok()
            .or_else(|| {
                self.checked_out_parent(&receiver)
                    .map(|view| RootDenials::of_checked_out(receiver.clone(), view))
            })
            .ok_or_else(unknown)?;
        let (_, root_sandbox) = self
            .parent_rights_ceiling(&manager, giver)
            .ok_or_else(unknown)?;
        // Without the mode of the receiver: that cuts every start anyway.
        let (delegable, sandbox) = self
            .parent_rights(&manager, &receiver, true)
            .ok_or_else(unknown)?;
        drop(manager);
        let root_denials = root.root_denials.as_ref().ok_or_else(unknown)?;

        let mut rights = call.wanted(recorded.as_ref())?;
        // The record of an undeclared worker names only the target. The tools
        // it cannot start without belong to the right, and the question names
        // them.
        if let Some(missing) = recorded
            .as_ref()
            .filter(|missing| missing.target_not_granted && missing.tools.is_empty())
        {
            rights
                .tools
                .extend(self.target_requirements(&missing.target).0);
        }
        let startable = |name: &str| {
            self.roles
                .get(name)
                .is_some_and(|role| self.openable(&caller, role.organizational_role, name))
                && !own_denials.denies(name)
                && (rights.targets.contains(name)
                    || self.permanently_granted(&caller, AgentRoleId::Worker, name))
        };
        let scope: Vec<String> = if rights.workers.is_empty() {
            self.roles
                .keys()
                .filter(|name| startable(name) && self.detached_work_refusal(name).is_none())
                .cloned()
                .collect()
        } else {
            for name in &rights.workers {
                if !startable(name) {
                    return Err(format!(
                        "'{}' is no worker this orchestrator can start with this right",
                        display_name(name)
                    ));
                }
                if let Some(reason) = self.detached_work_refusal(name) {
                    return Err(format!(
                        "'{}' cannot start with a temporary right: {reason}",
                        display_name(name)
                    ));
                }
            }
            rights.workers.iter().cloned().collect()
        };

        let held = sandbox.permissions();
        let mut permissions = BTreeSet::new();
        for tool in &rights.tools {
            let shown = display_name(tool);
            let permission = policy
                .permission_of(tool)
                .ok_or_else(|| format!("'{shown}' cannot be granted"))?;
            if root_denials.denies_tool(tool) || !self.root_holds(&root, root_denials, tool) {
                return Err(format!(
                    "'{shown}' cannot be granted: this session can neither use it nor pass it on"
                ));
            }
            if !scope
                .iter()
                .any(|worker| self.admitted_tools(worker).contains(tool))
            {
                return Err(format!("no worker in scope may use '{shown}'"));
            }
            if !held.contains(permission) {
                permissions.insert(permission);
            }
        }
        // Only for workers named in the grant: a grant for any worker must not
        // collect the needs of all of them.
        if !rights.workers.is_empty() {
            for worker in &scope {
                permissions.extend(
                    self.target_requirements(worker)
                        .1
                        .into_iter()
                        .filter(|permission| !held.contains(*permission)),
                );
            }
        }
        if let Some(permission) = permissions
            .iter()
            .find(|permission| !root_sandbox.permissions().contains(**permission))
        {
            return Err(format!(
                "permission {permission:?} cannot be granted: this session does not hold it"
            ));
        }
        if let Some(host) = rights
            .hosts
            .iter()
            .find(|host| !root_sandbox.network_scope().allows(host))
        {
            return Err(format!(
                "host '{}' cannot be granted: this session may not reach it",
                display_name(host)
            ));
        }

        rights
            .targets
            .retain(|name| !self.permanently_granted(&caller, AgentRoleId::Worker, name));
        rights.tools.retain(|tool| {
            !delegable.is_tool_enabled(&ToolName::new(tool.as_str()))
                || policy
                    .permission_of(tool)
                    .is_some_and(|permission| permissions.contains(&permission))
        });
        rights
            .hosts
            .retain(|host| !sandbox.network_scope().allows(host));
        if !rights.hosts.is_empty()
            && !held.contains(Permission::NetworkAccess)
            && !permissions.contains(&Permission::NetworkAccess)
        {
            return Err(
                "a host is of no use without a tool that may reach the network; grant that as well"
                    .to_owned(),
            );
        }
        if !(permissions.is_empty() && rights.hosts.is_empty())
            && widened_sandbox(&root_sandbox, &sandbox, &permissions, &rights.hosts).is_none()
        {
            return Err("the sandbox of this orchestrator cannot be widened that way".to_owned());
        }
        // Resolve implicit targets once for the question. A different set
        // at activation needs fresh consent, later roster growth never
        // widens a grant. Do this after computing explicit worker needs.
        if scope.is_empty() {
            return Err("no eligible worker in the approved scope".to_owned());
        }
        rights.workers = scope.into_iter().collect();
        rights.permissions = permissions;
        if rights.is_empty() {
            return Err("this orchestrator already holds all of this".to_owned());
        }
        Ok(CheckedGrant {
            receiver,
            receiver_role: running.role,
            path,
            rights,
        })
    }

    /// The role and the child orchestrator grants of `root`, if it is the
    /// assistant the user talks to: a user interface, or a hosted root without
    /// a definition of its own.
    fn root_assistant_grants(
        &self,
        manager: &SessionManager,
        root: &SessionId,
    ) -> Option<(AgentRoleId, Vec<String>)> {
        let external = self
            .external_root_parent
            .as_ref()
            .filter(|external| &external.session_id == root);
        let context = if let Ok(session) = manager.get(root) {
            session.spawn_context().cloned()?
        } else {
            external.map(|external| external.spawn_context.clone())?
        };
        let gives = match context.organizational_role {
            AgentRoleId::UserInterface => true,
            AgentRoleId::RootOrchestrator => external
                .is_some_and(|external| external.declared_workers == DeclaredWorkers::SpawnMatrix),
            _ => false,
        };
        gives.then_some((
            context.organizational_role,
            context.allowed_child_orchestrators,
        ))
    }

    /// Checks a call and keeps it for the answer of the user.
    ///
    /// # Returns
    /// The question.
    ///
    /// # Errors
    /// The reason for the model; nothing is kept then.
    pub(super) fn prepare_grant(
        &self,
        giver: &SessionId,
        call_id: &ToolCallId,
        arguments: &serde_json::Value,
    ) -> Result<String, String> {
        if self.grant_policy.is_none() {
            return Err(GRANTS_UNAVAILABLE.to_owned());
        }
        let now = Instant::now();
        // An earlier review of this call must not survive a refused one.
        let _ = self.grants.take_prepared(giver, call_id, now);
        let call = GrantCall::parse(arguments)?;
        let checked = self.checked_grant(giver, &call, now)?;
        let text = question(&call, &checked)?;
        self.grants.prepare(giver, call_id, call, checked, now);
        Ok(text)
    }

    /// Activates the temporary right of the reviewed call `call_id`.
    ///
    /// # Description
    /// The call must have been reviewed ([`harw_extension_api::AgentSpawner::review_grant`]),
    /// also in full mode. Only explicit consent for this exact call counts.
    /// Everything is checked
    /// again, and the time of the right starts now. An approval works once,
    /// even if the activation fails.
    ///
    /// # Arguments
    /// - `giver` (`&SessionId`): the root session that made the call.
    /// - `call_id` (`&ToolCallId`): the call.
    ///
    /// # Returns
    /// The new right.
    ///
    /// # Errors
    /// No reviewed call, no approval, or a rule that does not hold any more.
    ///
    /// # Concurrency
    /// Short locks, one after the other; must not be called while a
    /// controller lock is held.
    pub fn activate_grant(
        &self,
        giver: &SessionId,
        call_id: &ToolCallId,
    ) -> Result<GrantSummary, AgentSpawnError> {
        if self.grant_policy.is_none() {
            return Err(Self::reject(GRANTS_UNAVAILABLE));
        }
        let now = Instant::now();
        let prepared = self
            .grants
            .take_prepared(giver, call_id, now)
            .ok_or_else(|| Self::reject("no reviewed temporary right waits for this call"))?;
        let approval = if prepared.approved {
            GrantApproval::User
        } else {
            return Err(Self::reject(
                "the user has not approved this temporary right",
            ));
        };
        let checked = self
            .checked_grant(giver, &prepared.call, now)
            .map_err(Self::reject)?;
        // The user agreed to what the question showed and to nothing else.
        if !prepared.checked.covers(&checked) {
            return Err(Self::reject(
                "the rights of this orchestrator changed since the question; ask again",
            ));
        }
        // Under `active`: the end of the receiver's run either is seen here
        // or finds the new grant.
        let active = self
            .active
            .lock()
            .map_err(|_| Self::reject("child registry lock is poisoned"))?;
        let running = active
            .get(checked.receiver.as_str())
            .is_some_and(|record| !record.status.is_terminal())
            && self
                .child_cancel_token(&checked.receiver)
                .is_some_and(|token| !token.is_cancelled());
        if !running {
            return Err(Self::reject("this orchestrator has already ended"));
        }
        Ok(self.grants.activate(prepared, checked, approval, now))
    }

    /// Takes a temporary right back, or refuses an open request.
    ///
    /// # Description
    /// New starts stop at once. The workers started with the right are
    /// cancelled together with everything below them; the receiver and its
    /// other workers go on. The receiver gets `explanation` once per cancelled
    /// worker.
    ///
    /// # Arguments
    /// - `giver` (`&SessionId`): the root session that gave the right.
    /// - `id` (`&str`): the id of a right or of an open request.
    /// - `explanation` (`Option<&str>`): a sentence for the receiver.
    ///
    /// # Returns
    /// What was ended.
    ///
    /// # Errors
    /// One and the same for a foreign, ended and unknown id.
    ///
    /// # Concurrency
    /// Short locks, one after the other; must not be called while a
    /// controller lock is held.
    pub fn revoke_grant(
        &self,
        giver: &SessionId,
        id: &str,
        explanation: Option<&str>,
    ) -> Result<GrantRevocation, AgentSpawnError> {
        let now = Instant::now();
        let Some((receiver, workers)) = self.grants.revoke(giver, id, now) else {
            let own = self.grants.open_request(id, now).is_some_and(|request| {
                &request.session != giver && self.root_for(&request.session).as_ref() == Some(giver)
            });
            return if own && self.grants.refuse_request(id, now) {
                Ok(GrantRevocation {
                    id: id.to_owned(),
                    cancelled: Vec::new(),
                })
            } else {
                Err(Self::reject(NO_SUCH_GRANT))
            };
        };
        let cancelled = self.stop_grant_workers(workers);
        for worker in &cancelled {
            self.explain_revocation(&receiver, worker, explanation);
        }
        Ok(GrantRevocation {
            id: id.to_owned(),
            cancelled,
        })
    }

    /// Ends the temporary rights the run of `session` held and stops the
    /// workers started with them. A worker in the background has a cancel
    /// token of its own, so the end of its parent alone would not reach it.
    ///
    /// # Concurrency
    /// Short locks, one after the other; must not be called while `active`
    /// or `cancellations` is held.
    pub(super) fn end_grants_of_run(&self, session: &SessionId) {
        let workers = self.grants.run_ended(session, Instant::now());
        self.stop_grant_workers(workers);
    }

    /// Cancels `workers` and everything below them.
    ///
    /// # Returns
    /// Those that were still working.
    fn stop_grant_workers(&self, workers: Vec<SessionId>) -> Vec<SessionId> {
        let mut cancelled = Vec::new();
        for worker in workers {
            for descendant in self.list_descendants_for(&worker) {
                self.request_cancellation_with_reason(&descendant.child, CancelReason::Parent);
            }
            let working = self
                .child_record(&worker)
                .is_some_and(|record| !record.status.is_terminal());
            if self.request_cancellation_with_reason(&worker, CancelReason::Parent) && working {
                cancelled.push(worker);
            }
        }
        cancelled
    }

    /// Tells `receiver` why its `worker` was cancelled. Never through
    /// `deliver_to_child`: that would answer an open question.
    fn explain_revocation(
        &self,
        receiver: &SessionId,
        worker: &SessionId,
        explanation: Option<&str>,
    ) {
        let Some(explanation) = explanation.map(str::trim).filter(|text| !text.is_empty()) else {
            return;
        };
        let delivered = BackgroundResult::capture(
            receiver.clone(),
            BackgroundSource::ChildMessage {
                child: worker.clone(),
                question: false,
            },
            format!(
                "The temporary right this agent was started with was taken back, and the agent \
                 was stopped. Reason: {}",
                escape_line(explanation, REVOKE_EXPLANATION_MAX_CHARS)
            ),
        )
        .is_some_and(|notice| self.comms.deliver_result_to_running_child(notice));
        if !delivered {
            tracing::debug!(
                receiver = %receiver,
                child = %worker,
                "delegation_grant.revocation_notice_not_delivered"
            );
        }
    }

    /// Notes that `session` asks its root for the right behind its own open
    /// request `id`.
    ///
    /// # Arguments
    /// - `session` (`&SessionId`): the orchestrator that lacks the right.
    /// - `id` (`&str`): the id of its request.
    ///
    /// # Errors
    /// One and the same for a foreign, closed and unknown id.
    ///
    /// # Concurrency
    /// Leaf lock.
    pub fn ask_right_request(&self, session: &SessionId, id: &str) -> Result<(), AgentSpawnError> {
        if self.grants.mark_asked(session, id, Instant::now()) {
            Ok(())
        } else {
            Err(Self::reject(NO_SUCH_GRANT))
        }
    }

    /// What `session` may see: a root the rights it gave and the open
    /// requests below it, an orchestrator its own rights and requests and
    /// those that pass through it.
    pub fn grant_view_of(&self, session: &SessionId) -> GrantView {
        let now = Instant::now();
        let mut view = self.grants.view(session, now);
        if self.child_record(session).is_none() {
            view.requests = self
                .grants
                .open_requests(now)
                .into_iter()
                .filter(|request| self.root_for(&request.session).as_ref() == Some(session))
                .collect();
        }
        view
    }
}
