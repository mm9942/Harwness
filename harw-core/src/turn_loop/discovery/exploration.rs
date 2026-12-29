//! Only bind observations from this turn's traced executor. Neither an
//! imported transcript nor an observer callback can populate this slot.
//! This is an untrusted, ephemeral input to tool selection, never an effect
//! receipt, a workspace snapshot, or permission to train.
use super::{catalog_revision, collect_callable_tool_catalog};
use crate::{AgentSession, CoreError, CoreResult, model::ModelRequest};
use harw_protocol::items::{ResultTrust, ToolCallResult, ToolPlacement, TurnItem};
use harw_tools::{ToolCall, exploration};
use harw_types::{ContentDigest, ItemId, SessionId, ToolCallId, TurnId};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExplorerPredecessor {
    session: SessionId,
    turn: TurnId,
    catalog: ContentDigest,
    sandbox: harw_authority::SandboxSpec,
    call: ToolCallId,
    call_item: ItemId,
    invocation: ContentDigest,
    result_item: ItemId,
    observation: ContentDigest,
    placement: Option<ContentDigest>,
}

fn invocation(name: &str, args: &serde_json::Value) -> Option<ContentDigest> {
    serde_json::to_vec(&(name, args)).ok().map(|bytes| ContentDigest::of(&bytes))
}

fn catalog(session: &AgentSession) -> Option<ContentDigest> {
    catalog_revision(session, &collect_callable_tool_catalog(session, false).ok()?)
}

pub(crate) fn result_revision(name: &str, result: &ToolCallResult) -> Option<ContentDigest> {
    let ToolCallResult::Success { value } = result else { return None };
    exploration::Demand::for_name(name)?.view?;
    Some(exploration::export(name, value)?.revision)
}

impl ExplorerPredecessor {
    /// The call/result pair may have intervening sibling calls. Reject
    /// duplicate IDs, out-of-order results, edited arguments and redactions.
    fn matches(&self, items: &[TurnItem]) -> bool {
        let mut name = None;
        let mut seen = false;
        for item in items {
            match item {
                TurnItem::ToolCall(c) if c.call_id == self.call => {
                    if name.is_some() || c.id != self.call_item
                        || invocation(&c.tool_name, &c.arguments) != Some(self.invocation) {
                        return false;
                    }
                    name = Some(c.tool_name.as_str());
                }
                TurnItem::ToolResult(r) if r.call_id == self.call || r.id == self.result_item => {
                    let Some(tool) = name else { return false };
                    if seen || r.call_id != self.call || r.id != self.result_item
                        || r.trust != ResultTrust::Untrusted
                        || result_revision(tool, &r.result) != Some(self.observation)
                    {
                        return false;
                    }
                    seen = true;
                }
                _ => {}
            }
        }
        seen
    }

    pub(crate) fn current(&self, session: &AgentSession) -> bool {
        session.id() == &self.session && session.current_turn() == Some(&self.turn)
            && session.spawn_context().is_some_and(|s| s.sandbox == self.sandbox)
            && self.matches(session.history().items())
            && catalog(session) == Some(self.catalog)
    }
}

/// Called after successful persistence, for a non-cancelled invocation.
/// Compare against the original executor output before hints or guards.
pub(crate) fn record_exploration(
    session: &mut AgentSession, call: &ToolCall, original: Option<ContentDigest>,
    placement: Option<&ToolPlacement>, offered: Option<&super::super::explorer_preflight::Offer>,
) {
    if !call.name.as_str().starts_with("explore.") { return; }
    session.explorer_result = None;
    let Some(observation) = original else { return };
    let Some(TurnItem::ToolResult(r)) = session.history().last() else { return };
    let (Some(turn), Some(scope), Some(offered), Some(catalog), Some(invocation)) = (
        session.current_turn(), session.spawn_context(), offered, catalog(session),
        invocation(call.name.as_str(), &call.arguments),
    ) else { return };
    if !offered.still_current(session) { return; }
    let Some(call_item) = session.history().items().iter().rev().find_map(|item| match item {
        TurnItem::ToolCall(c) if c.call_id == call.id => Some(c.id.clone()),
        _ => None,
    }) else { return };
    let prior = ExplorerPredecessor {
        session: session.id().clone(), turn: turn.clone(), catalog,
        sandbox: scope.sandbox.clone(), call: call.id.clone(), call_item, invocation,
        result_item: r.id.clone(), observation,
        placement: placement.and_then(|p| serde_json::to_vec(p).ok()).map(|b| ContentDigest::of(&b)),
    };
    if prior.matches(session.history().items()) {
        session.explorer_result = Some(prior);
    }
}

pub(crate) fn explorer_predecessor(
    session: &AgentSession, request: &ModelRequest,
) -> CoreResult<Option<ExplorerPredecessor>> {
    let Some(prior) = &session.explorer_result else { return Ok(None) };
    // Compaction can remove the pair. Do not recover it from hidden history.
    if !request.history.items().iter().any(|item| matches!(item,
        TurnItem::ToolResult(r) if r.call_id == prior.call || r.id == prior.result_item))
    {
        return Ok(None);
    }
    if !prior.matches(request.history.items()) || !prior.current(session) {
        return Err(CoreError::TurnRejected("stale Explorer predecessor".to_owned()));
    }
    Ok(Some(prior.clone()))
}
