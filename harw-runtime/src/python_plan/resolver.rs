//! One generation per trusted local root. All handles are host-only.
//! A compiled feature, an actor label or a draft supplies no authorization.
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}};

use harw_authority::{Permission, SandboxSpec};
use harw_core::session::{AgentSession, SessionState};
use harw_knowledge::KnowledgeStore;
use harw_registry_defaults::{WorkbenchContextProvider, memory_tools::ToolMemory};
use harw_tool_python::planning::{NAME, PlanResolver, PlanView};
use harw_tools::{ToolCall, ToolExecutionContext};
use harw_agent_artifact::ArtifactDigest;
use harw_types::{ApprovalActor, ContentDigest, Principal, PrincipalKind, SessionId, ToolCallId, TurnId};

use super::MountError;
use crate::assembly::SessionLifecycleHook;

/// Retain only in the authenticating host. Drop or revoke *before* replacing
/// any environment, policy, descriptor, scope, reference set or grant.
/// A new generation requires a fresh session assembly and discovery.
pub struct PlanOwner(Arc<State>);

/// A trusted host must independently authenticate the agent, the human
/// and the grant for this exact artifact, session, projection, environment,
/// references and generation. A label, plan or SDK default cannot implement
/// this check. No product issuer is currently registered.
pub trait PlanMandate: Send + Sync {
    fn current_approval(
        &self, agent: &Principal, artifact: &ArtifactDigest, view: &PlanView,
    ) -> Option<Principal>;
}

struct State {
    artifact: ArtifactDigest,
    approver: Principal,
    mandate: Arc<dyn PlanMandate>,
    view: Arc<PlanView>,
    principal: Principal,
    store_root: std::path::PathBuf,
    bound: AtomicBool,
    closed: AtomicBool,
    active: Mutex<Option<Arc<Invocation>>>,
}

struct Invocation {
    turn: TurnId,
    call: ToolCallId,
    arguments: ContentDigest,
}

/// A weak attachment. Keeping a registry or an old executor alive cannot
/// keep the grant alive. There is no model constructor or wire decoder.
pub struct PlanAttachment(Weak<State>);

/// Retain only across this admitted, non-parallel dispatch. Drop on return,
/// cancellation or unwind, before the next call or approval retry.
#[must_use]
pub(crate) struct CallWindow(Weak<State>, Arc<Invocation>);

impl Drop for CallWindow {
    fn drop(&mut self) {
        if let Some(state) = self.0.upgrade()
            && let Ok(mut active) = state.active.lock()
            && active.as_ref().is_some_and(|call| Arc::ptr_eq(call, &self.1))
        {
            *active = None;
        }
    }
}

fn same_principal(expected: &Principal, current: &Principal) -> bool {
    current == expected && !current.id().trim().is_empty()
}

fn independent_approval(agent: &Principal, human: &Principal, actor: &ApprovalActor) -> bool {
    agent.kind() == PrincipalKind::Model
        && agent.approval_actor().is_none()
        && !agent.id().trim().is_empty()
        && human.kind() == PrincipalKind::Human
        && !human.id().trim().is_empty()
        && human.id() != agent.id()
        && human.approval_actor().as_ref() == Some(actor)
        && matches!(actor, ApprovalActor::Operator { id } if id.as_str() != agent.id())
}

impl State {
    fn authorized(&self) -> bool {
        self.mandate.current_approval(&self.principal, &self.artifact, &self.view)
            .is_some_and(|human| same_principal(&self.approver, &human)
                && independent_approval(&self.principal, &human, self.view.scope.submitter()))
    }
}

impl Invocation {
    fn matches(&self, turn: &TurnId, call: &ToolCall) -> bool {
        &self.turn == turn && self.call == call.id && arguments(call) == Some(self.arguments)
    }
}

fn arguments(call: &ToolCall) -> Option<ContentDigest> {
    if call.name.as_str() != NAME || call.id.as_str().trim().is_empty() {
        return None;
    }
    let object = call.arguments.as_object()?;
    if object.len() != 3 || object.get("revision")?.as_str()?.len() != 64
        || object.get("action")?.as_str()?.len() > 8
        || object.get("draft_json")?.as_str()?.len() > 256 * 1024
    {
        return None;
    }
    let bytes = serde_json::to_vec(&call.arguments).ok()?;
    Some(ContentDigest::of(&bytes))
}

