//! SDK-owned handles for an independently admitted readonly agent route.

use std::fmt;
use std::sync::Arc;

use harw_protocol::agent_tools::{
    AgentToolPort, BoundToolCall, RuntimeBinding, RuntimeInstanceId, ScopedTools,
};
use harw_protocol::session_port::{PortError, PortFuture, ToolPort};
use harw_protocol::session_wire::{
    HelloAck, HelloParams, ToolCallParams, ToolCallResultFrame, ToolCancelParams,
};
use harw_protocol::{ResultTrust, ToolCallResult};
use harw_tool_remote::{ScopedToolClient, ScopedToolTarget};
use harw_types::{ContentDigest, NodeId, TenantId, ToolCallId, TurnId, WorkspaceId};
use serde_json::{Value, json};

use crate::{
    BoxFuture, RemoteCallErrorKind, RemoteConnectError, RemoteConnectErrorKind, RemoteConnectStage,
    Result, SdkError, SessionId,
};

/// The exact destination session, workspace and admitted standalone runtime.
#[derive(Clone, Debug)]
pub struct AgentToolTarget {
    tenant: TenantId,
    workspace: WorkspaceId,
    session: harw_types::SessionId,
    runtime: RuntimeBinding,
}

impl AgentToolTarget {
    /// Choose a scope known from the local runtime supervisor and Owner policy.
    /// The authenticated server must independently confirm the complete scope.
    pub fn new(tenant: &str, workspace: &str, session: &SessionId, instance: &str) -> Result<Self> {
        Ok(Self {
            tenant: TenantId::try_from_str(tenant)
                .map_err(|error| SdkError::invalid("tenant", &error.to_string()))?,
            workspace: WorkspaceId::try_from_str(workspace)
                .map_err(|error| SdkError::invalid("workspace", &error.to_string()))?,
            session: session.to_core()?,
            runtime: RuntimeBinding::StandaloneSession {
                instance: RuntimeInstanceId::parse(instance)
                    .map_err(|error| SdkError::invalid("instance", error.to_string()))?,
            },
        })
    }
}

/// The readonly operations supported by v1.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AgentTool {
    /// Reads a bounded prefix of an exported regular file.
    ReadFile,
    /// Lists bounded visible entries in an exported directory.
    ListDirectory,
}

impl AgentTool {
    fn name(self) -> &'static str {
        match self {
            Self::ReadFile => "fs.read",
            Self::ListDirectory => "fs.list",
        }
    }

    fn from_wire(name: &str) -> Option<Self> {
        match name {
            "fs.read" => Some(Self::ReadFile),
            "fs.list" => Some(Self::ListDirectory),
            _ => None,
        }
    }
}

/// A catalog entry admitted on this connection.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct AgentToolDescriptor {
    /// One supported readonly operation.
    pub tool: AgentTool,
    /// Help supplied with the authenticated catalog.
    pub description: String,
    /// JSON input constraints on the operation.
    pub input_schema: Value,
}

/// Provenance of an authenticated readonly tool result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentToolTrust {
    /// Content came from a workspace or another external source.
    Untrusted,
    /// The destination runtime synthesized the result.
    Runtime,
}

/// An agent tool's completed execution.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AgentToolResult {
    /// The tool payload or a completed tool error.
    pub outcome: std::result::Result<Value, String>,
    /// Node that executed this call in its readonly export sandbox.
    pub gateway_node: String,
    /// The authenticated gateway's duration in milliseconds.
    pub duration_ms: u64,
    /// The origin of the result content.
    pub trust: AgentToolTrust,
}

