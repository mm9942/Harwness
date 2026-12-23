//! The terminal route has its own Onion admission and WebSocket limits.

use std::future::{Future, pending};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::{owner_process_channel_binding_of, peer_of};
use harw_protocol::dod::ApplicationEvent;
use harw_protocol::terminal::{
    MAX_TERMINAL_BINARY_BYTES, MAX_TERMINAL_CONTROL_BYTES, TERMINAL_WS_PATH, TerminalBlock,
    TerminalClientControl as Client, TerminalErrorCode as Refusal, TerminalHandle,
    TerminalServerControl as Server, TerminalSnapshot, TerminalState, TerminalVersion,
};
use harw_session_host::{ApplicationAudit, ConnectionId};
use harw_session_ws::upgrade;
use harw_terminal::{
    TerminalAccess, TerminalAttachment, TerminalIdentity, TerminalOutput, TerminalOutputWatch,
    TerminalResizeOutcome, TerminalService, TerminalSocketPermit,
};
use harw_types::{AuthStrength, ContentDigest, PermissionTier, PrincipalKind, TrustZone};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{interval, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::{ClientStreamScope, LiveGuard, UpgradeHandler, status};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_TURN: Duration = Duration::from_millis(25);
const IDLE_GRANT_TURN: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct TerminalRoute {
    service: Arc<TerminalService>,
}

impl TerminalRoute {
    pub(crate) fn new(service: Arc<TerminalService>) -> Self {
        Self { service }
    }

    pub(crate) async fn upgrade<B: Send + 'static>(
        self,
        handler: &UpgradeHandler,
        scope: Arc<ClientStreamScope>,
        request: Request<B>,
    ) -> Response<Full<Bytes>> {
        let Some(onion) = scope.onion.as_ref() else {
            return status(StatusCode::NOT_FOUND, "");
        };
        if !onion.is_client() || !scope.current() || handler.host.is_draining() {
            return status(StatusCode::SERVICE_UNAVAILABLE, "");
        }
        let Ok(peer) = peer_of(&request) else {
            return status(StatusCode::UNAUTHORIZED, "");
        };
        let Some(witness) = owner_process_channel_binding_of(&request) else {
            return status(StatusCode::FORBIDDEN, "");
        };
        if witness.is_dialer() || !witness.is_live() || witness.peer() != &peer {
            return status(StatusCode::FORBIDDEN, "");
        }
        let connection = ConnectionId::next();
        let Ok(identity) = handler.mapper.map(&peer, connection).await else {
            return status(StatusCode::FORBIDDEN, "");
        };
        let requires_owner = self.service.requires_owner();
        let (Some(tenant), Some(device), Some(peer_node), Some(key_fingerprint)) = (
            identity.tenant.clone(),
            identity.device.clone(),
            identity.authenticated_node.clone(),
            identity.authenticated_key_fingerprint,
        ) else {
            return status(StatusCode::FORBIDDEN, "");
        };
        if identity.connection != connection
            || peer_node != peer.node_id
            || key_fingerprint == [0; 32]
            || witness.verified_peer_key_fingerprint() != Some(key_fingerprint)
            || identity.principal.kind() != PrincipalKind::Human
            || (requires_owner && identity.principal.tier() != PermissionTier::Owner)
            || identity.agent.is_some()
            || identity.zone != TrustZone::Remote
            || identity.strength != AuthStrength::MutualTls
        {
            return status(StatusCode::FORBIDDEN, "");
        }
        let newest = [TerminalVersion::V3, TerminalVersion::V2]
            .into_iter()
            .find(|version| {
                upgrade::validate_upgrade_for(&request, TERMINAL_WS_PATH, version.subprotocol())
                    .is_ok()
            });
        let version = if let Some(version) = newest {
            version
        } else {
            if let Err(error) = upgrade::validate_upgrade_for(
                &request,
                TERMINAL_WS_PATH,
                TerminalVersion::V1.subprotocol(),
            ) {
                return upgrade::rejection_response(&error);
            }
            TerminalVersion::V1
        };
        let Some(closed) = handler.live.register_channel(
            connection,
            device.clone(),
            harw_protocol::channel::ClientChannel::Terminal,
        ) else {
            return status(StatusCode::TOO_MANY_REQUESTS, "");
        };
        let guard = LiveGuard {
            live: handler.live.clone(),
            connection,
        };
        let Ok(port) = handler.host.connect(identity) else {
            return status(StatusCode::FORBIDDEN, "");
        };
        let host = Arc::clone(&handler.host);
        let audit = host
            .application_audit(Some(&tenant))
            .for_identity(port.identity());
        let access_host = Arc::clone(&host);
        let mapper = Arc::clone(&handler.mapper);
        let revoked = closed.clone();
        let carrier = Arc::clone(&scope);
        let (release_gate, owner_connection) = if requires_owner {
            let (gate, connection) = crate::owner_execution::gate(
                Arc::clone(&host),
                port.identity().clone(),
                Arc::clone(&mapper),
                Arc::clone(&scope),
                closed.clone(),
                |mapper, identity| mapper.terminal_identity_current(identity),
            );
            (Some(gate), Some(connection))
        } else {
            (None, None)
        };
        let current = Arc::new(move || {
            carrier.current()
                && !access_host.is_draining()
                && port.identity_is_current()
                && (!requires_owner || port.identity().principal.tier() == PermissionTier::Owner)
                && mapper.terminal_identity_current(port.identity())
        });
        let terminal_identity = TerminalIdentity {
            tenant,
            device,
            peer_node,
            key_fingerprint,
            node: self.service.node().clone(),
        };
        let service = self.service;
        let (access, slot) = match blocking(move || {
            if *revoked.borrow() || revoked.has_changed().is_err() {
                return Err(Refusal::Denied);
            }
            let mut access = if let Some(gate) = release_gate {
                service.access_with_owner_gate(terminal_identity, current, gate)?
            } else {
                service.access(terminal_identity, current)?
            };
            let available = access.bind_socket(revoked);
            let permit = access.reserve_socket()?;
            Ok((access, SocketAdmission { permit, available }))
        })
        .await
        {
            Ok(admitted) => admitted,
            Err(Refusal::Denied) => return status(StatusCode::FORBIDDEN, ""),
            Err(_) => return status(StatusCode::SERVICE_UNAVAILABLE, ""),
        };
        let config = WebSocketConfig::default()
            .read_buffer_size(MAX_TERMINAL_BINARY_BYTES)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_TERMINAL_BINARY_BYTES + 1024)
            .max_message_size(Some(MAX_TERMINAL_BINARY_BYTES))
            .max_frame_size(Some(MAX_TERMINAL_BINARY_BYTES));
        if !(slot.available)() {
            return status(StatusCode::SERVICE_UNAVAILABLE, "");
        }
        let carrier = Arc::clone(&scope);
        let response = scope
            .with_terminal_upgrade(|| {
                if host.is_draining()
                    || *closed.borrow()
                    || witness.verified_peer_key_fingerprint() != Some(key_fingerprint)
                {
                    return None;
                }
                Some(upgrade::upgrade_server_for(
                    request,
                    config,
                    TERMINAL_WS_PATH,
                    version.subprotocol(),
                    move |socket| async move {
                        let _guard = guard;
                        let _owner_connection = owner_connection;
                        tokio::select! {
                            biased;
                            () = carrier.current_retired() => {},
                            () = run(socket, access, closed, slot, version, &audit) => {},
                        }
                        audit.record(ApplicationEvent::TerminalChannelEnded);
                    },
                ))
            })
            .flatten();
        match response {
            Some(Ok(response)) => {
                #[cfg(feature = "onion-rollover")]
                let response = scope.publication_headers(response);
                response.map(|_| Full::new(Bytes::new()))
            }
            Some(Err(error)) => upgrade::rejection_response(&error),
            None => status(StatusCode::SERVICE_UNAVAILABLE, ""),
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Refusal::Unavailable)?
}

