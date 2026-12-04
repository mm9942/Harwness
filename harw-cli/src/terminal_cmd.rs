//! Composition of terminal CLI commands with the selected enrolled profile.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_transport::{TranscriptWrappedVerifier, node_key_fingerprint};
use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalError, TerminalEvent, TerminalSnapshot,
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile, OnionClientConfig, OnionConnector,
};
use harw_tui::app::remote_terminal;

use crate::attach_cmd::{NodeRoute, Target, load_node_identity_for_profile, resolve_target};
use crate::cli::{AttachArgs, TerminalAction, TerminalArgs};

mod open_receipts;
use open_receipts::{Binding, Caller, Record, Store, TerminalOpenRequest, store_error};

struct ReceiptIdentity {
    home: PathBuf,
    caller: Caller,
    managed_enrollment: Option<String>,
}

struct TerminalTarget {
    profile: ConnectionProfile,
    carrier: TerminalCarrier,
}

enum TerminalCarrier {
    Pinned {
        home: PathBuf,
        local_profile: String,
        pin_directory: PathBuf,
        pins: String,
        connector: OnionConnector,
        caller: Caller,
        route_digest: String,
    },
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Managed(crate::attach_cmd::ManagedTarget),
}

impl TerminalTarget {
    async fn new(target: Target, home: PathBuf) -> Result<Self, String> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(managed) = crate::attach_cmd::managed_terminal_target(&target, home.clone()).await? {
            return Ok(Self {
                profile: managed.profile().clone(),
                carrier: TerminalCarrier::Managed(managed),
            });
        }
        let (alias, endpoint, expected_node) = require_onion(target)?;
        let route_digest = digest(endpoint.as_bytes());
        crate::attach_cmd::require_unmanaged_alias(&home, &alias)?;
        let local_profile = harw_home::active_profile_name(&home);
        let pin_directory =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &local_profile)?;
        let pins = read_pins(&pin_directory)?;
        let pin = pins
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
        let local = load_node_identity_for_profile(&home, &local_profile).await?;
        let caller = terminal_caller(&local_profile, &local);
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
            profile,
            carrier: TerminalCarrier::Pinned {
                home,
                local_profile,
                pin_directory,
                pins,
                connector,
                caller,
                route_digest,
            },
        })
    }

    fn require_same_identity(&self) -> Result<(), String> {
        match &self.carrier {
            TerminalCarrier::Pinned { home, local_profile, pin_directory, pins, .. } => {
                crate::attach_cmd::require_unmanaged_alias(home, self.profile.label())?;
                if harw_home::active_profile_name(home).as_str() != local_profile
                    || &read_pins(pin_directory)? != pins
                {
                    return Err(
                        "enrolled profile or peer pins changed during the terminal operation".into(),
                    );
                }
                Ok(())
            }
            #[cfg(all(target_os = "linux", feature = "onion"))]
            TerminalCarrier::Managed(managed) => managed.verify_profile(),
        }
    }

    async fn connect(&self) -> Result<TerminalConnection, String> {
        self.connect_at(None).await
    }

    async fn connect_at(&self, expected_record: Option<[u8; 32]>) -> Result<TerminalConnection, String> {
        self.require_same_identity()?;
        let result = match &self.carrier {
            TerminalCarrier::Pinned { connector, .. } => {
                if expected_record.is_some() {
                    return Err("A managed receipt cannot use an unmanaged terminal route".into());
                }
                Box::pin(connector.connect_terminal(&self.profile, &ConnectCancellation::new()))
                    .await.map_err(|error| error.to_string())
            }
            #[cfg(all(target_os = "linux", feature = "onion"))]
            TerminalCarrier::Managed(managed) => match expected_record {
                Some(record) => managed.connect_terminal_at(Some(record)).await,
                None => managed.connect_terminal().await,
            },
        };
        let connection = result.map_err(|error| format!("{}: {error}", self.profile.label()))?;
        self.require_same_identity()?;
        Ok(connection)
    }

    async fn receipt_identity(&self) -> Result<ReceiptIdentity, String> {
        self.require_same_identity()?;
        let identity = match &self.carrier {
            TerminalCarrier::Pinned { home, local_profile, caller, route_digest, .. } => {
                let local = load_node_identity_for_profile(home, local_profile).await?;
                let (alias, endpoint, node) = require_onion(resolve_terminal_alias(self.profile.label())?)?;
                if terminal_caller(local_profile, &local) != *caller || alias != self.profile.label()
                    || node != self.profile.node_id().as_str() || digest(endpoint.as_bytes()) != *route_digest
                {
                    return Err("The pinned terminal receipt's route or caller changed".into());
                }
                ReceiptIdentity { home: home.clone(), caller: caller.clone(), managed_enrollment: None }
            }
            #[cfg(all(target_os = "linux", feature = "onion"))]
            TerminalCarrier::Managed(managed) => {
                let (home, profile, node, pin, enrollment) = managed.terminal_receipt_identity().await?;
                ReceiptIdentity { home, caller: Caller { profile, node, pin }, managed_enrollment: Some(enrollment) }
            }
        };
        self.require_same_identity()?;
        Ok(identity)
    }

    fn binding(&self, identity: &ReceiptIdentity, endpoint: String) -> Binding {
        Binding {
            alias: self.profile.label().to_owned(), endpoint, node: self.profile.node_id().as_str().to_owned(),
            pin: digest(self.profile.public_key()), caller: identity.caller.clone(),
        }
    }

    fn route_binding(&self, identity: &ReceiptIdentity, connection: &TerminalConnection) -> Result<String, String> {
        if connection.route_retired() || connection.authenticated_node() != self.profile.node_id() {
            return Err("The authenticated terminal route retired or changed identity".into());
        }
        match (&identity.managed_enrollment, connection.managed_route_record()) {
            (Some(enrollment), Some(record)) => Ok(format!("managed:{enrollment}:{}", blake3::Hash::from_bytes(record).to_hex())),
            (None, None) => self.pinned_route_binding(),
            _ => Err("The terminal receipt's transport changed".into()),
        }
    }

    fn pinned_route_binding(&self) -> Result<String, String> {
        match &self.carrier {
            TerminalCarrier::Pinned { route_digest, .. } => Ok(route_digest.clone()),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            TerminalCarrier::Managed(_) => Err("A managed receipt cannot use an unmanaged terminal route".into()),
        }
    }

    fn expected_record(&self, identity: &ReceiptIdentity, receipt: &Record) -> Result<Option<[u8; 32]>, String> {
        match &identity.managed_enrollment {
            Some(enrollment) => {
                let prefix = format!("managed:{enrollment}:");
                let record = receipt.binding.endpoint.strip_prefix(&prefix)
                    .and_then(|value| blake3::Hash::from_hex(value).ok())
                    .ok_or("The saved terminal Open is bound to another managed route")?;
                Ok(Some(*record.as_bytes()))
            }
            None if receipt.binding.endpoint == self.pinned_route_binding()? => Ok(None),
            None => Err("The saved terminal Open is bound to another pinned route".into()),
        }
    }

    async fn lookup_saved(&self, identity: &ReceiptIdentity, receipt: &Record) -> Result<bool, String> {
        receipt.require_binding(&self.binding(identity, receipt.binding.endpoint.clone()))?;
        let expected = self.expected_record(identity, receipt)?;
        let mut connection = self.connect_at(expected).await?;
        receipt.require_binding(&self.binding(identity, self.route_binding(identity, &connection)?))?;
        if !receipt.permits_profile(connection.profiles()) {
            return Err("The saved execution profile and account are no longer granted.".into());
        }
        let sessions = listed(&mut connection).await?;
        let current = self.receipt_identity().await?;
        let binding = self.binding(&current, self.route_binding(&current, &connection)?);
        receipt.require_binding(&binding)?;
        if let Some(session) = sessions.iter().find(|row| receipt.matches_snapshot(row)) {
            confirm_receipt(&current, &receipt.request_id, &binding);
            print_session(self, session);
            return Ok(true);
        }
        println!("{}: no visible receipt for {}; the bounded List is inconclusive",
            self.profile.label(), receipt.request_id);
        Ok(false)
    }
}

