//! Host commands over the existing operator command service.
//!
//! Two carriers reach it: the seal of a Files connection ([`bind`]) and a
//! device whose message this process handles ([`DeviceCommands`]). Both use the
//! one command authority with its grants, receipts, limits and audit, so a
//! request id that was used on one is never started again on the other.
//!
//! This module has no grant, no execution path and no receipt of its own. A
//! right to files never counts here: every call is admitted again with the
//! command grants that the device has at that moment.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use harw_cloud_files::{HostCommandPort, RunOutput};
use harw_protocol::cloud_files_v2::{HostRefusal, RunCommand, RunMode, RunProfile};
use harw_protocol::operator_command::{
    CommandSpec, CommandStatus, ExpressionProfile, MAX_BLOCK_BYTES, MAX_OUTPUT_BYTES, ProfileInfo,
    Receipt, Refusal,
};
use harw_session_host::{ApplicationAudit, HostConnection};
use harw_terminal::operator_command::{
    OperatorCommandProgress, OperatorCommandRun, OperatorCommandSubmission,
};

use crate::operator_command::{CommandAuthority, CommandConnection, command_event};
use crate::owner_execution::OwnerConnection;

mod device;
pub use device::DeviceCommands;

/// Commands of one connection whose output can still be read.
const MAX_RUNS: usize = 8;

type Run = (Receipt, Arc<OperatorCommandRun>);

struct SealedCommands {
    /// Admits once per call. An access kept for the connection would take one
    /// of the few command places of the device while nothing runs.
    authority: CommandAuthority,
    audit: ApplicationAudit,
    /// Whether a shell line is accepted. Only a person at the device sends one.
    shell: bool,
    runs: Mutex<VecDeque<Run>>,
}

/// Call it before the first frame. The returned guard must end with the
/// connection.
pub(crate) fn bind(
    connection: CommandConnection,
    port: &Arc<HostConnection>,
) -> Option<OwnerConnection> {
    // The connection owns this port, so the port must not keep it alive.
    let visit = Arc::downgrade(port);
    let (commands, owner_connection) = SealedCommands::new(connection, true, move || {
        visit
            .upgrade()
            .is_some_and(|port| port.identity_is_current())
    });
    if port.bind_host_commands(commands) {
        owner_connection
    } else {
        None
    }
}

impl SealedCommands {
    /// The only way to build one, for both carriers. The returned guard must
    /// end with what `connected` stands for.
    fn new(
        connection: CommandConnection,
        shell: bool,
        connected: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (Arc<Self>, Option<OwnerConnection>) {
        let audit = connection
            .host
            .application_audit(connection.identity.tenant.as_ref())
            .for_identity(&connection.identity);
        let (authority, owner_connection) = connection.authority(connected);
        let commands = Arc::new(Self {
            authority,
            audit,
            shell,
            runs: Mutex::default(),
        });
        (commands, owner_connection)
    }

    fn runs(&self) -> MutexGuard<'_, VecDeque<Run>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, receipt: &Receipt) -> Option<Arc<OperatorCommandRun>> {
        self.runs()
            .iter()
            .find(|(held, _)| held == receipt)
            .map(|(_, run)| Arc::clone(run))
    }

    /// The service recomputes the digest, so the receipt covers exactly what
    /// runs here. A shell line never falls back to an argv or the reverse.
    fn submit(
        &self,
        receipt: &Receipt,
        profile: &str,
        folder: &str,
        command: &RunCommand,
    ) -> Result<OperatorCommandSubmission, Refusal> {
        accepted(self.shell, command)?;
        let access = self.authority.admit()?;
        let node = self.authority.service.node().clone();
        let available = &*self.authority.available;
        match command {
            RunCommand::Argv { argv } => {
                let spec = CommandSpec {
                    node,
                    profile: profile.to_owned(),
                    cwd: folder.to_owned(),
                    argv: argv.clone(),
                };
                access.submit_on_ingress(spec, receipt.clone(), available)
            }
            RunCommand::Shell { line } => {
                // Its fingerprint comes from the host, never from the client.
                let spec = access
                    .expression_profiles()?
                    .into_iter()
                    .find(|row| row.id == profile)
                    .ok_or(Refusal::Unavailable)?
                    .spec(node, folder.to_owned(), line.clone())?;
                access.submit_expression_on_ingress(spec, receipt.clone(), available)
            }
        }
    }