struct SocketAdmission {
    permit: TerminalSocketPermit,
    available: Arc<dyn Fn() -> bool + Send + Sync>,
}

struct Attachment {
    terminal: Arc<TerminalAttachment>,
    output: u64,
    wake: TerminalOutputWatch,
    // Continue immediately after a block while retaining socket input fairness.
    drain: bool,
}

impl Attachment {
    async fn new(terminal: TerminalAttachment, output: u64) -> Result<Self, Refusal> {
        let terminal = Arc::new(terminal);
        let wake = terminal.watch_output().await?;
        Ok(Self {
            terminal,
            output,
            wake,
            drain: true,
        })
    }
}

enum TerminalTurn<T> {
    Inbound(T),
    Output,
}

async fn next_terminal_turn<T>(
    inbound: impl Future<Output = T>,
    output: impl Future<Output = ()>,
    prefer_output: bool,
) -> TerminalTurn<T> {
    if prefer_output {
        tokio::select! {
            biased;
            () = output => TerminalTurn::Output,
            message = inbound => TerminalTurn::Inbound(message),
        }
    } else {
        tokio::select! {
            biased;
            message = inbound => TerminalTurn::Inbound(message),
            () = output => TerminalTurn::Output,
        }
    }
}

async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    access: TerminalAccess,
    mut closed: watch::Receiver<bool>,
    admission: SocketAdmission,
    version: TerminalVersion,
    audit: &ApplicationAudit,
) {
    let SocketAdmission {
        mut permit,
        available,
    } = admission;
    if !available() {
        return;
    }
    let negotiated = tokio::select! {
        biased;
        _ = closed.changed() => return,
        inbound = timeout(HELLO_TIMEOUT, socket.next()) => match inbound {
            Ok(Some(Ok(Message::Text(text)))) => match Client::decode(text.as_bytes()) {
                Ok(Client::Hello { feature }) => feature == version.feature(),
                _ => false,
            },
            _ => false,
        }
    };
    if !available() {
        return;
    }
    if !negotiated {
        send_control(
            &mut socket,
            Server::Error {
                code: Refusal::Invalid,
            },
        )
        .await;
        return;
    }
    let current = access.clone();
    let ready = blocking(move || current.ready()).await;
    if !available() {
        return;
    }
    match ready {
        Ok((profiles, limits)) => {
            if !send_control(
                &mut socket,
                Server::Ready {
                    feature: version.feature().into(),
                    profiles,
                    limits,
                },
            )
            .await
            {
                return;
            }
        }
        Err(code) => {
            send_control(&mut socket, Server::Error { code }).await;
            return;
        }
    }
    let mut attached: Option<Attachment> = None;
    let mut turn = interval(OUTPUT_TURN);
    turn.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_grants = interval(IDLE_GRANT_TURN);
    idle_grants.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prefer_output = false;
    loop {
        if !available() {
            return;
        }
        if *closed.borrow() {
            send_control(
                &mut socket,
                Server::Error {
                    code: Refusal::Denied,
                },
            )
            .await;
            return;
        }
        let unattached = attached.is_none();
        let io = tokio::select! {
            biased;
            change = closed.changed() => {
                if change.is_err() {
                    return;
                }
                continue;
            }
            _ = idle_grants.tick(), if unattached => {
                let revalidated = blocking(move || permit.revalidate()).await;
                if !available() || *closed.borrow() {
                    return;
                }
                permit = match revalidated {
                    Ok(active) => active,
                    Err(code) => {
                        send_control(&mut socket, Server::Error { code }).await;
                        return;
                    }
                };
                continue;
            }
            io = next_terminal_turn(
                socket.next(),
                async {
                    let Some(writer) = attached.as_mut() else {
                        return pending().await;
                    };
                    if !writer.drain {
                        tokio::select! {
                            _ = writer.wake.ready() => {},
                            _ = turn.tick() => {},
                        }
                    }
                },
                prefer_output,
            ) => io,
        };
        match io {
            TerminalTurn::Inbound(inbound) => {
                let Some(Ok(message)) = inbound else {
                    return;
                };
                if !available() || *closed.borrow() {
                    return;
                }
                // Send the receipt before choosing the PTY output turn. The
                // next read can still win immediately if the echo is pending.
                prefer_output = true;
                let response = match message {
                    Message::Text(text) => match Client::decode(text.as_bytes()) {
                        Ok(control) if access.requires_owner() && opens(&control) => {
                            let Some(result) = open_while_current(
                                &mut socket,
                                &mut closed,
                                access.clone(),
                                &mut attached,
                                control,
                                version,
                                audit,
                            )
                            .await
                            else {
                                return;
                            };
                            result
                        }
                        Ok(control) => {
                            dispatch(access.clone(), &mut attached, control, version, audit).await
                        }
                        Err(_) => Err(Refusal::Invalid),
                    },
                    Message::Binary(bytes) => input(&attached, &bytes).await,
                    Message::Ping(_) | Message::Pong(_) => {
                        if !matches!(timeout(WRITE_TIMEOUT, socket.flush()).await, Ok(Ok(()))) {
                            return;
                        }
                        continue;
                    }
                    _ => return,
                };
                let response = response.unwrap_or_else(|code| Server::Error { code });
                if !available() || *closed.borrow() {
                    return;
                }
                let fatal = matches!(
                    response,
                    Server::Error {
                        code: Refusal::Denied
                    }
                );
                if !send_control(&mut socket, response).await || fatal {
                    return;
                }
            }
            TerminalTurn::Output => {
                if !available() || *closed.borrow() {
                    return;
                }
                let Some(writer) = attached.as_mut() else {
                    continue;
                };
                prefer_output = false;
                writer.drain = false;
                let terminal = Arc::clone(&writer.terminal);
                let offset = writer.output;
                let output = blocking(move || terminal.output(offset)).await;
                if !available() || *closed.borrow() {
                    return;
                }
                match output {
                    Ok(TerminalOutput::Pending) => {}
                    Ok(TerminalOutput::Block(block)) => {
                        let Ok(bytes) = block.encode() else {
                            return;
                        };
                        if !send(&mut socket, Message::Binary(bytes.into())).await {
                            return;
                        }
                        writer.output = block.offset + block.bytes.len() as u64;
                        writer.drain = true;
                    }
                    Ok(TerminalOutput::Gap { from, to }) => {
                        if !send_control(&mut socket, Server::OutputGap { from, to }).await {
                            return;
                        }
                        writer.output = to;
                        writer.drain = true;
                    }
                    Ok(TerminalOutput::State(session)) => {
                        if let Some(event) = output_event(session.state) {
                            // The attachment checked the generation before releasing this state.
                            record_terminal(audit, event, Some(&session.handle), None);
                        }
                        if !send_control(&mut socket, Server::Status { session }).await {
                            return;
                        }
                        attached = None;
                    }
                    Err(code) => {
                        send_control(&mut socket, Server::Error { code }).await;
                        return;
                    }
                }
            }
        }
    }
}

