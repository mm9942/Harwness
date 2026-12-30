//! Read-only projection of a live execution session's callable catalog.

use harw_agent_dsl::roles::AgentRoleId;
use harw_tools::{ToolName, ToolSpec};
use harw_types::ContentDigest;
use serde::Serialize;

pub mod tool_suggestion;

use crate::error::{CoreError, CoreResult};
use crate::mode::InteractionMode;
use crate::session::AgentSession;

use super::{
    DELEGATE_WAVE_TOOL_NAME, append_handoff_tools, collect_tool_catalog, find_executor,
    handoff_role, is_valid_handoff_role, restrict_delegate_wave_roles, session_delegation_targets,
};

/// A registered or generated schema that the current turn loop can route.
/// This snapshot conveys no permission to invoke it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ToolCapability {
    pub name: ToolName,
    pub canonical_name: String,
    pub descriptor_digest: ContentDigest,
    pub role: Option<AgentRoleId>,
    pub mode: InteractionMode,
    pub delegation_targets: Vec<DelegationCapabilityTarget>,
}

/// Exact target name and organizational role supplied by the current spawner.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DelegationCapabilityTarget {
    pub name: String,
    pub role: String,
}

fn project(
    session: &AgentSession,
    spec: &ToolSpec,
    canonical_name: &str,
    delegation_targets: Vec<DelegationCapabilityTarget>,
) -> CoreResult<ToolCapability> {
    let bytes = serde_json::to_vec(spec).map_err(|_| CoreError::InvalidToolProjection {
        name: spec.name().to_owned(),
    })?;
    Ok(ToolCapability {
        name: ToolName::new(spec.name()),
        canonical_name: canonical_name.to_owned(),
        descriptor_digest: ContentDigest::of(&bytes),
        role: session
            .spawn_context()
            .map(|spawn| spawn.organizational_role),
        mode: session.mode(),
        delegation_targets,
    })
}

/// Whether this session's default turn budget permits tool calls.
#[must_use]
pub fn has_tool_budget(session: &AgentSession) -> bool {
    session
        .default_turn_limits()
        .is_none_or(|limits| limits.max_tool_calls > 0)
}

/// Local correlation for the admitted registered schemas of this exact
/// session visit. Generated handoffs remain under the live spawner. No
/// descriptors, permissions, identities or tool names enter the model ABI.
///
/// # Errors
/// A required missing or unclassified binding, stale provider or malformed
/// projection prevents review. This digest grants no right to call a tool.
pub fn registered_tool_revision(session: &AgentSession) -> CoreResult<ContentDigest> {
    let (_, _, revision) = super::discovery::prepare_model_catalog(session)?;
    Ok(revision)
}

/// Gather callable metadata through the same provider, activation, alias and
/// delegation checks as the normal turn. Argument-specific policy, sandbox,
/// approvals and source currentness are checked again by the real executor.
/// # Errors
/// Returns the turn loop's registry error for duplicate or invalid tool entries.
pub fn tool_capabilities(session: &AgentSession) -> CoreResult<Vec<ToolCapability>> {
    if session.spawn_context().is_none() || !has_tool_budget(session) {
        return Ok(Vec::new());
    }

    let admitted = collect_tool_catalog(session, false)?;
    let mut specs: Vec<ToolSpec> = admitted.iter().map(|tool| tool.full.clone()).collect();
    let mut targets = Vec::new();
    if let Some(Ok(delegation)) =
        session_delegation_targets(session, session.mode() == InteractionMode::Plan)
    {
        targets = delegation
            .targets
            .iter()
            .filter(|target| is_valid_handoff_role(&target.name))
            .map(|target| DelegationCapabilityTarget {
                name: target.name.clone(),
                role: target.role.clone(),
            })
            .collect();
        targets.sort_unstable_by(|a, b| (&a.name, &a.role).cmp(&(&b.name, &b.role)));
        targets.dedup();
        let names = targets
            .iter()
            .map(|target| target.name.clone())
            .collect::<Vec<_>>();
        append_handoff_tools(session, &mut specs, &delegation.targets);
        restrict_delegate_wave_roles(&mut specs, &names);
    }

    let mut capabilities = Vec::new();
    for spec in specs {
        let name = ToolName::new(spec.name());
        if let Ok(index) = admitted.binary_search_by(|tool| tool.full.name().cmp(name.as_str())) {
            let tool = &admitted[index];
            if !tool.explorer_visible(session) || !tool.source.tool_source_is_current()
                || find_executor(session, &name).is_none()
            {
                continue;
            }
            let canonical = tool.source.activation_name(&name).unwrap_or(name.as_str());
            let delegation_targets =
                if canonical == name.as_str() && canonical == DELEGATE_WAVE_TOOL_NAME {
                    if targets.is_empty() {
                        continue;
                    }
                    targets.clone()
                } else {
                    Vec::new()
                };
            capabilities.push(project(session, &spec, canonical, delegation_targets)?);
        } else if super::generated_delegation_tool_available(session, &name) {
            let role = handoff_role(&name);
            let offered = targets
                .iter()
                .filter(|target| role.as_ref().is_none_or(|name| target.name == *name))
                .cloned()
                .collect::<Vec<_>>();
            if !offered.is_empty() {
                capabilities.push(project(session, &spec, name.as_str(), offered)?);
            }
        }
    }
    Ok(capabilities)
}
