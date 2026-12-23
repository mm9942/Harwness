//! The CLI consumes the public SDK command port using its enrolled profile.

mod pins;
mod receipts;

use std::future::Future;
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_tui::app::pinned_command::{CommandSource, CommandSourceFactory};
use tokio::sync::OnceCell;

use harw_node_transport::AuthHubSign as _;
use harw_protocol::operator_command::valid_expression;
use harwness_sdk::{
    ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, OperatorCommandChannel,
    OperatorCommandClient, OperatorCommandConnection, OperatorCommandError, OperatorCommandEvent,
    OperatorCommandIntent, OperatorCommandReceipt, OperatorCommandState, OperatorCommandStatus,
    SigningError, operator_command_text,
};

use crate::attach_cmd::{
    NodeCustodyConfig, NodeRoute, Target, alias_store, resolve_target, target_from_record,
};
use crate::cli::{AttachArgs, OperatorCommandAction, OperatorCommandArgs};

mod output;
use output::OutputText;

const STALE_CUSTODY: &str = "The enrolled AuthHub identity changed. Reopen this command client to select the current enrollment.";

struct Custodian {
    home: PathBuf,
    profile: String,
    selected: NodeCustodyConfig,
}

impl NodeSigner for Custodian {
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> harwness_sdk::BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move {
            let current =
                NodeCustodyConfig::load(&self.home, &self.profile).map_err(|_| SigningError)?;
            if harw_home::active_profile_name(&self.home) != self.profile
                || !current.same_custody(&self.selected)
                || key_id != current.node.as_str()
            {
                return Err(SigningError);
            }
            // Reload the configured bearer credential for this operation. The
            // SDK checks the signature against the selected public identity.
            let signer =
                crate::session_listener::HubSign(current.authhub().map_err(|_| SigningError)?);
            signer
                .sign_with_key(
                    crate::session_listener::NODE_IDENTITY_NAMESPACE,
                    current.key_id(),
                    message.to_vec(),
                )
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
    custody: NodeCustodyConfig,
    public_key: Vec<u8>,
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
        let custody = NodeCustodyConfig::load(&home, &enrolled_profile)?;
        let public_key = custody.public_key(&custody.authhub()?).await?;
        let signer = Custodian {
            home: home.clone(),
            profile: enrolled_profile.clone(),
            selected: custody.clone(),
        };
        let credentials = NodeCredentials::new(custody.node.as_str(), public_key.clone(), signer)
            .map_err(|error| error.to_string())?
            .with_required_transport(custody.required_transport);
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
            custody,
            public_key,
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

    async fn verify_custody(&self) -> Result<(), String> {
        self.check()?;
        let current = NodeCustodyConfig::load(&self.home, &self.enrolled_profile)?;
        if !current.same_custody(&self.custody) {
            return Err(STALE_CUSTODY.into());
        }
        // Query the live latest key. Rotation generates a fresh public key,
        // which also changes the caller's receipt identity in the SDK.
        let public_key = current.public_key(&current.authhub()?).await?;
        self.check()?;
        let after = NodeCustodyConfig::load(&self.home, &self.enrolled_profile)?;
        if public_key != self.public_key || !after.same_custody(&current) {
            return Err(STALE_CUSTODY.into());
        }
        Ok(())
    }
}

struct CommandTarget {
    enrollment: Arc<CommandEnrollment>,
    client: OperatorCommandClient,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    managed: Option<Arc<crate::attach_cmd::hosted::PinnedSource>>,
}

impl CommandTarget {
    async fn new(target: Target, home: PathBuf) -> Result<Self, String> {
        let enrolled_profile = harw_home::active_profile_name(&home);
        let pins = EnrollmentPins::load(&home, &enrolled_profile)?;
        let profile = pins.profile(&target)?;
        let enrollment =
            CommandEnrollment::load(home, enrolled_profile, pins, std::slice::from_ref(&profile))
                .await?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let managed = crate::attach_cmd::target_rollover(&enrollment.home, target, None).await?;
        Self::selected(
            Arc::new(enrollment),
            &profile,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed,
        )
        .await
    }

    async fn selected(
        enrollment: Arc<CommandEnrollment>,
        profile: &ConnectionProfile,
        #[cfg(all(target_os = "linux", feature = "onion"))] managed: Option<
            Arc<crate::attach_cmd::hosted::PinnedSource>,
        >,
    ) -> Result<Self, String> {
        let client = enrollment
            .context
            .operator_commands(profile)
            .map_err(|error| error.to_string())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let client = match &managed {
            Some(source) => client
                .with_managed_rollover(
                    source
                        .managed_owner()
                        .await?
                        .ok_or("Managed command enrollment changed")?,
                )
                .map_err(|error| error.to_string())?,
            None => client,
        };
        // Without its file keys a command ends here: only the host's own answer
        // may choose the direct route.
        #[cfg(all(unix, feature = "onion-files-client"))]
        let client =
            client.with_sealed_files(crate::host_files::sealed_home(&enrollment.state_dir).await?);
        Ok(Self {
            enrollment,
            client,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed,
        })
    }

