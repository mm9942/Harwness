//! Capability metadata for the exact governed Personal UIA work session and
//! separately admitted human command surface.

use std::collections::{BTreeMap, BTreeSet};

use harw_core::turn_loop::capabilities::{ToolCapability, has_tool_budget, tool_capabilities};
use harw_core::{AgentSession, CoreResult, InteractionMode};
use harw_operations::adapter::CommandAdapter;
pub use harw_protocol::uia::AssistantToolUnavailable as UnavailableReason;
use harw_protocol::uia::{AssistantToolAccess, AssistantToolParity, AssistantToolRow};
use harw_tools::{ToolName, ToolSpec};
use harw_types::{ContentDigest, IngressSurface, NodeId, PermissionTier, Principal, PrincipalKind};
use serde::Serialize;

use crate::spec::EntryKind;

/// Roles the wire format accepts for one delegated tool.
const MAX_WIRE_ROLES: usize = 8;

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
        /// Set for a tool, never for an operator command.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<ToolName>,
        reason: UnavailableReason,
        /// The node that was asked, if the reason belongs to one.
        #[serde(skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        /// The missing feature, if the reason belongs to one.
        #[serde(skip_serializing_if = "Option::is_none")]
        feature: Option<String>,
    },
}

/// Why this session can use no tool at all.
fn blocked(session: Option<&AgentSession>) -> Option<UnavailableReason> {
    let Some(session) = session else {
        return Some(UnavailableReason::WorkSessionUnavailable);
    };
    if !has_tool_budget(session) {
        return Some(UnavailableReason::TurnDoesNotAllowTools);
    }
    session
        .spawn_context()
        .is_none()
        .then_some(UnavailableReason::ExecutionScopeUnavailable)
}

/// Why a tool is missing from the inventory of this session.
#[must_use]
pub fn missing_reason(session: Option<&AgentSession>) -> UnavailableReason {
    blocked(session).unwrap_or(UnavailableReason::ToolNotAdmitted)
}

/// The built-in tools of the interactive CLI under its own permissions. Tools
/// that exist only through configuration, such as MCP, are not part of it.
#[must_use]
pub fn baseline_tools() -> BTreeSet<&'static str> {
    let profile = EntryKind::Tui.profile();
    profile
        .registry_profile
        .tool_names_for(&profile.permissions)
        .into_iter()
        .collect()
}

/// Append one row for each baseline tool that this inventory does not have and
/// report the coverage. This describes a difference and admits no tool.
pub fn compare_with_baseline(
    capabilities: &mut Vec<Capability>,
    reason: UnavailableReason,
    node: Option<&NodeId>,
) -> AssistantToolParity {
    let baseline = baseline_tools();
    let present: BTreeSet<&str> = capabilities
        .iter()
        .filter_map(|capability| match capability {
            Capability::Direct { tool } | Capability::Delegated { tool } => {
                Some(tool.canonical_name.as_str())
            }
            _ => None,
        })
        .collect();
    let missing: Vec<&str> = baseline
        .iter()
        .copied()
        .filter(|name| !present.contains(name))
        .collect();
    let count = |tools: usize| u16::try_from(tools).unwrap_or(u16::MAX);
    let parity = AssistantToolParity {
        baseline: count(baseline.len()),
        available: count(baseline.len() - missing.len()),
    };
    capabilities.extend(missing.into_iter().map(|name| Capability::Unavailable {
        tool: Some(ToolName::new(name)),
        reason,
        node: node.cloned(),
        feature: None,
    }));
    parity
}