fn output_event(state: TerminalState) -> Option<ApplicationEvent> {
    Some(match state {
        TerminalState::Exited => ApplicationEvent::TerminalExited,
        TerminalState::Revoked => ApplicationEvent::TerminalRevoked,
        TerminalState::Lost => ApplicationEvent::TerminalLost,
        TerminalState::Detached => ApplicationEvent::TerminalDetached,
        TerminalState::Attached | TerminalState::Closing => return None,
    })
}

fn record_terminal(
    audit: &ApplicationAudit,
    event: ApplicationEvent,
    handle: Option<&TerminalHandle>,
    observation: Option<ContentDigest>,
) {
    if !audit.enabled() {
        return;
    }
    if let Some(handle) = handle.filter(|handle| handle.is_valid()) {
        audit.record_terminal(event, handle, observation);
    } else {
        audit.record(event);
    }
}

// Only broker responses carry confirmed handles. A replay returns a durable
// snapshot, which need not refer to an active lease or current generation.
fn confirmed_handle(response: &Result<Server, Refusal>, close: bool) -> Option<&TerminalHandle> {
    let session = match response.as_ref().ok()? {
        Server::Opened { session } | Server::Attached { session }
            if session.state == TerminalState::Attached =>
        {
            session
        }
        Server::Detached { session } if session.state == TerminalState::Detached => session,
        Server::Status { session } if close && session.state == TerminalState::Closing => session,
        _ => return None,
    };
    session.handle.is_valid().then_some(&session.handle)
}

