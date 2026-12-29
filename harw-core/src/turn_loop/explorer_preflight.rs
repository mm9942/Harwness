//! A read-only proposal must refer to the exact Explorer interface offered in
//! this model round. This fence cannot replace approval, the turn meter, the
//! session read guard, cancellation or the executor's filesystem checks.
use super::{AgentSession, ModelRequest, capabilities, discovery, retrieval};
use harw_tools::{ToolCall, ToolName, ToolSpec, discovery::{Binding, Gate, Requirement}};
use harw_types::ContentDigest;

pub(crate) struct Offer {
    revision: ContentDigest,
    sandbox: harw_authority::SandboxSpec,
    tools: Vec<ToolSpec>,
    predecessor: Option<discovery::ExplorerPredecessor>,
    pub(super) context: Option<retrieval::ContextAttempt>,
}

impl Offer {
    pub(crate) fn still_current(&self, session: &AgentSession) -> bool {
        session.spawn_context().is_some_and(|scope| scope.sandbox == self.sandbox)
            && self.context.as_ref().is_none_or(retrieval::ContextAttempt::is_current)
            && capabilities::registered_tool_revision(session).ok() == Some(self.revision)
    }

    pub(super) fn capture(
        session: &AgentSession, request: &ModelRequest, revision: Option<ContentDigest>,
    ) -> Option<Self> {
        let revision = revision?;
        session.explorer_check?;
        let tools: Vec<_> = request.tools.iter()
            .filter(|spec| spec.name().starts_with("explore.")).cloned().collect();
        if tools.is_empty() { return None; }
        Some(Self {
            revision,
            sandbox: session.spawn_context()?.sandbox.clone(),
            tools,
            predecessor: discovery::explorer_predecessor(session, request).ok()?,
            context: None,
        })
    }
}

/// A remote alias must not evade the canonical read budget or validate
/// against a different local schema. Only the exact mounted names are linked.
pub(super) fn applies(session: &AgentSession, name: &ToolName) -> bool {
    name.as_str().starts_with("explore.") || session.registry().tool_providers().iter()
        .any(|source| source.activation_name(name).is_some_and(|s| s.starts_with("explore.")))
}

pub(super) const REFUSAL: &str =
    "Explorer proposal invalid or no longer current. Check the offered schema and scope.";

pub(super) fn allows(session: &AgentSession, call: &ToolCall, offer: Option<&Offer>) -> bool {
    if !applies(session, &call.name) { return true; }
    let (Some(offer), Some(validate), Some(scope)) =
        (offer, session.explorer_check, session.spawn_context()) else { return false };
    let name = call.name.as_str();
    let mut matching = offer.tools.iter().filter(|spec| spec.name() == name);
    let Some(spec) = matching.next() else { return false };
    matching.next().is_none()
        && !session.registry().tool_providers().iter()
            .any(|source| source.activation_name(&call.name).is_some())
        && matches!(session.tool_requirement(name),
            Requirement::Optional | Requirement::Required | Requirement::Unknown)
        && scope.sandbox == offer.sandbox
        && session.invocation_gate(name) == Gate::CheckAtDispatch
        && crate::session::tool_binding(session.registry(), name) == Binding::Bound
        && validate(spec, Some(call)).is_some_and(|route| {
            Some(route) == harw_tools::exploration::Demand::for_name(name)
        })
        && offer.predecessor.as_ref().is_none_or(|prior| prior.current(session))
        && offer.still_current(session)
        // The loop has already charged this call. Recheck cancellation and
        // wall time after every external fence, including across approvals.
        && session.active_turn_control().is_some_and(|control| control.tool_checkpoint(0).is_none())
}