    /// What the durable receipt says. It starts nothing.
    fn recorded(&self, receipt: &Receipt) -> Result<CommandStatus, Refusal> {
        self.authority.admit()?.status(receipt)
    }
}

impl HostCommandPort for SealedCommands {
    fn profiles(&self) -> Result<Vec<RunProfile>, HostRefusal> {
        let access = self.authority.admit().map_err(refusal)?;
        let fixed = access.ready().map_err(refusal)?;
        let shell = if self.shell {
            access.expression_profiles().map_err(refusal)?
        } else {
            Vec::new()
        };
        Ok(run_profiles(fixed, shell))
    }

    fn start(
        &self,
        receipt: &Receipt,
        profile: &str,
        folder: &str,
        command: &RunCommand,
    ) -> Result<RunOutput, HostRefusal> {
        let result = self.submit(receipt, profile, folder, command);
        self.audit.record(command_event(&result));
        match result {
            // The output is read later: a failing read must not make an
            // accepted start look refused.
            Ok(submission) => {
                if let Some(run) = submission.run {
                    keep(&mut self.runs(), (receipt.clone(), run));
                }
                Ok(without_output(submission.status))
            }
            Err(Refusal::Unavailable) => {
                after_unavailable(self.recorded(receipt)).map(without_output)
            }
            Err(error) => Err(refusal(error)),
        }
    }

    fn status(
        &self,
        receipt: &Receipt,
        stdout_from: u64,
        stderr_from: u64,
    ) -> Result<RunOutput, HostRefusal> {
        if !(self.authority.available)() {
            return Err(HostRefusal::Unavailable);
        }
        let access = self.authority.admit().map_err(refusal)?;
        let Some(run) = self.run(receipt) else {
            // Another connection started it. The output was not kept, but its
            // size is still reported.
            return access.status(receipt).map(without_output).map_err(refusal);
        };
        pages((stdout_from, stderr_from), |stdout, stderr| {
            access.progress(&run, stdout, stderr)
        })
        .map_err(refusal)
    }

    /// `Cancelling` means that the end is not confirmed yet. A command that
    /// ended first keeps its real result.
    fn cancel(&self, receipt: &Receipt) -> Result<RunOutput, HostRefusal> {
        let available = &*self.authority.available;
        if !available() {
            return Err(HostRefusal::Unavailable);
        }
        let access = self.authority.admit().map_err(refusal)?;
        match access.cancel_on_ingress(receipt, available) {
            Ok(status) => Ok(without_output(status)),
            // The stop may already be set although it could not be recorded.
            Err(Refusal::Unavailable) => Err(HostRefusal::OutcomeUnknown),
            Err(error) => Err(refusal(error)),
        }
    }
}

/// Asked before any admission, so a refused line has started nothing.
fn accepted(shell: bool, command: &RunCommand) -> Result<(), Refusal> {
    match command {
        RunCommand::Shell { .. } if !shell => Err(Refusal::Denied),
        RunCommand::Shell { .. } | RunCommand::Argv { .. } => Ok(()),
    }
}

/// No wildcard, so that a new refusal cannot pass unnoticed.
fn refusal(error: Refusal) -> HostRefusal {
    match error {
        Refusal::Denied => HostRefusal::NotShared,
        Refusal::Unavailable => HostRefusal::Unavailable,
        Refusal::Invalid => HostRefusal::Unsupported,
        Refusal::Conflict => HostRefusal::Conflict,
        Refusal::Busy => HostRefusal::Busy,
        // The start may still be under way.
        Refusal::NotFound => HostRefusal::OutcomeUnknown,
    }
}

/// The client reads `Unavailable` after a start as "nothing was started", so
/// it needs the proof that there is no receipt.
fn after_unavailable(
    recorded: Result<CommandStatus, Refusal>,
) -> Result<CommandStatus, HostRefusal> {
    match recorded {
        Ok(status) => Ok(status),
        Err(Refusal::NotFound) => Err(HostRefusal::Unavailable),
        Err(_) => Err(HostRefusal::OutcomeUnknown),
    }
}

