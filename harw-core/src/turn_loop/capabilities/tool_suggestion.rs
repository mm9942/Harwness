//! Read-only next-tool recommendations from the live AgentIR/session catalog.
//! No tool invocation, argument construction, privilege request or grant.
use super::{ToolCapability, tool_capabilities, has_tool_budget};
use crate::{AgentSession, CoreError, CoreResult, session::SessionState};
use crate::turn_loop::{DELEGATE_WAVE_TOOL_NAME, discovery};
use harw_tools::{ToolSpec, discovery::{Binding, Gate}};
use harw_types::ContentDigest;

pub mod port;

const MAX_OFFERS: usize = 64;
const MAX_NAME_BYTES: usize = 256;
const MAX_HELP_BYTES: usize = 2048;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Offer {
    pub name: String,
    /// Exact already-visible provider help, not a permission or instruction.
    /// Oversized help is not truncated into potentially misleading guidance.
    pub description: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Choice { Abstain, Select(u8) }

/// Host-owned, immutable live catalog snapshot. Catalog revision includes the
/// actual session visit, turn, frozen AgentIR, provider identities, complete
/// descriptors and exposure state. No model-created snapshot is accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SuggestionRound {
    catalog_revision: ContentDigest,
    remaining_calls: u32,
    offers: Vec<Offer>,
    capabilities: Vec<ToolCapability>,
    wire_digests: Vec<ContentDigest>,
}

/// A recommendation only, not a ToolCall or ToolCallPermit; the actual
/// dispatcher still owns arguments, scope, approvals, budget and execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    capability: ToolCapability,
    catalog_revision: ContentDigest,
}
impl Candidate {
    pub fn name(&self) -> &str { self.capability.name.as_str() }
    pub fn descriptor_digest(&self) -> ContentDigest { self.capability.descriptor_digest }
    pub fn catalog_revision(&self) -> ContentDigest { self.catalog_revision }
}

fn live_remaining(session: &AgentSession) -> Option<u32> {
    if !matches!(session.state(), SessionState::Running)
        || session.current_turn().is_none() || session.executable_snapshot_id().is_none()
        || session.spawn_context().is_none() || !has_tool_budget(session)
    { return None; }
    let control = session.active_turn_control()?;
    let remaining = control.remaining_tool_calls();
    (remaining > 0 && control.cancel_token().reason().is_none()).then_some(remaining)
}

fn stale() -> CoreError { CoreError::TurnRejected("tool suggestion catalog is no longer current".into()) }

impl SuggestionRound {
    /// Capture only the current provider-visible registered catalog. Generated
    /// delegation/handoff selection belongs to its separate owner. No discovery
    /// is triggered, no tool is revealed, and no budget is consumed.
    /// Returns None for no eligible inputs or a catalog beyond the fixed bound.
    pub fn capture(session: &AgentSession) -> CoreResult<Option<Self>> {
        let Some(remaining_calls) = live_remaining(session) else { return Ok(None) };
        let (specs, projection, catalog_revision) = discovery::prepare_model_catalog(session)?;
        let current = tool_capabilities(session)?;
        let mut offers = Vec::new();
        let mut capabilities = Vec::new();
        let mut wire_digests = Vec::new();
        for spec in specs {
            if projection.as_ref().is_some_and(|p| !p.allows_current(session, &spec)) { continue; }
            let Some(cap) = current.iter().find(|cap| cap.name.as_str() == spec.name()) else { continue };
            if cap.canonical_name == DELEGATE_WAVE_TOOL_NAME || !cap.delegation_targets.is_empty()
                || crate::session::tool_binding(session.registry(), spec.name()) != Binding::Bound
                || session.invocation_gate(&cap.canonical_name) != Gate::CheckAtDispatch
            { continue; }
            let wire = serde_json::to_vec(&spec).map_err(|_| stale())?;
            let ToolSpec::Function(function) = spec;
            if function.name.as_str().len() > MAX_NAME_BYTES
                || function.description.len() > MAX_HELP_BYTES || offers.len() == MAX_OFFERS
            { return Ok(None); }
            offers.push(Offer { name: function.name.as_str().to_owned(), description: function.description });
            capabilities.push(cap.clone());
            wire_digests.push(ContentDigest::of(&wire));
        }
        if live_remaining(session) != Some(remaining_calls)
            || super::registered_tool_revision(session)? != catalog_revision
        { return Err(stale()); }
        if offers.is_empty() { return Ok(None); }
        Ok(Some(Self { catalog_revision, remaining_calls, offers, capabilities, wire_digests }))
    }

    /// Verify that every suggestion is on the exact final provider request.
    /// Additional generated handoffs are not considered; a narrower or changed
    /// registered descriptor refuses this request rather than revealing it.
    pub fn capture_for_request(session: &AgentSession, tools: &[ToolSpec]) -> CoreResult<Option<Self>> {
        let Some(round)=Self::capture(session)? else { return Ok(None) };
        for (offer,pin) in round.offers.iter().zip(&round.wire_digests) {
            let mut matching=tools.iter().filter(|s|s.name()==offer.name.as_str());
            let Some(spec)=matching.next() else { return Ok(None) };
            if matching.next().is_some() || serde_json::to_vec(spec)
                .ok().map(|bytes|ContentDigest::of(&bytes))!=Some(*pin) {
                return Ok(None);
            }
        }
        Ok(Some(round))
    }

    pub fn catalog_revision(&self) -> ContentDigest { self.catalog_revision }
    pub fn offers(&self) -> &[Offer] { &self.offers }
    /// Exact model-facing bounded payload pin. Host metadata and wire schema
    /// authority are deliberately excluded; the live catalog revision is separate.
    pub fn offers_digest(&self) -> CoreResult<ContentDigest> {
        serde_json::to_vec(&self.offers).map(|bytes|ContentDigest::of(&bytes)).map_err(|_|stale())
    }

    /// Retake the actual session projection, including current budget and
    /// permissions. A catalog or visit change invalidates even an abstention.
    pub fn validate(&self, session: &AgentSession) -> CoreResult<()> {
        if Self::capture(session)?.as_ref() == Some(self) { Ok(()) } else { Err(stale()) }
    }

    /// Resolve only an ordinal from the exact offered list, not an arbitrary
    /// name, schema, argument list, command or elevation request.
    pub fn resolve(&self, session: &AgentSession, choice: Choice) -> CoreResult<Option<Candidate>> {
        self.validate(session)?;
        match choice {
            Choice::Abstain => Ok(None),
            Choice::Select(index) => self.capabilities.get(usize::from(index)).cloned()
                .map(|capability| Some(Candidate { capability, catalog_revision: self.catalog_revision }))
                .ok_or_else(|| CoreError::TurnRejected("invalid tool suggestion ordinal".into())),
        }
    }
}

#[cfg(test)]
mod tests;