    fn require_same_identity(&self) -> Result<(), String> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        match &self.managed {
            Some(source) => source.require_managed()?,
            None if crate::attach_cmd::target_rollover_present(
                &self.enrollment.home,
                self.client.label(),
            )? =>
            {
                return Err("The command's managed Onion selection changed.".into());
            }
            None => {}
        }
        self.enrollment.check()
    }

    async fn connect(&self) -> Result<OperatorCommandConnection, String> {
        self.verify_enrollment().await?;
        let connection = self
            .client
            .connect()
            .await
            .map_err(|error| error.to_string())?;
        self.check_current()?;
        Ok(connection)
    }

    /// For the status or cancellation of a saved receipt, which names its route.
    async fn connect_receipt(
        &self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandConnection, String> {
        self.verify_enrollment().await?;
        let connection = self
            .client
            .connect_receipt(receipt)
            .await
            .map_err(|error| error.to_string())?;
        self.check_current()?;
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

    fn verify_enrollment(&self) -> harwness_sdk::BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            self.check_current()?;
            self.enrollment.verify_custody().await?;
            self.check_current()
        })
    }

    fn save_receipt(&self, receipt: &OperatorCommandReceipt) -> Result<PathBuf, String> {
        self.client
            .validate_receipt(receipt)
            .map_err(receipt_error)?;
        self.check_current()?;
        receipts::save(&self.enrollment.state_dir, self.client.label(), receipt)
    }
}