/// A single, authenticated scoped agent connection. Clones share its catalog
/// and lifetime. Use a newly admitted connection after a grant changes.
///
/// A session ends after 60 minutes or 512 MiB, whichever comes first. New
/// calls are refused unsent about two minutes before the age limit. When
/// [`Self::wait_for_renewal`] resolves, call [`AgentToolContext::connect`]
/// again with the runtime proof, use the new session for new work and let
/// running calls finish on the old one. Nothing is moved or sent again.
#[derive(Clone)]
pub struct AgentToolSession {
    pub(crate) client: Arc<ScopedToolClient>,
    renewal: Arc<dyn RenewablePort>,
    executor: tokio::runtime::Handle,
}

impl fmt::Debug for AgentToolSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentToolSession")
            .field("gateway_node", &self.gateway_node())
            .finish_non_exhaustive()
    }
}

impl AgentToolSession {
    /// The authenticated destination selected by this session.
    #[must_use]
    pub fn gateway_node(&self) -> &str {
        self.client.scope().node.as_str()
    }

    /// Wait until the owner should admit a fresh session, well before this one
    /// reaches its limits. This session stays usable for its running calls and
    /// is never replaced in place. It does not resolve because the connection
    /// ended early; `catalog` reports that.
    pub async fn wait_for_renewal(&self) {
        self.renewal.wait_for_renewal().await;
    }

    /// The catalog confirmed on the live authenticated connection.
    /// A closed channel or expired confirmation returns a revoked error.
    pub fn catalog(&self) -> Result<Vec<AgentToolDescriptor>> {
        Ok(self
            .client
            .catalog()
            .map_err(port_error)?
            .tools
            .iter()
            .filter_map(|tool| {
                Some(AgentToolDescriptor {
                    tool: AgentTool::from_wire(&tool.name)?,
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                })
            })
            .collect())
    }

    /// Prepare one request against the listed tool and this exact destination.
    /// A prepared request has a single-use call ID and supports explicit cancellation.
    pub fn prepare(&self, tool: AgentTool, path: impl Into<String>) -> Result<AgentToolCall> {
        if !self
            .client
            .catalog()
            .map_err(port_error)?
            .tools
            .iter()
            .any(|entry| entry.name == tool.name())
        {
            return Err(SdkError::invalid(
                "tool",
                "outside the admitted agent catalog",
            ));
        }
        let call = ToolCallParams {
            session_id: self.client.scope().session.clone(),
            turn_id: TurnId::new(),
            call_id: ToolCallId::new(),
            tool_name: tool.name().into(),
            arguments: json!({"path":path.into()}),
            parent_call_id: None,
        };
        Ok(AgentToolCall {
            session: self.clone(),
            call,
        })
    }
}

/// A prepared read-only tool invocation bound to one connection and call ID.
pub struct AgentToolCall {
    session: AgentToolSession,
    call: ToolCallParams,
}

impl AgentToolCall {
    /// Execute once. A transport failure leaves the outcome unknown.
    pub async fn run(&self) -> Result<AgentToolResult> {
        let mut cancel = CancelOnDrop {
            session: &self.session,
            params: Some(self.cancel_params()),
        };
        let answer = self.session.client.call_tool(self.call.clone()).await;
        cancel.params = None;
        let frame = answer.map_err(port_error)?;
        Ok(AgentToolResult {
            outcome: match frame.result {
                ToolCallResult::Success { value } => Ok(value),
                ToolCallResult::Error { message } => Err(message),
            },
            gateway_node: self.session.gateway_node().into(),
            duration_ms: frame.duration_ms,
            trust: match frame.trust {
                ResultTrust::Untrusted => AgentToolTrust::Untrusted,
                ResultTrust::Runtime => AgentToolTrust::Runtime,
            },
        })
    }

    /// Cancel this invocation on the same connection. Cancellation is idempotent.
    pub async fn cancel(&self) -> Result<()> {
        self.session
            .client
            .cancel_tool(self.cancel_params())
            .await
            .map_err(port_error)
    }

    fn cancel_params(&self) -> ToolCancelParams {
        ToolCancelParams {
            session_id: self.call.session_id.clone(),
            call_id: self.call.call_id.clone(),
        }
    }
}

