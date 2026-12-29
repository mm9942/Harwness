//! Owner-local, read-only service evidence. No dispatch, probing, policy
//! construction or inference. Keep this module private to the trusted runtime.
//! Consume immediately under the same work binding. Discard the whole inventory
//! on rebind, revision change or cancellation. It has no cross-turn validity.

mod demand;
#[cfg(feature = "cloud-workload-placement")]
mod placement;
#[cfg(feature = "cloud-workload-placement")]
pub(crate) use placement::{PlacementEvidence, Target};
pub(crate) mod readback;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;

use harw_authority::Permission;
use harw_agent_dsl::roles::AgentRoleId;
use harw_core::turn_loop::capabilities::ToolCapability;
use harw_core::{AgentSession, CoreResult, InteractionMode};
use harw_operations::{ApprovalPolicy, PermissionTier, Surface, registry::OperationRegistry};
use harw_registry_defaults::{authority::tool_permission, capability_catalog};
use harw_types::{ContentDigest, HostId, SessionId, TenantId, WorkspaceId};

use crate::uia_capabilities::{Capability, tool_inventory};
pub(crate) use demand::{Contract, ContractVersion, Demand, DemandKind, Task};

/// Retained by the owner only. The host is the work-session host, not an
/// assertion about where a remote engine or cloud worker lives.
pub(crate) struct Scope<'a> {
    pub host: &'a HostId,
    pub tenant: &'a TenantId,
    pub workspace: &'a WorkspaceId,
    pub session: &'a SessionId,
}

/// A session-visible schema can exist without a usable service. Hidden names,
/// masked tools and missing permissions intentionally produce the same state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Registration {
    Direct,
    NotEstablished,
    Conflicting,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Availability {
    Unknown,
    UnsupportedBySource,
    PlacementFeatureOff,
    PlacementEligible,
    PlacementUnconfirmed,
}

/// Only evidence of the session's generic permission. An argument-specific
/// grant is never inferred here, even for read-only operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Authorization {
    Unknown,
    SandboxPermissionOnly(Permission),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    ContractOnly,
    SessionCatalog,
    SessionAndOperationRegistry,
    RevalidatedPlacement,
}

/// Data-only advisory projection. A target service, not the Rust provider,
/// is the subject of installed/current_version. None means unknown. Current
/// sources have no authenticated live version or installation attestation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SpecialistInput {
    pub task: Task,
    pub kind: DemandKind,
    pub contract_version: ContractVersion,
    pub source: Source,
    pub registered: Registration,
    pub installed: Option<bool>,
    pub current_version: Option<(u32, u32, u32)>,
    pub available: Availability,
    pub authorized: Authorization,
}

impl SpecialistInput {
    fn baseline(demand: Demand) -> Self {
        let (registered, available) = match demand.contract {
            Contract::Unsupported => (Registration::NotApplicable, Availability::UnsupportedBySource),
            Contract::Placement if !cfg!(feature = "cloud-workload-placement") => {
                (Registration::NotApplicable, Availability::PlacementFeatureOff)
            }
            Contract::Placement => (Registration::NotApplicable, Availability::Unknown),
            _ => (Registration::NotEstablished, Availability::Unknown),
        };
        Self {
            task: demand.task,
            kind: demand.kind,
            contract_version: demand.version,
            source: Source::ContractOnly,
            registered,
            installed: None,
            current_version: None,
            available,
            authorized: Authorization::Unknown,
        }
    }
}

/// Only the closed input goes to the specialist. Keep the exact descriptor
/// with the scope on the host for auditing or comparison against a later read.
pub(crate) struct Evidence<'a> {
    pub scope: &'a Scope<'a>,
    pub descriptor: Option<ContentDigest>,
    pub input: SpecialistInput,
}

pub(crate) struct Inventory<'a> {
    scope: Scope<'a>,
    session: &'a AgentSession,
    operations: &'a OperationRegistry,
    visible: Vec<Capability>,
}

