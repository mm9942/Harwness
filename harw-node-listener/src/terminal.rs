//! The terminal route has its own Onion admission and WebSocket limits.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::{owner_process_channel_binding_of, peer_of};
use harw_protocol::terminal::{
    MAX_TERMINAL_BINARY_BYTES, MAX_TERMINAL_CONTROL_BYTES, TERMINAL_WS_PATH, TerminalBlock,
    TerminalClientControl as Client, TerminalErrorCode as Refusal, TerminalServerControl as Server,
    TerminalVersion,
};
use harw_session_host::ConnectionId;
use harw_session_ws::upgrade;
use harw_terminal::{
    TerminalAccess, TerminalAttachment, TerminalIdentity, TerminalOutput, TerminalService,
    TerminalResizeOutcome, TerminalSocketPermit,
};
use harw_types::{AuthStrength, PrincipalKind, TrustZone};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{interval, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::{LiveGuard, OnionIngress, UpgradeHandler, node_ingress_enabled, status};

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
        request: Request<B>,
    ) -> Response<Full<Bytes>> {
        if !onion.publication().is_live() {
            return status(StatusCode::FORBIDDEN, "");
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
            || identity.agent.is_some()
            || identity.zone != TrustZone::Remote
            || identity.strength != AuthStrength::MutualTls
        {
            return status(StatusCode::FORBIDDEN, "");
        }
        let version = if upgrade::validate_upgrade_for(
            &request,
            TERMINAL_WS_PATH,
            TerminalVersion::V2.subprotocol(),
        )
        .is_ok()
        {
            TerminalVersion::V2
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
        let Ok(port) = handler.host.connect(identity) else {
            return status(StatusCode::FORBIDDEN, "");
        };
        let closed = handler.live.register(connection, device.clone());
        let guard = LiveGuard {
            live: handler.live.clone(),
            connection,
        };
        let host = Arc::clone(&handler.host);
        let mapper = Arc::clone(&handler.mapper);
        let revoked = closed.clone();
        let current = Arc::new(move || {
            onion.publication().is_live()
                && !*revoked.borrow()
                && !host.is_draining()
                && node_ingress_enabled(&host)
                && port.identity_is_current()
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
            let access = service.access(terminal_identity, current)?;
            let slot = access.reserve_socket()?;
            Ok((access, slot))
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
        match upgrade::upgrade_server_for(
            request,
            config,
            TERMINAL_WS_PATH,
            version.subprotocol(),
            move |socket| async move {
                let _guard = guard;
                run(socket, access, closed, slot, version).await;
            },
        ) {
            Ok(response) => response.map(|_| Full::new(Bytes::new())),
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
    version: TerminalVersion,
) {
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
    let mut attached = None;
    let mut turn = interval(OUTPUT_TURN);
    turn.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_grants = interval(IDLE_GRANT_TURN);
    idle_grants.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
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
                let response = match message {
                    Message::Text(text) => match Client::decode(text.as_bytes()) {
                        Ok(control) => dispatch(access.clone(), &mut attached, control, version).await,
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

async fn dispatch(
    access: TerminalAccess,
    attached: &mut Option<Attachment>,
    control: Client,
    version: TerminalVersion,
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
            match blocking(move || terminal.resize_with_outcome(size)).await? {
                TerminalResizeOutcome::Applied(size) => Ok(Server::Resized { size }),
                TerminalResizeOutcome::Unchanged(unchanged) if version == TerminalVersion::V2 => {
                    Ok(Server::ResizeRefused { requested: size, unchanged })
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
