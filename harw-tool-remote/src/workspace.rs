/root/harw-wt/pr177-delivery/harw-tool-remote/src/workspace.rs:

//! Model-facing aliases for one independently selected read-only workspace.

use std::sync::Arc;

use harw_extension_api::ToolProvider;
use harw_tools::{
    ExecutionPlacement, PlacedToolExecutorFuture, PlacedToolOutput, ToolCall, ToolExecutionContext,
    ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput, ToolSpec,
};
use harw_types::{ContentDigest, NodeId};

use crate::{RemoteToolError, RemoteToolProvider};

struct WorkspaceTool {
    original: ToolName,
    spec: ToolSpec,
    executor: Arc<dyn ToolExecutor>,
    parallel_safe: bool,
}

/// A separate catalog for a single already authenticated workspace. The
/// model supplies only the arguments of the existing remote tool schema.
pub struct RemoteWorkspaceProvider {
    tools: Vec<WorkspaceTool>,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl RemoteWorkspaceProvider {
    pub fn new(
        provider: &RemoteToolProvider,
        node: &NodeId,
        key: [u8; 32],
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self, RemoteToolError> {
        let identity =
            serde_json::to_vec(&(node, key, provider.session_id())).map_err(|error| {
                RemoteToolError::InvalidDescriptor {
                    tool: node.as_str().into(),
                    reason: format!("invalid selected workspace binding: {error}"),
                }
            })?;
        let digest = ContentDigest::of(&identity).to_string();
        let source = &digest[..12];
        let mut tools = Vec::new();
        for mut spec in provider.tools() {
            let ToolSpec::Function(function) = &mut spec;
            let original = function.name.clone();
            let (suffix, help) = match original.as_str() {
                "fs.read" => ("fs_read", "Read a file in the selected remote workspace."),
                "fs.list" => (
                    "fs_list",
                    "List a directory in the selected remote workspace.",
                ),
                name => {
                    return Err(RemoteToolError::InvalidDescriptor {
                        tool: name.into(),
                        reason: "unsupported workspace tool".into(),
                    });
                }
            };
            let alias = ToolName::new(format!("remote_{source}_{suffix}"));
            function.name = alias.clone();
            function.description = format!("{help} Pass a relative path.");
            let inner =
                provider
                    .executor(&original)
                    .ok_or_else(|| RemoteToolError::InvalidDescriptor {
                        tool: original.as_str().into(),
                        reason: "missing workspace tool executor".into(),
                    })?;
            tools.push(WorkspaceTool {
                parallel_safe: provider.parallel_safe(&original),
                original: original.clone(),
                spec,
                executor: Arc::new(WorkspaceExecutor {
                    inner,
                    original,
                    alias,
                    node: node.as_str().to_owned(),
                }),
            });
        }
        Ok(Self {
            tools,
            current: Arc::new(current),
        })
    }

    pub fn names(&self) -> impl Iterator<Item = (&str, &str)> {
        self.tools
            .iter()
            .map(|tool| (tool.original.as_str(), tool.spec.name()))
    }

    /// Retain the aliases admitted by the local runtime and approval policy.
    pub fn retain(&mut self, mut admitted: impl FnMut(&str, &str) -> bool) {
        self.tools
            .retain(|tool| admitted(tool.original.as_str(), tool.spec.name()));
    }
}

impl ToolProvider for RemoteWorkspaceProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        if !(self.current)() {
            return Vec::new();
        }
        self.tools.iter().map(|tool| tool.spec.clone()).collect()
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        if !(self.current)() {
            return None;
        }
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| Arc::clone(&tool.executor))
    }

    fn parallel_safe(&self, name: &ToolName) -> bool {
        self.tools
            .iter()
            .any(|tool| tool.spec.name() == name.as_str() && tool.parallel_safe)
    }

    fn activation_name(&self, name: &ToolName) -> Option<&str> {
        self.names()
            .find_map(|(original, alias)| (alias == name.as_str()).then_some(original))
    }
}

struct WorkspaceExecutor {
    inner: Arc<dyn ToolExecutor>,
    original: ToolName,
    alias: ToolName,
    node: String,
}

impl ToolExecutor for WorkspaceExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move { self.execute_placed(context, call).await.output })
    }

    fn execute_placed<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> PlacedToolExecutorFuture<'a> {
        Box::pin(async move {
            if call.name != self.alias {
                return PlacedToolOutput {
                    output: Ok(ToolOutput::error(
                        "workspace tool name does not match the selected alias",
                    )),
                    placement: None,
                };
            }
            let mut original = call.clone();
            original.name = self.original.clone();
            let mut result = self.inner.execute_placed(context, &original).await;
            if matches!(result.placement, Some(ExecutionPlacement::Gateway { .. })) {
                result.placement = self.placement();
            }
            result
        })
    }

    fn placement(&self) -> Option<ExecutionPlacement> {
        Some(ExecutionPlacement::Gateway {
            node: Some(self.node.clone()),
        })
    }
}