struct CancelOnDrop<'a> {
    session: &'a AgentToolSession,
    params: Option<ToolCancelParams>,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(params) = self.params.take() {
            let client = self.session.client.clone();
            drop(self.session.executor.spawn(async move {
                let _ = client.cancel_tool(params).await;
            }));
        }
    }
}

fn port_error(error: harw_protocol::PortError) -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::from_port(error))
}

/// Private 256-bit proof delivered by the local runtime issuer. It is
/// distinct from the caller's node key and redacted in Debug output.
pub struct AgentRuntimeProof(zeroize::Zeroizing<[u8; 32]>);

impl AgentRuntimeProof {
    /// Retain the provisioned proof in zeroizing memory.
    pub fn from_bytes(proof: [u8; 32]) -> Result<Self> {
        if proof == [0; 32] {
            return Err(SdkError::invalid(
                "runtime_proof",
                "must be a nonzero issued credential",
            ));
        }
        Ok(Self(zeroize::Zeroizing::new(proof)))
    }
}

impl fmt::Debug for AgentRuntimeProof {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AgentRuntimeProof(<redacted>)")
    }
}

/// The independently reviewed internal Onion service profile and pin.
#[derive(Clone)]
pub struct AgentToolProfile(harw_session_remote::internal::InternalProfile);

impl AgentToolProfile {
    /// Set the service ID, exact locator generation, node ID and ML-DSA-65
    /// key from the destination Owner's trusted internal profile, including
    /// its independent profile revision. This selects only the internal plane.
    pub fn new(
        service: &str,
        locator: &str,
        locator_generation: u64,
        node: &str,
        key: Vec<u8>,
        revision: u64,
    ) -> Result<Self> {
        use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
        use harw_onion::{OnionLocator, OnionServiceId};
        let service = OnionServiceId::new(service)
            .map_err(|_| SdkError::invalid("service", "invalid internal service ID"))?;
        let locator: OnionLocator = locator
            .parse()
            .map_err(|_| SdkError::invalid("locator", "invalid v3 Onion locator"))?;
        let generation = LocatorGeneration::new(locator_generation)
            .map_err(|_| SdkError::invalid("locator_generation", "must be positive"))?;
        let revision = std::num::NonZeroU64::new(revision)
            .ok_or_else(|| SdkError::invalid("revision", "must be positive"))?;
        let node = NodeId::try_from_str(node)
            .map_err(|_| SdkError::invalid("node", "invalid destination node ID"))?;
        harw_session_remote::internal::InternalProfile::new(
            service,
            LocatorVersion::new(generation, locator),
            node,
            key,
            revision,
        )
        .map(Self)
        .map_err(crate::RemoteConnectError::from_remote)
    }
}

/// An independent ML-DSA-65 service identity signing custodian.
/// The SDK calls it with canonical `ServiceHandshake` messages for the
/// configured node ID in `harw.service-identity` on the context's network
/// executor. Retain the key separately.
pub trait InternalServiceSigner: Send + Sync + 'static {
    /// Sign a canonical service handshake message with the named key.
    fn sign_service<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> crate::BoxFuture<'a, std::result::Result<Vec<u8>, crate::SigningError>>;
}

struct SignerAdapter<S>(S);

impl<S: InternalServiceSigner> harw_node_transport::AuthHubSign for SignerAdapter<S> {
    fn sign_with_key<'a>(
        &'a self,
        _: &'a str,
        key_id: &'a str,
        message: Vec<u8>,
    ) -> harw_node_transport::SignFuture<'a> {
        Box::pin(async move {
            self.0.sign_service(key_id, &message).await.map_err(|_| {
                harw_node_transport::SignerError::new("internal SDK service signer unavailable")
            })
        })
    }
}

/// Retains one explicit service credential and an internal Arti client.
/// Clones share the client, its protected storage paths and its network
/// executor. An admitted session keeps them alive while it is in use.
#[derive(Clone)]
pub struct AgentToolContext(Arc<InternalRuntime>);