fn without_output(status: CommandStatus) -> RunOutput {
    RunOutput {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    }
}

/// A shell row names its interpreter, because the receipt digest of a line
/// covers the whole reviewed profile.
fn run_profiles(fixed: Vec<ProfileInfo>, shell: Vec<ExpressionProfile>) -> Vec<RunProfile> {
    let fixed = fixed.into_iter().map(|profile| RunProfile {
        id: profile.id,
        account: profile.account,
        folders: vec![profile.cwd],
        mode: RunMode::Argv { argv: profile.argv },
        interpreter: None,
    });
    let shell = shell.into_iter().map(|profile| RunProfile {
        id: profile.id,
        account: profile.account,
        folders: profile.cwds,
        mode: RunMode::Shell,
        interpreter: Some(profile.interpreter),
    });
    fixed.chain(shell).collect()
}

/// Reads both streams from their offsets, at most what one command keeps. The
/// last status is as new as the last block.
fn pages(
    from: (u64, u64),
    mut read: impl FnMut(u64, u64) -> Result<OperatorCommandProgress, Refusal>,
) -> Result<RunOutput, Refusal> {
    let mut at = from;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut further = MAX_OUTPUT_BYTES / MAX_BLOCK_BYTES;
    loop {
        let progress = read(at.0, at.1)?;
        let last = further == 0 || progress.stdout.is_none() && progress.stderr.is_none();
        for (offset, kept, block) in [
            (&mut at.0, &mut stdout, progress.stdout),
            (&mut at.1, &mut stderr, progress.stderr),
        ] {
            if let Some(block) = block {
                *offset = offset.saturating_add(block.bytes.len() as u64);
                kept.extend_from_slice(&block.bytes);
            }
        }
        if last {
            return Ok(RunOutput {
                status: progress.status,
                stdout,
                stderr,
            });
        }
        further -= 1;
    }
}

/// The oldest entry makes room. Its state stays readable by receipt.
fn keep<T>(runs: &mut VecDeque<T>, run: T) {
    if runs.len() >= MAX_RUNS {
        runs.pop_front();
    }
    runs.push_back(run);
}

#[cfg(test)]
mod tests {
    use harw_protocol::operator_command::{Channel, CommandState, OutputBlock};
    use harw_types::NodeId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn status(state: CommandState, stdout: usize, stderr: usize) -> CommandStatus {
        CommandStatus {
            receipt: Receipt {
                request_id: "a".repeat(32),
                digest: [1; 32],
            },
            profile: "shell".into(),
            cwd: "work".into(),
            state,
            exit_code: None,
            signal: None,
            stdout_bytes: stdout as u64,
            stderr_bytes: stderr as u64,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn fixed_profile() -> ProfileInfo {
        ProfileInfo {
            id: "uptime".into(),
            account: "harw_tools".into(),
            cwd: "work".into(),
            argv: vec!["/usr/bin/uptime".into()],
        }
    }

    fn shell_profile() -> ExpressionProfile {
        ExpressionProfile {
            id: "shell".into(),
            account: "harw_shell".into(),
            cwds: vec!["work".into(), "reports".into()],
            interpreter: vec!["/usr/bin/bash".into(), "--noprofile".into(), "-c".into()],
        }
    }

    /// The same bounded block that the service returns.
    fn block(channel: Channel, output: &[u8], offset: u64) -> Option<OutputBlock> {
        let start = usize::try_from(offset).ok()?;
        let end = output.len().min(start.checked_add(MAX_BLOCK_BYTES)?);
        let bytes = output.get(start..end).filter(|bytes| !bytes.is_empty())?;
        Some(OutputBlock {
            channel,
            offset,
            bytes: bytes.to_vec(),
        })
    }

    fn reader<'a>(
        stdout: &'a [u8],
        stderr: &'a [u8],
        rounds: &'a mut usize,
    ) -> impl FnMut(u64, u64) -> Result<OperatorCommandProgress, Refusal> + 'a {
        move |out, err| {
            *rounds += 1;
            Ok(OperatorCommandProgress {
                stdout: block(Channel::Stdout, stdout, out),
                stderr: block(Channel::Stderr, stderr, err),
                status: status(CommandState::Running, stdout.len(), stderr.len()),
            })
        }
    }

