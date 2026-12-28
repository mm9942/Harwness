//! Closed owner-local training event metadata. Not a wire protocol or an approval.
//! The Shape itself is intentionally not serializable: its IDs stay in owner custody.
use harw_types::{ToolCallId, TurnId};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClass {
    Read,
    Search,
    Edit,
    Test,
    Plan,
    Delegate,
    Other,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Host,
    Sandbox,
    Gateway,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Completed,
    Failed,
    Aborted,
}

/// Private owner-side metadata. Never serialize the raw IDs into a training
/// example. A durable owner reconciles turn/call IDs to authenticated receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    Started {
        turn: TurnId,
    },
    UserMessage {
        turn: TurnId,
    },
    AssistantMessage {
        turn: TurnId,
    },
    Requested {
        turn: TurnId,
        call: ToolCallId,
        class: ToolClass,
    },
    Completed {
        turn: TurnId,
        call: ToolCallId,
        success: bool,
        placement: Placement,
    },
    Terminal {
        turn: TurnId,
        state: Terminal,
    },
}
