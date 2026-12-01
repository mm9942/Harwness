//! The human operator command WebSocket on a proved accepted Onion stream.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::{owner_process_channel_binding_of, peer_of};
use harw_protocol::operator_command::{
    Client, MAX_CONTROL_BYTES, PATH, Refusal, SUBPROTOCOL, Server, decode,
};
use harw_session_host::ConnectionId;
use harw_session_host::listeners::ListenerAdmission;
use harw_session_ws::upgrade;
use harw_terminal::operator_command::{
    OperatorCommandAccess, OperatorCommandIdentity, OperatorCommandRun, OperatorCommandService,
};
use harw_types::{AuthStrength, PrincipalKind, TrustZone};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{interval, timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::{LiveGuard, OnionIngress, UpgradeHandler, status};

const READ_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_TURN: Duration = Duration::from_millis(25);

#[derive(Clone)]
pub(crate) struct CommandRoute(pub(crate) Arc<OperatorCommandService>);

impl CommandRoute {
    pub(crate) async fn upgrade<B: Send + 'static>(
        self,
        handler: &UpgradeHandler,
        onion: Arc<OnionIngress>,
        admission: ListenerAdmission,
        request: Request<B>,
    ) -> Response<Full<Bytes>> {
        if !onion.is_client() || !admission.enabled() || handler.host.is_draining() {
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
        if let Err(error) = upgrade::validate_upgrade_for(&request, PATH, SUBPROTOCOL) {
            return upgrade::rejection_response(&error);
        }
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
            !*revoked.borrow()
                && port.identity_is_current()
                && mapper.operator_command_identity_current(port.identity())
        });
        let service = self.0;
        let identity = OperatorCommandIdentity {
            tenant,
            device,
            peer_node,
            key_fingerprint,
            node: service.node().clone(),
        };
        let access = match blocking(move || service.admit(identity, current)).await {
            Ok(access) => access,
            Err(Refusal::Denied) => return status(StatusCode::FORBIDDEN, ""),
            Err(_) => return status(StatusCode::SERVICE_UNAVAILABLE, ""),
        };
        let ready = access.clone();
        if let Err(error) = blocking(move || ready.ready()).await {
            return status(
                if error == Refusal::Denied {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                "",
            );
        }
        if !onion.is_client() || !admission.enabled() || host.is_draining() {
            return status(StatusCode::SERVICE_UNAVAILABLE, "");
        }
        let config = WebSocketConfig::default()
            .read_buffer_size(MAX_CONTROL_BYTES)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_CONTROL_BYTES + 1024)
            .max_message_size(Some(MAX_CONTROL_BYTES))
            .max_frame_size(Some(MAX_CONTROL_BYTES));
        match upgrade::upgrade_server_for(
            request,
            config,
            PATH,
            SUBPROTOCOL,
            move |socket| async move {
                let _guard = guard;
                let publication = onion.publication().clone();
                let retirement = admission.clone();
                let available: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                    onion.is_client() && admission.enabled() && !host.is_draining()
                });
                tokio::select! {
                    biased;
                    () = retirement.retired() => {}
                    () = publication.retired() => {}
                    () = serve(socket, access, closed, available) => {}
                }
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

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    access: OperatorCommandAccess,
    mut closed: watch::Receiver<bool>,
    available: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    if !available() || !matches!(receive(&mut socket, &mut closed).await, Ok(Client::Hello)) {
        return;
    }
    let ready = access.clone();
    let profiles = match blocking(move || ready.ready()).await {
        Ok(profiles) => profiles,
        Err(code) => {
            send(&mut socket, Server::Error { code }).await;
            return;
        }
    };
    if !send(&mut socket, Server::Ready { profiles }).await {
        return;
    }
    let operation = match receive(&mut socket, &mut closed).await {
        Ok(operation) => operation,
        Err(_) => return,
    };
    let worker = access.clone();
    match operation {
        Client::Submit { spec, receipt } => {
            match blocking(move || worker.submit_on_ingress(spec, receipt, available.as_ref()))
                .await
            {
                Ok(submission) => {
                    let streaming = submission.run.is_some();
                    if send(
                        &mut socket,
                        Server::Submitted {
                            status: submission.status,
                            streaming,
                        },
                    )
                    .await
                        && let Some(run) = submission.run
                    {
                        stream(&mut socket, access, run, closed).await;
                    }
                }
                Err(code) => {
                    send(&mut socket, Server::Error { code }).await;
                }
            }
        }
        Client::Status { receipt } => {
            let event = blocking(move || {
                if !available() {
                    return Err(Refusal::Unavailable);
                }
                worker.status(&receipt)
            })
            .await;
            send(
                &mut socket,
                event.map_or_else(
                    |code| Server::Error { code },
                    |status| Server::Status { status },
                ),
            )
            .await;
        }
        Client::Cancel { receipt } => {
            let event =
                blocking(move || worker.cancel_on_ingress(&receipt, available.as_ref())).await;
            send(
                &mut socket,
                event.map_or_else(
                    |code| Server::Error { code },
                    |status| Server::Status { status },
                ),
            )
            .await;
        }
        Client::Hello => {
            send(
                &mut socket,
                Server::Error {
                    code: Refusal::Invalid,
                },
            )
            .await;
        }
    }
}

async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
) -> Result<Client, Refusal> {
    if *closed.borrow() {
        return Err(Refusal::Denied);
    }
    tokio::select! {
        biased;
        _ = closed.changed() => Err(Refusal::Denied),
        input = timeout(READ_TIMEOUT, socket.next()) => match input {
            Ok(Some(Ok(Message::Text(text)))) => decode(text.as_bytes()),
            _ => Err(Refusal::Invalid),
        }
    }
}

async fn stream<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    access: OperatorCommandAccess,
    run: Arc<OperatorCommandRun>,
    mut closed: watch::Receiver<bool>,
) {
    let mut at = (0, 0);
    let mut turns = interval(OUTPUT_TURN);
    turns.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = closed.changed() => return,
            inbound = socket.next() => {
                if !matches!(inbound, Some(Ok(Message::Ping(_) | Message::Pong(_))))
                    || !matches!(timeout(WRITE_TIMEOUT, socket.flush()).await, Ok(Ok(())))
                { return }
            }
            _ = turns.tick() => {
                let grant = access.clone();
                let current = Arc::clone(&run);
                let progress = match blocking(move || grant.progress(&current, at.0, at.1)).await {
                    Ok(progress) => progress,
                    Err(code) => { send(socket, Server::Error { code }).await; return; }
                };
                for (offset, output) in [(&mut at.0, progress.stdout), (&mut at.1, progress.stderr)] {
                    if let Some(output) = output {
                        let Some(end) = output.end() else { return };
                        let Ok(frame) = output.encode() else { return };
                        if !matches!(timeout(WRITE_TIMEOUT, socket.send(Message::Binary(frame.into()))).await, Ok(Ok(()))) { return }
                        *offset = end;
                    }
                }
                if progress.status.state.is_final() && at == (progress.status.stdout_bytes, progress.status.stderr_bytes) {
                    send(socket, Server::Finished { status: progress.status }).await;
                    return;
                }
            }
        }
    }
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    event: Server,
) -> bool {
    let Ok(data) = serde_json::to_string(&event) else {
        return false;
    };
    data.len() <= MAX_CONTROL_BYTES
        && matches!(
            timeout(WRITE_TIMEOUT, socket.send(Message::Text(data.into()))).await,
            Ok(Ok(()))
        )
}