    fn bytes(length: usize) -> Vec<u8> {
        (0..length).map(|at| (at % 251) as u8).collect()
    }

    #[test]
    fn profiles_mark_the_shell_and_keep_what_the_digest_covers() {
        let rows = run_profiles(vec![fixed_profile()], vec![shell_profile()]);
        assert!(rows.iter().all(RunProfile::is_valid));
        let [fixed, shell] = &rows[..] else {
            panic!("two rows expected");
        };
        assert_eq!(fixed.id, "uptime");
        assert_eq!(fixed.account, "harw_tools");
        assert_eq!(fixed.folders, ["work"]);
        assert!(matches!(&fixed.mode, RunMode::Argv { argv } if *argv == fixed_profile().argv));
        assert!(fixed.interpreter.is_none());
        assert_eq!(shell.id, "shell");
        assert_eq!(shell.account, "harw_shell");
        assert_eq!(shell.folders, shell_profile().cwds);
        assert!(matches!(shell.mode, RunMode::Shell));
        assert_eq!(shell.interpreter, Some(shell_profile().interpreter));
    }

    #[test]
    fn without_an_expression_profile_there_is_no_shell_row() {
        let rows = run_profiles(vec![fixed_profile()], Vec::new());
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].mode, RunMode::Argv { .. }));
        assert!(run_profiles(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn a_client_computes_the_digest_of_the_host_from_the_shell_row() -> TestResult {
        let digest = |profile: &ExpressionProfile, folder: &str, line: &str| {
            NodeId::try_from_str("host-node")
                .map_err(|_| Refusal::Invalid)
                .and_then(|node| profile.spec(node, folder.into(), line.into()))
                .and_then(|spec| spec.digest())
                .map_err(|error| format!("{error:?}"))
        };
        let row = run_profiles(Vec::new(), vec![shell_profile()])
            .pop()
            .ok_or("shell row expected")?;
        let rebuilt = ExpressionProfile {
            id: row.id,
            account: row.account,
            cwds: row.folders,
            interpreter: row.interpreter.ok_or("interpreter expected")?,
        };
        let host = digest(&shell_profile(), "work", "id")?;
        assert_eq!(digest(&rebuilt, "work", "id")?, host);
        assert_ne!(digest(&rebuilt, "work", "id -u")?, host);
        assert_ne!(digest(&rebuilt, "reports", "id")?, host);
        let other = ExpressionProfile {
            interpreter: vec!["/usr/bin/bash".into(), "-c".into()],
            ..rebuilt
        };
        assert_ne!(digest(&other, "work", "id")?, host);
        Ok(())
    }

    #[test]
    fn pages_join_uneven_streams_and_stop_after_both_ended() -> TestResult {
        let (stdout, stderr) = (bytes(2 * MAX_BLOCK_BYTES + 5), bytes(7));
        let mut rounds = 0;
        let output = pages((0, 0), reader(&stdout, &stderr, &mut rounds))
            .map_err(|error| format!("{error:?}"))?;
        assert!(output.stdout == stdout && output.stderr == stderr);
        assert_eq!(rounds, 4);
        Ok(())
    }

    #[test]
    fn pages_begin_at_the_given_offsets() -> TestResult {
        let (stdout, stderr) = (bytes(MAX_BLOCK_BYTES + 9), bytes(20));
        let mut rounds = 0;
        let output = pages((10, 20), reader(&stdout, &stderr, &mut rounds))
            .map_err(|error| format!("{error:?}"))?;
        assert!(output.stdout == stdout[10..] && output.stderr.is_empty());
        let mut rounds = 0;
        let output = pages((u64::MAX, u64::MAX), reader(&stdout, &stderr, &mut rounds))
            .map_err(|error| format!("{error:?}"))?;
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(rounds, 1);
        Ok(())
    }

    #[test]
    fn one_answer_holds_the_whole_kept_output() -> TestResult {
        let full = bytes(MAX_OUTPUT_BYTES);
        let mut rounds = 0;
        let output = pages((0, 0), reader(&full, &full, &mut rounds))
            .map_err(|error| format!("{error:?}"))?;
        assert!(output.stdout == full && output.stderr == full);
        assert!(output.status.is_valid());
        Ok(())
    }

    #[test]
    fn the_last_status_belongs_to_the_answer() -> TestResult {
        let mut round = 0;
        let output = pages((0, 0), |out, _| {
            round += 1;
            let state = if round == 1 {
                CommandState::Running
            } else {
                CommandState::Cancelled
            };
            Ok(OperatorCommandProgress {
                stdout: block(Channel::Stdout, b"done", out),
                stderr: None,
                status: status(state, 4, 0),
            })
        })
        .map_err(|error| format!("{error:?}"))?;
        assert_eq!(output.stdout, b"done");
        assert_eq!(output.status.state, CommandState::Cancelled);
        Ok(())
    }

    #[test]
    fn a_failed_page_is_passed_on_and_an_endless_reader_stops() {
        let mut round = 0;
        let failed = pages((0, 0), |out, _| {
            round += 1;
            if round == 2 {
                return Err(Refusal::Denied);
            }
            Ok(OperatorCommandProgress {
                stdout: block(Channel::Stdout, b"part", out),
                stderr: None,
                status: status(CommandState::Running, 4, 0),
            })
        });
        assert_eq!(failed.err(), Some(Refusal::Denied));

        let mut rounds = 0;
        let endless = pages((0, 0), |offset, _| {
            rounds += 1;
            Ok(OperatorCommandProgress {
                stdout: Some(OutputBlock {
                    channel: Channel::Stdout,
                    offset,
                    bytes: vec![b'x'],
                }),
                stderr: None,
                status: status(CommandState::Running, MAX_OUTPUT_BYTES, 0),
            })
        });
        assert!(endless.is_ok_and(|output| output.stdout.len() == 17));
        assert_eq!(rounds, MAX_OUTPUT_BYTES / MAX_BLOCK_BYTES + 1);
    }

    #[test]
    fn a_shell_line_needs_a_carrier_that_accepts_it() {
        let line = RunCommand::Shell { line: "id".into() };
        let argv = RunCommand::Argv {
            argv: vec!["/usr/bin/uptime".into()],
        };
        assert_eq!(accepted(false, &line), Err(Refusal::Denied));
        assert_eq!(accepted(true, &line), Ok(()));
        for shell in [false, true] {
            assert_eq!(accepted(shell, &argv), Ok(()));
        }
    }

    #[test]
    fn only_a_missing_receipt_proves_that_nothing_started() {
        for state in [CommandState::Running, CommandState::OutcomeUnknown] {
            let known = status(state, 0, 0);
            assert_eq!(after_unavailable(Ok(known.clone())), Ok(known));
        }
        assert_eq!(
            after_unavailable(Err(Refusal::NotFound)),
            Err(HostRefusal::Unavailable)
        );
        for open in [
            Refusal::Denied,
            Refusal::Unavailable,
            Refusal::Invalid,
            Refusal::Conflict,
            Refusal::Busy,
        ] {
            assert_eq!(
                after_unavailable(Err(open)),
                Err(HostRefusal::OutcomeUnknown)
            );
        }
    }

    #[test]
    fn every_refusal_has_its_own_meaning() {
        for (error, expected) in [
            (Refusal::Denied, HostRefusal::NotShared),
            (Refusal::Unavailable, HostRefusal::Unavailable),
            (Refusal::Invalid, HostRefusal::Unsupported),
            (Refusal::Conflict, HostRefusal::Conflict),
            (Refusal::Busy, HostRefusal::Busy),
            (Refusal::NotFound, HostRefusal::OutcomeUnknown),
        ] {
            assert_eq!(refusal(error), expected);
        }
    }

    #[test]
    fn a_further_run_replaces_only_the_oldest() {
        let mut runs = VecDeque::new();
        for run in 0..=MAX_RUNS {
            keep(&mut runs, run);
        }
        assert!(runs.into_iter().eq(1..=MAX_RUNS));
    }
}
