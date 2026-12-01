//! The CLI consumes the public SDK command port using its enrolled profile.

mod pins;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_tui::app::pinned_command::{CommandSource, CommandSourceFactory};
use tokio::sync::OnceCell;

use harw_node_transport::AuthHubSign as _;
use harwness_sdk::{
    ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, OperatorCommandChannel,
    OperatorCommandClient, OperatorCommandConnection, OperatorCommandError, OperatorCommandEvent,
    OperatorCommandReceipt, OperatorCommandState, OperatorCommandStatus, SigningError,
};

use crate::attach_cmd::{
    NodeRoute, Target, alias_store, load_enrolled_node_custody, resolve_target, target_from_record,
};
use crate::cli::{AttachArgs, OperatorCommandAction, OperatorCommandArgs};

mod output;
use output::OutputText;

struct Custodian(Arc<crate::session_listener::HubSign>);

impl NodeSigner for Custodian {
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> harwness_sdk::BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move {
            self.0
                .sign_with_key("harw.node-identity", key_id, message.to_vec())
                .await
                .map_err(|_| SigningError)
        })
    }
}

struct CommandEnrollment {
    home: PathBuf,
    enrolled_profile: String,
    state_dir: PathBuf,
    pins: String,
    context: NodeContext,
}

struct EnrollmentPins {
    state_dir: PathBuf,
    pins: String,
}

impl EnrollmentPins {
    fn load(home: &Path, enrolled_profile: &str) -> Result<Self, String> {
        let state_dir =
            crate::session_serve_remote::remote_state_dir_for_profile(home, enrolled_profile)?;
        let pins = read_pins(&state_dir)?;
        let (_, invalid) = crate::session_listener::parse_peers(&pins);
        if invalid != 0 {
            return Err("The enrolled profile contains invalid peer pins".into());
        }
        Ok(Self { state_dir, pins })
    }

    fn profile(&self, target: &Target) -> Result<ConnectionProfile, String> {
        let Target::Node {
            alias,
            endpoint,
            expected_node,
            route: NodeRoute::OnionOnly,
        } = target
        else {
            return Err("Operator commands require an explicitly pinned Onion host alias".into());
        };
        let exact_pin = pins::selected_pin(&self.pins, expected_node)?;
        ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": alias,
                "server_node_id": expected_node,
                "server_public_key_hex": exact_pin,
                "onion": endpoint,
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())
    }
}

impl CommandEnrollment {
    async fn load(
        home: PathBuf,
        enrolled_profile: String,
        pins: EnrollmentPins,
        trusted: &[ConnectionProfile],
    ) -> Result<Self, String> {
        let (node, public_key, signer) =
            load_enrolled_node_custody(&home, &enrolled_profile).await?;
        let credentials = NodeCredentials::new(node.as_str(), public_key, Custodian(signer))
            .map_err(|error| error.to_string())?;
        let tor_root = pins.state_dir.join("operator-command-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let context = NodeContext::new(credentials, trusted)
            .map_err(|error| error.to_string())?
            .with_onion_storage(state, cache);
        Ok(Self {
            home,
            enrolled_profile,
            state_dir: pins.state_dir,
            pins: pins.pins,
            context,
        })
    }

    fn check(&self) -> Result<(), String> {
        if harw_home::active_profile_name(&self.home) != self.enrolled_profile
            || read_pins(&self.state_dir)? != self.pins
        {
            return Err("Enrolled profile or pins changed during the operator command".into());
        }
        Ok(())
    }
}

struct CommandTarget {
    enrollment: Arc<CommandEnrollment>,
    client: OperatorCommandClient,
}

impl CommandTarget {
    async fn new(target: Target, home: PathBuf) -> Result<Self, String> {
        let enrolled_profile = harw_home::active_profile_name(&home);
        let pins = EnrollmentPins::load(&home, &enrolled_profile)?;
        let profile = pins.profile(&target)?;
        let enrollment =
            CommandEnrollment::load(home, enrolled_profile, pins, std::slice::from_ref(&profile))
                .await?;
        Self::selected(Arc::new(enrollment), &profile)
    }

    fn selected(
        enrollment: Arc<CommandEnrollment>,
        profile: &ConnectionProfile,
    ) -> Result<Self, String> {
        let client = enrollment
            .context
            .operator_commands(profile)
            .map_err(|error| error.to_string())?;
        Ok(Self { enrollment, client })
    }

    fn require_same_identity(&self) -> Result<(), String> {
        self.enrollment.check()
    }

