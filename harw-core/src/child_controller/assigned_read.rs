//! One local, in-process delegation from an appointed orchestrator through
//! one assigned child orchestrator to one named workspace reader.
//! No tool, wire representation, recovered lease or plan may install an owner.

use super::{ChildRecord, ManagedAgentSpawner};
use crate::cancel::{CancelReason, CancelToken};
use crate::session_manager::SessionManager;
use harw_agent_dsl::executable::SnapshotId;
use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{Permission, SandboxSpec, WorkspaceBinding};
use harw_extension_api::{AgentSpawnError, SpawnInput};
use harw_tools::ToolName;
use harw_types::{ApprovalActor, Principal, SessionId, ToolCallId};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A live admission, including the actual parent handoff, not a role label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub session: SessionId,
    pub handoff: ToolCallId,
    pub role: String,
    pub snapshot: SnapshotId,
}

/// Values from the current host and its compiled roster. The owner must
/// compare the entire input (including instructions, context and ceiling).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub root: SessionId,
    pub actor: ApprovalActor,
    pub human: Principal,
    pub root_snapshot: SnapshotId,
    pub workspace: WorkspaceBinding,
    pub issuer: Seat,
    pub supervisor: Seat,
    pub worker: String,
    pub worker_snapshot: SnapshotId,
    pub handoff: ToolCallId,
}

/// Explicit organization and task pins in the independent approval record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub path: String,
    pub job: Option<harw_types::WorkId>,
    pub criterion: Option<harw_types::ContentDigest>,
    pub family: String,
    pub clan: String,
    pub cell: String,
    pub goal: String,
    pub goal_revision: u64,
    pub plan: String,
    pub task: String,
    pub attempt: String,
    pub revision: u64,
    pub authority_epoch: u64,
}

/// Separate grants whose subjects are exactly the seats in `route`.
/// No execution permission for either supervisor is represented here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Powers {
    pub appoint_supervisor: bool,
    pub delegate_read_execution: bool,
    pub issue_derived_read: bool,
    pub distribute_to_reader: bool,
}

impl Powers {
    fn complete(self) -> bool {
        self.appoint_supervisor && self.delegate_read_execution
            && self.issue_derived_read && self.distribute_to_reader
    }
}

/// One-way epoch fence. Retain the other handle at the owner and invalidate
/// before requesting cancellation, including during registration races.
#[derive(Clone, Debug, Default)]
pub struct Revocation {
    invalid: Arc<std::sync::atomic::AtomicBool>,
    worker: Arc<std::sync::OnceLock<CancelToken>>,
}

impl Revocation {
    pub fn invalidate(&self) {
        self.invalid.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(token) = self.worker.get() {
            token.cancel(CancelReason::Parent);
        }
    }

    pub(super) fn attach(&self, token: &CancelToken) {
        if self.worker.set(token.clone()).is_err() || self.revoked() {
            token.cancel(CancelReason::Parent);
        }
    }

