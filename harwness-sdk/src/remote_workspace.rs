//! An exact, independently granted read-only workspace-agent connection.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use harw_node_transport::{
    NodeVerifier, PinnedPeers, TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_protocol::session_wire::{ToolCallParams, ToolListParams};
use harw_protocol::{ToolCallResult, ToolPort};
use harw_session_remote::{
    AgentToolConnection, AgentToolTarget, ConnectCancellation, OnionClientConfig, OnionConnector,
    OnionLocator,
};
use harw_types::{NodeId, ToolCallId, TurnId};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::{
    NodeCredentials, RemoteCallErrorKind, RemoteConnectError, Result, SdkError, SessionId,
};

/// A v3 Onion listener, its separately trusted key and one exact hosted session.
#[derive(Clone)]
pub struct WorkspaceAgentTarget {
    target: AgentToolTarget,
    verifier: Arc<dyn NodeVerifier>,
    session: SessionId,
}

impl WorkspaceAgentTarget {
    /// Selects one target from trusted configuration supplied out of band.
    /// `public_key` is the listener's raw ML-DSA-65 public key.
    pub fn new(
        onion: &str,
        node_id: &str,
        public_key: Vec<u8>,
        session: SessionId,
    ) -> Result<Self> {
        let locator: OnionLocator = onion.parse().map_err(|_| {
            SdkError::invalid(
                "onion",
                "expected the selected workspace agent's v3 Onion locator",
            )
        })?;
        let node = NodeId::try_from_str(node_id).map_err(|_| {
            SdkError::invalid(
                "node_id",
                "expected a valid workspace agent listener node ID",
            )
        })?;
        let mut pins = PinnedPeers::new();
        pins.pin(node.clone(), public_key.clone())
            .map_err(|_| invalid_peer_key())?;
        let target = AgentToolTarget::new(locator, node, public_key, session.to_core()?)
            .map_err(|_| invalid_peer_key())?;
        Ok(Self {
            target,
            verifier: Arc::new(TranscriptWrappedVerifier::new(pins)),
            session,
        })
    }

    /// Exact locator for an isolated dial through a platform-owned Tor client.
    #[cfg(feature = "remote-workspace-shared-carrier")]
    #[must_use]
    pub fn locator(&self) -> &OnionLocator {
        self.target.locator()
    }

    /// Node ID selected for this connection.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.target.node().as_str()
    }

    /// The only hosted session this target can select.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session
    }
}

fn invalid_peer_key() -> SdkError {
    SdkError::invalid(
        "public_key",
        "expected the listener's nonzero raw ML-DSA-65 public key",
    )
}

/// Client identity and reusable embedded Tor state for one exact workspace grant.
pub struct WorkspaceAgentClient {
    agent: NodeCredentials,
    target: WorkspaceAgentTarget,
    onion: OnionClientConfig,
    connector: OnceCell<OnionConnector>,
}

impl WorkspaceAgentClient {
    /// Configures the enrolled workspace-agent identity and private Tor storage.
    /// The listener and caller must have independently assigned identities.
    pub fn new(
        agent: NodeCredentials,
        target: WorkspaceAgentTarget,
        state_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
    ) -> Result<Self> {
        let agent_fingerprint = node_key_fingerprint(&agent.0.identity.public_key)
            .ok_or_else(|| SdkError::invalid("agent", "invalid workspace agent key"))?;
        if agent.node_id() == target.node_id() || agent_fingerprint == target.target.fingerprint() {
            return Err(SdkError::invalid(
                "agent",
                "the workspace agent and listener must use different IDs and keys",
            ));
        }
        Ok(Self {
            agent,
            target,
            onion: OnionClientConfig::new(state_dir, cache_dir),
            connector: OnceCell::new(),
        })
    }

    /// Opens the authenticated workspace-agent connection and reads its grants.
    /// Each attempt uses the selected Onion route exclusively.
    pub async fn connect(&self) -> Result<WorkspaceAgentConnection> {
        let connector = self
            .connector
            .get_or_try_init(|| async {
                OnionConnector::launch(
                    self.agent.0.clone(),
                    Arc::clone(&self.target.verifier),
                    &self.onion,
                )
                .map_err(RemoteConnectError::from_remote)
            })
            .await?;
        let cancellation = ConnectCancellation::new();
        let connection = connector
            .connect_workspace_agent(&self.target.target, &cancellation)
            .await
            .map_err(RemoteConnectError::from_remote)?;
        WorkspaceAgentConnection::described(connection, &self.target).await
    }
}

impl WorkspaceAgentConnection {
    /// Authenticate the exact independently enrolled agent and read its
    /// available grants over a platform-owned, sealed workspace circuit.
    #[cfg(feature = "remote-workspace-shared-carrier")]
    pub async fn connect_over(
        target: &WorkspaceAgentTarget,
        local: &harw_node_transport::LocalNode,
        stream: harw_onion::DialedIsolatedOnionStream,
        cancellation: &ConnectCancellation,
    ) -> Result<Self> {
        let connection = harw_session_remote::connect_agent_tools_over(
            &target.target,
            local,
            stream,
            harw_session_remote::OnionConnectBudgets::default(),
            cancellation,
        )
        .await
        .map_err(RemoteConnectError::from_remote)?;
        Self::described(connection, target).await
    }

