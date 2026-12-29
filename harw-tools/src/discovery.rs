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

/// Frozen AgentIR declaration. Implicit resident tools need not be declared.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement { Required, Optional, Forbidden, Undeclared, Unknown }

/// A current registry observation, independent of authorization or success.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Binding {
    Bound, GeneratedPending, NotRegistered, NotInstalled, MissingExecutor, MissingDescriptor, Ambiguous, Stale,
    Disabled, Unavailable, Denied, LimitReached, Unknown,
}

/// Reserved product surfaces. These describe missing integration points,
/// never infer an interpreter from a transport, browser or shell.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeFamily { Python, Frontend, NodeJs }

/// Exact namespace boundaries also apply to the canonical name of an alias.
#[must_use]
pub fn unbound_family(name: &str) -> Option<RuntimeFamily> {
    // This one read-only descriptor is linked separately. Its resolver
    // and exact session-bound provider are checked by the composition root.
    if name == "py3.plan" { return None; }
    match name.split('.').next()? {
        "py3" => Some(RuntimeFamily::Python),
        "frontend" => Some(RuntimeFamily::Frontend),
        "nodejs" | "node" => Some(RuntimeFamily::NodeJs),
        _ => None,
    }
}

/// Host review and execution demand the entire intersection. Pure graph
/// validation consumes descriptors only. It cannot create a review or a job.
pub const PYTHON_HOST_RIGHTS: &[harw_authority::Permission] = &[
    harw_authority::Permission::ReadWorkspace,
    harw_authority::Permission::WriteWorkspace,
    harw_authority::Permission::ExecuteProcess,
];

/// A descriptor or generic approval rule cannot substitute for an absent
/// supervised execution owner. Shared by admission, discovery and approval.
#[must_use]
pub fn execution_owner_missing(name: &str) -> bool {
    unbound_family(name).is_some()
}

/// These are independent gates. An open activation filter is only a ceiling.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate { Excluded, CheckAtDispatch, ExactAssignmentRequired, MissingOwner, Unknown }

/// Host diagnostics may include names the current agent may never invoke.
/// This record is deliberately not serializable as a model response.
#[derive(Debug, Clone)]
pub struct InventoryEntry {
    pub name: String,
    pub agent_snapshot: Option<String>,
    pub requirement: Requirement,
    pub binding: Binding,
    pub invocation: Gate,
    pub explicit_pass: bool,
    pub delegate_execution: Gate,
    pub appoint_supervisor: Gate,
    pub issue_derived: Gate,
    pub distribute_derived: Gate,
}

/// Describes only names already visible in this session. A descriptor digest
/// identifies the complete callable schema. The lease identifies this visit.
#[derive(Debug, Clone, Serialize)]
pub struct Capability {
    pub schema: &'static str,
    pub name: String,
    pub agent_snapshot: Option<String>,
    pub catalog_revision: String,
    pub descriptor_digest: String,
    pub requirement: Requirement,
    pub binding: Binding,
    pub invocation: Gate,
    pub explicit_pass: bool,
    pub delegate_execution: Gate,
    pub appoint_supervisor: Gate,
    pub issue_derived: Gate,
    pub distribute_derived: Gate,
    pub outcome: Observation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exploration: Option<crate::exploration::Demand>,
}

/// Discovery makes no statement about a past or future effect.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Observation { InventoryOnly }

/// One page of admitted registered tool names. Names do not carry authority.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDiscoveryPage {
    pub tools: Vec<String>,
    pub next_cursor: Option<String>,
    /// Full help and callable schemas of the tools selected on this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub described_tools: Vec<ToolSpec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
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