impl<'a> Inventory<'a> {
    /// The owner supplies the authenticated host and that session's operation
    /// registry. No caller-provided catalog, personal-chat tool or alternate
    /// session. Obtain one permission-filtered projection for the whole batch.
    pub(crate) fn capture(
        session: &'a AgentSession,
        host: &'a HostId,
        operations: &'a OperationRegistry,
    ) -> CoreResult<Option<Self>> {
        let Some(spawn) = session.spawn_context() else {
            return Ok(None);
        };
        let workspace = spawn.sandbox.workspace();
        let scope = Scope {
            host,
            tenant: workspace.tenant(),
            workspace: workspace.workspace(),
            session: session.id(),
        };
        if [scope.host.as_str(), scope.tenant.as_str(), scope.workspace.as_str(),
            scope.session.as_str()].iter().any(|id| id.trim().is_empty())
        {
            return Ok(None);
        }
        Ok(Some(Self { scope, session, operations, visible: tool_inventory(session)? }))
    }

    /// Strictly one existing direct canonical route. Never promote an alias,
    /// a synthetic personal capability or a delegated path to direct access.
    pub(crate) fn inspect(&self, task: Task) -> Evidence<'_> {
        let demand = task.demand();
        let mut result = Evidence {
            scope: &self.scope,
            descriptor: None,
            input: SpecialistInput::baseline(demand),
        };
        let name = match demand.contract {
            Contract::Tool(name, _) | Contract::Operation(name) => name,
            Contract::Placement | Contract::Unsupported => return result,
        };
        let Some(spawn) = self.session.spawn_context() else {
            return result;
        };
        let tool = match direct_route(
            &self.visible,
            name,
            spawn.organizational_role,
            self.session.mode(),
        ) {
            Ok(tool) => tool,
            Err(reason) => {
                result.input.registered = reason;
                return result;
            }
        };

        match demand.contract {
            Contract::Tool(_, provider) => {
                let Some(permission) = declared_permission(name, provider) else {
                    result.input.registered = Registration::Conflicting;
                    return result;
                };
                if !spawn.sandbox.permissions().contains(permission) {
                    return result;
                }
                result.input.authorized = Authorization::SandboxPermissionOnly(permission);
                result.input.source = Source::SessionCatalog;
            }
            Contract::Operation(_) => {
                if !operation_matches(self.operations, name, demand.kind) {
                    result.input.registered = Registration::Conflicting;
                    return result;
                }
                // A declared operation never proves a bound tenant/profile,
                // maintainer approval or installation of CloudServiceControl.
                result.input.source = Source::SessionAndOperationRegistry;
            }
            Contract::Placement | Contract::Unsupported => return result,
        }
        result.descriptor = Some(tool.descriptor_digest);
        result.input.registered = Registration::Direct;
        result
    }
}

fn direct_route<'a>(
    visible: &'a [Capability],
    name: &str,
    role: AgentRoleId,
    mode: InteractionMode,
) -> Result<&'a ToolCapability, Registration> {
    let mut matching = visible.iter().filter(|cap| match cap {
        Capability::Direct { tool } | Capability::Delegated { tool } => {
            tool.name.as_str() == name || tool.canonical_name == name
        }
        _ => false,
    });
    let first = matching.next().ok_or(Registration::NotEstablished)?;
    if matching.next().is_some() {
        return Err(Registration::Conflicting);
    }
    let Capability::Direct { tool } = first else {
        return Err(Registration::NotEstablished);
    };
    if tool.name.as_str() != name
        || tool.canonical_name != name
        || !tool.delegation_targets.is_empty()
        || tool.role != Some(role)
        || tool.mode != mode
    {
        return Err(Registration::Conflicting);
    }
    Ok(tool)
}

fn declared_permission(
    name: &str,
    provider: capability_catalog::ToolProvider,
) -> Option<Permission> {
    let entry = capability_catalog::lookup(name)?;
    if *entry.provider != provider
        || !matches!(entry.pattern, capability_catalog::ToolPattern::Exact(exact) if exact == name)
    {
        return None;
    }
    tool_permission(name)
}

fn operation_matches(registry: &OperationRegistry, name: &str, kind: DemandKind) -> bool {
    let Some(operation) = registry.find_by_name(name) else {
        return false;
    };
    let meta = operation.meta();
    let expected = match kind {
        DemandKind::Metadata => (true, ApprovalPolicy::None),
        DemandKind::Mutation => (false, ApprovalPolicy::Always),
        _ => return false,
    };
    let mut surfaces = meta.surfaces.iter().filter_map(|surface| match surface {
        Surface::ModelTool { readonly, approval } => Some((*readonly, *approval)),
        _ => None,
    });
    meta.name == name
        && meta.permission == PermissionTier::Maintainer
        && surfaces.next() == Some(expected)
        && surfaces.next().is_none()
}
