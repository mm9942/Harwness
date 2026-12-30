//! Source-only regression cases. No service calls or receipt fabrication.

use super::*;
use harw_tools::ToolName;

#[test]
fn builtin_contracts_retain_their_actual_permission_and_effect() {
    use DemandKind::{Content, Metadata, Mutation, NetworkRead};
    use Permission::{ExecuteProcess, ManageContainers, NetworkAccess, ReadCargoRegistry, ReadWorkspace};
    use Task::*;

    for (task, kind, permission) in [
        (PodmanImageCatalog, Metadata, ManageContainers),
        (PodmanRun, Mutation, ManageContainers),
        (JobList, Metadata, ReadWorkspace),
        (JobStatus, Metadata, ReadWorkspace),
        (StartProcessJob, Mutation, ExecuteProcess),
        (StopProcessJob, Mutation, ReadWorkspace),
        (DependencyGraph, Metadata, ReadWorkspace),
        (LockedDependencies, Metadata, ReadWorkspace),
        (RegistrySourceRead, Content, ReadCargoRegistry),
        (RegistrySourceSearch, Content, ReadCargoRegistry),
        (RegistrySourceList, Metadata, ReadCargoRegistry),
        (WorkspaceHash, Metadata, ReadWorkspace),
        (NetworkDocument, NetworkRead, NetworkAccess),
    ] {
        let demand = task.demand();
        assert_eq!(demand.kind, kind);
        let Contract::Tool(name, provider) = demand.contract else {
            panic!("expected an exact built-in tool for {task:?}");
        };
        assert_eq!(declared_permission(name, provider), Some(permission));
        let baseline = SpecialistInput::baseline(demand);
        assert_eq!(baseline.registered, Registration::NotEstablished);
        assert_eq!(baseline.authorized, Authorization::Unknown);
    }
}

#[test]
fn cloud_metadata_alone_is_not_service_readiness_or_approval() {
    let mut registry = OperationRegistry::new();
    assert!(harw_cloud_ops::register_cloud(&mut registry).is_ok());
    for task in [Task::CloudProfile, Task::CloudEnrollments, Task::CloudRestart] {
        let demand = task.demand();
        let Contract::Operation(name) = demand.contract else {
            panic!("expected a cloud operation");
        };
        assert!(operation_matches(&registry, name, demand.kind));
        assert!(!operation_matches(&OperationRegistry::new(), name, demand.kind));
        let baseline = SpecialistInput::baseline(demand);
        assert_eq!(baseline.available, Availability::Unknown);
        assert_eq!(baseline.authorized, Authorization::Unknown);
        assert_eq!(baseline.installed, None);
        assert_eq!(baseline.current_version, None);
    }
    assert!(!operation_matches(&registry, "cloud.cloudctl.restart", DemandKind::Metadata));
}

#[test]
fn no_fallback_from_unsupported_or_unobserved_services() {
    let unsupported = SpecialistInput::baseline(Task::S3ObjectMetadata.demand());
    assert_eq!(unsupported.available, Availability::UnsupportedBySource);
    assert_eq!(unsupported.installed, None);
    for task in [Task::DockerBuildPlacement, Task::PodmanBuildPlacement] {
        let demand = task.demand();
        assert_eq!(demand.contract, Contract::Placement);
        let input = SpecialistInput::baseline(demand);
        assert_eq!(input.contract_version, ContractVersion::DockerCompatibleClientV1_41);
        assert_eq!(input.current_version, None);
        assert_eq!(input.authorized, Authorization::Unknown);
        assert_eq!(input.registered, Registration::NotApplicable);
        assert_ne!(input.available, Availability::PlacementEligible);
    }
}

#[test]
fn aliases_delegation_and_unbound_tools_are_not_direct_routes() {
    let name = "deps.locked";
    let role = AgentRoleId::RootOrchestrator;
    let mode = InteractionMode::Explore;
    let tool = ToolCapability {
        name: ToolName::new(name),
        canonical_name: name.to_owned(),
        descriptor_digest: ContentDigest::of(b"synthetic-descriptor"),
        role: Some(role),
        mode,
        delegation_targets: Vec::new(),
    };
    let direct = Capability::Direct { tool: tool.clone() };
    let delegated = Capability::Delegated { tool: tool.clone() };
    assert!(direct_route(std::slice::from_ref(&direct), name, role, mode).is_ok());
    for rows in [
        vec![],
        vec![delegated.clone()],
        vec![direct.clone(), delegated],
        vec![direct.clone(), direct],
        vec![Capability::Direct {
            tool: ToolCapability { role: None, ..tool.clone() },
        }],
        vec![Capability::Direct {
            tool: ToolCapability { name: ToolName::new("alias"), ..tool.clone() },
        }],
        vec![Capability::Direct {
            tool: ToolCapability { mode: InteractionMode::Chat, ..tool },
        }],
    ] {
        assert!(direct_route(&rows, name, role, mode).is_err());
    }
}