/// Rows for a remote owner after a comparison with the baseline. They carry
/// names and access only, no command text, description or descriptor digest.
#[must_use]
pub fn wire_rows(capabilities: &[Capability]) -> Vec<AssistantToolRow> {
    let baseline = baseline_tools();
    let mut rows = BTreeMap::new();
    let mut operations = Vec::new();
    for capability in capabilities {
        let (name, canonical, access) = match capability {
            Capability::Direct { tool } => (
                tool.name.as_str(),
                tool.canonical_name.as_str(),
                AssistantToolAccess::Direct {},
            ),
            Capability::Delegated { tool } => (
                tool.name.as_str(),
                tool.canonical_name.as_str(),
                AssistantToolAccess::Delegated {
                    roles: wire_roles(tool),
                },
            ),
            Capability::OperatorOnly {
                operation,
                permission,
                ..
            } => {
                operations.push((*operation, *permission));
                continue;
            }
            Capability::Unavailable {
                tool: Some(tool),
                reason,
                node,
                feature,
            } => (
                tool.as_str(),
                tool.as_str(),
                AssistantToolAccess::Unavailable {
                    reason: *reason,
                    node: node.clone(),
                    feature: feature.clone(),
                },
            ),
            Capability::Unavailable { tool: None, .. } => continue,
        };
        rows.entry(name.to_owned())
            .or_insert_with(|| AssistantToolRow {
                name: name.to_owned(),
                access,
                baseline: Some(baseline.contains(canonical)),
            });
    }
    // A command of the same name never hides what is known about a tool.
    for (operation, permission) in operations {
        rows.entry(operation.to_owned())
            .or_insert_with(|| AssistantToolRow {
                name: operation.to_owned(),
                access: AssistantToolAccess::OperatorOnly { permission },
                baseline: Some(baseline.contains(operation)),
            });
    }
    rows.into_values().collect()
}

/// The exact targets, or their fewer roles if there are too many targets.
fn wire_roles(tool: &ToolCapability) -> Vec<String> {
    let targets = &tool.delegation_targets;
    let mut labels: BTreeSet<&str> = targets.iter().map(|target| target.name.as_str()).collect();
    if labels.len() > MAX_WIRE_ROLES {
        labels = targets.iter().map(|target| target.role.as_str()).collect();
    }
    labels
        .into_iter()
        .take(MAX_WIRE_ROLES)
        .map(str::to_owned)
        .collect()
}

/// Necessary conditions only, evaluated on the current session's sandbox.
/// The caller resolves source-scoped aliases before invoking this check.
/// A custom provider may own a guard outside the built-in catalog. Keep
/// that state unknown without granting or revoking the provider's rights.
pub(crate) fn tool_permission_gate(
    canonical: &str,
    sandbox: &harw_authority::SandboxSpec,
) -> harw_tools::discovery::Gate {
    use harw_registry_defaults::authority::{ToolNeeds, tool_needs};
    use harw_tools::discovery::Gate;

    let needs = tool_needs(canonical);
    match needs {
        ToolNeeds::Unknown => Gate::Unknown,
        ToolNeeds::Unavailable { .. } => Gate::MissingOwner,
        ToolNeeds::OperationGuard => Gate::CheckAtDispatch,
        ToolNeeds::Sandbox { .. } if !needs.covered_by(sandbox.permissions()) => Gate::Excluded,
        ToolNeeds::Sandbox { .. } if needs.necessary().contains(&harw_authority::Permission::ReadWorkspace)
            && harw_tools::sandbox_guard::exact_view_excludes_read(sandbox, canonical) => Gate::Excluded,
        // check_file_publication rejects even an in-scope destination
        // until these two local tools have an isolated publication owner.
        ToolNeeds::Sandbox { .. } if matches!(canonical, "fs.write" | "fs.edit")
            && !sandbox.write_scope().is_workspace() => Gate::MissingOwner,
        ToolNeeds::Sandbox { .. } => Gate::CheckAtDispatch,
    }
}