fn start_observation(
    enabled: bool,
    session: &TerminalSnapshot,
    observe: impl FnOnce(&TerminalHandle) -> Option<ContentDigest>,
) -> Option<ContentDigest> {
    if enabled && session.state == TerminalState::Attached && session.handle.is_valid() {
        observe(&session.handle)
    } else {
        None
    }
}

fn terminal_event(response: &Result<Server, Refusal>, close: bool) -> Option<ApplicationEvent> {
    Some(match response {
        Ok(Server::Opened { .. }) => ApplicationEvent::TerminalOpened,
        Ok(Server::Attached { .. }) => ApplicationEvent::TerminalAttached,
        Ok(Server::Detached { .. }) => ApplicationEvent::TerminalDetached,
        Ok(Server::Status { .. }) if close => ApplicationEvent::TerminalCloseAccepted,
        Ok(Server::Status { .. }) => ApplicationEvent::TerminalOpenReplayed,
        Err(_) => ApplicationEvent::TerminalControlRefused,
        _ => return None,
    })
}

/// Every control that can start a shell. The protected launch decision and the
/// lifecycle audit both depend on this one list.
fn opens(control: &Client) -> bool {
    matches!(control, Client::Open { .. } | Client::OpenIn { .. })
}

/// A start folder exists only since v3. Older versions refuse the control.
fn supported(control: &Client, version: TerminalVersion) -> bool {
    !matches!(control, Client::OpenIn { .. }) || version.at_least(TerminalVersion::V3)
}

