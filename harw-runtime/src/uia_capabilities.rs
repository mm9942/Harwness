//! Capability metadata for the exact governed Personal UIA work session and
//! separately admitted human command surface.

use harw_core::turn_loop::capabilities::{ToolCapability, has_tool_budget, tool_capabilities};
use harw_core::{AgentSession, CoreResult};
use harw_operations::adapter::CommandAdapter;
use harw_tools::ToolName;
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    WorkSessionUnavailable,
    ExecutionScopeUnavailable,
    TurnDoesNotAllowTools,
    ToolNotAdmitted,
    OperatorCommandNotAdmitted,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Capability {
    Direct {
        tool: ToolCapability,
    },
    Delegated {
        tool: ToolCapability,
    },
    OperatorOnly {
        operation: &'static str,
        command: String,
        permission: PermissionTier,
    },
    Unavailable {
        reason: UnavailableReason,
    },
}

/// Inventory of the tools available under the work session's mounted registry
/// and effective role and mode. Never use a different session as a substitute.
/// # Errors
/// Returns a registry error for an invalid current catalog.
pub fn tool_inventory(session: &AgentSession) -> CoreResult<Vec<Capability>> {
    let Some(scope) = session.spawn_context() else {
        return Ok(Vec::new());
    };
    Ok(tool_capabilities(session)?
        .into_iter()
        .filter(|tool| {
            harw_registry_defaults::authority::tool_permission(&tool.canonical_name)
                .is_none_or(|permission| scope.sandbox.permissions().contains(permission))
        })
        .map(|tool| {
            if tool.delegation_targets.is_empty() {
                Capability::Direct { tool }
            } else {
                Capability::Delegated { tool }
            }
        })
        .collect())
}

/// Resolve an exact tool name in this work session. Inactive, unauthorized,
/// unmounted and unknown tools deliberately share the same outward reason.
/// # Errors
/// Returns a registry error for an invalid current catalog.
pub fn resolve_tool(session: Option<&AgentSession>, name: &ToolName) -> CoreResult<Capability> {
    let Some(session) = session else {
        return Ok(Capability::Unavailable {
            reason: UnavailableReason::WorkSessionUnavailable,
        });
    };
    if !has_tool_budget(session) {
        return Ok(Capability::Unavailable {
            reason: UnavailableReason::TurnDoesNotAllowTools,
        });
    }
    if session.spawn_context().is_none() {
        return Ok(Capability::Unavailable {
            reason: UnavailableReason::ExecutionScopeUnavailable,
        });
    }
    Ok(tool_inventory(session)?
        .into_iter()
        .find(|entry| match entry {
            Capability::Direct { tool } | Capability::Delegated { tool } => &tool.name == name,
            _ => false,
        })
        .unwrap_or(Capability::Unavailable {
            reason: UnavailableReason::ToolNotAdmitted,
        }))
}

/// Describe an explicitly selected, locally mounted human command. The caller
/// must supply the adapter from the current authorized host and exact command
/// surface. This returns no dispatcher, arguments, or permission to invoke it.
#[must_use]
pub fn resolve_operator_command(
    principal: &Principal,
    adapter: Option<&CommandAdapter>,
) -> Capability {
    if principal.kind() == PrincipalKind::Human
        && matches!(
            principal.surface(),
            IngressSurface::Cli | IngressSurface::Tui
        )
        && let Some(adapter) = adapter
        && principal.tier() >= adapter.permission()
    {
        return Capability::OperatorOnly {
            operation: adapter.operation().meta().name,
            command: adapter.path().to_owned(),
            permission: adapter.permission(),
        };
    }
    Capability::Unavailable {
        reason: UnavailableReason::OperatorCommandNotAdmitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::turn_loop::TurnLimits;
    use harw_extension_api::registry::ExtensionRegistry;
    use harw_operations::{
        CommandVisibility, OpContext, OpFuture, OpInput, Operation, OperationMeta, Surface,
    };
    use harw_types::AgentRole;
    use std::sync::Arc;

    struct OperatorFixture(OperationMeta);

    impl Operation for OperatorFixture {
        fn meta(&self) -> &OperationMeta {
            &self.0
        }

        fn run<'a>(&'a self, _ctx: &'a OpContext, _input: OpInput) -> OpFuture<'a> {
            panic!("capability lookup must never dispatch an operation")
        }
    }

    #[test]
    fn operator_command_requires_a_local_human_with_the_mounted_permission()
    -> Result<(), Box<dyn std::error::Error>> {
        let op = Arc::new(OperatorFixture(OperationMeta {
            name: "fixture.manage",
            permission: PermissionTier::Maintainer,
            surfaces: vec![Surface::Command {
                path: "/fixture/manage",
                visibility: CommandVisibility::TuiOnly,
            }],
            ..OperationMeta::default()
        }));
        let adapters = CommandAdapter::from_operation(op);
        let adapter = adapters.first().ok_or("command adapter missing")?;
        let owner = Principal::trusted_ingress(
            PrincipalKind::Human,
            "fixture",
            IngressSurface::Tui,
            PermissionTier::Owner,
        );
        let observer = Principal::trusted_ingress(
            PrincipalKind::Human,
            "fixture",
            IngressSurface::Tui,
            PermissionTier::Observer,
        );
        let remote = Principal::trusted_ingress(
            PrincipalKind::Human,
            "fixture",
            IngressSurface::Gateway,
            PermissionTier::Owner,
        );
        let model = Principal::trusted_ingress(
            PrincipalKind::Model,
            "fixture",
            IngressSurface::Tui,
            PermissionTier::Owner,
        );
        let unavailable = Capability::Unavailable {
            reason: UnavailableReason::OperatorCommandNotAdmitted,
        };

        assert_eq!(
            resolve_operator_command(&owner, Some(adapter)),
            Capability::OperatorOnly {
                operation: "fixture.manage",
                command: "/fixture/manage".to_owned(),
                permission: PermissionTier::Maintainer,
            }
        );
        assert_eq!(resolve_operator_command(&owner, None), unavailable);
        for principal in [&observer, &remote, &model] {
            assert_eq!(
                resolve_operator_command(principal, Some(adapter)),
                unavailable
            );
        }
        Ok(())
    }

    #[test]
    fn conversation_only_session_uses_no_governed_work_catalog() -> CoreResult<()> {
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let session = AgentSession::new(
            AgentRole::Assistant,
            None,
            ExtensionRegistry::builder().build(),
            events,
        )
        .with_default_turn_limits(TurnLimits {
            max_tool_calls: 0,
            ..TurnLimits::default()
        });
        let name = ToolName::new("fs.read");

        assert!(tool_inventory(&session)?.is_empty());
        assert_eq!(
            resolve_tool(Some(&session), &name)?,
            Capability::Unavailable {
                reason: UnavailableReason::TurnDoesNotAllowTools,
            }
        );
        assert_eq!(
            resolve_tool(None, &name)?,
            Capability::Unavailable {
                reason: UnavailableReason::WorkSessionUnavailable,
            }
        );
        Ok(())
    }
}
