//! A target and an immutable authorized catalog on an authenticated R18 port.

use std::collections::BTreeSet;
use std::sync::Arc;

use harw_protocol::agent_tools::{
    AgentToolPort, BoundToolCall, InternalToolPublication, RuntimeBinding, ScopedTools, ToolScope,
    digest,
};
use harw_protocol::items::{ResultTrust, ToolPlacement};
use harw_protocol::session_port::{PortError, PortFuture, ToolPort};
use harw_protocol::session_wire::{
    ToolCallParams, ToolCallResultFrame, ToolCancelParams, ToolListParams, ToolListResult,
};
use harw_tools::{AdditionalProperties, JsonSchema, JsonSchemaType};
use harw_types::{ContentDigest, NodeId, SessionId, TenantId, WorkspaceId};

/// The selected authenticated peer, local attempt and exact destination.
/// No part of this selection comes from tool arguments.
#[derive(Clone, Debug)]
pub struct ScopedToolTarget {
    pub node: NodeId,
    pub node_key: [u8; 32],
    pub caller: NodeId,
    pub caller_key: ContentDigest,
    pub runtime: RuntimeBinding,
    pub tenant: TenantId,
    pub session: SessionId,
    pub workspace: WorkspaceId,
    pub host_epoch: u64,
    pub publication: Option<InternalToolPublication>,
}

/// The client-side R18 adapter. Every dispatch carries the same listed scope
/// and descriptor digest, and the authentic server revalidates it.
pub struct ScopedToolClient {
    port: Arc<dyn AgentToolPort>,
    listed: ScopedTools,
}

impl ScopedToolClient {
    pub async fn connect(
        port: Arc<dyn AgentToolPort>,
        target: &ScopedToolTarget,
    ) -> Result<Self, PortError> {
        let listed = port.list_scoped_tools().await?;
        let scope = &listed.scope;
        if scope.node != target.node
            || scope.node_key.as_bytes() != &target.node_key
            || scope.caller != target.caller
            || scope.caller_key != target.caller_key
            || scope.runtime != target.runtime
            || scope.agent != format!("agent:{}", target.caller.as_str())
            || scope.tenant != target.tenant
            || scope.session != target.session
            || scope.workspace != target.workspace
            || scope.host_epoch != target.host_epoch
            || scope.connection == 0
            || scope.publication != target.publication
        {
            return Err(PortError::Denied(
                "selected agent tool scope does not match the admitted scope".into(),
            ));
        }
        if digest(&listed.tools).map_err(invalid_catalog)? != scope.descriptors {
            return Err(PortError::Protocol(
                "agent tool descriptor digest did not match".into(),
            ));
        }
        let mut names = BTreeSet::new();
        if listed.tools.iter().any(|tool| {
            !matches!(tool.name.as_str(), "fs.read" | "fs.list")
                || !names.insert(&tool.name)
                || tool.placement != expected_placement(scope)
                || tool.approval != harw_protocol::ToolApproval::Never
                || tool.description.len() > 1024
                || !valid_schema(&tool.input_schema)
        }) {
            return Err(PortError::Protocol(
                "unsupported or ambiguous scoped tool catalog".into(),
            ));
        }
        Ok(Self { port, listed })
    }

    pub fn catalog(&self) -> &ScopedTools {
        &self.listed
    }

    fn accepts(&self, session: &SessionId) -> Result<(), PortError> {
        if session != &self.listed.scope.session {
            return Err(PortError::NotFound);
        }
        Ok(())
    }
}

fn valid_schema(wire: &serde_json::Value) -> bool {
    serde_json::from_value::<JsonSchema>(wire.clone()).is_ok_and(|schema| {
        serde_json::to_value(&schema).ok().as_ref() == Some(wire)
            && is_readonly_path_schema(&schema)
    })
}

fn is_readonly_path_schema(schema: &JsonSchema) -> bool {
    let mut schema = schema.clone();
    schema.description = None;
    if let Some(path) = schema
        .properties
        .as_mut()
        .and_then(|props| props.get_mut("path"))
    {
        path.description = None;
    }
    schema
        == JsonSchema {
            schema_type: Some(JsonSchemaType::Object),
            properties: Some(std::collections::BTreeMap::from([(
                "path".into(),
                JsonSchema {
                    schema_type: Some(JsonSchemaType::String),
                    ..JsonSchema::default()
                },
            )])),
            required: Some(vec!["path".into()]),
            additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
            ..JsonSchema::default()
        }
}

fn expected_placement(scope: &ToolScope) -> ToolPlacement {
    ToolPlacement::Gateway {
        node: Some(scope.node.as_str().into()),
    }
}

fn invalid_catalog(_: serde_json::Error) -> PortError {
    PortError::Protocol("could not encode scoped agent tool binding".into())
}

impl ToolPort for ScopedToolClient {
    fn list_tools(&self, params: ToolListParams) -> PortFuture<'_, ToolListResult> {
        Box::pin(async move {
            self.accepts(&params.session_id)?;
            Ok(ToolListResult {
                tools: self.listed.tools.clone(),
            })
        })
    }

    fn call_tool(&self, params: ToolCallParams) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            self.accepts(&params.session_id)?;
            if params.parent_call_id.is_some()
                || !self
                    .listed
                    .tools
                    .iter()
                    .any(|tool| tool.name == params.tool_name)
            {
                return Err(PortError::Denied(
                    "tool is outside the selected readonly scope".into(),
                ));
            }
            let id = params.call_id.clone();
            let request =
                BoundToolCall::new(&self.listed.scope, params).map_err(invalid_catalog)?;
            let frame = self.port.call_bound_tool(request).await?;
            if frame.call_id != id
                || frame.placement != expected_placement(&self.listed.scope)
                || frame.result.is_success() && frame.trust != ResultTrust::Untrusted
            {
                return Err(PortError::Protocol(
                    "remote tool result does not match its admitted call or provenance".into(),
                ));
            }
            Ok(frame)
        })
    }

    fn cancel_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.accepts(&params.session_id)?;
            self.port.cancel_bound_tool(params).await
        })
    }
}

#[cfg(test)]
mod tests;
