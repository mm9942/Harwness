//! Closed task vocabulary. These are questions, never instructions to dispatch.
//! The names and providers below are references into existing contracts.

use harw_registry_defaults::capability_catalog::{ToolProvider, providers};
use harw_tool_container_run::{CONTAINER_IMAGES_TOOL, CONTAINER_RUN_TOOL};
use harw_tool_job::{JOB_LIST_TOOL, JOB_START_TOOL, JOB_STATUS_TOOL, JOB_STOP_TOOL};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Task {
    PodmanImageCatalog,
    PodmanRun,
    PodmanBuildPlacement,
    DockerBuildPlacement,
    CloudProfile,
    CloudEnrollments,
    CloudRestart,
    JobList,
    JobStatus,
    StartProcessJob,
    StopProcessJob,
    DependencyGraph,
    LockedDependencies,
    RegistrySourceRead,
    RegistrySourceSearch,
    RegistrySourceList,
    WorkspaceHash,
    NetworkDocument,
    S3ObjectMetadata,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DemandKind {
    Metadata,
    Content,
    NetworkRead,
    Mutation,
    PlacementOnly,
    Unsupported,
}

/// Static client/schema facts, never a version read from a live server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContractVersion {
    Unspecified,
    CloudStatusSchema2,
    DockerCompatibleClientV1_41,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Contract {
    Tool(&'static str, ToolProvider),
    Operation(&'static str),
    Placement,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Demand {
    pub task: Task,
    pub kind: DemandKind,
    pub contract: Contract,
    pub version: ContractVersion,
}

impl Task {
    /// The owner selects the relevant subset. There is no arbitrary name,
    /// endpoint, executable, SQL, credential or argument channel.
    pub(crate) const fn demand(self) -> Demand {
        use Contract::{Operation, Placement, Tool};
        use DemandKind::{Content, Metadata, Mutation, NetworkRead, PlacementOnly};
        use Task::*;

        let (kind, contract) = match self {
            PodmanImageCatalog => (Metadata, Tool(CONTAINER_IMAGES_TOOL, providers::CONTAINER)),
            PodmanRun => (Mutation, Tool(CONTAINER_RUN_TOOL, providers::CONTAINER)),
            PodmanBuildPlacement | DockerBuildPlacement => (PlacementOnly, Placement),
            CloudProfile => (Metadata, Operation("cloud.status")),
            CloudEnrollments => (Metadata, Operation("cloud.enrollments.list")),
            CloudRestart => (Mutation, Operation("cloud.cloudctl.restart")),
            JobList => (Metadata, Tool(JOB_LIST_TOOL, providers::JOB)),
            JobStatus => (Metadata, Tool(JOB_STATUS_TOOL, providers::JOB)),
            StartProcessJob => (Mutation, Tool(JOB_START_TOOL, providers::JOB)),
            StopProcessJob => (Mutation, Tool(JOB_STOP_TOOL, providers::JOB)),
            DependencyGraph => (Metadata, Tool("deps.graph", providers::DEPS)),
            LockedDependencies => (Metadata, Tool("deps.locked", providers::DEPS)),
            RegistrySourceRead => (Content, Tool("deps.source_read", providers::DEPS)),
            RegistrySourceSearch => (Content, Tool("deps.source_search", providers::DEPS)),
            RegistrySourceList => (Metadata, Tool("deps.source_list", providers::DEPS)),
            WorkspaceHash => (Metadata, Tool("fsread.hash", providers::FSREAD)),
            NetworkDocument => (NetworkRead, Tool("web.fetch", providers::WEB)),
            S3ObjectMetadata => (DemandKind::Unsupported, Contract::Unsupported),
        };
        let version = match self {
            CloudProfile => ContractVersion::CloudStatusSchema2,
            // harw-job-executor-oci/src/http.rs. This says nothing about
            // the remote provider version or any particular engine install.
            PodmanBuildPlacement | DockerBuildPlacement => {
                ContractVersion::DockerCompatibleClientV1_41
            }
            _ => ContractVersion::Unspecified,
        };
        Demand { task: self, kind, contract, version }
    }
}