    async fn described(
        connection: AgentToolConnection,
        target: &WorkspaceAgentTarget,
    ) -> Result<Self> {
        let described = connection
            .list_tools(ToolListParams {
                session_id: connection.session().clone(),
            })
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        let tools = described
            .tools
            .into_iter()
            .map(|descriptor| match descriptor.name.as_str() {
                "fs.read" => Ok(WorkspaceAgentTool::Read),
                "fs.list" => Ok(WorkspaceAgentTool::ListDirectory),
                _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
            })
            .collect::<Result<Vec<_>>>()?;
        #[cfg(test)]
        let connection = tests::Connection::Wire(Box::new(connection));
        Ok(Self {
            connection,
            target: target.clone(),
            tools,
        })
    }
}

/// A read-only operation that the selected gateway advertised for this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkspaceAgentTool {
    /// Read one workspace-relative file.
    Read,
    /// List one workspace-relative directory.
    ListDirectory,
}

/// The authenticated source and grant listing for one direct workspace read.
pub struct WorkspaceAgentConnection {
    #[cfg(not(test))]
    connection: AgentToolConnection,
    #[cfg(test)]
    connection: tests::Connection,
    target: WorkspaceAgentTarget,
    tools: Vec<WorkspaceAgentTool>,
}

impl WorkspaceAgentConnection {
    /// The independently authenticated workspace-agent source.
    #[must_use]
    pub fn target(&self) -> &WorkspaceAgentTarget {
        &self.target
    }

    /// Operations advertised by the server on this connection. The server
    /// still rechecks the grant when an operation is requested.
    #[must_use]
    pub fn tools(&self) -> &[WorkspaceAgentTool] {
        &self.tools
    }

    /// Read one relative path on the exact selected workspace.
    /// Dropping the operation also drops its dedicated connection.
    pub async fn read(self, path: &str) -> Result<UntrustedWorkspaceResult, WorkspaceAgentError> {
        self.request(WorkspaceAgentTool::Read, path).await
    }

    /// List one relative directory on the exact selected workspace.
    /// Dropping the operation also drops its dedicated connection.
    pub async fn list_dir(
        self,
        path: &str,
    ) -> Result<UntrustedWorkspaceResult, WorkspaceAgentError> {
        self.request(WorkspaceAgentTool::ListDirectory, path).await
    }

    async fn request(
        self,
        tool: WorkspaceAgentTool,
        path: &str,
    ) -> Result<UntrustedWorkspaceResult, WorkspaceAgentError> {
        validate_path(path)?;
        if !self.tools.contains(&tool) {
            return Err(WorkspaceAgentError::NotGranted);
        }
        let tool_name = match tool {
            WorkspaceAgentTool::Read => "fs.read",
            WorkspaceAgentTool::ListDirectory => "fs.list",
        };
        let reply = self
            .connection
            .call_tool(ToolCallParams {
                session_id: self.connection.session().clone(),
                turn_id: TurnId::new(),
                call_id: ToolCallId::new(),
                tool_name: tool_name.to_owned(),
                arguments: json!({"path": path}),
                parent_call_id: None,
            })
            .await
            .map_err(|error| WorkspaceAgentError::Remote(RemoteCallErrorKind::from_port(error)))?;
        // AgentToolConnection already verifies the exact call, gateway placement
        // and untrusted provenance before returning any successful response.
        match reply.result {
            ToolCallResult::Success { value } => Ok(UntrustedWorkspaceResult(value)),
            ToolCallResult::Error { .. } => Err(WorkspaceAgentError::OperationFailed),
        }
    }
}

fn validate_path(path: &str) -> Result<(), WorkspaceAgentError> {
    if path.is_empty()
        || path.contains('\0')
        || !Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(WorkspaceAgentError::InvalidPath);
    }
    Ok(())
}

/// Data supplied by the selected workspace. Treat it as untrusted content.
pub struct UntrustedWorkspaceResult(Value);

impl UntrustedWorkspaceResult {
    /// Returns the data exactly as the authenticated workspace delivered it.
    #[must_use]
    pub fn value(&self) -> &Value {
        &self.0
    }
}

impl fmt::Debug for UntrustedWorkspaceResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UntrustedWorkspaceResult")
            .finish_non_exhaustive()
    }
}

/// Failure to read or list one workspace path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkspaceAgentError {
    /// The supplied path was empty, absolute or included a parent step.
    InvalidPath,
    /// This operation was absent from the exact connection's grant listing.
    NotGranted,
    /// The gateway accepted the call but could not read or list the path.
    OperationFailed,
    /// The gateway refused the call or the remote transport failed.
    Remote(RemoteCallErrorKind),
}

impl fmt::Display for WorkspaceAgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("expected a workspace-relative path"),
            Self::NotGranted => f.write_str("the operation is not granted on the workspace"),
            Self::OperationFailed => f.write_str("the remote workspace operation failed"),
            Self::Remote(kind) => write!(f, "remote workspace call: {kind:?}"),
        }
    }
}