async fn open_while_current<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    control: Client,
    version: TerminalVersion,
    audit: &ApplicationAudit,
) -> Option<Result<Server, Refusal>> {
    // Keep observing the upgraded transport through the protected launch decision.
    let opened = dispatch(access, attached, control, version, audit);
    tokio::pin!(opened);
    loop {
        tokio::select! {
            biased;
            _ = closed.changed() => return None,
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    if !matches!(timeout(WRITE_TIMEOUT, socket.flush()).await, Ok(Ok(()))) {
                        return None;
                    }
                }
                _ => return None,
            },
            result = &mut opened => return Some(result),
        }
    }
}

async fn dispatch(
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    control: Client,
    version: TerminalVersion,
    audit: &ApplicationAudit,
) -> Result<Server, Refusal> {
    let lifecycle = opens(&control)
        || matches!(
            &control,
            Client::Close { .. } | Client::Attach { .. } | Client::Detach
        );
    let close = matches!(&control, Client::Close { .. });
    let mut observation = None;
    let result = dispatch_control(
        access,
        attached,
        control,
        version,
        lifecycle && audit.enabled(),
        &mut observation,
    )
    .await;
    if lifecycle && let Some(event) = terminal_event(&result, close) {
        record_terminal(audit, event, confirmed_handle(&result, close), observation);
    }
    result
}

async fn dispatch_control(
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    control: Client,
    version: TerminalVersion,
    observe: bool,
    observation: &mut Option<ContentDigest>,
) -> Result<Server, Refusal> {
    if !supported(&control, version) {
        return Err(Refusal::Invalid);
    }
    match control {
        Client::Hello { .. } => Err(Refusal::Invalid),
        Client::List => blocking(move || access.list())
            .await
            .map(|sessions| Server::Listed { sessions }),
        Client::Open {
            request_id,
            profile,
            size,
        } => {
            open_terminal(access, attached, observe, observation, move |access| {
                access.open(&request_id, &profile, size)
            })
            .await
        }
        Client::OpenIn {
            request_id,
            profile,
            size,
            directory,
        } => {
            open_terminal(access, attached, observe, observation, move |access| {
                access.open_in(&request_id, &profile, size, &directory)
            })
            .await
        }
        Client::Attach {
            handle,
            output_offset,
        } => {
            if attached.is_some() {
                return Err(Refusal::Busy);
            }
            let (terminal, session, sample) = blocking(move || {
                let (terminal, session) = access.attach(&handle, output_offset)?;
                let sample = start_observation(observe, &session, |current| {
                    access.session_observation(current)
                });
                Ok((terminal, session, sample))
            })
            .await?;
            *attached = Some(Attachment::new(terminal, output_offset).await?);
            *observation = sample;
            Ok(Server::Attached { session })
        }
        Client::Resize { size } => {
            let terminal = Arc::clone(&attached.as_ref().ok_or(Refusal::Invalid)?.terminal);
            match blocking(move || terminal.resize_with_outcome(size)).await? {
                TerminalResizeOutcome::Applied(size) => Ok(Server::Resized { size }),
                TerminalResizeOutcome::Unchanged(unchanged)
                    if version.at_least(TerminalVersion::V2) =>
                {
                    Ok(Server::ResizeRefused {
                        requested: size,
                        unchanged,
                    })
                }
                TerminalResizeOutcome::Unchanged(_) => Err(Refusal::Unavailable),
            }
        }
        Client::Detach => {
            let terminal = attached.take().ok_or(Refusal::Invalid)?.terminal;
            blocking(move || terminal.detach())
                .await
                .map(|session| Server::Detached { session })
        }
        Client::Close { handle } => blocking(move || access.close(&handle))
            .await
            .map(|session| Server::Status { session }),
        Client::Status { handle } => blocking(move || access.status(&handle))
            .await
            .map(|session| Server::Status { session }),
    }
}