impl ReceiptIdentity {
    fn store(&self, create: bool) -> Result<Option<Store>, String> {
        Store::open(&self.home, &self.caller.profile, create).map_err(store_error)
    }

    fn saved_request(&self, id: &str) -> Result<Option<Record>, String> {
        let Some(store) = self.store(false)? else { return Ok(None); };
        match store.get(id) {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }
}

fn terminal_caller(profile: &str, local: &harw_node_transport::LocalNode) -> Caller {
    Caller { profile: profile.to_owned(), node: local.node_id().as_str().to_owned(), pin: digest(&local.identity.public_key) }
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn confirm_receipt(identity: &ReceiptIdentity, id: &str, binding: &Binding) {
    let result = identity.store(false).and_then(|store| {
        store.ok_or_else(|| "Terminal receipt journal disappeared".to_owned())?.confirm(id, binding)
    });
    if let Err(error) = result {
        eprintln!("Open {id}: local receipt confirmation could not be saved ({error}).");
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

fn resolve_terminal_alias(alias: &str) -> Result<Target, String> {
    resolve_target(&AttachArgs {
        host: Some(alias.to_owned()),
        socket: None,
        session: None,
        rollover_preflight: false,
        rollover_recover: None,
    })
}

pub(crate) fn run(args: &TerminalArgs, home_override: Option<PathBuf>) -> Result<(), String> {
    let target = resolve_terminal_alias(&args.host)?;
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
        let target = TerminalTarget::new(target, home).await?;
        if let TerminalAction::List { request_id: Some(id) } = &args.action {
            let identity = target.receipt_identity().await?;
            if let Some(receipt) = identity.saved_request(id)? {
                target.lookup_saved(&identity, &receipt).await?;
                return Ok(());
            }
        }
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
    let account = connection.profiles().iter().find(|entry| entry.id == profile)
        .ok_or("Terminal grant refused for the selected execution profile.")?.account.clone();
    let identity = target.receipt_identity().await?;
    let binding = target.binding(&identity, target.route_binding(&identity, &connection)?);
    let request = TerminalOpenRequest {
        request_id: intent.request_id().to_owned(), profile: profile.to_owned(), account, size,
    };
    let receipt = Record::new(binding.clone(), &request);
    identity.store(true)?.ok_or("Could not create the terminal receipt journal")?
        .reserve(&receipt).map_err(store_error)?;
    {
        let mut output = io::stderr().lock();
        writeln!(output, "Terminal Open request {} on host {} as local profile {}",
            request.request_id, target.profile.label(), identity.caller.profile)
            .and_then(|()| output.flush())
            .map_err(|error| format!("could not display the saved terminal Open request ID: {error}"))?;
    }
    let event = match connection.begin_open(&mut intent).await {
        Ok(()) => connection.next_event().await,
        Err(error) => Err(error),
    };
    match event {
        Ok(TerminalEvent::Opened(session)) => {
            confirm_receipt(&identity, &request.request_id, &binding);
            interactive(target, &mut connection, session, 0).await
        }
        Ok(TerminalEvent::OpenReceipt(session)) => {
            confirm_receipt(&identity, &request.request_id, &binding);
            print_session(target, &session);
            Ok(())
        }
        Ok(TerminalEvent::Refused(code)) => Err(code.to_string()),
        Ok(_) => Err("unexpected terminal open reply".into()),
        Err(error @ TerminalError::OutcomeUnknown(_)) => {
            drop(connection);
            match target.lookup_saved(&identity, &receipt).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(format!("{error} (saved Open request {} remains unresolved)", request.request_id)),
                Err(lookup) => Err(format!("{error} (saved Open request {}; lookup: {lookup})", request.request_id)),
            }
        }
        Err(error) => Err(error.to_string()),
    }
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
        "{} / {} · {}@{} · Open {}",
        target.profile.label(),
        connection.authenticated_node().as_str(),
        account,
        session.profile,
        session.open_request_id,
    );
    match remote_terminal::run(connection, &session, &caption, &mut offset).await {
        Ok(outcome) => {
            print_session(target, &outcome.snapshot);
            println!("output_offset={offset}");
            if outcome.unconfirmed_input {
                eprintln!("Pending terminal input has no confirmed outcome.");
            }
            Ok(())
        }
        Err(error) => Err(format!(
            "{error}; terminal={}:{} output_offset={offset}",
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
