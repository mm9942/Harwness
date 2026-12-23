//! Single-use authenticated worker entry. No interactive endpoint or
//! delegated protocol can reuse this mount after the owner handoff.
use std::{process::ExitCode, sync::Arc};

use harw_agent_artifact::Bundle;
use harw_agent_dsl::ir_v2::Interface;
use harw_runtime::{EmbeddedAgent, RuntimeError, deployment::network::MountedNetworkWorker};

use crate::{
    RunnerArgs, RunnerContext, RunnerError, capabilities, choose_interface,
    context::{ChildBrokerDeployment, OFFLINE_ECHO_ENV},
};

// Fixed status lines for the parent. They never contain task or answer text.
const TURN_STARTED: &str = "Remote worker: the model turn has started.";
const TURN_ENDED: &str =
    "Remote worker: the model turn has ended. The result is being handed over.";

fn stopped() -> RunnerError {
    RunnerError::Transport(RuntimeError::Config {
        detail: "native worker lost its owner, exceeded its grant or failed to acknowledge handoff"
            .into(),
    })
}

pub(super) fn run(
    agent: Arc<EmbeddedAgent>,
    bundle: Bundle,
    args: RunnerArgs,
) -> Result<ExitCode, RunnerError> {
    let interface = choose_interface(
        args.interface,
        &agent.root_ir().binary,
        &capabilities::compiled_interfaces(),
    )?;
    if interface != Interface::Cli
        || args.prompt.is_some()
        || args.listen.is_some()
        || args.child.is_some()
        || args.child_protocol.is_some()
        || args.flags.full_access
        || args.allow_degraded
        || args.offline_echo
        || args.flags.no_network
        || std::env::var_os(OFFLINE_ECHO_ENV).is_some()
        || std::env::var_os("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE").is_some()
        || std::env::var_os("HARW_EMBEDDED_CHILD_PROVIDER_EXPORT").is_some()
        || std::env::var_os("HARW_EMBEDDED_CHILD_PROJECT_EXPORT").is_some()
    {
        return Err(RunnerError::Usage(
            "native workers require a single CLI turn from their owner-approved task file".into(),
        ));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|source| RunnerError::Io {
            context: "start native worker runtime",
            source,
        })?;
    let json = args.json;
    let completed = runtime.block_on(async move {
        let (worker, mounted, prompt) = MountedNetworkWorker::mount(agent.as_ref().clone())
            .await
            .map_err(RunnerError::Transport)?;
        let context = RunnerContext {
            bundle,
            configured_transport: mounted.transport().map(|manifest| manifest.profile),
            agent: Arc::new(mounted),
            args,
            brokered_children: ChildBrokerDeployment::Disabled,
        };
        let cancellation = worker.cancellation();
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(stopped()),
            _ = tokio::signal::ctrl_c() => Err(stopped()),
            report = execute(&worker, &context, prompt) => report,
        };
        worker.shutdown().await;
        result
    })?;
    // The operator authorized an owner digest, not a local plaintext copy.
    if json {
        println!(
            "{}",
            serde_json::json!({"handed_off": true, "completed": completed})
        );
    } else {
        println!("native worker handoff acknowledged (completed={completed})");
    }
    Ok(if completed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn execute(
    worker: &MountedNetworkWorker,
    context: &RunnerContext,
    prompt: String,
) -> Result<bool, RunnerError> {
    let runtime = context
        .builder()
        .map_err(|_| stopped())?
        .home(worker.session_directory())
        .cwd(worker.session_directory())
        .scaffold_home(false)
        .ephemeral(true)
        .build()
        .map_err(|_| stopped())?;
    let mut session = runtime.session().map_err(|_| stopped())?;
    // The turn starts without waiting for the status line.
    let (report, ()) = tokio::join!(session.send(prompt), worker.progress(TURN_STARTED));
    let report = report.map_err(|_| stopped())?;
    if report.tool_calls != 0 || report.approvals != 0 {
        return Err(stopped());
    }
    let tokens = report
        .usage
        .prompt_tokens()
        .checked_add(report.usage.output_tokens)
        .ok_or_else(stopped)?;
    let completed = report.status.is_completed();
    if completed {
        worker.progress(TURN_ENDED).await;
    }
    worker
        .handoff(
            report.text.as_deref().unwrap_or_default(),
            tokens,
            completed,
        )
        .await
        .map_err(RunnerError::Transport)?;
    Ok(completed)
}