    async fn connect(&self) -> Result<OperatorCommandConnection, String> {
        self.require_same_identity()?;
        let connection = self
            .client
            .connect()
            .await
            .map_err(|error| error.to_string())?;
        self.require_same_identity()?;
        Ok(connection)
    }
}

impl CommandSource for CommandTarget {
    fn client(&self) -> &OperatorCommandClient {
        &self.client
    }

    fn check_current(&self) -> Result<(), String> {
        self.require_same_identity()?;
        // A new locator for the original node preserves its pin. A repointed
        // alias or a different credential profile requires fresh selection.
        if !matches!(
            resolve_alias(self.client.label())?,
            Target::Node { route: NodeRoute::OnionOnly, expected_node, .. }
                if expected_node == self.client.node_id()
        ) {
            return Err("The command alias no longer selects the original node".into());
        }
        Ok(())
    }
}

fn resolve_alias(alias: &str) -> Result<Target, String> {
    resolve_target(&AttachArgs {
        host: Some(alias.into()),
        socket: None,
        session: None,
    })
}

/// Shares one enrolled SDK context and Tor runtime across this TUI's commands.
pub(crate) struct WorkspaceSources {
    home: PathBuf,
    profile: String,
    enrollment: OnceCell<Arc<CommandEnrollment>>,
}

impl WorkspaceSources {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            profile: harw_home::active_profile_name(&home),
            home,
            enrollment: OnceCell::new(),
        }
    }

    async fn target(&self, alias: &str) -> Result<CommandTarget, String> {
        if harw_home::active_profile_name(&self.home) != self.profile {
            return Err("The active enrollment changed after this command client started".into());
        }
        let target = resolve_alias(alias)?;
        let pins = EnrollmentPins::load(&self.home, &self.profile)?;
        let profile = pins.profile(&target)?;
        let enrollment = self
            .enrollment
            .get_or_try_init(|| async {
                // Alias records supply routes. Only keys in the enrolled peer
                // registry can contribute to the SDK's verifier.
                let mut trusted = vec![profile.clone()];
                trusted.extend(
                    alias_store()?
                        .list()
                        .map_err(|error| error.to_string())?
                        .iter()
                        .filter_map(|record| target_from_record(record).ok())
                        .filter_map(|target| pins.profile(&target).ok()),
                );
                CommandEnrollment::load(self.home.clone(), self.profile.clone(), pins, &trusted)
                    .await
                    .map(Arc::new)
            })
            .await?;
        enrollment.check()?;
        CommandTarget::selected(Arc::clone(enrollment), &profile)
    }
}

impl CommandSourceFactory for WorkspaceSources {
    fn select<'a>(
        &'a self,
        alias: &'a str,
    ) -> harwness_sdk::BoxFuture<'a, Result<Box<dyn CommandSource>, String>> {
        Box::pin(async move { Ok(Box::new(self.target(alias).await?) as Box<dyn CommandSource>) })
    }
}

fn read_pins(dir: &Path) -> Result<String, String> {
    crate::session_serve_remote::read_private_peer_pins(dir)
        .map_err(|_| "Private enrolled-profile peer pins are unavailable".into())
}

pub(crate) fn run(
    args: &OperatorCommandArgs,
    home_override: Option<PathBuf>,
) -> Result<u8, String> {
    let action = &args.action;
    let target = resolve_alias(action.host())?;
    let home = crate::home::resolve_home(home_override)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let target = CommandTarget::new(target, home).await?;
        if let OperatorCommandAction::Status { receipt, .. }
        | OperatorCommandAction::Cancel { receipt, .. } = action
        {
            target
                .client
                .validate_receipt(receipt)
                .map_err(receipt_error)?;
        }
        let mut connection = target.connect().await?;
        match action {
            OperatorCommandAction::Profiles { .. } => {
                target.require_same_identity()?;
                if connection.profiles().is_empty() {
                    println!(
                        "No operator command execution profiles are ready on {}",
                        target.client.node_id()
                    );
                }
                for profile in connection.profiles() {
                    println!(
                        "{} account={} workspace={} {:?}",
                        profile.id, profile.account, profile.cwd, profile.argv
                    );
                }
                Ok(0)
            }
            OperatorCommandAction::Run {
                execution_profile,
                workspace,
                argv,
                ..
            } => {
                run_command(
                    &target,
                    connection,
                    execution_profile,
                    workspace,
                    argv.clone(),
                )
                .await
            }
            OperatorCommandAction::Status { receipt, .. } => {
                let status = connection.status(receipt).await.map_err(receipt_error)?;
                target.require_same_identity()?;
                println!("{}", summary(&status));
                Ok(0)
            }
            OperatorCommandAction::Cancel { receipt, .. } => {
                let status = connection.cancel(receipt).await.map_err(receipt_error)?;
                target.require_same_identity()?;
                println!("{}", summary(&status));
                Ok(0)
            }
        }
    })
}

