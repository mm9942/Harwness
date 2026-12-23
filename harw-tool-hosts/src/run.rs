//! `hosts.run` and `hosts.status`.
//!
//! A command is started at most once. Nothing here ever starts it again, and
//! every answer about an unknown outcome says so.

use std::sync::Arc;

use harw_extension_api::lenient::lenient_opt_u64;
use harw_protocol::cloud_files_v2::{MAX_RUN_LINE_BYTES, RunMode, RunProfile};
use harw_protocol::operator_command::{CommandState, valid_expression};
use harw_sealed_files::client::RunOutput;
use harw_sealed_files::transfer::{FailReason, TransferKind, TransferState, TransferView};
use harw_tools::{ToolCall, ToolExecutionContext, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Fault, HostAction, HostEntry, HostFail, HostFiles, HostJob, HostQuestion, arguments, data,
    detached, known_host, shown,
};

const NEVER_AGAIN: &str = "The outcome is unknown: the command may have run. Never start it \
                           again. Look at the present state of what it was meant to change.";

/// A command for one host. Profile and folder are among those the host offers.
#[derive(PartialEq, Eq)]
pub struct RunOrder {
    pub profile: String,
    pub folder: String,
    pub command: HostCommand,
}

#[derive(PartialEq, Eq)]
pub enum HostCommand {
    /// Exactly the argv of the profile.
    Fixed(Vec<String>),
    Shell(ConfirmedShell),
}

/// A shell line that a person has confirmed. Only this module can make one, and
/// only from [`Confirmation::Confirmed`], so an unconfirmed line never reaches
/// [`HostFiles::run`].
#[derive(PartialEq, Eq)]
pub struct ConfirmedShell {
    line: String,
}

impl ConfirmedShell {
    #[must_use]
    pub fn line(&self) -> &str {
        &self.line
    }
}

/// Everything a person must see before a shell line runs. Raw text of the model
/// and the host: the window makes hidden characters visible.
#[derive(Clone, PartialEq, Eq)]
pub struct ShellProposal {
    pub host_id: String,
    pub host_name: String,
    pub account: String,
    pub profile: String,
    pub folder: String,
    pub line: String,
}

/// The answer of a person to a [`ShellProposal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    Confirmed,
    Declined,
    /// Nobody can answer here.
    NoPerson,
}

hide_content!(RunOrder, HostCommand, ConfirmedShell, ShellProposal);

// --- hosts.run -----------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    host: String,
    profile: String,
    folder: Option<String>,
    argv: Option<Vec<String>>,
    line: Option<String>,
}

enum Planned {
    Fixed(Vec<String>),
    /// Not confirmed yet.
    Shell(String),
}

struct RunPlan {
    host: HostEntry,
    profile: RunProfile,
    folder: String,
    command: Planned,
}

/// Argv as the model has to pass it.
fn argv_text(argv: &[String]) -> String {
    json!(argv).to_string()
}

async fn plan(hosts: &dyn HostFiles, call: &ToolCall) -> Result<RunPlan, Fault> {
    let args: RunArgs = arguments(call)?;
    let host = known_host(hosts, &args.host).await?;
    let Some(profiles) = &host.profiles else {
        return Err(Fault::said(
            "The command profiles of this host are not known now; the host is offline. Nothing \
             was started. Try hosts.list again later.",
        ));
    };
    let Some(profile) = profiles.iter().find(|profile| profile.id == args.profile) else {
        return Err(Fault::said(
            "This host offers no profile with exactly this id. Nothing was started. Use \
             hosts.list.",
        ));
    };
    let folder = match (args.folder, profile.folders.as_slice()) {
        (Some(folder), folders) if folders.contains(&folder) => folder,
        (None, [only]) => only.clone(),
        (_, folders) => {
            let folders: Vec<String> = folders.iter().map(|folder| shown(folder)).collect();
            return Err(Fault::said(format!(
                "folder must be exactly one of the folders of this profile: {}. Nothing was \
                 started.",
                folders.join(", ")
            )));
        }
    };
    let command = match (&profile.mode, args.argv, args.line) {
        (RunMode::Argv { argv }, Some(given), None) if given == *argv => Planned::Fixed(given),
        // The approval window shows the call, so the call must hold the command.
        (RunMode::Argv { argv }, None, None) => {
            return Err(Fault::said(format!(
                "Nothing was started. This profile has a fixed command; pass it as argv: {}",
                argv_text(argv)
            )));
        }
        (RunMode::Argv { .. }, Some(_), None) => {
            return Err(Fault::said(
                "argv is not the fixed command of this profile, or the profile has changed. \
                 Nothing was started. List the hosts again and pass exactly its argv.",
            ));
        }
        (RunMode::Argv { .. }, _, Some(_)) => {
            return Err(Fault::said(
                "This profile runs only its fixed command and no line. Nothing was started.",
            ));
        }
        (RunMode::Shell, None, Some(line))
            if line.len() <= MAX_RUN_LINE_BYTES && valid_expression(&line) =>
        {
            Planned::Shell(line)
        }
        (RunMode::Shell, None, Some(_)) => {
            return Err(Fault::arguments(
                "line must hold 1 to 4096 bytes, must not start with `-` or `+` and may contain \
                 no control characters but tab and line feed",
            ));
        }
        (RunMode::Shell, _, _) => {
            return Err(Fault::said(
                "This is a shell profile: pass line and no argv. Nothing was started.",
            ));
        }
    };
    let profile = profile.clone();
    Ok(RunPlan {
        host,
        profile,
        folder,
        command,
    })
}

