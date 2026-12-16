//! Fixed-profile process dispatch and receipt lookup through the public SDK.

use std::{io::Write as _, path::PathBuf};

use harwness_sdk::{
    OperatorCommandChannel, OperatorCommandEvent, OperatorCommandReceipt, OperatorCommandState,
    OperatorCommandStatus,
    fleet::{FleetOperationId, FleetWorkerProfile},
};

use super::hosted_turn::{read_profile, sdk_context};

pub(super) enum Action {
    Submit {
        hub_profile: PathBuf,
        worker_profile: PathBuf,
        worker_control: String,
        profile: String,
        id: String,
    },
    Status {
        worker_profile: PathBuf,
        receipt: String,
    },
}

pub(super) fn run(home: Option<PathBuf>, action: Action) -> Result<(), String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet process client runtime unavailable")?
        .block_on(execute(home, action))
}

async fn execute(home: Option<PathBuf>, action: Action) -> Result<(), String> {
    match action {
        Action::Submit {
            hub_profile,
            worker_profile,
            worker_control,
            profile,
            id,
        } => {
            let hub = read_profile(&hub_profile)?;
            let service = read_profile(&worker_profile)?;
            let (context, current) = sdk_context(home, &[hub.clone(), service.clone()]).await?;
            let worker = FleetWorkerProfile::new(service, &worker_control)
                .map_err(|error| error.to_string())?;
            let id = FleetOperationId::new(id).map_err(|error| error.to_string())?;
            let fleet = context
                .fleet(&hub, None)
                .map_err(|error| error.to_string())?
                .with_current_trust(move |peer| current(peer));
            let snapshot = fleet.snapshot().await.map_err(|error| error.to_string())?;
            let worker = fleet
                .select_worker(&snapshot, &worker)
                .map_err(|error| error.to_string())?;
            let mut process = fleet
                .prepare_process(&worker, &profile, id)
                .await
                .map_err(|error| error.to_string())?;
            eprintln!("C1 receipt {}", process.receipt().token());
            let mut status = fleet
                .commit_process(&mut process)
                .await
                .map_err(|error| error.to_string())?;
            while process.is_streaming() {
                match fleet
                    .next_process_event(&mut process)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    OperatorCommandEvent::Output(output) => {
                        let text = harwness_sdk::operator_command_text(&output.bytes);
                        match output.channel {
                            OperatorCommandChannel::Stdout => {
                                std::io::stdout().write_all(text.as_bytes())
                            }
                            OperatorCommandChannel::Stderr => {
                                std::io::stderr().write_all(text.as_bytes())
                            }
                        }
                        .map_err(|error| error.to_string())?;
                    }
                    OperatorCommandEvent::Finished(final_status) => status = final_status,
                    _ => return Err("unknown C1 frame; query the original receipt".into()),
                }
            }
            print_status(status)
        }
        Action::Status {
            worker_profile,
            receipt,
        } => {
            let worker = read_profile(&worker_profile)?;
            let receipt =
                OperatorCommandReceipt::parse(&receipt).map_err(|error| error.to_string())?;
            let (context, current) = sdk_context(home, std::slice::from_ref(&worker)).await?;
            let status = context
                .fleet_receipts()
                .with_current_trust(move |peer| current(peer))
                .process(&worker, &receipt)
                .await
                .map_err(|error| error.to_string())?;
            print_status(status)
        }
    }
}

fn print_status(status: OperatorCommandStatus) -> Result<(), String> {
    use OperatorCommandState as State;
    let state = match status.state {
        State::Pending => "pending",
        State::Running => "running",
        State::Cancelling => "cancelling",
        State::Exited => "exited",
        State::Cancelled => "cancelled",
        State::Revoked => "revoked",
        State::TimedOut => "timed_out",
        State::Refused => "refused",
        State::OutcomeUnknown => "outcome_unknown",
        _ => return Err("unknown C1 status; query the original receipt".into()),
    };
    let result = serde_json::json!({
        "receipt": status.receipt.token(),
        "profile": status.profile,
        "cwd": status.cwd,
        "state": state,
        "exit_code": status.exit_code,
        "signal": status.signal,
        "stdout_bytes": status.stdout_bytes,
        "stderr_bytes": status.stderr_bytes,
        "stdout_truncated": status.stdout_truncated,
        "stderr_truncated": status.stderr_truncated,
    });
    println!("{result}");
    Ok(())
}
