//! A Linux PTY launcher's supervisor and the gateway's terminal broker.

#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod broker;
pub mod launcher;
mod local;
pub mod operator_command;
mod state;

pub use broker::{
    TerminalAccess, TerminalAttachment, TerminalGrant, TerminalGrantTable, TerminalIdentity,
    TerminalOutput, TerminalProfile, TerminalService, TerminalServiceConfig, TerminalSocketPermit,
};

pub use harw_job_exec::TerminalDirectoryIdentity;