pub(crate) async fn run(
    context: &ToolExecutionContext,
    hosts: &Arc<dyn HostFiles>,
    call: &ToolCall,
) -> Result<ToolOutput, Fault> {
    let RunPlan {
        host,
        profile,
        folder,
        command,
    } = plan(&**hosts, call).await?;
    let command = match command {
        Planned::Fixed(argv) => HostCommand::Fixed(argv),
        // In every approval mode: under full access nothing else asks. It is
        // not detached, so that a cancelled turn also ends the open question.
        Planned::Shell(line) => {
            let proposal = ShellProposal {
                host_id: host.id.clone(),
                host_name: host.name.clone(),
                account: profile.account,
                profile: profile.id.clone(),
                folder: folder.clone(),
                line,
            };
            match hosts.confirm_expression(context, &proposal).await {
                Confirmation::Confirmed => HostCommand::Shell(ConfirmedShell {
                    line: proposal.line,
                }),
                Confirmation::Declined => {
                    return Err(Fault::said(
                        "The owner declined. Nothing was started. Do not try again in another \
                         form.",
                    ));
                }
                Confirmation::NoPerson => {
                    return Err(Fault::said(
                        "A free shell line needs a person's confirmation; nobody can answer \
                         here. Nothing was started.",
                    ));
                }
            }
        }
    };
    let order = RunOrder {
        profile: profile.id,
        folder,
        command,
    };
    let host = host.id;
    let id = detached(context, hosts, move |_, files| {
        Box::pin(async move { files.run(&host, order).await })
    })
    .await?
    .map_err(Fault::effect)?;
    Ok(data(json!({
        "id": shown(&id),
        "state": "started",
        "hint": "It continues in the background. hosts.status with this id shows state and \
                 output; never start the command again.",
    })))
}

pub(crate) async fn question(
    hosts: &dyn HostFiles,
    call: &ToolCall,
) -> Result<HostQuestion, Fault> {
    let plan = plan(hosts, call).await?;
    let command = match &plan.command {
        Planned::Fixed(argv) => argv_text(argv),
        Planned::Shell(line) => line.clone(),
    };
    Ok(HostQuestion {
        action: HostAction::Run,
        host: Some(shown(&plan.host.name)),
        host_id: Some(shown(&plan.host.id)),
        path: None,
        target: None,
        replaces: false,
        include_hidden: false,
        changes: None,
        account: Some(shown(&plan.profile.account)),
        profile: Some(shown(&plan.profile.id)),
        folder: Some(shown(&plan.folder)),
        // A cut command must never look complete.
        command: Some(harw_untrusted_text::escape_line(&command, usize::MAX)),
        permanent: false,
    })
}

// --- hosts.status --------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    id: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    stdout_from: Option<u64>,
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    stderr_from: Option<u64>,
}

pub(crate) async fn status(hosts: &dyn HostFiles, call: &ToolCall) -> Result<ToolOutput, Fault> {
    let args: StatusArgs = arguments(call)?;
    if args.id.is_none() && (args.stdout_from.is_some() || args.stderr_from.is_some()) {
        return Err(Fault::arguments("stdout_from and stderr_from need id"));
    }
    let from = (args.stdout_from.unwrap_or(0), args.stderr_from.unwrap_or(0));
    let jobs = hosts
        .status(args.id.as_deref(), from.0, from.1)
        .await
        .map_err(Fault::read)?;
    if jobs.is_empty() {
        return if args.id.is_some() {
            Err(Fault::read(HostFail::UnknownJob))
        } else {
            Ok(data(json!({
                "jobs": [],
                "hint": "There are no commands or transfers.",
            })))
        };
    }
    // The list names the jobs; the output of one is read with its id.
    let output = args.id.is_some().then_some(from);
    let jobs: Vec<Value> = jobs
        .iter()
        .map(|job| match job {
            HostJob::Command {
                id,
                host,
                output: run,
            } => command_row(id, host, run, output),
            HostJob::Transfer(view) => transfer_row(view),
        })
        .collect();
    Ok(data(json!({ "jobs": jobs })))
}

