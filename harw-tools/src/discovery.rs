//! Shared request and result types for model-facing tool discovery.

use serde::{Deserialize, Serialize};

/// Name of the read-only, session-bound catalog operation.
pub const TOOL_DISCOVER_NAME: &str = "tool.discover";

/// Search only the names in the caller's currently admitted registry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoveryQuery {
    pub query: Option<String>,
    pub cursor: Option<String>,
}

/// One page of admitted registered tool names. Names do not carry authority.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDiscoveryPage {
    pub tools: Vec<String>,
    pub next_cursor: Option<String>,
}

/// Result of validating a discovery request against a current session snapshot.
#[derive(Debug, Clone)]
pub enum ToolDiscoveryResponse {
    Page(ToolDiscoveryPage),
    StaleCursor,
    InvalidQuery,
    Unavailable,
}