async fn open_terminal(
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    observe: bool,
    observation: &mut Option<ContentDigest>,
    start: impl FnOnce(
        &TerminalAccess,
    ) -> Result<(Option<TerminalAttachment>, TerminalSnapshot), Refusal>
    + Send
    + 'static,
) -> Result<Server, Refusal> {
    if attached.is_some() {
        return Err(Refusal::Busy);
    }
    let (terminal, session, sample) = blocking(move || {
        let (terminal, session) = start(&access)?;
        let sample = start_observation(observe && terminal.is_some(), &session, |handle| {
            access.session_observation(handle)
        });
        Ok((terminal, session, sample))
    })
    .await?;
    let Some(terminal) = terminal else {
        return Ok(Server::Status { session });
    };
    *attached = Some(Attachment::new(terminal, 0).await?);
    *observation = sample;
    Ok(Server::Opened { session })
}

async fn input(attached: &Option<Attachment>, bytes: &[u8]) -> Result<Server, Refusal> {
    let terminal = Arc::clone(&attached.as_ref().ok_or(Refusal::Invalid)?.terminal);
    let block = TerminalBlock::decode(bytes).map_err(|_| Refusal::Invalid)?;
    blocking(move || terminal.input(&block))
        .await
        .map(|offset| Server::InputConsumed { offset })
}