    pub fn revoked(&self) -> bool {
        self.invalid.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A consumed, single-start, single-tool-call release. The id belongs to
/// the root revocation namespace. The epoch and expiry may only be shortened.
pub struct Release {
    pub id: uuid::Uuid,
    pub fence: Revocation,
    pub route: Route,
    pub assignment: Assignment,
    /// Commitments to the two answered, independent one-shot prompts, in order.
    pub decisions: [harw_types::ContentDigest; 2],
    pub user_mandate: Powers,
    pub inherited: Powers,
    pub expires: Instant,
}

/// Proof of the compiled route and live *delegable* ceiling produced by
/// the controller. No deserialization, public constructor or execution right.
pub struct ReadOffer {
    route: Route,
    id: uuid::Uuid,
    definitions: [String; 3],
}

impl ReadOffer {
    pub fn route(&self) -> &Route { &self.route }
    pub fn id(&self) -> String { self.id.to_string() }
    pub fn definitions(&self) -> &[String; 3] { &self.definitions }

    /// The independent local owner supplies the decision, never the child.
    pub fn release(self, assignment: Assignment, user_mandate: Powers, inherited: Powers,
        expires: Instant, decisions: [harw_types::ContentDigest; 2]) -> Release {
        Release {
            id: self.id, fence: Revocation::default(), route: self.route,
            assignment, inherited, user_mandate, expires, decisions,
        }
    }
}

pub type Review<'a> = std::pin::Pin<Box<dyn std::future::Future<
    Output = Result<(), AgentSpawnError>> + Send + 'a>>;

/// Trusted host boundary. Atomically authenticate the human decision, current
/// task, membership, issuer, consent epoch, remaining quota and exact input,
/// then spend the id once even on later refusal. Return Ok(None) ONLY for
/// unrelated handoffs. Denial, revocation and unknown demanded facts are Err.
/// Revocation calls ManagedAgentSpawner::revoke_grant(root, id, ...) and
/// retries until registration or definitive refusal. Never call under a
/// controller lock. No built-in issuer exists for unattended/remote entry.
pub trait AssignedReadOwner: Send + Sync {
    fn executor(&self) -> Option<Arc<dyn harw_tools::executor::ToolExecutor>> { None }

    fn begin_read(&self, _receipt: &super::assigned_receipt::AssignedChildReceipt,
        _call: &ToolCallId) -> Option<harw_tools::executor::FinishAssignedRead> { None }


    /// Review outside all controller locks. A successful return is never
    /// itself authorization. Only consume can release a start.
    fn review<'a>(&'a self, _offer: ReadOffer, _input: &'a SpawnInput) -> Review<'a> {
        Box::pin(async { Ok(()) })
    }

    /// Clear a reviewed but unconsumed offer after a later refusal.
    fn finish_review(&self, _handoff: &ToolCallId) {}

    /// Non-consuming offer for selection. Cannot be activated directly.
    fn preview(&self, root: &SessionId, supervisor: &SessionId) -> Option<Release>;
    fn consume(&self, route: &Route, input: &SpawnInput) -> Result<Option<Release>, AgentSpawnError>;
}

pub(super) struct ReviewGuard {
    owner: Arc<dyn AssignedReadOwner>,
    handoff: ToolCallId,
}

impl Drop for ReviewGuard {
    fn drop(&mut self) {
        self.owner.finish_review(&self.handoff);
    }
}

pub(super) struct Binding {
    root: SessionId,
    actor: ApprovalActor,
    human: Principal,
    root_snapshot: SnapshotId,
    workspace: WorkspaceBinding,
    pub(super) owner: Arc<dyn AssignedReadOwner>,
}

impl Binding {
    pub(super) fn preview(&self, supervisor: &SessionId) -> Option<Release> {
        let hint = self.owner.preview(&self.root, supervisor)?;
        let route = &hint.route;
        (route.root == self.root && route.root_snapshot == self.root_snapshot
            && route.actor == self.actor && route.human == self.human
            && route.workspace == self.workspace && &route.supervisor.session == supervisor
            && hint.covers(route, Instant::now())).then_some(hint)
    }
}

fn exact(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.trim() == value
        && !value.contains('*') && !value.chars().any(char::is_control)
}

impl Release {
    pub fn covers(&self, route: &Route, now: Instant) -> bool {
        let a = &self.assignment;
        self.route == *route && !self.id.is_nil() && !self.fence.revoked()
            && self.decisions[0] != self.decisions[1]
            && self.user_mandate.complete() && self.inherited.complete()
            && exact(&a.path) && !a.path.contains(['?', '[', ']', '\u{005c}'])
            && harw_authority::FileWriteScope::exact_files([a.path.clone()]).is_ok()
            && a.job.is_some() == a.criterion.is_some()
            && a.job.as_ref().is_none_or(|id| id.as_str().strip_prefix("assigned-read-")
                .is_some_and(|s| !s.is_empty() && s.len() <= 64
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')))
            && a.authority_epoch > 0 && a.revision > 0 && a.goal_revision > 0
            && [&a.family, &a.clan, &a.cell, &a.goal, &a.plan, &a.task, &a.attempt]
                .iter().all(|v| exact(v))
            && self.expires > now
            && self.expires.saturating_duration_since(now) <= Duration::from_secs(60)
    }

    pub(super) fn live_in(&self, active: &BTreeMap<String, ChildRecord>) -> bool {
        let route = &self.route;
        let live = |seat: &Seat, parent: &SessionId| {
            active.get(seat.session.as_str()).is_some_and(|r| {
                r.child == seat.session && &r.parent == parent && r.role == seat.role
                    && r.handoff_call_id == seat.handoff && !r.status.is_terminal()
            })
        };
        live(&route.issuer, &route.root) && live(&route.supervisor, &route.issuer.session)
    }
}

impl ManagedAgentSpawner {
    /// Called once by the trusted local composition root before publication.
    pub fn bind_assigned_reader(
        &self, root: SessionId, human: Principal, actor: ApprovalActor,
        root_snapshot: SnapshotId, workspace: WorkspaceBinding,
        owner: Arc<dyn AssignedReadOwner>,
    ) -> bool {
        self.child_backend.is_none() && self.grant_policy.is_some()
            && human.kind() == harw_types::PrincipalKind::Human
            && human.surface() == harw_types::IngressSurface::Tui
            && human.tier() >= harw_types::PermissionTier::Operator
            && exact(human.id()) && human.approval_actor().as_ref() == Some(&actor)
            && matches!(&actor, ApprovalActor::Operator { id } if exact(id))
            && self.external_root_parent.as_ref().is_some_and(|registered|
                registered.session_id == root && registered.snapshot.as_ref() == Some(&root_snapshot)
                && registered.spawn_context.organizational_role == AgentRoleId::UserInterface
                && registered.spawn_context.approval_actor.as_ref() == Some(&actor)
                && registered.spawn_context.sandbox.workspace() == &workspace)
            && self.assigned_reader.set(Binding { root, human, actor, root_snapshot, workspace, owner }).is_ok()
    }

    /// The issuer and receiver are already running. A missing edge here
    /// provides no extra right. Only the normal admission can then succeed.
    pub(super) fn assigned_read(
        &self, worker: &str, input: &SpawnInput,
    ) -> Result<Option<Release>, AgentSpawnError> {
        let Some((binding, route)) = self.reader_route(worker, input)? else { return Ok(None) };
        let release = binding.owner.consume(&route, input)?;
        if release.as_ref().is_some_and(|r| !r.covers(&route, Instant::now())) {
            return Err(Self::reject("assigned read does not cover this handoff"));
        }
        Ok(release)
    }

    fn reader_route(&self, worker: &str, input: &SpawnInput)
        -> Result<Option<(&Binding, Route)>, AgentSpawnError>
    {
        let Some(binding) = self.assigned_reader.get() else { return Ok(None) };
        let Some(supervisor) = self.child_record(&input.parent_session_id) else { return Ok(None) };
        let Some(issuer) = self.child_record(&supervisor.parent) else { return Ok(None) };
        if issuer.parent != binding.root || issuer.child == supervisor.child
            || issuer.child == binding.root || supervisor.child == binding.root
            || issuer.status.is_terminal() || supervisor.status.is_terminal()
            || !exact(worker) || !exact(&issuer.role) || !exact(&supervisor.role)
        {
            return Ok(None);
        }
        let (Some(top), Some(sub), Some(leaf)) = (
            self.definition_of(&issuer.role), self.definition_of(&supervisor.role),
            self.definition_of(worker),
        ) else { return Ok(None) };
        let seat = |record: ChildRecord, snapshot| Seat {
            session: record.child, role: record.role, handoff: record.handoff_call_id, snapshot,
        };
        let route = Route {
            root: binding.root.clone(), actor: binding.actor.clone(), workspace: binding.workspace.clone(),
            human: binding.human.clone(), root_snapshot: binding.root_snapshot.clone(),
            issuer: seat(issuer, top.snapshot_id()), supervisor: seat(supervisor, sub.snapshot_id()),
            worker: worker.to_owned(), worker_snapshot: leaf.snapshot_id(),
            handoff: input.handoff_call_id.clone(),
        };
        if !self.matches_reader(&route) {
            return Ok(None);
        }
        Ok(Some((binding, route)))
    }

    pub(super) async fn prepare_assigned_read(
        &self, worker: &str, input: &SpawnInput, sandbox: &SandboxSpec, has_suggestions: bool,
    ) -> Result<Option<ReviewGuard>, AgentSpawnError> {
        let Some((binding, route)) = self.reader_route(worker, input)? else { return Ok(None) };
        let denied = || Self::reject("no independent read delegation");
        let read = ToolName::new("fs.read");
        {
            let manager = self.manager.lock().map_err(|_| denied())?;
            let (tools, bound) = self.parent_rights(&manager, &route.supervisor.session, false)
                .ok_or_else(denied)?;
            // Ordinary delegation stays on its existing path.
            if tools.is_tool_enabled(&read) && worker != "assigned-reader" {
                return Ok(None);
            }
            if has_suggestions || tools.explicitly_denies_tool(&read)
                || sandbox.ensure_child_of(&bound).is_err()
                || !self.read_ceiling(&manager, &route, sandbox)
            {
                return Err(denied());
            }
        }
        let top = self.definition_of(&route.issuer.role).ok_or_else(denied)?;
        let sub = self.definition_of(&route.supervisor.role).ok_or_else(denied)?;
        let leaf = self.definition_of(&route.worker).ok_or_else(denied)?;
        // A static pass-on ceiling constrains an independently granted
        // appointment. In particular it cannot mint an issue-derived power.
        let offer = ReadOffer {
            route, id: uuid::Uuid::new_v4(),
            definitions: [top.id().to_string(), sub.id().to_string(), leaf.id().to_string()],
        };
        binding.owner.review(offer, input).await?;
        Ok(Some(ReviewGuard {
            owner: Arc::clone(&binding.owner), handoff: input.handoff_call_id.clone(),
        }))
    }

    pub(super) fn matches_reader(&self, route: &Route) -> bool {
        let (Some(top), Some(sub), Some(leaf)) = (
            self.definition_of(&route.issuer.role), self.definition_of(&route.supervisor.role),
            self.definition_of(&route.worker),
        ) else { return false };
        if route.worker == "assigned-reader" && (route.issuer.role != "root-orchestrator"
            || route.supervisor.role != "assigned-read-supervisor"
            || !sub.spawn_contract().pass_on_tools().iter().any(|t| t == "fs.read")
            || sub.tool_surface().admitted().iter().any(|t| t == "fs.read"))
        {
            return false;
        }
        if top.snapshot_id() != route.issuer.snapshot
            || sub.snapshot_id() != route.supervisor.snapshot
            || leaf.snapshot_id() != route.worker_snapshot
            || top.role() != AgentRoleId::RootOrchestrator
            || sub.role() != AgentRoleId::ChildOrchestrator || leaf.role() != AgentRoleId::Worker
            || !top.spawn_contract().child_orchestrators().contains(&route.supervisor.role)
            || !top.spawn_contract().pass_on_tools().iter().any(|t| t == "fs.read")
            || !sub.spawn_contract().delegation_targets()
                .is_some_and(|names| names.iter().any(|name| name == &route.worker))
            || sub.tool_surface().forbidden().iter().any(|t| t == "fs.read")
            || !leaf.tool_surface().admitted().iter().any(|t| t == "fs.read")
            || leaf.tool_surface().forbidden().iter().any(|t| t == "fs.read")
            || leaf.tool_surface().admitted().iter().any(|t| t != "fs.read")
            || !leaf.spawn_contract().pass_on_tools().is_empty()
        {
            return false;
        }
        true
    }

    pub(super) fn read_ceiling(
        &self, manager: &SessionManager, route: &Route, sandbox: &SandboxSpec,
    ) -> bool {
        let current = |seat: &Seat| {
            manager.get(&seat.session).ok().and_then(|s| s.executable_snapshot_id().cloned())
                .or_else(|| self.checked_out_parent(&seat.session).and_then(|s| s.snapshot))
                .as_ref() == Some(&seat.snapshot)
        };
        let read = ToolName::new("fs.read");
        let holds = |session: &SessionId| self.parent_rights(manager, session, false)
            .is_some_and(|(tools, bound)| tools.is_tool_enabled(&read)
                && bound.workspace() == &route.workspace && sandbox.ensure_child_of(&bound).is_ok());
        let root_snapshot = manager.get(&route.root).ok()
            .and_then(|s| s.executable_snapshot_id().cloned())
            .or_else(|| self.checked_out_parent(&route.root).and_then(|s| s.snapshot))
            .or_else(|| self.external_root_parent.as_ref().filter(|r| r.session_id == route.root
                && r.spawn_context.approval_actor.as_ref() == Some(&route.actor)
                && r.spawn_context.sandbox.workspace() == &route.workspace)
                .and_then(|r| r.snapshot.clone()));
        root_snapshot.as_ref() == Some(&route.root_snapshot)
            && current(&route.issuer) && current(&route.supervisor)
            && holds(&route.root) && holds(&route.issuer.session)
            && sandbox.workspace() == &route.workspace
            && sandbox.permissions().iter().eq([Permission::ReadWorkspace])
            && sandbox.network_scope().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appointing_an_agent_never_mints_onward_rights() {
        let all = Powers { appoint_supervisor: true, delegate_read_execution: true,
            issue_derived_read: true, distribute_to_reader: true };
        assert!(all.complete());
        assert!(!Powers { issue_derived_read: false, ..all }.complete());
        assert!(!Powers { appoint_supervisor: false, ..all }.complete());
        assert!(!Powers { distribute_to_reader: false, ..all }.complete());
        assert!(!Powers { delegate_read_execution: false, ..all }.complete());
        for value in ["", " ", "cell*", "*", "task\n", " x"] {
            assert!(!exact(value));
        }
    }
}
