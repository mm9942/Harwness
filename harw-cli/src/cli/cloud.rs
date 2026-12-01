//! CLI grammar for cloud workload policy and opt-in fleet services.

use std::path::PathBuf;

use clap::{Subcommand, ValueHint};

/// Actions under `harw cloud`.
#[derive(Debug, Subcommand)]
pub enum CloudAction {
    /// Provision or serve the explicitly configured Onion fleet control role.
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    Fleet {
        #[command(subcommand)]
        action: CloudFleetAction,
    },
    /// Validate or describe an explicit local policy; no live placement or dispatch.
    Policy {
        /// Offline operation to perform.
        #[command(subcommand)]
        action: CloudPolicyAction,
    },
}

/// Local owner-only policy operations.
#[derive(Debug, Subcommand)]
pub enum CloudPolicyAction {
    /// Validate the syntax and configured profile/workload combinations.
    Validate {
        /// Owner-private regular policy TOML file (for example, Unix mode 0600).
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        file: PathBuf,
    },
    /// List the configured nodes, profiles and workload ceilings (not live nodes).
    Describe {
        /// Owner-private regular policy TOML file (for example, Unix mode 0600).
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        file: PathBuf,
    },
}

#[cfg(all(target_os = "linux", feature = "onion-fleet"))]
#[derive(Debug, Subcommand)]
pub enum CloudFleetAction {
    /// Provision a new private authority journal from existing custody and trust.
    Provision {
        #[arg(long, value_hint = ValueHint::FilePath)]
        config: PathBuf,
    },
    /// Prepare this host's independently enrolled hub role for an exact predecessor.
    Prepare {
        #[arg(long, value_hint = ValueHint::FilePath)]
        config: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// Serve one provisioned local fleet role over its pinned Onion service.
    Serve {
        #[arg(long, value_hint = ValueHint::FilePath)]
        config: PathBuf,
    },
}
