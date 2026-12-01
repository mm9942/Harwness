//! Composition of terminal CLI commands with the selected enrolled profile.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use harw_node_transport::{TranscriptWrappedVerifier, node_key_fingerprint};
use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalError, TerminalEvent, TerminalSnapshot,
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile, OnionClientConfig, OnionConnector,
};
use harw_tui::app::remote_terminal::{self, TerminalConnectionFactory, TerminalSource};
use tokio::sync::OnceCell;

use crate::attach_cmd::{NodeRoute, Target, load_node_identity, resolve_target};
use crate::cli::{AttachArgs, TerminalAction, TerminalArgs};

struct TerminalEnrollment {
    home: PathBuf,
    local_profile: String,
    pin_directory: PathBuf,
    pins: String,
    connector: OnionConnector,
}

impl TerminalEnrollment {
    async fn load(home: PathBuf, local_profile: String) -> Result<Self, String> {
        let pin_directory =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &local_profile)?;
        let pins = read_pins(&pin_directory)?;
        let local = load_node_identity(&home, &local_profile).await?;
        let (peers, _) = crate::session_listener::parse_peers(&pins);
        let verifier = Arc::new(TranscriptWrappedVerifier::new(peers));
        let tor_root = pin_directory.join("terminal-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let connector =
            OnionConnector::launch(local, verifier, &OnionClientConfig::new(state, cache))
                .map_err(|error| error.to_string())?;
        Ok(Self {
            home,
            local_profile,
            pin_directory,
            pins,
            connector,
        })
    }

    fn require_same_identity(&self) -> Result<(), String> {
        if harw_home::active_profile_name(&self.home) != self.local_profile
            || read_pins(&self.pin_directory)? != self.pins
        {
            return Err(
                "enrolled profile or peer pins changed during the terminal operation".into(),
            );
        }
        Ok(())
    }
}

struct TerminalTarget {
    profile: ConnectionProfile,
    enrollment: Arc<TerminalEnrollment>,
}

impl TerminalTarget {
    fn new(
        (alias, endpoint, expected_node): (String, String, String),
        enrollment: Arc<TerminalEnrollment>,
    ) -> Result<Self, String> {
        let pin = enrollment
            .pins
            .lines()
            .map(str::trim)
            .filter_map(|line| line.split_once('|'))
            .find_map(|(node, key)| (node.trim() == expected_node).then(|| key.trim()))
            .ok_or("selected host has no pinned key in the enrolled profile")?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": alias,
                "server_node_id": expected_node,
                "server_public_key_hex": pin,
                "onion": endpoint,
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;
        if node_key_fingerprint(profile.public_key()).is_none() {
            return Err("selected host has an invalid pinned key".into());
        }
        Ok(Self {
            profile,
            enrollment,
        })
    }

    async fn connect(&self) -> Result<TerminalConnection, String> {
        self.enrollment.require_same_identity()?;
        let connection = Box::pin(
            self.enrollment
                .connector
                .connect_terminal(&self.profile, &ConnectCancellation::new()),
        )
        .await
        .map_err(|error| format!("{}: {error}", self.profile.label()))?;
        self.enrollment.require_same_identity()?;
        Ok(connection)
    }
}

impl TerminalSource for TerminalTarget {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalConnection, String>> + Send + '_>> {
        Box::pin(TerminalTarget::connect(self))
    }
}

/// The TUI's windows share this enrolled profile and its retained Tor runtime.
pub(crate) struct WorkspaceSources {
    home: PathBuf,
    local_profile: String,
    enrollment: OnceCell<Arc<TerminalEnrollment>>,
}

impl WorkspaceSources {
    pub(crate) fn new(home: PathBuf) -> Self {
        let local_profile = harw_home::active_profile_name(&home);
        Self {
            home,
            local_profile,
            enrollment: OnceCell::new(),
        }
    }

    async fn target(&self, alias: &str) -> Result<TerminalTarget, String> {
        let target = require_onion(resolve_target(&AttachArgs {
            host: Some(alias.into()),
            socket: None,
            session: None,
        })?)?;
        if harw_home::active_profile_name(&self.home) != self.local_profile {
            return Err("the active enrollment changed after this terminal client started".into());
        }
        let enrollment = self
            .enrollment
            .get_or_try_init(|| async {
                TerminalEnrollment::load(self.home.clone(), self.local_profile.clone())
                    .await
                    .map(Arc::new)
            })
            .await?;
        TerminalTarget::new(target, enrollment.clone())
    }
}

