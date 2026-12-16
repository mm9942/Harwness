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
    /// Show the hosted Worker's dedicated Fleet control Onion locator offline.
    ControlIdentity {
        /// Existing private absolute directory for the control service state.
        #[arg(long, value_hint = ValueHint::DirPath)]
        service_state: PathBuf,
        /// Separate existing private absolute directory for the control service cache.
        #[arg(long, value_hint = ValueHint::DirPath)]
        service_cache: PathBuf,
        /// Virtual port to include in the locator.
        #[arg(
            long,
            default_value_t = harw_onion::DEFAULT_VIRTUAL_PORT,
            value_parser = clap::value_parser!(u16).range(1..)
        )]
        port: u16,
        /// Create the fixed harw-fleet-control identity in two empty directories.
        #[arg(long)]
        provision: bool,
    },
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
    /// Submit one exact text turn to an existing fleet-hosted session.
    HostedTurn {
        /// Independently trusted current hub profile JSON.
        #[arg(long, value_hint = ValueHint::FilePath)]
        hub_profile: PathBuf,
        /// Independently trusted execution owner's session profile JSON.
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        /// The worker's separate, enrolled fleet control Onion locator.
        #[arg(long)]
        worker_control: String,
        #[arg(long)]
        session: String,
        /// Preserve this operation ID and the original input on retry.
        #[arg(long)]
        id: String,
        /// Transcript generation and durable head observed on the session.
        #[arg(long)]
        generation: u32,
        #[arg(long)]
        head: u64,
        /// File containing the exact UTF-8 prompt text.
        #[arg(long, value_hint = ValueHint::FilePath)]
        input: PathBuf,
    },
    /// Recover the original turn receipt on its authenticated Worker.
    HostedTurnStatus {
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        /// Original receipt JSON emitted before turning execution over to the Worker.
        #[arg(long, value_hint = ValueHint::FilePath)]
        receipt: PathBuf,
    },
    /// Ask an already granted fixed C1 profile to run through the selected fleet.
    #[cfg(feature = "onion-fleet-process")]
    Process {
        #[arg(long, value_hint = ValueHint::FilePath)]
        hub_profile: PathBuf,
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        #[arg(long)]
        worker_control: String,
        #[arg(long)]
        profile: String,
        /// Preserve this original 32-digit lowercase hexadecimal request ID.
        #[arg(long)]
        id: String,
    },
    /// Read the original C1 receipt directly on its pinned Worker.
    #[cfg(feature = "onion-fleet-process")]
    ProcessStatus {
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        #[arg(long)]
        receipt: String,
    },
    /// Run one exact Worker-local compile approval on its selected Worker.
    #[cfg(feature = "onion-fleet-compile")]
    Compile {
        #[arg(long, value_hint = ValueHint::FilePath)]
        hub_profile: PathBuf,
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        #[arg(long)]
        worker_control: String,
        #[arg(long)]
        registration: String,
        /// Lowercase BLAKE3 digest of the local approval.
        #[arg(long)]
        approval: String,
    },
    /// Read the original Worker compile result without submitting a job.
    #[cfg(feature = "onion-fleet-compile")]
    CompileStatus {
        #[arg(long, value_hint = ValueHint::FilePath)]
        worker_profile: PathBuf,
        #[arg(long)]
        worker_control: String,
        #[arg(long, value_hint = ValueHint::FilePath)]
        receipt: PathBuf,
    },
    /// Inspect or explicitly approve a root-provisioned Worker registration.
    #[cfg(feature = "onion-fleet-compile")]
    CompileReview {
        #[arg(long, value_hint = ValueHint::FilePath)]
        config: PathBuf,
        /// Exact approval digest shown by this action before approval.
        #[arg(long)]
        approve: Option<String>,
    },
}
