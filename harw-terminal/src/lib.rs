//! A Linux PTY launcher's supervisor and the gateway's terminal broker.

#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod broker;
pub mod launcher;
mod local;
#[cfg(feature = "operator-command")]
pub mod operator_command;
mod state;

pub use broker::{
    TerminalAccess, TerminalAttachment, TerminalGrant, TerminalGrantTable, TerminalIdentity,
    TerminalOutput, TerminalOutputWatch, TerminalProfile, TerminalResizeOutcome, TerminalService,
    TerminalServiceConfig, TerminalSocketPermit,
};