async fn send_control<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    control: Server,
) -> bool {
    let Ok(data) = serde_json::to_string(&control) else {
        return false;
    };
    data.len() <= MAX_TERMINAL_CONTROL_BYTES && send(socket, Message::Text(data.into())).await
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    message: Message,
) -> bool {
    matches!(
        timeout(WRITE_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    fn snapshot() -> TerminalSnapshot {
        use harw_protocol::terminal::TerminalSize;
        TerminalSnapshot {
            handle: TerminalHandle {
                id: "ab".repeat(16),
                epoch: 7,
            },
            profile: "private-profile".into(),
            open_request_id: "cd".repeat(16),
            state: TerminalState::Attached,
            size: TerminalSize { rows: 24, cols: 80 },
            input_offset: 37,
            output_start: 16,
            output_end: 55,
            exit_code: None,
            signal: None,
        }
    }

    #[test]
    fn startup_samples_only_the_newly_confirmed_generation_when_enabled() {
        let mut session = snapshot();
        let calls = std::cell::Cell::new(0);
        let digest = ContentDigest::of(b"synthetic terminal observation");
        let probe = |handle: &TerminalHandle| {
            calls.set(calls.get() + 1);
            assert_eq!(handle.epoch, 7);
            Some(digest)
        };
        assert_eq!(start_observation(false, &session, probe), None);
        assert_eq!(start_observation(true, &session, probe), Some(digest));
        assert_eq!(start_observation(true, &session, |_| None), None);
        let confirmed = Ok(Server::Attached {
            session: session.clone(),
        });
        assert_eq!(confirmed_handle(&confirmed, false), Some(&session.handle));
        session.handle.epoch = 0;
        assert_eq!(start_observation(true, &session, probe), None);
        assert!(
            confirmed_handle(
                &Ok(Server::Opened {
                    session: session.clone()
                }),
                false
            )
            .is_none()
        );
        session.handle.epoch = 7;
        for state in [
            TerminalState::Closing,
            TerminalState::Detached,
            TerminalState::Exited,
            TerminalState::Lost,
            TerminalState::Revoked,
        ] {
            session.state = state;
            assert_eq!(start_observation(true, &session, probe), None);
            assert!(
                confirmed_handle(
                    &Ok(Server::Attached {
                        session: session.clone()
                    }),
                    false
                )
                .is_none()
            );
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn only_confirmed_transitions_carry_handles_without_a_fresh_sample() {
        let mut session = snapshot();
        session.state = TerminalState::Detached;
        let detached = Ok(Server::Detached {
            session: session.clone(),
        });
        assert_eq!(confirmed_handle(&detached, false), Some(&session.handle));
        session.state = TerminalState::Closing;
        let status = Ok(Server::Status {
            session: session.clone(),
        });
        assert_eq!(confirmed_handle(&status, true), Some(&session.handle));
        assert!(confirmed_handle(&status, false).is_none());
        assert!(confirmed_handle(&Err(Refusal::Stale), true).is_none());
        assert_eq!(output_event(TerminalState::Closing), None);
        assert_eq!(output_event(TerminalState::Attached), None);
        assert_eq!(
            output_event(TerminalState::Lost),
            Some(ApplicationEvent::TerminalLost)
        );
    }

    #[test]
    fn lifecycle_observations_distinguish_retries_and_omit_io() {
        let session = snapshot();
        assert_eq!(
            terminal_event(
                &Ok(Server::Opened {
                    session: session.clone()
                }),
                false
            ),
            Some(ApplicationEvent::TerminalOpened),
        );
        let status = Ok(Server::Status { session });
        assert!(confirmed_handle(&status, false).is_none());
        assert!(confirmed_handle(&status, true).is_none());
        assert_eq!(
            terminal_event(&status, false),
            Some(ApplicationEvent::TerminalOpenReplayed)
        );
        assert_eq!(
            terminal_event(&status, true),
            Some(ApplicationEvent::TerminalCloseAccepted)
        );
        assert_eq!(
            terminal_event(&Err(Refusal::Stale), true),
            Some(ApplicationEvent::TerminalControlRefused)
        );
        assert_eq!(
            terminal_event(&Ok(Server::InputConsumed { offset: 37 }), false),
            None
        );
        assert_eq!(
            terminal_event(&Ok(Server::OutputGap { from: 1, to: 8 }), false),
            None
        );
    }

    #[test]
    fn a_start_folder_takes_the_protected_open_path_and_needs_v3() {
        use harw_protocol::terminal::TerminalSize;

        let size = TerminalSize { rows: 24, cols: 80 };
        let handle = snapshot().handle;
        let open = Client::Open {
            request_id: "cd".repeat(16),
            profile: "private-profile".into(),
            size,
        };
        let open_in = Client::OpenIn {
            request_id: "cd".repeat(16),
            profile: "private-profile".into(),
            size,
            directory: "/srv/project".into(),
        };
        let versions = [
            TerminalVersion::V1,
            TerminalVersion::V2,
            TerminalVersion::V3,
        ];
        assert!(opens(&open) && opens(&open_in));
        assert_eq!(
            versions.map(|version| supported(&open_in, version)),
            [false, false, true]
        );
        assert_eq!(versions.map(|version| supported(&open, version)), [true; 3]);
        for control in [
            Client::Hello {
                feature: TerminalVersion::V3.feature().into(),
            },
            Client::List,
            Client::Attach {
                handle: handle.clone(),
                output_offset: 0,
            },
            Client::Resize { size },
            Client::Detach,
            Client::Close {
                handle: handle.clone(),
            },
            Client::Status { handle },
        ] {
            assert!(!opens(&control));
            assert!(supported(&control, TerminalVersion::V1));
        }
        for refusal in [Refusal::DirectoryUnavailable, Refusal::UpdateRequired] {
            assert_eq!(
                terminal_event(&Err(refusal), false),
                Some(ApplicationEvent::TerminalControlRefused)
            );
        }
    }

    #[tokio::test]
    async fn terminal_turn_prefers_the_other_direction_only_if_it_is_ready() {
        assert!(matches!(
            next_terminal_turn(ready(7), ready(()), true).await,
            TerminalTurn::Output,
        ));
        assert!(matches!(
            next_terminal_turn(ready(7), ready(()), false).await,
            TerminalTurn::Inbound(7),
        ));
        assert!(matches!(
            next_terminal_turn(ready(7), pending(), true).await,
            TerminalTurn::Inbound(7),
        ));
        assert!(matches!(
            next_terminal_turn(pending::<()>(), ready(()), false).await,
            TerminalTurn::Output,
        ));
    }
}