/// Inventory of the tools available under the work session's mounted registry
/// and effective role and mode. Never use a different session as a substitute.
/// # Errors
/// Returns a registry error for an invalid current catalog.
pub fn tool_inventory(session: &AgentSession) -> CoreResult<Vec<Capability>> {
    let Some(scope) = session.spawn_context() else {
        return Ok(Vec::new());
    };
    // The local audit includes forbidden and absent declarations. Only join
    // it to names already visible through the actual turn projection.
    let local: BTreeMap<_, _> = session.capability_inventory().into_iter()
        .map(|entry| (entry.name.clone(), entry)).collect();
    Ok(tool_capabilities(session)?
        .into_iter()
        .filter(|tool| {
            use harw_tools::discovery::{Binding, Gate};
            if harw_core::child_approval::is_generated_delegation_tool(&tool.name) {
                return !tool.delegation_targets.is_empty()
                    && harw_core::session::tool_binding(session.registry(), tool.name.as_str())
                        == Binding::GeneratedPending;
            }
            local.get(tool.name.as_str()).is_some_and(|entry| {
                entry.binding == Binding::Bound && entry.invocation == Gate::CheckAtDispatch
            })
        })
        .filter(|tool| {
            tool_permission_gate(&tool.canonical_name, &scope.sandbox)
                == harw_tools::discovery::Gate::CheckAtDispatch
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

/// Describe a tool that the personal conversation itself offers in a turn. It
/// belongs to no work session, so it has no role and no delegation target, and
/// it never counts as coverage of the baseline. None if the schema is invalid.
#[must_use]
pub fn personal_tool(spec: &ToolSpec) -> Option<Capability> {
    let bytes = serde_json::to_vec(spec).ok()?;
    Some(Capability::Direct {
        tool: ToolCapability {
            name: ToolName::new(spec.name()),
            canonical_name: spec.name().to_owned(),
            descriptor_digest: ContentDigest::of(&bytes),
            role: None,
            mode: InteractionMode::Explore,
            delegation_targets: Vec::new(),
        },
    })
}

/// Resolve an exact tool name in this work session. Inactive, unauthorized,
/// unmounted and unknown tools deliberately share the same outward reason.
/// # Errors
/// Returns a registry error for an invalid current catalog.
pub fn resolve_tool(session: Option<&AgentSession>, name: &ToolName) -> CoreResult<Capability> {
    let unavailable = |reason| Capability::Unavailable {
        tool: Some(name.clone()),
        reason,
        node: None,
        feature: None,
    };
    if let Some(reason) = blocked(session) {
        return Ok(unavailable(reason));
    }
    let inventory = session.map(tool_inventory).transpose()?;
    Ok(inventory
        .unwrap_or_default()
        .into_iter()
        .find(|entry| match entry {
            Capability::Direct { tool } | Capability::Delegated { tool } => &tool.name == name,
            _ => false,
        })
        .unwrap_or_else(|| unavailable(UnavailableReason::ToolNotAdmitted)))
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
        tool: None,
        reason: UnavailableReason::OperatorCommandNotAdmitted,
        node: None,
        feature: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::turn_loop::{TurnLimits, capabilities::DelegationCapabilityTarget};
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
            tool: None,
            reason: UnavailableReason::OperatorCommandNotAdmitted,
            node: None,
            feature: None,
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
            missing(&name, UnavailableReason::TurnDoesNotAllowTools)
        );
        assert_eq!(
            resolve_tool(None, &name)?,
            missing(&name, UnavailableReason::WorkSessionUnavailable)
        );
        assert_eq!(
            missing_reason(Some(&session)),
            UnavailableReason::TurnDoesNotAllowTools
        );
        Ok(())
    }

    fn missing(name: &ToolName, reason: UnavailableReason) -> Capability {
        Capability::Unavailable {
            tool: Some(name.clone()),
            reason,
            node: None,
            feature: None,
        }
    }

    fn mounted(name: &str, canonical: &str, targets: &[(&str, &str)]) -> ToolCapability {
        ToolCapability {
            name: ToolName::new(name),
            canonical_name: canonical.to_owned(),
            descriptor_digest: ContentDigest::of(b"descriptor"),
            role: None,
            mode: InteractionMode::default(),
            delegation_targets: targets
                .iter()
                .map(|(name, role)| DelegationCapabilityTarget {
                    name: (*name).to_owned(),
                    role: (*role).to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn missing_baseline_tools_are_named_once_without_a_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let baseline = baseline_tools();
        for name in ["fs.read", "fs.write", "shell.exec"] {
            assert!(baseline.contains(name), "{name}");
        }
        let node = NodeId::try_from_str("coordinator")?;
        let mut capabilities = vec![Capability::Direct {
            tool: mounted("read_file", "fs.read", &[]),
        }];
        let parity = compare_with_baseline(&mut capabilities, missing_reason(None), Some(&node));
        assert_eq!(usize::from(parity.baseline), baseline.len());
        assert_eq!(parity.available, 1);
        assert_eq!(capabilities.len(), baseline.len());
        for capability in &capabilities[1..] {
            let Capability::Unavailable {
                tool: Some(tool),
                reason: UnavailableReason::WorkSessionUnavailable,
                node: Some(asked),
                feature: None,
            } = capability
            else {
                return Err(format!("unexpected row {capability:?}").into());
            };
            assert!(tool.as_str() != "fs.read" && baseline.contains(tool.as_str()));
            assert_eq!(asked, &node);
        }
        Ok(())
    }

    #[test]
    fn a_personal_tool_is_listed_once_and_covers_no_baseline_tool()
    -> Result<(), Box<dyn std::error::Error>> {
        let spec = ToolSpec::Function(harw_tools::FunctionToolSpec {
            name: ToolName::new("peer_review_0123456789ab"),
            description: "Fixture".to_owned(),
            parameters: harw_tools::JsonSchema::default(),
            strict: true,
        });
        let reason = UnavailableReason::TurnDoesNotAllowTools;
        let mut without = Vec::new();
        let expected = compare_with_baseline(&mut without, reason, None);
        let mut capabilities = vec![personal_tool(&spec).ok_or("schema")?];
        assert!(compare_with_baseline(&mut capabilities, reason, None) == expected);
        assert_eq!(capabilities[1..], without);
        let rows = wire_rows(&capabilities);
        let found: Vec<_> = rows
            .iter()
            .filter(|row| row.name == spec.name())
            .map(|row| (&row.access, row.baseline))
            .collect();
        assert!(matches!(
            found[..],
            [(AssistantToolAccess::Direct {}, Some(false))]
        ));
        assert_eq!(rows.len(), without.len() + 1);
        Ok(())
    }

    #[test]
    fn wire_rows_are_unique_and_carry_no_command_text() -> Result<(), Box<dyn std::error::Error>> {
        let names: Vec<String> = (0..=MAX_WIRE_ROLES)
            .map(|index| format!("worker-{index}"))
            .collect();
        let many: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "coder")).collect();
        let mut capabilities = vec![
            Capability::Direct {
                tool: mounted("fs.read", "fs.read", &[]),
            },
            Capability::Delegated {
                tool: mounted(
                    "delegate",
                    "delegate",
                    &[("one", "coder"), ("two", "coder")],
                ),
            },
            Capability::Delegated {
                tool: mounted("delegate_wave", "delegate_wave", &many),
            },
            Capability::Unavailable {
                tool: None,
                reason: UnavailableReason::OperatorCommandNotAdmitted,
                node: None,
                feature: None,
            },
        ];
        for operation in ["fs.read", "fixture.manage"] {
            capabilities.push(Capability::OperatorOnly {
                operation,
                command: "/private/command".to_owned(),
                permission: PermissionTier::Owner,
            });
        }
        compare_with_baseline(&mut capabilities, UnavailableReason::ToolNotAdmitted, None);
        let rows = wire_rows(&capabilities);
        let distinct: BTreeSet<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(distinct.len(), rows.len());
        assert!(rows.iter().all(|row| row.baseline.is_some()));
        let access = |name: &str| {
            rows.iter()
                .find(|row| row.name == name)
                .map(|row| &row.access)
        };
        assert!(matches!(
            access("fs.read"),
            Some(AssistantToolAccess::Direct {})
        ));
        assert!(matches!(
            access("fixture.manage"),
            Some(AssistantToolAccess::OperatorOnly {
                permission: PermissionTier::Owner
            })
        ));
        assert!(matches!(
            access("delegate"),
            Some(AssistantToolAccess::Delegated { roles }) if *roles == ["one", "two"]
        ));
        assert!(matches!(
            access("delegate_wave"),
            Some(AssistantToolAccess::Delegated { roles }) if *roles == ["coder"]
        ));
        let json = serde_json::to_string(&rows)?;
        for private in ["/private/command", "descriptor"] {
            assert!(!json.contains(private));
        }
        Ok(())
    }

    #[test]
    fn known_reasons_keep_their_json() -> Result<(), serde_json::Error> {
        for (reason, name) in [
            (
                UnavailableReason::WorkSessionUnavailable,
                "work_session_unavailable",
            ),
            (
                UnavailableReason::ExecutionScopeUnavailable,
                "execution_scope_unavailable",
            ),
            (
                UnavailableReason::TurnDoesNotAllowTools,
                "turn_does_not_allow_tools",
            ),
            (UnavailableReason::ToolNotAdmitted, "tool_not_admitted"),
            (
                UnavailableReason::OperatorCommandNotAdmitted,
                "operator_command_not_admitted",
            ),
        ] {
            let capability = Capability::Unavailable {
                tool: None,
                reason,
                node: None,
                feature: None,
            };
            assert_eq!(
                serde_json::to_value(&capability)?,
                serde_json::json!({"status": "unavailable", "reason": name})
            );
        }
        Ok(())
    }
}