struct InternalRuntime {
    node: harw_node_transport::LocalNode,
    key: ContentDigest,
    storage: harw_onion::OnionClientConfig,
    connector: tokio::sync::OnceCell<harw_session_remote::internal::InternalConnector>,
    executor: tokio::sync::OnceCell<NetworkExecutor>,
}

struct NetworkExecutor(Option<tokio::runtime::Runtime>);

impl Drop for NetworkExecutor {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

struct PendingAdmission(tokio::task::AbortHandle);

impl Drop for PendingAdmission {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A wire port that reports when its owner should admit a fresh connection.
trait RenewablePort: AgentToolPort {
    fn wait_for_renewal(&self) -> BoxFuture<'_, ()>;
}

impl RenewablePort for harw_session_remote::agent_tools::AgentToolConnection {
    fn wait_for_renewal(&self) -> BoxFuture<'_, ()> {
        // The inherent method, not this one.
        Box::pin(harw_session_remote::agent_tools::AgentToolConnection::wait_for_renewal(self))
    }
}

struct OwnedAgentPort<P> {
    wire: P,
    _runtime: Arc<InternalRuntime>,
}

impl<P: RenewablePort> RenewablePort for OwnedAgentPort<P> {
    fn wait_for_renewal(&self) -> BoxFuture<'_, ()> {
        self.wire.wait_for_renewal()
    }
}

impl<P: AgentToolPort> AgentToolPort for OwnedAgentPort<P> {
    fn require_current(&self) -> Result<(), PortError> {
        self.wire.require_current()
    }

    fn hello_agent_tools(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
        self.wire.hello_agent_tools(params)
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        self.wire.list_scoped_tools()
    }

    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        self.wire.call_bound_tool(params)
    }

    fn cancel_bound_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        self.wire.cancel_bound_tool(params)
    }
}

impl AgentToolContext {
    /// Use a separately enrolled service identity and dedicated Arti state
    /// and cache directories. The same context can connect to multiple explicitly pinned internal profiles.
    pub fn new(
        node: &str,
        key: Vec<u8>,
        signer: impl InternalServiceSigner,
        state_dir: impl Into<std::path::PathBuf>,
        cache_dir: impl Into<std::path::PathBuf>,
    ) -> Result<Self> {
        use harw_node_transport::{
            AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint,
        };
        let node = NodeId::try_from_str(node)
            .map_err(|_| SdkError::invalid("node", "invalid local service identity"))?;
        node_key_fingerprint(&key)
            .ok_or_else(|| SdkError::invalid("key", "invalid raw ML-DSA-65 public key"))?;
        let signer = AuthHubNodeSigner::for_service(Arc::new(SignerAdapter(signer)), &node)
            .and_then(|signer| signer.with_self_check(key.clone()))
            .map_err(|_| SdkError::invalid("node", "invalid local service signer"))?;
        let fingerprint = ContentDigest::of(&key);
        let identity = NodeIdentity {
            node_id: node,
            key_ref: signer.key().to_string(),
            public_key: key,
        };
        Ok(Self(Arc::new(InternalRuntime {
            node: LocalNode::new(identity, Arc::new(signer)),
            key: fingerprint,
            storage: harw_onion::OnionClientConfig::new(state_dir, cache_dir),
            connector: tokio::sync::OnceCell::new(),
            executor: tokio::sync::OnceCell::new(),
        })))
    }

    /// Authenticate the exact internal Onion target, verify its publication,
    /// prove the runtime lease and confirm the explicit workspace/session.
    pub async fn connect(
        &self,
        profile: &AgentToolProfile,
        target: AgentToolTarget,
        proof: &AgentRuntimeProof,
    ) -> Result<AgentToolSession> {
        let owner = self.0.clone();
        let profile = profile.clone();
        let proof = zeroize::Zeroizing::new(*proof.0);
        self.0
            .admit(Box::pin(async move {
                owner.open(&profile, target, &proof).await
            }))
            .await
    }
}

