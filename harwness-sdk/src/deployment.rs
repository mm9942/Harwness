//! Public SDK composition and transport choices.

/// Process composition ceiling selected by the embedding application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DeploymentProfile {
    /// Local development process.
    Coding,
    /// Cloud control and directory services.
    CloudHub,
    /// Worker process execution.
    WorkerHub,
    /// Rootless container lifecycle.
    ContainerHub,
    /// Builds, tests and linting.
    CompileHub,
}

impl DeploymentProfile {
    pub(crate) fn to_runtime(self) -> harw_runtime::deployment::DeploymentProfile {
        use harw_runtime::deployment::DeploymentProfile as Runtime;
        match self {
            Self::Coding => Runtime::Coding,
            Self::CloudHub => Runtime::CloudHub,
            Self::WorkerHub => Runtime::WorkerHub,
            Self::ContainerHub => Runtime::ContainerHub,
            Self::CompileHub => Runtime::CompileHub,
        }
    }
}

/// Transport selected by trusted embedding code for the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransportProfile {
    /// No embedded transport.
    Offline,
    /// Outbound human client transport.
    Client,
    /// Outbound internal agent transport.
    AgentOutbound,
    /// Internal agent transport and its peer listener.
    AgentPeer,
    /// Human client transport and its gateway listener.
    ClientGateway,
    /// Separate client and internal agent planes.
    DualPlane,
    /// Job-scoped encrypted local IPC.
    LocalBroker,
}

impl TransportProfile {
    /// The stable profile label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.to_runtime().as_str()
    }

    pub(crate) fn to_runtime(self) -> harw_runtime::deployment::TransportProfile {
        use harw_runtime::deployment::TransportProfile as Runtime;
        match self {
            Self::Offline => Runtime::Offline,
            Self::Client => Runtime::Client,
            Self::AgentOutbound => Runtime::AgentOutbound,
            Self::AgentPeer => Runtime::AgentPeer,
            Self::ClientGateway => Runtime::ClientGateway,
            Self::DualPlane => Runtime::DualPlane,
            Self::LocalBroker => Runtime::LocalBroker,
        }
    }
}