fn resolve_alias(alias: &str) -> Result<Target, String> {
    resolve_target(&AttachArgs {
        in_process: false,
        rollover_preflight: false,
        rollover_recover: None,
        rollover_fetch: false,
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
    #[cfg(all(target_os = "linux", feature = "onion"))]
    hosted: Option<Arc<crate::attach_cmd::hosted::PinnedSource>>,
}

impl WorkspaceSources {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            profile: harw_home::active_profile_name(&home),
            home,
            enrollment: OnceCell::new(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            hosted: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn with_hosted(
        mut self,
        source: Arc<crate::attach_cmd::hosted::PinnedSource>,
    ) -> Self {
        self.hosted = Some(source);
        self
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
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let managed =
            crate::attach_cmd::target_rollover(&self.home, target, self.hosted.as_deref()).await?;
        CommandTarget::selected(
            Arc::clone(enrollment),
            &profile,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed,
        )
        .await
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
    if let OperatorCommandAction::Expression { expression, .. } = action {
        check_expression_request(expression)?;
    }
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
        let mut connection = match action {
            OperatorCommandAction::Status { receipt, .. }
            | OperatorCommandAction::Cancel { receipt, .. } => {
                target.connect_receipt(receipt).await?
            }
            _ => target.connect().await?,
        };
        match action {
            OperatorCommandAction::Profiles { .. } => {
                target.require_same_identity()?;
                if connection.profiles().is_empty() && connection.expression_profiles().is_empty() {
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
                for profile in connection.expression_profiles() {
                    println!(
                        "Shell expression {} account={} workspaces={} interpreter={:?}",
                        profile.id,
                        profile.account,
                        profile.cwds.join(","),
                        profile.interpreter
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
            OperatorCommandAction::Expression {
                execution_profile,
                workspace,
                expression,
                ..
            } => {
                run_expression(
                    &target,
                    connection,
                    execution_profile,
                    workspace,
                    expression,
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
                target.verify_enrollment().await?;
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
    connection: OperatorCommandConnection,
    execution_profile: &str,
    workspace: &str,
    argv: Vec<String>,
) -> Result<u8, String> {
    if !connection.profiles().iter().any(|profile| {
        profile.id == execution_profile && profile.cwd == workspace && profile.argv == argv
    }) {
        return Err("The selected node did not admit this exact command profile, directory and argument vector".into());
    }
    let intent = connection
        .prepare(execution_profile, workspace, argv)
        .map_err(|error| error.to_string())?;
    submit_intent(target, connection, intent).await
}

/// Refuse before any connection. A shell expression always needs a human who
/// sees the full text, so there is no option that skips the question.
fn check_expression_request(expression: &str) -> Result<(), String> {
    if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return Err(
            "A shell expression needs a confirmation in an interactive terminal. Nothing was sent"
                .into(),
        );
    }
    if !valid_expression(expression) {
        return Err(
            "A shell expression needs 1 to 4096 bytes of text without control characters and must not start with - or +. Nothing was sent"
                .into(),
        );
    }
    Ok(())
}

async fn run_expression(
    target: &CommandTarget,
    connection: OperatorCommandConnection,
    execution_profile: &str,
    workspace: &str,
    expression: &str,
) -> Result<u8, String> {
    let profile = connection
        .expression_profiles()
        .iter()
        .find(|profile| {
            profile.id == execution_profile && profile.cwds.iter().any(|cwd| cwd == workspace)
        })
        .cloned()
        .ok_or(
            "The selected node did not admit this shell expression profile and directory. Nothing was sent",
        )?;
    // The server closes a connection that stays idle during the review.
    drop(connection);
    let shown = visible_expression(expression);
    eprintln!(
        "Shell expression\nNode: {}\nProfile: {}\nAccount: {}\nWorkspace: {}\nInterpreter: {:?}\nFull text:\n{}",
        target.client.node_id(),
        profile.id,
        profile.account,
        workspace,
        profile.interpreter,
        shown
    );
    if shown != expression {
        eprintln!("Hidden characters are shown escaped.");
    }
    eprint!("Type yes to run exactly this text: ");
    let answer = tokio::task::spawn_blocking(|| {
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).map(|_| answer)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    if !confirms(&answer) {
        return Err("Nothing was sent".into());
    }
    let connection = target.connect().await?;
    if !connection.expression_profiles().contains(&profile) {
        return Err(
            "The shell expression profile changed during the review. Nothing was sent".into(),
        );
    }
    let intent = connection
        .prepare_expression(&profile, workspace, expression)
        .map_err(|error| error.to_string())?;
    submit_intent(target, connection, intent).await
}

/// The expression for review. Besides the characters that the output view
/// escapes, this makes the remaining invisible ones visible: every code point
/// that Unicode lets a display ignore, and the annotation marks.
fn visible_expression(expression: &str) -> String {
    let mut shown = String::new();
    for character in operator_command_text(expression.as_bytes()).chars() {
        if matches!(character,
            '\u{ad}' | '\u{34f}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' |
            '\u{180b}'..='\u{180f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{ffa0}' |
            '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' |
            '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
        {
            shown.extend(character.escape_unicode());
        } else {
            shown.push(character);
        }
    }
    shown
}

fn confirms(answer: &str) -> bool {
    answer.trim_end_matches(['\r', '\n']) == "yes"
}

/// Save the receipt first, then send this intent once and follow its output.
async fn submit_intent(
    target: &CommandTarget,
    mut connection: OperatorCommandConnection,
    mut intent: OperatorCommandIntent,
) -> Result<u8, String> {
    let receipt = intent.receipt();
    let saved = target.save_receipt(&receipt)?;
    target.verify_enrollment().await?;
    // A private, durable receipt is already available if stderr closes.
    eprintln!(
        "Operator command receipt {} on {} (saved in {})",
        receipt.token(),
        target.client.node_id(),
        saved.display()
    );
    let accepted = connection
        .submit(&mut intent)
        .await
        .map_err(|error| error.to_string())?;
    target.verify_enrollment().await?;
    if !connection.is_streaming() {
        eprintln!("{}", summary(&accepted));
        return exit_code(accepted.state, accepted.exit_code, accepted.signal);
    }
    stream_and_cancel(
        stream_command(target, &mut connection),
        tokio::signal::ctrl_c(),
        async {
            match request_cancel(target, &receipt).await {
                Ok(status) => eprintln!("{}", summary(&status)),
                Err(error) => eprintln!("Command cancellation could not be confirmed. {error}"),
            }
        },
    )
    .await
}

async fn stream_and_cancel(
    stream: impl Future<Output = Result<u8, String>>,
    interrupt: impl Future<Output = io::Result<()>>,
    cancel: impl Future<Output = ()>,
) -> Result<u8, String> {
    tokio::pin!(stream);
    tokio::select! {
        biased;
        signal = interrupt => {
            if signal.is_err() {
                return stream.await;
            }
            // Drain the original stream while the one cancellation request uses its own socket.
            let ((), result) = tokio::join!(cancel, stream);
            result
        }
        result = &mut stream => result,
    }
}

async fn stream_command(
    target: &CommandTarget,
    connection: &mut OperatorCommandConnection,
) -> Result<u8, String> {
    let mut stdout = OutputText::default();
    let mut stderr = OutputText::default();
    loop {
        let event = connection.next_event().await.map_err(receipt_error)?;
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
    let mut connection = target.connect_receipt(receipt).await?;
    target.verify_enrollment().await?;
    let status = connection.cancel(receipt).await.map_err(receipt_error)?;
    target.verify_enrollment().await?;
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
        "{} {} {} {:?} exit={:?} signal={:?} stdout={}{} stderr={}{}{}",
        status.receipt.token(),
        status.profile,
        status.cwd,
        status.state,
        status.exit_code,
        status.signal,
        status.stdout_bytes,
        if status.stdout_truncated { "+" } else { "" },
        status.stderr_bytes,
        if status.stderr_truncated { "+" } else { "" },
        if status.sealed { " route=sealed" } else { "" },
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

    // The test fixture uses the same trusted config loader and an isolated
    // AuthHub public-key responder. It stops before dialing a command target.
    #[tokio::test]
    async fn same_profile_reenrollment_and_rotated_hub_key_refuse_before_command_connect()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let home = tempfile::tempdir()?;
        let profile = harw_home::active_profile_name(home.path());
        let state_dir =
            crate::session_serve_remote::remote_state_dir_for_profile(home.path(), &profile)?;
        crate::session_serve::private_dir(&state_dir)?;
        let pins = "";
        harw_fsutil::write_atomic(
            &state_dir.join(crate::session_listener::PEERS_FILE),
            pins.as_bytes(),
            harw_fsutil::AtomicWriteOptions::private(),
        )?;
        let socket = home.path().join("auth.sock");
        let listener = UnixListener::bind(&socket)?;
        let file = home.path().join("config.toml");
        let configure = |node: &str, auth_socket: &Path| {
            std::fs::write(
                &file,
                format!(
                    "[session_listener]\nnode_id = \"{node}\"\n[infrastructure]\nauth_socket = \"{}\"\n",
                    auth_socket.display(),
                ),
            )
        };
        configure("original", &socket)?;
        let selected = NodeCustodyConfig::load(home.path(), &profile)?;
        let signer = Custodian {
            home: home.path().into(),
            profile: profile.clone(),
            selected: selected.clone(),
        };
        let key = vec![1; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let context =
            NodeContext::new(NodeCredentials::new("original", key.clone(), signer)?, &[])?;
        let enrollment = CommandEnrollment {
            home: home.path().into(),
            enrolled_profile: profile,
            state_dir,
            pins: pins.into(),
            custody: selected,
            public_key: key,
            context,
        };
        configure("replacement", &socket)?;
        assert_eq!(enrollment.verify_custody().await, Err(STALE_CUSTODY.into()));
        configure("original", &home.path().join("replacement-auth.sock"))?;
        assert_eq!(enrollment.verify_custody().await, Err(STALE_CUSTODY.into()));
        configure("original", &socket)?;
        let reply = async {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await?;
            assert!(line.starts_with("GET /v1/keys/harw.node-identity/original/public "));
            while !line.is_empty() && line != "\r\n" {
                line.clear();
                socket.read_line(&mut line).await?;
            }
            let rotated = [2; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\n\r\n",
                rotated.len(),
            );
            socket.write_all(response.as_bytes()).await?;
            socket.write_all(&rotated).await
        };
        let (result, replied) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(enrollment.verify_custody(), reply)
        })
        .await?;
        replied?;
        assert_eq!(result, Err(STALE_CUSTODY.into()));
        Ok(())
    }

    #[test]
    fn only_the_exact_answer_confirms_an_expression() {
        assert!(confirms("yes\n"));
        assert!(confirms("yes\r\n"));
        for answer in ["", "\n", "y\n", "Yes\n", " yes\n", "yes please\n"] {
            assert!(!confirms(answer), "{answer:?}");
        }
    }

    #[test]
    fn the_reviewed_expression_shows_hidden_characters() {
        let plain = "for i in 1 2; do\n\techo \"\\$i\"\ndone";
        assert_eq!(visible_expression(plain), plain);
        assert_eq!(
            visible_expression("a\u{202e}b\u{e0041}c\u{ad}"),
            "a\\u{202e}b\\u{e0041}c\\u{ad}"
        );
        for hidden in [
            '\u{34f}',
            '\u{115f}',
            '\u{1160}',
            '\u{3164}',
            '\u{ffa0}',
            '\u{fe00}',
            '\u{fe0f}',
            '\u{e0100}',
            '\u{e01ef}',
        ] {
            assert_eq!(
                visible_expression(&format!("a{hidden}b")),
                format!("a{}b", hidden.escape_unicode())
            );
        }
    }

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
