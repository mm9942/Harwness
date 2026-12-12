//! Shared CLI flow for authenticated remote terminals.

use std::io::{self, Write as _};
use std::path::PathBuf;

use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalError, TerminalEvent, TerminalSnapshot,
};
use harw_session_remote::ConnectionProfile;
use harw_tui::app::remote_terminal;

use crate::cli::{TerminalAction, TerminalArgs};

use super::backend::TerminalTarget;
use super::open_receipts::{Binding, Caller, Record, Store, TerminalOpenRequest, store_error};
use super::resolve_terminal_alias;

pub(super) struct ReceiptIdentity {
    pub(super) home: PathBuf,
    pub(super) caller: Caller,
    pub(super) managed_enrollment: Option<String>,
}

impl ReceiptIdentity {
    fn binding(&self, profile: &ConnectionProfile, endpoint: String) -> Binding {
        Binding {
            alias: profile.label().to_owned(),
            endpoint,
            node: profile.node_id().as_str().to_owned(),
            pin: digest(profile.public_key()),
            caller: self.caller.clone(),
        }
    }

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

async fn lookup_saved(
    target: &TerminalTarget,
    identity: &ReceiptIdentity,
    receipt: &Record,
) -> Result<bool, String> {
    receipt.require_binding(&identity.binding(target.profile(), receipt.binding.endpoint.clone()))?;
    let mut connection = target.connect_saved(identity, receipt).await?;
    receipt.require_binding(&identity.binding(target.profile(), target.route_binding(identity, &connection)?))?;
    if !receipt.permits_profile(connection.profiles()) {
        return Err("The saved execution profile and account are no longer granted.".into());
    }
    let sessions = listed(&mut connection).await?;
    let current = target.receipt_identity().await?;
    let binding = current.binding(target.profile(), target.route_binding(&current, &connection)?);
    receipt.require_binding(&binding)?;
    if let Some(session) = sessions.iter().find(|row| receipt.matches_snapshot(row)) {
        confirm_receipt(&current, &receipt.request_id, &binding);
        print_session(target, session);
        return Ok(true);
    }
    println!("{}: no visible receipt for {}; the bounded List is inconclusive",
        target.profile().label(), receipt.request_id);
    Ok(false)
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
                lookup_saved(&target, &identity, &receipt).await?;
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
                target.profile().label()
            );
        }
    } else {
        for profile in connection.profiles() {
            println!(
                "{}\tprofile={}\taccount={}",
                target.profile().label(),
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
    let binding = identity.binding(target.profile(), target.route_binding(&identity, &connection)?);
    let request = TerminalOpenRequest {
        request_id: intent.request_id().to_owned(), profile: profile.to_owned(), account, size,
    };
    let receipt = Record::new(binding.clone(), &request);
    identity.store(true)?.ok_or("Could not create the terminal receipt journal")?
        .reserve(&receipt).map_err(store_error)?;
    {
        let mut output = io::stderr().lock();
        writeln!(output, "Terminal Open request {} on host {} as local profile {}",
            request.request_id, target.profile().label(), identity.caller.profile)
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
            match lookup_saved(target, &identity, &receipt).await {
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
        target.profile().label(),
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
        target.profile().label(),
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