impl InternalRuntime {
    async fn admit<P: RenewablePort + 'static>(
        self: &Arc<Self>,
        open: BoxFuture<'static, Result<(P, ScopedToolTarget)>>,
    ) -> Result<AgentToolSession> {
        let executor = self
            .executor
            .get_or_try_init(|| async {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("harw-agent-tools")
                    .enable_all()
                    .build()
                    .map(|runtime| NetworkExecutor(Some(runtime)))
                    .map_err(|_| {
                        RemoteConnectError::new(
                            RemoteConnectStage::Configuration,
                            RemoteConnectErrorKind::Configuration,
                        )
                    })
            })
            .await
            .map_err(SdkError::RemoteConnect)?;
        let runtime = executor.0.as_ref().ok_or_else(executor_lost)?;
        let owner = self.clone();
        let executor = runtime.handle().clone();
        // Arti, its wire supervisor and scope confirmation all start on this
        // executor. Synchronous local model assembly can occupy the embedder.
        let connect = runtime.spawn(async move {
            let (wire, target) = open.await?;
            let port = Arc::new(OwnedAgentPort {
                wire,
                _runtime: owner,
            });
            let client = ScopedToolClient::connect(port.clone(), &target)
                .await
                .map_err(port_error)?;
            Ok(AgentToolSession {
                client: Arc::new(client),
                renewal: port,
                executor,
            })
        });
        let _pending = PendingAdmission(connect.abort_handle());
        connect.await.map_err(|_| executor_lost())?
    }

    async fn open(
        &self,
        profile: &AgentToolProfile,
        target: AgentToolTarget,
        proof: &[u8; 32],
    ) -> Result<(
        harw_session_remote::agent_tools::AgentToolConnection,
        ScopedToolTarget,
    )> {
        use harw_session_remote::{
            ConnectCancellation, agent_tools::AgentToolConnection, internal::InternalConnector,
        };
        let connector = self
            .connector
            .get_or_try_init(|| async {
                let client = harw_onion::OnionClient::launch(&self.storage).map_err(|_| {
                    SdkError::RemoteConnect(RemoteConnectError::new(
                        RemoteConnectStage::Configuration,
                        RemoteConnectErrorKind::Configuration,
                    ))
                })?;
                Ok::<_, SdkError>(InternalConnector::new(self.node.clone(), Arc::new(client)))
            })
            .await?;
        let scope = harw_protocol::agent_tools::digest(&(
            &target.tenant,
            &target.session,
            &target.workspace,
            &target.runtime,
        ))
        .map_err(|_| SdkError::invalid("target", "invalid scoped destination"))?;
        let cancel = ConnectCancellation::new();
        let connection = Box::pin(connector.connect(
            &profile.0,
            scope.as_bytes(),
            std::time::Duration::from_secs(30),
            &cancel,
        ))
        .await
        .map_err(RemoteConnectError::from_remote)?;
        let wire = Box::pin(AgentToolConnection::connect(connection, proof, &cancel))
            .await
            .map_err(RemoteConnectError::from_remote)?;
        let target = ScopedToolTarget {
            node: wire.node().clone(),
            node_key: wire.node_key(),
            caller: self.node.node_id().clone(),
            caller_key: self.key,
            runtime: target.runtime,
            tenant: target.tenant,
            session: target.session,
            workspace: target.workspace,
            host_epoch: wire.host_epoch(),
            publication: Some(wire.publication().clone()),
        };
        Ok((wire, target))
    }
}

fn executor_lost() -> SdkError {
    SdkError::RemoteConnect(RemoteConnectError::new(
        RemoteConnectStage::SessionHello,
        RemoteConnectErrorKind::Unavailable,
    ))
}

#[cfg(test)]
mod tests;