async fn run_command(
    target: &CommandTarget,
    mut connection: OperatorCommandConnection,
    execution_profile: &str,
    workspace: &str,
    argv: Vec<String>,
) -> Result<u8, String> {
    let mut intent = target
        .client
        .prepare(execution_profile, workspace, argv)
        .map_err(|error| error.to_string())?;
    let receipt = intent.receipt();
    target.require_same_identity()?;
    // Publish the status/cancel token before the first possible side effect.
    eprintln!(
        "Operator command receipt {} on {}",
        receipt.token(),
        target.client.node_id()
    );
    let accepted = connection
        .submit(&mut intent)
        .await
        .map_err(|error| error.to_string())?;
    if !connection.is_streaming() {
        eprintln!("{}", summary(&accepted));
        return exit_code(accepted.state, accepted.exit_code, accepted.signal);
    }
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut cancel_requested = false;
    let mut stdout = OutputText::default();
    let mut stderr = OutputText::default();
    loop {
        let event = tokio::select! {
            biased;
            signal = &mut interrupt, if !cancel_requested => {
                cancel_requested = true;
                if signal.is_ok() {
                    match request_cancel(target, &receipt).await {
                        Ok(status) => eprintln!("{}", summary(&status)),
                        Err(error) => eprintln!("Command cancellation could not be confirmed. {error}"),
                    }
                }
                continue;
            }
            event = connection.next_event() => event.map_err(|error| error.to_string())?,
        };
        target.require_same_identity()?;
        match event {
            OperatorCommandEvent::Output(output) => {
                let result = match output.channel {
                    OperatorCommandChannel::Stdout => {
                        write_text(io::stdout().lock(), &stdout.push(&output.bytes))
                    }
                    OperatorCommandChannel::Stderr => {
                        write_text(io::stderr().lock(), &stderr.push(&output.bytes))
                    }
                };
                result.map_err(|error| error.to_string())?;
            }
            OperatorCommandEvent::Finished(status) => {
                write_text(io::stdout().lock(), &stdout.finish())
                    .and_then(|()| write_text(io::stderr().lock(), &stderr.finish()))
                    .map_err(|error| error.to_string())?;
                eprintln!("{}", summary(&status));
                return exit_code(status.state, status.exit_code, status.signal);
            }
            _ => return Err("Unknown operator command event".into()),
        }
    }
}

fn write_text(mut stream: impl io::Write, text: &str) -> io::Result<()> {
    if !text.is_empty() {
        stream.write_all(text.as_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

async fn request_cancel(
    target: &CommandTarget,
    receipt: &OperatorCommandReceipt,
) -> Result<OperatorCommandStatus, String> {
    let mut connection = target.connect().await?;
    let status = connection.cancel(receipt).await.map_err(receipt_error)?;
    target.require_same_identity()?;
    Ok(status)
}

fn receipt_error(error: OperatorCommandError) -> String {
    match error {
        OperatorCommandError::NotFound => {
            "The original target returned no command receipt. The outcome remains unresolved."
                .into()
        }
        error => error.to_string(),
    }
}

fn summary(status: &OperatorCommandStatus) -> String {
    format!(
        "{} {} {} {:?} exit={:?} signal={:?} stdout={}{} stderr={}{}",
        status.receipt.token(),
        status.profile,
        status.cwd,
        status.state,
        status.exit_code,
        status.signal,
        status.stdout_bytes,
        if status.stdout_truncated { "+" } else { "" },
        status.stderr_bytes,
        if status.stderr_truncated { "+" } else { "" }
    )
}

fn exit_code(
    state: OperatorCommandState,
    code: Option<i32>,
    signal: Option<i32>,
) -> Result<u8, String> {
    match state {
        OperatorCommandState::Exited => {
            let code = code
                .or_else(|| signal.and_then(|signal| signal.checked_add(128)))
                .and_then(|code| u8::try_from(code).ok());
            code.ok_or_else(|| "Operator command exit status is unavailable".into())
        }
        OperatorCommandState::Cancelled => Ok(130),
        OperatorCommandState::TimedOut => Ok(124),
        state => Err(format!("Operator command ended in state {state:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_exit_codes_distinguish_normal_completion_timeout_and_cancel() {
        assert_eq!(
            exit_code(OperatorCommandState::Exited, Some(0), None),
            Ok(0)
        );
        assert_eq!(
            exit_code(OperatorCommandState::TimedOut, None, Some(9)),
            Ok(124)
        );
        assert_eq!(
            exit_code(OperatorCommandState::Cancelled, None, Some(9)),
            Ok(130)
        );
    }
}
