//! `harw-protocol` — Wire-Envelope und Event-/Item-Typen.
//!
//! Baut auf `harw-types` auf. Keine Runtime-Abhängigkeiten (kein tokio,
//! reqwest, Provider-SDKs). Neue Varianten sind additive Changes.

#![forbid(unsafe_code)]

pub mod agent_tools;
pub mod agent_tree;
pub mod app_adapter;
pub mod approvals;
pub mod channel;
pub mod cloud_files;
pub mod cloud_files_v2;
pub mod cloud_library;
pub mod cycle_control;
pub mod device_access;
pub mod dod;
pub mod e2ee;
pub mod endpoint;
pub mod events;
pub mod fleet_process;
pub mod fleet_turn;
pub mod items;
pub mod media;
pub mod methods;
pub mod onion_rollover;
pub mod operator_command;
pub mod orchestration;
pub mod owner_placement;
pub mod plan_status;
pub mod project_memory;
pub mod session_port;
pub mod session_projection;
pub mod session_wire;
pub mod terminal;
pub mod training;
pub mod uia;
pub mod wire;

pub use agent_tree::{
    AGENT_TREE_SCHEMA, AgentActivity, AgentRunKind, AgentTerminal, AgentTreeError, AgentTreeNode,
    AgentTreeSnapshot, NodeFacts, derive_activity, render_tree_ascii, render_tree_text,
};
pub use approvals::{ApprovalKind, ApprovalRequest, ApprovalResponse};
pub use events::{SessionEvent, TurnEvent};
pub use items::{
    AssistantMessageItem, ContentPart, ErrorItem, OpaqueReasoning, ReasoningItem, ResultTrust,
    ToolCallItem, ToolCallResult, ToolPlacement, ToolResultItem, TurnItem, UserMessageItem,
};
pub use media::{ImageDetail, ImageFormat, MediaRef, MediaRefError};
pub use orchestration::{AgentOrchestrationEvent, AgentOrchestrationStatus};
pub use session_port::{
    FrameSource, GatewayPort, PortError, PortFuture, SessionPort, ToolPort, ToolRefusal,
};
pub use session_wire::{
    AgentRole, ClientCaps, Cursor, FrameEnvelope, HostedState, PresenceEntry, SessionFrame,
    StreamProfile, ToolApproval, ToolDescriptor,
};
pub use wire::{
    NotificationEnvelope, ProtocolVersion, RequestEnvelope, ResponseEnvelope, WireError,
    WireMessage,
};

// Test-Fehlertyp (Bible R087/R165/R182), nur für Tests.
#[cfg(test)]
mod test_support;

pub mod internal_probe;