impl PlanOwner {
    /// Requires an already authorized host view. The environment owner must
    /// supply real revision, ABI manifest, generation and operation pins.
    pub fn from_authorized_view(
        principal: Principal, artifact: ArtifactDigest, view: PlanView,
        store: &KnowledgeStore, mandate: Arc<dyn PlanMandate>,
    ) -> Result<Self, MountError> {
        let approver = mandate.current_approval(&principal, &artifact, &view)
            .ok_or(MountError::InvalidBinding)?;
        if !independent_approval(&principal, &approver, view.scope.submitter()) {
            return Err(MountError::InvalidBinding);
        }
        Ok(Self(Arc::new(State {
            view: Arc::new(view), principal, artifact, mandate, approver, store_root: store.root().to_owned(),
            bound: AtomicBool::new(false), closed: AtomicBool::new(false),
            active: Mutex::new(None),
        })))
    }

    pub fn attachment(&self) -> PlanAttachment {
        PlanAttachment(Arc::downgrade(&self.0))
    }

    pub fn revoke(&self) {
        self.0.closed.store(true, Ordering::Release);
    }

}

impl SessionResolver {
    pub(crate) fn verify_session(&self, session: &AgentSession, principal: &Principal)
        -> Result<(), MountError>
    {
        let state = self.source.upgrade().ok_or(MountError::InvalidBinding)?;
        let spawn = session.spawn_context().ok_or(MountError::InvalidBinding)?;
        let snapshot = session.executable_snapshot_id().ok_or(MountError::InvalidBinding)?;
        if !same_principal(&state.principal, principal) || session.id() != &state.view.session
            || session.parent_session_id().is_some()
            || spawn.sandbox != self.sandbox
            || snapshot.to_string() != state.view.agent_snapshot
            || spawn.approval_actor.is_some()
            || self.current().is_none()
        {
            return Err(MountError::InvalidBinding);
        }
        Ok(())
    }

    /// Called by the trusted dispatcher only AFTER normal policy admission.
    /// Cross-check against the live session, never against tool arguments.
    pub(crate) fn enter(
        &self, session: &AgentSession, principal: &Principal,
        ctx: &ToolExecutionContext, call: &ToolCall,
    ) -> Result<CallWindow, MountError> {
        let state = self.source.upgrade().ok_or(MountError::InvalidBinding)?;
        self.verify_session(session, principal)?;
        if !matches!(session.state(), SessionState::Running)
            || session.current_turn() != Some(ctx.turn_id())
            || ctx.session_id() != session.id() || ctx.sandbox() != &self.sandbox
            || ctx.cancel().is_none_or(|c| c.is_cancelled())
        {
            return Err(MountError::InvalidBinding);
        }
        state.open(Invocation {
            turn: ctx.turn_id().clone(), call: call.id.clone(),
            arguments: arguments(call).ok_or(MountError::InvalidBinding)?,
        })
    }
}

impl Drop for PlanOwner {
    fn drop(&mut self) { self.revoke(); }
}

impl State {
    fn open(self: &Arc<Self>, invocation: Invocation) -> Result<CallWindow, MountError> {
        let mut active = self.active.lock().map_err(|_| MountError::InvalidBinding)?;
        if !self.bound.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
            || active.is_some()
        {
            return Err(MountError::InvalidBinding);
        }
        let call = Arc::new(invocation);
        *active = Some(call.clone());
        Ok(CallWindow(Arc::downgrade(self), call))
    }

    fn matches_call(&self, turn: &TurnId, call: &ToolCall) -> bool {
        let Ok(active) = self.active.lock() else { return false };
        active.as_ref().is_some_and(|a| a.matches(turn, call))
            && !self.closed.load(Ordering::Acquire)
    }
}

pub(crate) struct SessionResolver {
    source: Weak<State>,
    workbench: WorkbenchContextProvider,
    sandbox: SandboxSpec,
}

