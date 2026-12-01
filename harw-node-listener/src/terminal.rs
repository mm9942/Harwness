//! The terminal route has its own Onion admission and WebSocket limits.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::{owner_process_channel_binding_of, peer_of};
use harw_protocol::terminal::{
    MAX_TERMINAL_BINARY_BYTES, MAX_TERMINAL_CONTROL_BYTES, TERMINAL_FEATURE, TERMINAL_WS_PATH,
    TERMINAL_WS_SUBPROTOCOL, TerminalBlock, TerminalClientControl as Client,
    TerminalErrorCode as Refusal, TerminalServerControl as Server,
};
use harw_session_host::ConnectionId;
use harw_session_ws::upgrade;
use harw_terminal::{
    TerminalAccess, TerminalAttachment, TerminalIdentity, TerminalOutput, TerminalService,
    TerminalSocketPermit,
};
use harw_types::{AuthStrength, PermissionTier, PrincipalKind, TrustZone};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{interval, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::{ClientStreamScope, LiveGuard, OnionIngress, UpgradeHandler, status};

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
        onion: Arc<OnionIngress>,
        scope: Arc<ClientStreamScope>,
        request: Request<B>,
    ) -> Response<Full<Bytes>> {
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
            || requires_owner && identity.principal.tier() != PermissionTier::Owner
            || identity.agent.is_some()
            || identity.zone != TrustZone::Remote
            || identity.strength != AuthStrength::MutualTls
        {
            return status(StatusCode::FORBIDDEN, "");
        }
        if let Err(error) =
            upgrade::validate_upgrade_for(&request, TERMINAL_WS_PATH, TERMINAL_WS_SUBPROTOCOL)
        {
            return upgrade::rejection_response(&error);
        }
        let Ok(port) = handler.host.connect(identity) else {
            return status(StatusCode::FORBIDDEN, "");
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
        let mapper = Arc::clone(&handler.mapper);
        let revoked = closed.clone();
        let carrier = scope.clone();
        let host = Arc::clone(&handler.host);
        let current_host = Arc::clone(&host);
        let (release_gate, owner_connection) = if requires_owner {
            let (gate, connection) = crate::owner_execution::gate(
                Arc::clone(&host), port.identity().clone(), Arc::clone(&mapper),
                scope.clone(), closed.clone(), |mapper, identity| mapper.terminal_identity_current(identity),
            );
            (Some(gate), Some(connection))
        } else {
            (None, None)
        };
        // The mapper rereads enrollment and matches the original tier and key.
        let current = Arc::new(move || {
            !*revoked.borrow()
                && carrier.current()
                && port.identity_is_current()
                && (!requires_owner || (port.identity().principal.tier() == PermissionTier::Owner
                    && !current_host.is_draining()))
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
            let access = if let Some(gate) = release_gate {
                service.access_with_owner_gate(terminal_identity, current, gate)?
            } else {
                service.access(terminal_identity, current)?
            };
            let slot = access.reserve_socket()?;
            Ok((access, slot))
        })
        .await
        {
            Ok(admitted) => admitted,
            Err(Refusal::Denied) => return status(StatusCode::FORBIDDEN, ""),
            Err(_) => return status(StatusCode::SERVICE_UNAVAILABLE, ""),
        };
        if !scope.current() || handler.host.is_draining() || !onion.is_client() {
            return status(StatusCode::SERVICE_UNAVAILABLE, "");
        }
        #[cfg(feature = "onion-rollover")]
        let publication = scope.clone();
        let config = WebSocketConfig::default()
            .read_buffer_size(MAX_TERMINAL_BINARY_BYTES)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_TERMINAL_BINARY_BYTES + 1024)
            .max_message_size(Some(MAX_TERMINAL_BINARY_BYTES))
            .max_frame_size(Some(MAX_TERMINAL_BINARY_BYTES));
        match upgrade::upgrade_server_for(
            request,
            config,
            TERMINAL_WS_PATH,
            TERMINAL_WS_SUBPROTOCOL,
            move |socket| async move {
                let _guard = guard;
                let _owner_connection = owner_connection;
                let available = || scope.current() && !host.is_draining() && onion.is_client();
                tokio::select! {
                    biased;
                    () = scope.retired() => {}
                    () = run(socket, access, closed, slot, available) => {}
                }
            },
        ) {
            Ok(response) => {
                #[cfg(feature = "onion-rollover")]
                let response = publication.publication_headers(response);
                response.map(|_| Full::new(Bytes::new()))
            }
            Err(error) => upgrade::rejection_response(&error),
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

struct Attachment {
    terminal: Arc<TerminalAttachment>,
    output: u64,
}

async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    access: TerminalAccess,
    mut closed: watch::Receiver<bool>,
    mut slot: TerminalSocketPermit,
    available: impl Fn() -> bool,
) {
    let negotiated = tokio::select! {
        biased;
        _ = closed.changed() => return,
        inbound = timeout(HELLO_TIMEOUT, socket.next()) => match inbound {
            Ok(Some(Ok(Message::Text(text)))) => match Client::decode(text.as_bytes()) {
                Ok(Client::Hello { feature }) => feature == TERMINAL_FEATURE,
                _ => false,
            },
            _ => false,
        }
    };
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
    match blocking(move || current.ready()).await {
        Ok((profiles, limits)) => {
            if !send_control(
                &mut socket,
                Server::Ready {
                    feature: TERMINAL_FEATURE.into(),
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
    let mut attached = None;
    let mut turn = interval(OUTPUT_TURN);
    turn.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_grants = interval(IDLE_GRANT_TURN);
    idle_grants.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if !available() {
            send_control(
                &mut socket,
                Server::Error {
                    code: Refusal::Unavailable,
                },
            )
            .await;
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
        tokio::select! {
            change = closed.changed() => if change.is_err() { return },
            _ = idle_grants.tick(), if attached.is_none() => {
                slot = match blocking(move || slot.revalidate()).await {
                    Ok(active) => active,
                    Err(code) => {
                        send_control(&mut socket, Server::Error { code }).await;
                        return;
                    }
                };
            }
            inbound = socket.next() => {
                let Some(Ok(message)) = inbound else { return };
                if !available() {
                    send_control(&mut socket, Server::Error { code: Refusal::Unavailable }).await;
                    return;
                }
                let response = match message {
                    Message::Text(text) => match Client::decode(text.as_bytes()) {
                        Ok(control @ Client::Open { .. }) if access.requires_owner() => {
                            let Some(result) = open_while_current(
                                &mut socket, &mut closed, access.clone(), &mut attached, control,
                            ).await else { return };
                            result
                        }
                        Ok(control) => dispatch(access.clone(), &mut attached, control).await,
                        Err(_) => Err(Refusal::Invalid),
                    },
                    Message::Binary(bytes) => input(&attached, &bytes).await,
                    Message::Ping(_) | Message::Pong(_) => {
                        if !matches!(timeout(WRITE_TIMEOUT, socket.flush()).await, Ok(Ok(()))) { return }
                        continue;
                    }
                    _ => return,
                };
                let response = response.unwrap_or_else(|code| Server::Error { code });
                let fatal = matches!(response, Server::Error { code: Refusal::Denied });
                if !send_control(&mut socket, response).await || fatal { return }
            }
            _ = turn.tick(), if attached.is_some() => {
                let Some(writer) = attached.as_mut() else { continue };
                let terminal = Arc::clone(&writer.terminal);
                let offset = writer.output;
                match blocking(move || terminal.output(offset)).await {
                    Ok(TerminalOutput::Pending) => {},
                    Ok(TerminalOutput::Block(block)) => {
                        let Ok(bytes) = block.encode() else { return };
                        if !send(&mut socket, Message::Binary(bytes.into())).await { return }
                        writer.output = block.offset + block.bytes.len() as u64;
                    }
                    Ok(TerminalOutput::Gap { from, to }) => {
                        if !send_control(&mut socket, Server::OutputGap { from, to }).await { return }
                        writer.output = to;
                    }
                    Ok(TerminalOutput::State(session)) => {
                        if !send_control(&mut socket, Server::Status { session }).await { return }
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

async fn open_while_current<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    control: Client,
) -> Option<Result<Server, Refusal>> {
    // Keep observing the upgraded transport while the launch is staged.
    // A confirmed shell then follows the ordinary detach and reattach path.
    let opened = dispatch(access, attached, control);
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
) -> Result<Server, Refusal> {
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
            if attached.is_some() {
                return Err(Refusal::Busy);
            }
            let (terminal, session) =
                blocking(move || access.open(&request_id, &profile, size)).await?;
            let Some(terminal) = terminal else {
                return Ok(Server::Status { session });
            };
            *attached = Some(Attachment {
                terminal: Arc::new(terminal),
                output: 0,
            });
            Ok(Server::Opened { session })
        }
        Client::Attach {
            handle,
            output_offset,
        } => {
            if attached.is_some() {
                return Err(Refusal::Busy);
            }
            let (terminal, session) =
                blocking(move || access.attach(&handle, output_offset)).await?;
            *attached = Some(Attachment {
                terminal: Arc::new(terminal),
                output: output_offset,
            });
            Ok(Server::Attached { session })
        }
        Client::Resize { size } => {
            let terminal = Arc::clone(&attached.as_ref().ok_or(Refusal::Invalid)?.terminal);
            blocking(move || terminal.resize(size))
                .await
                .map(|size| Server::Resized { size })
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