impl std::error::Error for WorkspaceAgentError {}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_protocol::session_wire::ToolCallResultFrame;
    use harw_protocol::{PortError, PortFuture, ResultTrust, ToolPlacement};

    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    // Inject only at the already authenticated wire boundary. Production
    // connections continue to use AgentToolConnection directly.
    pub(super) enum Connection {
        Wire(Box<AgentToolConnection>),
        Fixture {
            session: harw_types::SessionId,
            calls: std::sync::mpsc::Sender<ToolCallParams>,
        },
    }

    impl Connection {
        pub(super) fn session(&self) -> &harw_types::SessionId {
            match self {
                Self::Wire(wire) => wire.session(),
                Self::Fixture { session, .. } => session,
            }
        }

        pub(super) fn call_tool(
            &self,
            params: ToolCallParams,
        ) -> PortFuture<'_, ToolCallResultFrame> {
            match self {
                Self::Wire(wire) => wire.call_tool(params),
                Self::Fixture { calls, .. } => Box::pin(async move {
                    let call_id = params.call_id.clone();
                    calls
                        .send(params)
                        .map_err(|_| PortError::Protocol("fixture closed".into()))?;
                    Ok(ToolCallResultFrame {
                        call_id,
                        result: ToolCallResult::success(json!("remote-only contents")),
                        placement: ToolPlacement::Gateway {
                            node: Some("fixture-listener".into()),
                        },
                        duration_ms: 0,
                        trust: ResultTrust::Untrusted,
                    })
                }),
            }
        }
    }

    #[tokio::test]
    async fn direct_read_uses_the_selected_session_and_only_the_advertised_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[17; 32])
            .map_err(|_| std::io::Error::other("workspace key fixture"))?;
        let target = WorkspaceAgentTarget::new(
            ONION,
            "fixture-listener",
            key.public_key().as_ref().to_vec(),
            SessionId::new("exact-session")?,
        )?;
        let (calls, received) = std::sync::mpsc::channel();
        let connect = |tools| WorkspaceAgentConnection {
            connection: Connection::Fixture {
                session: target.target.session().clone(),
                calls: calls.clone(),
            },
            target: target.clone(),
            tools,
        };
        let granted = connect(vec![WorkspaceAgentTool::Read]);
        assert_eq!(granted.target().node_id(), "fixture-listener");
        assert_eq!(granted.target().session_id().as_str(), "exact-session");
        let output = granted.read("docs/My Notes.md").await?;
        assert_eq!(output.value(), &json!("remote-only contents"));
        let call = received.try_recv()?;
        assert_eq!(call.session_id.as_str(), "exact-session");
        assert_eq!(call.tool_name, "fs.read");
        assert_eq!(call.arguments, json!({"path": "docs/My Notes.md"}));
        assert!(call.parent_call_id.is_none());

        let denied = connect(vec![WorkspaceAgentTool::ListDirectory]);
        assert_eq!(
            denied.read("docs/My Notes.md").await.err(),
            Some(WorkspaceAgentError::NotGranted),
        );
        assert!(received.try_recv().is_err());
        Ok(())
    }

    struct OfflineSigner;

    impl crate::NodeSigner for OfflineSigner {
        fn sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> crate::BoxFuture<'a, Result<Vec<u8>, crate::SigningError>> {
            Box::pin(async { Err(crate::SigningError) })
        }
    }

    #[test]
    fn accepts_only_workspace_relative_paths() {
        for invalid in ["", "/tmp/work", "../work", "docs/../notes", "x\0y"] {
            assert!(validate_path(invalid).is_err(), "{invalid:?}");
        }
        assert!(validate_path(".").is_ok());
        assert!(validate_path("docs/My Notes.md").is_ok());
    }

    #[test]
    fn untrusted_output_debug_excludes_the_payload() {
        let output = UntrustedWorkspaceResult(json!({"fixture": "hidden-output"}));
        assert!(!format!("{output:?}").contains("hidden-output"));
        assert_eq!(output.value(), &json!({"fixture": "hidden-output"}));
    }

    #[test]
    fn refuses_shared_agent_and_listener_keys_before_using_tor()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[17; 32])
            .map_err(|_| std::io::Error::other("workspace key fixture"))?;
        let public_key = key.public_key().as_ref().to_vec();
        let agent = NodeCredentials::new("fixture-agent", public_key.clone(), OfflineSigner)?;
        let session = SessionId::new("exact-session")?;
        assert!(
            WorkspaceAgentTarget::new(
                "127.0.0.1:443",
                "fixture-listener",
                public_key.clone(),
                session.clone()
            )
            .is_err()
        );
        let target =
            WorkspaceAgentTarget::new(ONION, "fixture-listener", public_key, session.clone())?;
        assert_eq!(target.node_id(), "fixture-listener");
        assert_eq!(target.session_id(), &session);
        assert!(matches!(
            WorkspaceAgentClient::new(agent, target, "unused-state", "unused-cache"),
            Err(SdkError::InvalidInput { field: "agent", .. })
        ));
        Ok(())
    }
}
