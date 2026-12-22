//! The human operator command WebSocket on a proved accepted Onion stream.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use harw_node_transport::{owner_process_channel_binding_of, peer_of};
use harw_protocol::dod::ApplicationEvent;
use harw_protocol::fleet_process::{C1Origin, ProcessAdmission, ProcessAuthorizer, ProcessCurrent};
use harw_protocol::operator_command::{
    Client, CommandSpec, Hello, MAX_CONTROL_BYTES, PATH, ProfileInfo, Receipt, Refusal,
    SUBPROTOCOL, Server, decode,
};
use harw_session_host::{ApplicationAudit, ConnectionId};
use harw_session_ws::upgrade;
use harw_terminal::operator_command::{
    OperatorCommandAccess, OperatorCommandIdentity, OperatorCommandRun, OperatorCommandService,
    OperatorCommandSubmission,
};
use harw_types::{AuthStrength, PermissionTier, PrincipalKind, TrustZone};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{interval, timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::{
    ClientStreamScope, LiveGuard, OnionIngress, UpgradeHandler, node_ingress_enabled, status,
};

const READ_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_TURN: Duration = Duration::from_millis(25);
const FLEET_OFFER_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct CommandRoute {
    service: Arc<OperatorCommandService>,
    fleet: Arc<OnceLock<Arc<dyn ProcessAuthorizer>>>,
}

impl CommandRoute {
    pub(crate) fn new(service: Arc<OperatorCommandService>) -> Self {
        Self {
            service,
            fleet: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn install_fleet(&self, gate: Arc<dyn ProcessAuthorizer>) -> Result<(), ()> {
        self.fleet.set(gate).map_err(|_| ())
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
        if let Err(error) = upgrade::validate_upgrade_for(&request, PATH, SUBPROTOCOL) {
            return upgrade::rejection_response(&error);
        }
        let Some(closed) = handler.live.register_channel(
            connection,
            device.clone(),
            harw_protocol::channel::ClientChannel::OperatorCommand,
        ) else {
            return status(StatusCode::TOO_MANY_REQUESTS, "");
        };
        let guard = LiveGuard {
            live: handler.live.clone(),
            connection,
        };
        // Shell expressions need the Owner tier in both execution scopes. The
        // mapper rechecks this tier with every currentness check below.
        let owner = identity.principal.tier() == PermissionTier::Owner;
        let Ok(port) = handler.host.connect(identity) else {
            return status(StatusCode::FORBIDDEN, "");
        };
        let host = Arc::clone(&handler.host);
        let audit = host
            .application_audit(Some(&tenant))
            .for_identity(port.identity());
        let mapper = Arc::clone(&handler.mapper);
        let revoked = closed.clone();
        let carrier = scope.clone();
        let current_host = Arc::clone(&host);
        let (release_gate, owner_connection) = if requires_owner {
            let (gate, connection) = crate::owner_execution::gate(
                Arc::clone(&host),
                port.identity().clone(),
                Arc::clone(&mapper),
                scope.clone(),
                closed.clone(),
                |mapper, identity| mapper.operator_command_identity_current(identity),
            );
            (Some(gate), Some(connection))
        } else {
            (None, None)
        };
        // The mapper rereads enrollment and matches the original tier and key.
        let current = Arc::new(move || {
            !*revoked.borrow()
                && revoked.has_changed().is_ok()
                && carrier.current()
                && !current_host.is_draining()
                && node_ingress_enabled(&current_host)
                && port.identity_is_current()
                && (!requires_owner || port.identity().principal.tier() == PermissionTier::Owner)
                && mapper.operator_command_identity_current(port.identity())
        });
        let service = self.service;
        let fleet = self
            .fleet
            .get()
            .filter(|_| !requires_owner)
            .cloned()
            .map(|authorizer| FleetIngress {
                authorizer,
                origin: C1Origin {
                    tenant: tenant.clone(),
                    device: device.clone(),
                    node: peer_node.clone(),
                    fingerprint: key_fingerprint,
                },
                current: {
                    let current = current.clone();
                    let scope = scope.clone();
                    Arc::new(move || scope.current() && current())
                },
                target: service.node().clone(),
            });
        let identity = OperatorCommandIdentity {
            tenant,
            device,
            peer_node,
            key_fingerprint,
            node: service.node().clone(),
        };
        let availability_host = Arc::clone(&host);
        let availability_scope = Arc::clone(&scope);
        let available: ProcessCurrent = Arc::new(move || {
            availability_scope.current()
                && !availability_host.is_draining()
                && node_ingress_enabled(&availability_host)
        });
        let access = match blocking(move || {
            if let Some(gate) = release_gate {
                service.admit_with_owner_gate(identity, current, gate)
            } else {
                service.admit(identity, current)
            }
        })
        .await
        {
            Ok(access) => access,
            Err(Refusal::Denied) => return status(StatusCode::FORBIDDEN, ""),
            Err(_) => return status(StatusCode::SERVICE_UNAVAILABLE, ""),
        };
        let access = if owner {
            access.with_shell_expressions()
        } else {
            access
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
        if !available() {
            return status(StatusCode::SERVICE_UNAVAILABLE, "");
        }
        let config = WebSocketConfig::default()
            .read_buffer_size(MAX_CONTROL_BYTES)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_CONTROL_BYTES + 1024)
            .max_message_size(Some(MAX_CONTROL_BYTES))
            .max_frame_size(Some(MAX_CONTROL_BYTES));
        let carrier = Arc::clone(&scope);
        let response = scope
            .with_live_mutation(|| {
                if host.is_draining()
                    || *closed.borrow()
                    || witness.verified_peer_key_fingerprint() != Some(key_fingerprint)
                {
                    return None;
                }
                Some(upgrade::upgrade_server_for(
                    request,
                    config,
                    PATH,
                    SUBPROTOCOL,
                    move |socket| async move {
                        let _guard = guard;
                        let _owner_connection = owner_connection;
                        tokio::select! {
                            biased;
                            () = carrier.current_retired() => {}
                            () = serve(socket, access, closed, available, fleet, requires_owner, audit) => {}
                        }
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

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    access: OperatorCommandAccess,
    mut closed: watch::Receiver<bool>,
    available: Arc<dyn Fn() -> bool + Send + Sync>,
    fleet: Option<FleetIngress>,
    requires_owner: bool,
    audit: ApplicationAudit,
) {
    if !available() {
        return;
    }
    let opened = receive_frame(&mut socket, &mut closed, READ_TIMEOUT, decode::<Hello>).await;
    let Ok(hello) = opened else {
        return;
    };
    let ready = access.clone();
    let listed = blocking(move || {
        let profiles = ready.ready()?;
        let expressions = if hello.shell_expressions {
            ready.expression_profiles()?
        } else {
            Vec::new()
        };
        Ok((profiles, expressions))
    });
    let (profiles, expressions) = match listed.await {
        Ok(listed) => listed,
        Err(code) => {
            send(&mut socket, Server::Error { code }).await;
            return;
        }
    };
    let fleet_profiles = fleet.as_ref().map(|_| profiles.clone());
    // An older client refuses any other frame than the plain list.
    let opening = if expressions.is_empty() {
        Server::Ready { profiles }
    } else {
        Server::ExpressionReadyV1 {
            profiles,
            expressions,
        }
    };
    if !send(&mut socket, opening).await {
        return;
    }
    let operation = match receive(&mut socket, &mut closed).await {
        Ok(operation) => operation,
        Err(_) => return,
    };
    let worker = access.clone();
    match operation {
        Client::Submit { spec, receipt } => {
            let submit = blocking(move || {
                let result = worker.submit_on_ingress(spec, receipt, available.as_ref());
                audit.record(command_event(&result));
                result
            });
            let settled = settle(&mut socket, &mut closed, requires_owner, submit).await;
            let Some(result) = settled else {
                return;
            };
            submitted(&mut socket, access, result, closed).await;
        }
        // Only a client that asked for expressions can have reviewed one.
        Client::SubmitExpressionV1 { spec, receipt } => {
            if !hello.shell_expressions {
                audit.record(ApplicationEvent::CommandRefused);
                send(
                    &mut socket,
                    Server::Error {
                        code: Refusal::Denied,
                    },
                )
                .await;
                return;
            }
            let submit = blocking(move || {
                let result = worker.submit_expression_on_ingress(spec, receipt, available.as_ref());
                audit.record(command_event(&result));
                result
            });
            let settled = settle(&mut socket, &mut closed, requires_owner, submit).await;
            let Some(result) = settled else {
                return;
            };
            submitted(&mut socket, access, result, closed).await;
        }
        Client::FleetPrepareV1 {
            profile,
            request_id,
        } => {
            let Some((fleet, exact_profile)) = fleet.zip(
                fleet_profiles.and_then(|rows| rows.into_iter().find(|row| row.id == profile)),
            ) else {
                audit.record(ApplicationEvent::CommandRefused);
                send(
                    &mut socket,
                    Server::Error {
                        code: Refusal::Denied,
                    },
                )
                .await;
                return;
            };
            let result = fleet_submit(
                &mut socket,
                &mut closed,
                worker,
                available,
                fleet,
                exact_profile,
                request_id,
            )
            .await;
            audit.record(command_event(&result));
            submitted(&mut socket, access, result, closed).await;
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
        Client::Hello | Client::FleetCommitV1 { .. } => {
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

/// Wait for a submission. An owner host submission is watched together with its
/// socket, and `None` means that connection ended first.
async fn settle<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    requires_owner: bool,
    submit: impl Future<Output = Result<OperatorCommandSubmission, Refusal>>,
) -> Option<Result<OperatorCommandSubmission, Refusal>> {
    if !requires_owner {
        return Some(submit.await);
    }
    tokio::pin!(submit);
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
            result = &mut submit => return Some(result),
        }
    }
}

fn command_event(result: &Result<OperatorCommandSubmission, Refusal>) -> ApplicationEvent {
    match result {
        Ok(submission) if submission.run.is_some() => ApplicationEvent::CommandAdmitted,
        // This could be a replay or a persisted refusal. A status-only
        // receipt never proves another execution.
        Ok(_) => ApplicationEvent::CommandReceiptOnly,
        Err(Refusal::Unavailable) => ApplicationEvent::CommandUnavailable,
        Err(_) => ApplicationEvent::CommandRefused,
    }
}

async fn submitted<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    access: OperatorCommandAccess,
    result: Result<OperatorCommandSubmission, Refusal>,
    closed: watch::Receiver<bool>,
) {
    match result {
        Ok(submission) => {
            let streaming = submission.run.is_some();
            if send(
                socket,
                Server::Submitted {
                    status: submission.status,
                    streaming,
                },
            )
            .await
                && let Some(run) = submission.run
            {
                stream(socket, access, run, closed).await;
            }
        }
        Err(code) => {
            send(socket, Server::Error { code }).await;
        }
    }
}

struct FleetIngress {
    authorizer: Arc<dyn ProcessAuthorizer>,
    origin: C1Origin,
    current: ProcessCurrent,
    target: harw_types::NodeId,
}

struct ConnectionOffer(Arc<AtomicBool>);

impl Drop for ConnectionOffer {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn fleet_submit<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    access: OperatorCommandAccess,
    available: ProcessCurrent,
    ingress: FleetIngress,
    profile: ProfileInfo,
    request_id: String,
) -> Result<OperatorCommandSubmission, Refusal> {
    let FleetIngress {
        authorizer,
        origin,
        current: authenticated,
        target,
    } = ingress;
    let spec = CommandSpec {
        node: target,
        profile: profile.id.clone(),
        cwd: profile.cwd.clone(),
        argv: profile.argv.clone(),
    };
    let receipt = Receipt {
        digest: spec.digest()?,
        request_id,
    };
    if !receipt.is_valid() {
        return Err(Refusal::Invalid);
    }
    let scope = ConnectionOffer(Arc::new(AtomicBool::new(true)));
    let open = scope.0.clone();
    let current: ProcessCurrent =
        Arc::new(move || open.load(Ordering::Acquire) && available() && authenticated());
    let fingerprint = profile.fingerprint()?;
    let expected = profile.clone();
    let readiness = access.clone();
    let ready: ProcessCurrent =
        Arc::new(move || readiness.ready().is_ok_and(|rows| rows.contains(&expected)));
    let ticket = authorizer
        .offer(origin, profile, receipt.clone(), current.clone(), ready)
        .await?;
    let offer = ticket.offer();
    if !current()
        || !ticket.current()
        || offer.placement.receipt != receipt
        || offer.placement.profile != spec.profile
        || offer.placement.profile_fingerprint != fingerprint
        || offer.placement.worker.node != spec.node.as_str()
        || !send(
            socket,
            Server::FleetOfferV1 {
                offer: offer.clone(),
            },
        )
        .await
    {
        return Err(Refusal::Unavailable);
    }
    match receive_with_timeout(socket, closed, FLEET_OFFER_WAIT).await? {
        Client::FleetCommitV1 { nonce } if nonce == offer.nonce => {}
        _ => return Err(Refusal::Invalid),
    }
    // Keep observing the original socket while waiting for the remote lookup
    // and during pre-effect submission. Dropping this scope retires the
    // closure even when spawn_blocking has already begun.
    let effect = async move {
        let admission = ticket.admit().await?;
        match admission {
            ProcessAdmission::Existing => {
                blocking(move || {
                    if !current() || !ticket.current() {
                        return Err(Refusal::Unavailable);
                    }
                    let status = access.status(&receipt)?;
                    if !current() || !ticket.current() {
                        return Err(Refusal::Unavailable);
                    }
                    Ok(OperatorCommandSubmission { status, run: None })
                })
                .await
            }
            ProcessAdmission::Fresh(permit) => {
                blocking(move || {
                    access.submit_on_fleet_ingress(
                        spec,
                        receipt,
                        &|| current() && permit.current(),
                        permit.release_checks(),
                    )
                })
                .await
            }
        }
    };
    tokio::select! {
        biased;
        _ = closed.changed() => Err(Refusal::Denied),
        _ = socket.next() => Err(Refusal::Unavailable),
        result = effect => result,
    }
}

async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
) -> Result<Client, Refusal> {
    receive_with_timeout(socket, closed, READ_TIMEOUT).await
}

async fn receive_with_timeout<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    deadline: Duration,
) -> Result<Client, Refusal> {
    receive_frame(socket, closed, deadline, decode).await
}

async fn receive_frame<S: AsyncRead + AsyncWrite + Unpin, T>(
    socket: &mut WebSocketStream<S>,
    closed: &mut watch::Receiver<bool>,
    deadline: Duration,
    decode: fn(&[u8]) -> Result<T, Refusal>,
) -> Result<T, Refusal> {
    if *closed.borrow() {
        return Err(Refusal::Denied);
    }
    tokio::select! {
        biased;
        _ = closed.changed() => Err(Refusal::Denied),
        input = timeout(deadline, socket.next()) => match input {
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

#[cfg(test)]
mod tests;
