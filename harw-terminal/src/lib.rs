//! A Linux PTY launcher's supervisor and the gateway's terminal broker.

#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use serde::{Deserialize, Serialize};

/// Execution selected explicitly in protected local configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionScope {
    #[default]
    Isolated,
    OwnerHost,
}

impl ExecutionScope {
    fn is_isolated(&self) -> bool {
        *self == Self::Isolated
    }

    fn permits_uid_pair(self, gateway: u32, launcher: u32) -> bool {
        match self {
            Self::Isolated => gateway != 0 && launcher != 0 && gateway != launcher,
            Self::OwnerHost => gateway == 0 && launcher == 0,
        }
    }
}

/// Counts from a read-only look at the launchers behind one gateway startup file.
///
/// Diagnosis only: an inspection creates no session, receipt or grant, and
/// callers must not derive any authority from it. A ready launcher does not
/// imply an admitted device, and a grant does not imply a ready launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LauncherInspection {
    /// Profiles in the validated startup file.
    pub profiles: usize,
    /// Profiles whose launcher answered the readiness probe.
    pub ready_profiles: usize,
    /// Profiles with at least one unexpired grant for the configured node.
    /// Current device enrollment is not checked. `None` means the grant
    /// publication could not be read or validated, which is not zero.
    pub granted_profiles: Option<usize>,
}

mod broker;
pub mod launcher;
mod local;
pub mod operator_command;
mod state;

pub use broker::{
    OwnerExecutionGate, TerminalAccess, TerminalAttachment, TerminalGrant, TerminalGrantTable,
    TerminalIdentity, TerminalOutput, TerminalOutputWatch, TerminalProfile, TerminalResizeOutcome,
    TerminalService, TerminalServiceConfig, TerminalSocketPermit,
};

pub use harw_job_exec::TerminalDirectoryIdentity;
