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

use super::{CheckedOutParent, ChildRecord, ManagedAgentSpawner};
use crate::activation::SessionActivation;
use crate::session::{AgentSession, mode_activation};
use crate::session_manager::SessionManager;
use harw_agent_dsl::executable::ExecutableAgentIr;
use harw_agent_dsl::ir_v2::ANY_CHILD_ORCHESTRATOR;
use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{Permission, PermissionSet};
use harw_extension_api::{SelectionRecord, TargetOrigin, UnsuitableTarget};
use harw_tools::ToolName;
use harw_types::{SessionId, ToolCallId};
use std::collections::{BTreeMap, BTreeSet};

/// Selection notes waiting for their admission; the oldest is dropped beyond
/// this. A turn starts far fewer children at once.
const SELECTION_NOTES_MAX: usize = 64;

/// Tools named in one [`tools_not_passed_on`] warning.
const LOST_TOOLS_NAMED_MAX: usize = 8;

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

/// Tools the child's definition admits and its registry serves, which its
/// parent may not pass on. Names only, capped; `None` without a loss.
pub(super) fn tools_not_passed_on(
    child: &AgentSession,
    definition: &ExecutableAgentIr,
    delegable: &SessionActivation,
) -> Option<String> {
    let surface = definition.tool_surface();
    let served = served_tools(child);
    let lost: BTreeSet<&String> = surface
        .admitted()
        .iter()
        .filter(|name| {
            !surface.forbidden().contains(name)
                && served.contains(name.as_str())
                && !delegable.is_tool_enabled(&ToolName::new(name.as_str()))
        })
        .collect();
    if lost.is_empty() {
        return None;
    }
    let mut named: Vec<String> = lost
        .iter()
        .take(LOST_TOOLS_NAMED_MAX)
        .map(|name| (*name).clone())
        .collect();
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
        DelegationCaller {
            session: caller.clone(),
            role,
            child_orchestrators: self.expanded_child_orchestrators(role, raw_child_orchestrators),
            declared: self.declared_workers(caller),
            root_denials: self.root_denials(manager, caller),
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

    /// Whether `caller` may start `target` at all.
    ///
    /// 1. The spawn matrix with the expanded grants ([`Self::spawn_permitted`]).
    /// 2. No denial of the root session. If the caller is the root and its
    ///    own definition declares the worker, the denial only hides the
    ///    target from its model.
    /// 3. Workers only as declared; seats of the user interface are exempt.
    ///
    /// A `false` must surface as the one neutral refusal and nowhere else.
    pub(super) fn target_granted(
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
                    || (!names.is_empty()
                        && custom(target)
                        && !names.iter().any(|name| custom(name)))
            }
        }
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
            .roles
            .get(target)
            .and_then(|definition| definition.registry_factory.executable_agent_ir(target))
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
            !served.contains(tool)
                || !child
                    .activation()
                    .is_tool_enabled(&ToolName::new(tool.as_str()))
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
        delegable: &SessionActivation,
        permissions: &PermissionSet,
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
        .or_else(|| self.missing_requirement(target, delegable, permissions))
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
}
