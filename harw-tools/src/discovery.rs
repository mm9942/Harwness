//! Shared request and result types for model-facing tool discovery.

use serde::{Deserialize, Serialize};

use crate::spec::TOOL_DESCRIBE_NAME;
use crate::{CONTEXT_LOAD_TOOL_NAME, ToolSpec};

/// Name of the read-only, session-bound catalog operation.
pub const TOOL_DISCOVER_NAME: &str = "tool.discover";

/// Tools that are always part of the model surface while the schemas of the
/// others are loaded progressively. The names do not carry authority.
pub const RESIDENT_TOOL_NAMES: &[&str] = &[
    TOOL_DISCOVER_NAME,
    TOOL_DESCRIBE_NAME,
    CONTEXT_LOAD_TOOL_NAME,
    "ask_user",
];

/// Search only the names in the caller's currently admitted registry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoveryQuery {
    pub query: Option<String>,
    pub queries: Option<Vec<String>>,
    pub cursor: Option<String>,
    pub include_descriptions: Option<bool>,
}

/// One page of admitted registered tool names. Names do not carry authority.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDiscoveryPage {
    pub tools: Vec<String>,
    pub next_cursor: Option<String>,
    /// Full help and callable schemas of the tools selected on this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub described_tools: Vec<ToolSpec>,
}

/// A batch page with the original query for single-query continuation.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDiscoveryQueryPage {
    pub query: String,
    pub tools: Vec<String>,
    pub next_cursor: Option<String>,
}

/// Pages from one admitted catalog and the full schemas selected across them.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDiscoveryBatch {
    pub results: Vec<ToolDiscoveryQueryPage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub described_tools: Vec<ToolSpec>,
}

/// Result of validating a discovery request against a current session snapshot.
#[derive(Debug, Clone)]
pub enum ToolDiscoveryResponse {
    Page(ToolDiscoveryPage),
    Batch(ToolDiscoveryBatch),
    StaleCursor,
    InvalidQuery,
    Unavailable,
}