impl PlanAttachment {
    pub(crate) fn bind(
        self, principal: &Principal, session: &SessionId, embedded: &crate::embedded::EmbeddedAgent, snapshot: &str,
        sandbox: &SandboxSpec, store: &Arc<KnowledgeStore>, memory: ToolMemory,
    ) -> Result<Arc<SessionResolver>, MountError> {
        let state = self.0.upgrade().ok_or(MountError::InvalidBinding)?;
        let view = &state.view;
        let ws = sandbox.workspace();
        if state.closed.load(Ordering::Acquire) || !same_principal(&state.principal, principal)
            || embedded.digest() != &state.artifact || embedded.root_id() != principal.id()
            || !state.authorized() || &view.session != session
            || view.agent_snapshot != snapshot || state.store_root.as_path() != store.root()
            || ws.tenant() != view.scope.tenant() || ws.workspace() != view.scope.workspace()
            || ws.canonical_root() != view.canonical_root.as_path()
            || !sandbox.permissions().contains(Permission::ReadWorkspace)
            || state.bound.swap(true, Ordering::AcqRel)
        {
            return Err(MountError::InvalidBinding);
        }
        let resolver = Arc::new(SessionResolver {
            source: self.0, sandbox: sandbox.clone(),
            workbench: WorkbenchContextProvider::new(store.clone()).with_project_memory(Some(memory)),
        });
        resolver.current().ok_or(MountError::InvalidBinding)?;
        Ok(resolver)
    }
}

impl PlanResolver for SessionResolver {
    fn current(&self) -> Option<Arc<PlanView>> {
        let state = self.source.upgrade()?;
        if state.closed.load(Ordering::Acquire) || state.active.is_poisoned() {
            return None;
        }
        // Read only the same host-owned projection as the Workbench provider.
        // A failed read or changed revision irreversibly withdraws this generation.
        if !state.authorized()
            || self.workbench.checked_session_revision(&state.view.session) != Some(state.view.projection)
            || !state.authorized()
        {
            state.closed.store(true, Ordering::Release);
            return None;
        }
        (!state.closed.load(Ordering::Acquire)).then(|| state.view.clone())
    }

    fn admits(&self, view: &PlanView, ctx: &ToolExecutionContext, call: &ToolCall) -> bool {
        self.source.upgrade().is_some_and(|state| {
            std::ptr::eq(state.view.as_ref(), view) && ctx.session_id() == &view.session
                && ctx.sandbox() == &self.sandbox && ctx.cancel().is_some_and(|t| !t.is_cancelled())
                && state.matches_call(ctx.turn_id(), call)
        })
    }
}

impl SessionLifecycleHook for SessionResolver {
    fn on_session_closed(&self, session: &SessionId) {
        if let Some(state) = self.source.upgrade() && &state.view.session == session {
            state.closed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_tools::ToolName;
    use harw_types::{IngressSurface, PermissionTier, PrincipalKind};
    use serde_json::json;

    #[test]
    fn cli_actor_alias_is_insufficient_for_identity() {
        let human = |id: &str| Principal::trusted_ingress(
            PrincipalKind::Human, id, IngressSurface::Cli, PermissionTier::Operator,
        );
        let a = human("synthetic-a");
        let b = human("synthetic-b");
        assert_eq!(a.approval_actor(), b.approval_actor());
        assert!(!same_principal(&a, &b));
        assert!(same_principal(&a, &a));
    }

    #[test]
    fn embedding_is_not_an_operator_grant() {
        let principal = |kind, id: &str| Principal::trusted_ingress(
            kind, id, IngressSurface::Tui, PermissionTier::Operator,
        );
        let agent = principal(PrincipalKind::Model, "agent");
        let operator = principal(PrincipalKind::Human, "human");
        let actor = operator.approval_actor().unwrap();
        assert!(independent_approval(&agent, &operator, &actor));
        assert!(!independent_approval(&operator, &operator, &actor));
        assert!(!independent_approval(&agent, &agent, &actor));
        assert!(!independent_approval(&agent, &principal(PrincipalKind::Human, "agent"), &actor));
        assert!(!independent_approval(&agent, &operator, &ApprovalActor::Operator { id: "agent".into() }));
    }

    #[test]
    fn dispatch_window_never_matches_a_different_turn_call_name_or_body() {
        let turn = TurnId::from_str("t1");
        let mut call = ToolCall {
            id: ToolCallId::from_str("call-1"),
            name: ToolName::new(NAME),
            arguments: json!({"action":"describe","revision":"a".repeat(64),"draft_json":""}),
        };
        let active = Invocation {
            turn: turn.clone(), call: call.id.clone(), arguments: arguments(&call).unwrap(),
        };
        assert!(active.matches(&turn, &call));
        assert!(!active.matches(&TurnId::from_str("t2"), &call));
        call.id = ToolCallId::from_str("call-2");
        assert!(!active.matches(&turn, &call));
        call.id = active.call.clone();
        call.arguments["action"] = json!("validate");
        assert!(!active.matches(&turn, &call));
        call.arguments["action"] = json!("describe");
        call.name = ToolName::new("py3.exec");
        assert!(!active.matches(&turn, &call));
    }
}