impl TerminalConnectionFactory for WorkspaceSources {
    fn select<'a>(
        &'a self,
        alias: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TerminalSource>, String>> + Send + 'a>> {
        Box::pin(async move {
            self.target(alias)
                .await
                .map(|target| Box::new(target) as Box<dyn TerminalSource>)
        })
    }
}

fn read_pins(directory: &Path) -> Result<String, String> {
    crate::session_serve_remote::read_private_peer_pins(directory)
        .map_err(|_| "private enrolled-profile peer pins are unavailable".into())
}

fn require_onion(target: Target) -> Result<(String, String, String), String> {
    let Target::Node {
        alias,
        endpoint,
        expected_node,
        route: NodeRoute::OnionOnly,
    } = target
    else {
        return Err("terminal commands require an explicitly pinned Onion host alias".into());
    };
    Ok((alias, endpoint, expected_node))
}

pub(crate) fn run(args: &TerminalArgs, home_override: Option<PathBuf>) -> Result<(), String> {
    if args.action.is_interactive() {
        remote_terminal::local_size().map_err(|error| error.to_string())?;
    }
    let home = crate::home::resolve_home(home_override)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let target = WorkspaceSources::new(home).target(&args.host).await?;
        let mut connection = target.connect().await?;
        match &args.action {
            TerminalAction::List { request_id } => {
                list(&target, &mut connection, request_id.as_deref()).await
            }
            TerminalAction::Open { execution_profile } => {
                open(&target, connection, execution_profile).await
            }
            TerminalAction::Attach {
                terminal,
                output_offset,
            } => {
                connection
                    .begin_attach(terminal, *output_offset)
                    .await
                    .map_err(display_error)?;
                match connection.next_event().await.map_err(display_error)? {
                    TerminalEvent::Attached(session) => {
                        interactive(&target, &mut connection, session, *output_offset).await
                    }
                    TerminalEvent::Refused(code) => Err(code.to_string()),
                    _ => Err("unexpected attach reply".into()),
                }
            }
            TerminalAction::Status { terminal } | TerminalAction::Close { terminal } => {
                if matches!(&args.action, TerminalAction::Close { .. }) {
                    connection
                        .begin_close(terminal)
                        .await
                        .map_err(display_error)?;
                } else {
                    connection
                        .begin_status(terminal)
                        .await
                        .map_err(display_error)?;
                }
                match connection.next_event().await.map_err(display_error)? {
                    TerminalEvent::Status(session) => {
                        print_session(&target, &session);
                        Ok(())
                    }
                    TerminalEvent::Refused(code) => Err(code.to_string()),
                    _ => Err("unexpected terminal status reply".into()),
                }
            }
        }
    })
}

async fn listed(connection: &mut TerminalConnection) -> Result<Vec<TerminalSnapshot>, String> {
    connection.begin_list().await.map_err(display_error)?;
    match connection.next_event().await.map_err(display_error)? {
        TerminalEvent::Listed(sessions) => Ok(sessions),
        TerminalEvent::Refused(code) => Err(code.to_string()),
        _ => Err("unexpected terminal list reply".into()),
    }
}

async fn list(
    target: &TerminalTarget,
    connection: &mut TerminalConnection,
    request: Option<&str>,
) -> Result<(), String> {
    let sessions = listed(connection).await?;
    if let Some(request) = request {
        if let Some(session) = sessions
            .iter()
            .find(|session| session.open_request_id == request)
        {
            print_session(target, session);
        } else {
            println!(
                "{}: no visible receipt for {request}; Open outcome remains unknown",
                target.profile.label()
            );
        }
    } else {
        for profile in connection.profiles() {
            println!(
                "{}\tprofile={}\taccount={}",
                target.profile.label(),
                profile.id,
                profile.account
            );
        }
        for session in sessions {
            print_session(target, &session);
        }
    }
    Ok(())
}