fn command_row(id: &str, host: &str, run: &RunOutput, from: Option<(u64, u64)>) -> Value {
    let status = &run.status;
    let mut row = json!({
        "id": shown(id),
        "kind": "command",
        "host": shown(host),
        "profile": shown(&status.profile),
        "folder": shown(&status.cwd),
        "state": command_state(status.state),
        "final": status.state.is_final(),
        "exit_code": status.exit_code,
        "signal": status.signal,
        "stdout_bytes": status.stdout_bytes,
        "stderr_bytes": status.stderr_bytes,
        "stdout_truncated": status.stdout_truncated,
        "stderr_truncated": status.stderr_truncated,
    });
    if let Some((stdout_from, stderr_from)) = from {
        row["stdout"] = output_row(&run.stdout, stdout_from, status.stdout_bytes);
        row["stderr"] = output_row(&run.stderr, stderr_from, status.stderr_bytes);
    }
    if status.state == CommandState::OutcomeUnknown {
        row["hint"] = json!(NEVER_AGAIN);
    }
    row
}

fn command_state(state: CommandState) -> &'static str {
    match state {
        CommandState::Pending => "pending",
        CommandState::Running => "running",
        CommandState::Cancelling => "cancelling",
        CommandState::Exited => "exited",
        CommandState::Cancelled => "cancelled",
        CommandState::Revoked => "revoked",
        CommandState::TimedOut => "timed_out",
        CommandState::Refused => "refused",
        CommandState::OutcomeUnknown => "outcome_unknown",
    }
}

/// One page of output. `next` counts bytes, not characters.
fn output_row(bytes: &[u8], from: u64, total: u64) -> Value {
    let tail = incomplete_tail(bytes);
    // Alone on its page the tail is shown, or reading would never go on.
    let used = if tail < bytes.len() {
        &bytes[..bytes.len() - tail]
    } else {
        bytes
    };
    let next = from.saturating_add(used.len() as u64);
    let text = String::from_utf8_lossy(used);
    json!({
        "text": text,
        "next": next,
        "more": next < total,
        "not_utf8": std::str::from_utf8(used).is_err(),
    })
}

/// Length of a character at the end of a page whose last bytes are missing.
fn incomplete_tail(bytes: &[u8]) -> usize {
    (1..=bytes.len().min(3))
        .find(|len| {
            let tail = &bytes[bytes.len() - len..];
            tail[0] >= 0xC0
                && std::str::from_utf8(tail).is_err_and(|error| error.error_len().is_none())
        })
        .unwrap_or(0)
}

fn transfer_row(view: &TransferView) -> Value {
    let (state, reason) = transfer_state(view.state);
    let mut row = json!({
        "id": shown(&view.id),
        "kind": "transfer",
        "transfer": view.kind.map(|kind| match kind {
            TransferKind::Download => "download",
            TransferKind::Upload => "upload",
            TransferKind::Copy => "copy",
        }),
        "name": view.name.as_deref().map(shown),
        "state": state,
        "bytes_done": view.bytes_done,
        "bytes_total": view.bytes_total,
        "bytes_per_second": view.bytes_per_second,
        "files_total": view.files_total,
        "files_done": view.files_done,
        "files_skipped": view.files_skipped,
        "files_failed": view.files_failed,
        "folders_failed": view.folders_failed,
    });
    if let Some(reason) = reason {
        row["reason"] = json!(fail_reason(reason));
        row["can_continue"] = json!(reason.can_resume());
    }
    row
}

fn transfer_state(state: TransferState) -> (&'static str, Option<FailReason>) {
    match state {
        TransferState::Queued => ("queued", None),
        TransferState::Running => ("running", None),
        TransferState::WaitingNetwork => ("waiting_for_network", None),
        TransferState::WaitingUnlock => ("waiting_for_unlock", None),
        TransferState::Paused => ("paused", None),
        TransferState::Checking => ("checking", None),
        TransferState::Saving => ("saving", None),
        TransferState::Done => ("done", None),
        TransferState::Failed(reason) => ("failed", Some(reason)),
    }
}

