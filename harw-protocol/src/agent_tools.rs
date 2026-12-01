//! Versioned, scope-bound R18 tools on the dedicated agent inlet.

use harw_types::{ContentDigest, InvalidId, NodeId, SessionId, TenantId, WorkId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::session_port::PortFuture;
use crate::session_wire::{
    HelloAck, HelloParams, ToolCallParams, ToolCallResultFrame, ToolCancelParams, ToolDescriptor,
};

pub use crate::channel::{
    INTERNAL_REMOTE_TOOLS_PATH as PATH, INTERNAL_REMOTE_TOOLS_SUBPROTOCOL as SUBPROTOCOL,
};
pub const FEATURE: &str = "agent_tools_v1";
pub const LIST: &str = "agent.tools.list";
pub const CALL: &str = "agent.tools.call";
pub const CANCEL: &str = "agent.tools.cancel";
pub const RUNTIME_PROOF_BYTES: usize = 32;

/// The supervisor's identity for one admitted runtime instance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RuntimeInstanceId(WorkId);

impl RuntimeInstanceId {
    #[must_use]
    pub fn new() -> Self {
        Self(WorkId::new())
    }

    pub fn parse(id: &str) -> Result<Self, InvalidId> {
        WorkId::try_from_str(id).map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// The Owner-issued standalone readonly session runtime. A future managed
/// job protocol must independently bind its attempt and full lineage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeBinding {
    StandaloneSession { instance: RuntimeInstanceId },
}

/// The exact accepted internal publication. Local test/adapter calls have no
/// Onion publication and never use this value as a synthetic witness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalToolPublication {
    pub service: String,
    pub generation: u64,
    pub locator_generation: u64,
}

/// The authenticated destination's current binding. The server independently
/// reconstructs it for every call. A digest is consistency evidence only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolScope {
    pub node: NodeId,
    pub node_key: ContentDigest,
    pub caller: NodeId,
    pub caller_key: ContentDigest,
    pub agent: String,
    pub runtime: RuntimeBinding,
    pub tenant: TenantId,
    pub session: SessionId,
    pub workspace: WorkspaceId,
    pub host_epoch: u64,
    pub connection: u64,
    pub publication: Option<InternalToolPublication>,
    pub policy: ContentDigest,
    pub grant_revision: u64,
    pub descriptors: ContentDigest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedTools {
    pub scope: ToolScope,
    pub tools: Vec<ToolDescriptor>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundToolCall {
    pub binding: ContentDigest,
    pub digest: ContentDigest,
    pub call: ToolCallParams,
}

impl BoundToolCall {
    pub fn new(scope: &ToolScope, call: ToolCallParams) -> Result<Self, serde_json::Error> {
        let binding = digest(scope)?;
        let digest = digest(&(binding, &call))?;
        Ok(Self {
            binding,
            digest,
            call,
        })
    }

    pub fn matches(&self, scope: &ToolScope) -> Result<bool, serde_json::Error> {
        Ok(self.call.session_id == scope.session
            && digest(scope)? == self.binding
            && digest(&(self.binding, &self.call))? == self.digest)
    }
}

/// Hash the canonical v1 JSON value. Object keys are sorted recursively so
/// enabling serde_json's preserve_order feature does not alter the wire.
pub fn digest<T: Serialize + ?Sized>(value: &T) -> Result<ContentDigest, serde_json::Error> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    let mut bytes = b"harw.agent-tools.v1\0".to_vec();
    serde_json::to_writer(&mut bytes, &value)?;
    Ok(ContentDigest::of(&bytes))
}

pub trait AgentToolPort: Send + Sync {
    /// Local liveness of this exact authenticated channel. Listing additionally
    /// confirms the server's current scoped grant over the channel.
    fn require_current(&self) -> Result<(), crate::session_port::PortError>;

    fn hello_agent_tools(&self, params: HelloParams) -> PortFuture<'_, HelloAck>;
    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools>;
    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame>;
    fn cancel_bound_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()>;
}