async fn open(
    target: &TerminalTarget,
    mut connection: TerminalConnection,
    profile: &str,
) -> Result<(), String> {
    let size = remote_terminal::local_size().map_err(|error| error.to_string())?;
    let mut intent = OpenIntent::new(profile, size).map_err(display_error)?;
    publish_open_intent(
        &mut io::stderr().lock(),
        target.profile.label(),
        target.profile.node_id().as_str(),
        &target.enrollment.local_profile,
        profile,
        intent.request_id(),
    )
    .map_err(|error| format!("could not publish terminal Open request ID: {error}"))?;
    let event = match connection.begin_open(&mut intent).await {
        Ok(()) => connection.next_event().await,
        Err(error) => Err(error),
    };
    match event {
        Ok(TerminalEvent::Opened(session)) => {
            interactive(target, &mut connection, session, 0).await
        }
        Ok(TerminalEvent::OpenReceipt(session)) => {
            print_session(target, &session);
            Ok(())
        }
        Ok(TerminalEvent::Refused(code)) => Err(code.to_string()),
        Ok(_) => Err("unexpected terminal open reply".into()),
        Err(error @ TerminalError::OutcomeUnknown(_)) => {
            drop(connection);
            let request_id = intent.request_id();
            Ok(match target.connect().await {
                Ok(mut fresh) => match listed(&mut fresh).await {
                    Ok(sessions) => match intent.reconcile(&sessions) {
                        Some(session) => print_session(target, session),
                        None => {
                            return Err(format!(
                                "{error} (Open request {request_id}; receipt absent from bounded List)"
                            ));
                        }
                    },
                    Err(reconcile) => {
                        return Err(format!(
                            "{error} (Open request {request_id}; List: {reconcile})"
                        ));
                    }
                },
                Err(reconcile) => {
                    return Err(format!(
                        "{error} (Open request {request_id}; reconciliation: {reconcile})"
                    ));
                }
            })
        }
        Err(error) => Err(error.to_string()),
    }
}

fn publish_open_intent(
    output: &mut impl io::Write,
    alias: &str,
    node: &str,
    enrollment: &str,
    profile: &str,
    request: &str,
) -> io::Result<()> {
    writeln!(
        output,
        "Terminal Open request {request} on host {alias} ({node}) as local profile {enrollment}, execution profile {profile}",
    )?;
    output.flush()
}

async fn interactive(
    target: &TerminalTarget,
    connection: &mut TerminalConnection,
    session: TerminalSnapshot,
    mut offset: u64,
) -> Result<(), String> {
    let account = connection
        .profiles()
        .iter()
        .find(|profile| profile.id == session.profile)
        .map(|profile| profile.account.as_str())
        .ok_or("selected terminal account is unavailable")?;
    let caption = format!(
        "{} / {} · {}@{}",
        target.profile.label(),
        connection.authenticated_node().as_str(),
        account,
        session.profile
    );
    match remote_terminal::run(connection, &session, &caption, &mut offset).await {
        Ok(outcome) => {
            print_session(target, &outcome.snapshot);
            println!("applied_output_offset={offset}");
            if outcome.unconfirmed_input {
                eprintln!("Pending terminal input has no confirmed outcome.");
            }
            Ok(())
        }
        Err(error) => Err(format!(
            "{error}; terminal={}:{} applied_output_offset={offset}",
            session.handle.id, session.handle.epoch
        )),
    }
}

fn print_session(target: &TerminalTarget, session: &TerminalSnapshot) {
    println!(
        "{}\t{}:{}\tprofile={}\t{:?}\trequest={}\toutput={}..{}\texit={:?}\tsignal={:?}",
        target.profile.label(),
        session.handle.id,
        session.handle.epoch,
        session.profile,
        session.state,
        session.open_request_id,
        session.output_start,
        session.output_end,
        session.exit_code,
        session.signal,
    );
}

fn display_error(error: TerminalError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_request_identity_is_flushed_to_the_operator() -> io::Result<()> {
        let mut output = io::BufWriter::new(Vec::new());
        let request = "11111111111111111111111111111111";
        publish_open_intent(&mut output, "lab", "lab-node", "local", "ops", request)?;
        let visible = String::from_utf8_lossy(output.get_ref());
        assert!(visible.contains(request));
        assert!(
            visible.contains("host lab (lab-node) as local profile local, execution profile ops")
        );
        assert!(output.buffer().is_empty());
        Ok(())
    }

    #[test]
    fn direct_and_unix_targets_cannot_connect_to_terminal() {
        assert!(require_onion(Target::Unix("/tmp/test.sock".into())).is_err());
        assert!(
            require_onion(Target::Node {
                alias: "lab".into(),
                endpoint: "127.0.0.1:8080".into(),
                expected_node: "node".into(),
                route: NodeRoute::DirectOptIn
            })
            .is_err()
        );
    }
}