fn fail_reason(reason: FailReason) -> &'static str {
    match reason {
        FailReason::SourceChanged => {
            "The source changed. Look at it again; a new copy needs its new revision."
        }
        FailReason::TargetChanged => "The target changed. Read it again before a new copy.",
        FailReason::Exists => "The name is taken at the target. Use another name or if_exists.",
        FailReason::NotShared => {
            "The export is not shared with this device, or no longer. Only the owner can share it."
        }
        FailReason::NotWritable => {
            "The target is read-only. Only the owner can allow writing, outside these tools."
        }
        FailReason::Integrity => "The content did not match its seal. Nothing was published.",
        FailReason::Damaged => "The stored transfer is damaged. Look at the target first.",
        FailReason::NewerStore => {
            "A newer version of harw stored the transfer. The owner must update harw here."
        }
        FailReason::KeyLost => "The key of the stored transfer no longer exists.",
        FailReason::NoSpace => "This device has no space left. Tell the owner.",
        FailReason::HostNoSpace => "The host has no space left. Tell the owner.",
        FailReason::TooLarge => "The file or folder is too large for a transfer.",
        FailReason::PlaceGone => "The local place is gone or may no longer be used.",
        FailReason::LocalFile => "The local file cannot be used.",
        FailReason::HostGone => "The host is no longer known to this device.",
        FailReason::IdentityChanged => {
            "The identity of the host has changed. The owner must check the host."
        }
        FailReason::VisitRefused => {
            "The host refused the protected connection. The owner must check the host."
        }
        FailReason::Unsupported => "The host does not support this. It may need an update.",
        FailReason::Conflict => {
            "The host knows this transfer with other content. Look at the target."
        }
        FailReason::OutcomeUnknown => {
            "The outcome is unknown. The file may exist at the target. Do not repeat the copy; \
             look at the target."
        }
        FailReason::HostRefused => "The host refused the transfer.",
        FailReason::Protocol => {
            "The host gave an unexpected answer. Look at the target before anything else."
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::operator_command::{CommandStatus, Receipt};

    use super::*;
    use crate::test_support::{
        FakeHosts, TestResult, call, context, ctx, error_of, json_of, missing, tool_call,
    };
    use crate::{HOSTS_RUN_TOOL, HOSTS_STATUS_TOOL};

    fn output(state: CommandState, stdout: &[u8], total: u64) -> HostJob {
        HostJob::Command {
            id: "command-1".to_owned(),
            host: "h1".to_owned(),
            output: RunOutput {
                status: CommandStatus {
                    receipt: Receipt {
                        request_id: "a".repeat(32),
                        digest: [1; 32],
                    },
                    profile: "disk".to_owned(),
                    cwd: "project".to_owned(),
                    state,
                    exit_code: None,
                    signal: None,
                    stdout_bytes: total,
                    stderr_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn a_shell_line_runs_only_after_a_person_confirmed_it() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = context(temp.path(), Vec::new())?;
        let hosts = FakeHosts::new("");
        let line = "du -sh . | sort";
        let arguments = json!({"host": "server", "profile": "shell", "line": line});
        for answer in [Confirmation::NoPerson, Confirmation::Declined] {
            hosts.state().answer = answer;
            error_of(call(&hosts, &context, HOSTS_RUN_TOOL, arguments.clone()).await?)?;
        }
        assert_eq!((hosts.effects(), hosts.state().asked.len()), (0, 2));
        hosts.state().answer = Confirmation::Confirmed;
        json_of(call(&hosts, &context, HOSTS_RUN_TOOL, arguments).await?)?;
        let state = hosts.state();
        let order = state.runs.first().ok_or_else(missing("run"))?;
        assert_eq!(
            (order.profile.as_str(), order.folder.as_str()),
            ("shell", "project")
        );
        assert!(matches!(
            &order.command,
            HostCommand::Shell(confirmed) if confirmed.line() == line
        ));
        let asked = state.asked.last().ok_or_else(missing("proposal"))?;
        assert_eq!(
            (
                asked.host_name.as_str(),
                asked.account.as_str(),
                asked.line.as_str()
            ),
            ("server", "worker", line)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_fixed_command_must_be_in_the_call() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = context(temp.path(), Vec::new())?;
        let hosts = FakeHosts::new("");
        for arguments in [
            json!({"host": "h1", "profile": "disk"}),
            json!({"host": "h1", "profile": "disk", "argv": ["/usr/bin/df"]}),
            json!({"host": "h1", "profile": "disk", "line": "df -h"}),
            json!({"host": "h1", "profile": "disk", "argv": ["/usr/bin/df", "-h"], "folder": "/"}),
            json!({"host": "h1", "profile": "dis", "argv": ["/usr/bin/df", "-h"]}),
            json!({"host": "h1", "profile": "shell", "argv": ["/usr/bin/df", "-h"]}),
            json!({"host": "h1", "profile": "shell", "line": "-c true"}),
        ] {
            error_of(call(&hosts, &context, HOSTS_RUN_TOOL, arguments).await?)?;
        }
        assert_eq!((hosts.effects(), hosts.state().asked.len()), (0, 0));

        let arguments = json!({"host": "h1", "profile": "disk", "argv": ["/usr/bin/df", "-h"]});
        let asked = question(&*hosts, &tool_call(HOSTS_RUN_TOOL, arguments.clone()))
            .await
            .map_err(|fault| fault.into_text(HOSTS_RUN_TOOL))
            .map_err(ctx("question"))?;
        assert_eq!(asked.command.as_deref(), Some("[\"/usr/bin/df\",\"-h\"]"));
        assert_eq!(asked.account.as_deref(), Some("worker"));
        assert_eq!(asked.action, HostAction::Run);
        assert_eq!(hosts.effects(), 0);
        json_of(call(&hosts, &context, HOSTS_RUN_TOOL, arguments).await?)?;
        assert_eq!(hosts.effects(), 1);
        assert!(hosts.state().asked.is_empty(), "the approval already asked");
        Ok(())
    }

    #[test]
    fn output_pages_count_bytes_and_never_split_a_character() {
        // The euro sign has three bytes.
        let page = output_row(b"ab\xe2\x82", 10, 20);
        assert_eq!(
            page,
            json!({"text": "ab", "next": 12, "more": true, "not_utf8": false})
        );
        let next = output_row(b"\xe2\x82\xacc", 12, 16);
        assert_eq!(
            next,
            json!({"text": "\u{20ac}c", "next": 16, "more": false, "not_utf8": false})
        );
        let alone = output_row(b"\xe2\x82", 0, 2);
        assert_eq!(
            (&alone["next"], &alone["not_utf8"]),
            (&json!(2), &json!(true))
        );
        let binary = output_row(b"\xffa", 0, 2);
        assert_eq!(binary["text"], json!("\u{fffd}a"));
        assert_eq!(binary["next"], json!(2));
    }

    #[tokio::test]
    async fn status_names_the_unknown_outcome_and_keeps_unknown_numbers() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = context(temp.path(), Vec::new())?;
        let hosts = FakeHosts::new("");
        let empty = json_of(call(&hosts, &context, HOSTS_STATUS_TOOL, json!({})).await?)?;
        assert_eq!(empty["jobs"], json!([]));
        let by_id = json!({"id": "command-1", "stdout_from": "0"});
        let error = error_of(call(&hosts, &context, HOSTS_STATUS_TOOL, by_id.clone()).await?)?;
        assert!(error.contains("No command or transfer"), "{error}");
        error_of(
            call(
                &hosts,
                &context,
                HOSTS_STATUS_TOOL,
                json!({"stdout_from": 1}),
            )
            .await?,
        )?;

        hosts.state().jobs = vec![
            output(CommandState::OutcomeUnknown, b"part", 9),
            HostJob::Transfer(TransferView {
                id: "transfer-1".to_owned(),
                kind: None,
                name: None,
                state: TransferState::Failed(FailReason::OutcomeUnknown),
                bytes_done: None,
                bytes_total: None,
                bytes_per_second: None,
                files_total: None,
                files_done: None,
                files_skipped: None,
                files_failed: None,
                folders_failed: None,
            }),
        ];
        let shown = json_of(call(&hosts, &context, HOSTS_STATUS_TOOL, by_id).await?)?;
        let (command, transfer) = (&shown["jobs"][0], &shown["jobs"][1]);
        assert_eq!(command["final"], json!(true));
        assert!(command["exit_code"].is_null());
        assert_eq!(command["stdout"]["next"], json!(4));
        assert_eq!(command["stdout"]["more"], json!(true));
        assert_eq!(command["hint"], json!(NEVER_AGAIN));
        assert_eq!(transfer["kind"], json!("transfer"));
        assert!(transfer["bytes_done"].is_null() && transfer["transfer"].is_null());
        assert_eq!(transfer["can_continue"], json!(false));
        let list = json_of(call(&hosts, &context, HOSTS_STATUS_TOOL, json!({})).await?)?;
        assert!(list["jobs"][0]["stdout"].is_null(), "only with an id");
        Ok(())
    }
}
