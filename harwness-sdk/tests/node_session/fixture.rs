//! Test-side credentials and servers. The consumer uses only SDK types.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use futures_util::{SinkExt, StreamExt};
use harw_node_transport::{
    LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeTransportServer, PinnedPeers,
    ServerOptions, SignFuture, SignerError, TranscriptWrappedSigner, TranscriptWrappedVerifier,
};
use harw_protocol::methods::{
    METHOD_SESSION_ATTACH, METHOD_SESSION_CREATE, METHOD_SESSION_HELLO, METHOD_SESSION_LIST,
    METHOD_TURN_SUBMIT,
};
use harw_protocol::session_wire::{
    AttachAck, Cursor, HelloAck, HostedState, ListResult, SESSION_WIRE_MINOR, SessionSummary,
    SubmitResult, error_codes,
};
use harw_protocol::{ClientCaps, FrameEnvelope, ResponseEnvelope, SessionFrame, WireError};
use harw_session_ws::codec::{CloseReason, Inbound, decode, encode_frame, encode_response};
use harw_session_ws::{Message, WebSocketStream, WsLimits, upgrade};
use harw_types::{NodeId, SessionId};
use harwness_sdk::serde_json::{self, json};
use harwness_sdk::{ConnectionProfile, SigningError};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{TestResult, consumer};

const CLIENT_ID: &str = "sdk-device";

pub(super) fn client_key(seed: u8) -> TestResult<Vec<u8>> {
    Ok(key_pair(seed)?.public_key().as_ref().to_vec())
}

pub(super) fn custodian(seed: u8) -> TestResult<impl harwness_sdk::NodeSigner> {
    let signer = key_pair(seed)?;
    Ok(consumer::Custodian(move |key_id: &str, message: &[u8]| {
        assert_eq!(key_id, CLIENT_ID);
        sign(&signer, message).map_err(|_| SigningError)
    }))
}

pub(super) fn context(
    seed: u8,
    signing_seed: u8,
    pins: &[ConnectionProfile],
) -> TestResult<harwness_sdk::NodeContext> {
    Ok(consumer::context(
        CLIENT_ID,
        client_key(seed)?,
        custodian(signing_seed)?,
        pins,
    )?)
}

fn key_pair(seed: u8) -> TestResult<PqdsaKeyPair> {
    PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
        .map_err(|_| "invalid fixture signing key".into())
}

fn sign(key: &PqdsaKeyPair, message: &[u8]) -> Result<Vec<u8>, SignerError> {
    let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
    let len = key
        .sign(message, &mut signature)
        .map_err(|_| SignerError::new("fixture signing failed"))?;
    signature.truncate(len);
    Ok(signature)
}

struct FixtureSigner(PqdsaKeyPair);

impl NodeSigner for FixtureSigner {
    fn sign<'a>(&'a self, message: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move { sign(&self.0, message) })
    }
}

/// A fake hosted session behind the real node handshake and WebSocket upgrade.
#[derive(Clone, Copy)]
pub(super) enum CreateFault {
    Refused,
    LostReply,
    AttachRefusedAfterCreate,
    AttachReplyLostAfterCreate,
}

#[derive(Clone, Copy)]
pub(super) enum TurnFault {
    BufferedRevocation,
    BufferedDraining,
    DrainingAfterSubmit,
    RevocationBeforeStale,
    DrainingBeforeStale,
    StaleThenRefused,
    RevocationWithLostSubmitReply,
}

#[derive(Clone)]
struct Gate {
    title: &'static str,
    attachments: Arc<AtomicUsize>,
    creates: Arc<AtomicUsize>,
    submits: Arc<AtomicUsize>,
    create_fault: CreateFault,
    turn_fault: Option<TurnFault>,
}

impl tower_service::Service<Request<Incoming>> for Gate {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let limits = WsLimits::default();
        let gate = self.clone();
        let response =
            upgrade::upgrade_server(request, limits.tungstenite_config(), move |ws| async move {
                gate.serve(ws, limits).await.expect("fixture WebSocket");
            })
            .map(|response| response.map(|_| Full::new(Bytes::new())))
            .unwrap_or_else(|rejection| upgrade::rejection_response(&rejection));
        std::future::ready(Ok(response))
    }
}

type FixtureSocket = WebSocketStream<harw_node_transport::UpgradedIo>;

impl Gate {
    async fn serve(&self, mut ws: FixtureSocket, limits: WsLimits) -> TestResult {
        let entry = SessionSummary {
            session_id: SessionId::try_from_str("equal-session-id")?,
            title: Some(self.title.to_owned()),
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        };
        let granted = ClientCaps {
            observe: true,
            control: true,
            ..ClientCaps::NONE
        };
        while let Some(Ok(message)) = ws.next().await {
            let Inbound::Request(request) = decode(message, &limits)? else {
                continue;
            };
            let mut reply = ResponseEnvelope {
                jsonrpc: "2.0".to_owned(),
                id: request.id,
                result: None,
                error: None,
            };
            let mut terminal_frame = None;
            let mut close_after_frame = false;
            match request.method.as_str() {
                METHOD_SESSION_HELLO => {
                    reply.result = Some(serde_json::to_value(HelloAck {
                        wire_minor: SESSION_WIRE_MINOR,
                        features: vec![],
                        host_epoch: 1,
                        granted,
                    })?);
                }
                METHOD_SESSION_LIST => {
                    reply.result = Some(serde_json::to_value(ListResult {
                        sessions: vec![entry.clone()],
                    })?);
                }
                METHOD_SESSION_ATTACH => {
                    self.attachments.fetch_add(1, Ordering::SeqCst);
                    match self.create_fault {
                        CreateFault::AttachRefusedAfterCreate => reply.error = Some(revoked()),
                        CreateFault::AttachReplyLostAfterCreate => {
                            ws.send(revoked_close()).await?;
                            return Ok(());
                        }
                        _ => {
                            reply.result = Some(serde_json::to_value(AttachAck {
                                session: entry.clone(),
                                granted,
                                head: Cursor::start(0),
                                replay_from: Cursor::start(0),
                                host_epoch: 1,
                            })?);
                            terminal_frame = match self.turn_fault {
                                Some(TurnFault::BufferedRevocation) => Some(SessionFrame::Revoked),
                                Some(TurnFault::BufferedDraining) => {
                                    Some(SessionFrame::HostDraining { retry_after_ms: 20 })
                                }
                                _ => None,
                            };
                        }
                    }
                }
                METHOD_SESSION_CREATE => match self.create_fault {
                    CreateFault::Refused => reply.error = Some(revoked()),
                    CreateFault::AttachRefusedAfterCreate
                    | CreateFault::AttachReplyLostAfterCreate => {
                        self.creates.fetch_add(1, Ordering::SeqCst);
                        reply.result = Some(serde_json::to_value(&entry)?);
                    }
                    CreateFault::LostReply => {
                        self.creates.fetch_add(1, Ordering::SeqCst);
                        ws.send(revoked_close()).await?;
                        return Ok(());
                    }
                },
                METHOD_TURN_SUBMIT => {
                    let attempt = self.submits.fetch_add(1, Ordering::SeqCst);
                    match self.turn_fault {
                        Some(
                            fault @ (TurnFault::RevocationBeforeStale
                            | TurnFault::DrainingBeforeStale
                            | TurnFault::StaleThenRefused),
                        ) if attempt == 0 => {
                            let notice = match fault {
                                TurnFault::RevocationBeforeStale => Some(SessionFrame::Revoked),
                                TurnFault::DrainingBeforeStale => {
                                    Some(SessionFrame::HostDraining { retry_after_ms: 20 })
                                }
                                _ => None,
                            };
                            // The reader queues the marker before it sees the
                            // correlated Stale reply. The socket stays open.
                            if let Some(frame) = notice {
                                send_frame(&mut ws, &entry.session_id, frame).await?;
                            }
                            reply.result = Some(serde_json::to_value(SubmitResult::Stale {
                                head: Cursor {
                                    durable: 1,
                                    ..Cursor::start(0)
                                },
                            })?);
                        }
                        Some(TurnFault::RevocationWithLostSubmitReply) => {
                            send_frame(&mut ws, &entry.session_id, SessionFrame::Revoked).await?;
                            ws.send(revoked_close()).await?;
                            return Ok(());
                        }
                        Some(TurnFault::DrainingAfterSubmit) => {
                            reply.result = Some(serde_json::to_value(SubmitResult::Accepted {
                                position: 0,
                            })?);
                            terminal_frame =
                                Some(SessionFrame::HostDraining { retry_after_ms: 20 });
                            close_after_frame = true;
                        }
                        _ => reply.error = Some(revoked()),
                    }
                }
                _ => return Err(format!("unexpected fixture request {}", request.method).into()),
            }
            ws.send(encode_response(&reply)?).await?;
            if let Some(frame) = terminal_frame {
                send_frame(&mut ws, &entry.session_id, frame).await?;
            }
            if close_after_frame {
                ws.send(Message::Close(Some(CloseReason::Draining.to_close_frame())))
                    .await?;
                return Ok(());
            }
        }
        Ok(())
    }
}

async fn send_frame(
    ws: &mut FixtureSocket,
    session_id: &SessionId,
    frame: SessionFrame,
) -> TestResult {
    ws.send(encode_frame(&FrameEnvelope {
        session_id: session_id.clone(),
        cursor: Cursor::start(0),
        frame,
    })?)
    .await?;
    Ok(())
}

fn revoked() -> WireError {
    WireError {
        code: error_codes::REVOKED,
        message: "fixture revocation".to_owned(),
        data: None,
    }
}

fn revoked_close() -> Message {
    Message::Close(Some(CloseReason::Revoked.to_close_frame()))
}

pub(super) struct Fixture {
    name: &'static str,
    public_key: Vec<u8>,
    addr: SocketAddr,
    attachments: Arc<AtomicUsize>,
    creates: Arc<AtomicUsize>,
    submits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

pub(super) fn authenticated_server(
    name: &str,
    seed: u8,
) -> TestResult<(NodeTransportServer, Vec<u8>)> {
    let server_key = key_pair(seed)?;
    let public_key = server_key.public_key().as_ref().to_vec();
    let local = LocalNode::new(
        NodeIdentity {
            node_id: NodeId::try_from_str(name)?,
            public_key: public_key.clone(),
            key_ref: format!("fixture/{name}"),
        },
        Arc::new(TranscriptWrappedSigner::new(FixtureSigner(server_key))),
    );
    let mut pins = PinnedPeers::new();
    pins.pin(NodeId::try_from_str(CLIENT_ID)?, client_key(1)?)?;
    let server = NodeTransportServer::new(
        local,
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        ServerOptions::default(),
    )?;
    Ok((server, public_key))
}

impl Fixture {
    pub(super) async fn start(
        name: &'static str,
        seed: u8,
        create_fault: CreateFault,
    ) -> TestResult<Self> {
        Self::start_with_faults(name, seed, create_fault, None).await
    }

    pub(super) async fn start_for_turn(fault: TurnFault) -> TestResult<Self> {
        Self::start_with_faults("turn-host", 7, CreateFault::Refused, Some(fault)).await
    }

    async fn start_with_faults(
        name: &'static str,
        seed: u8,
        create_fault: CreateFault,
        turn_fault: Option<TurnFault>,
    ) -> TestResult<Self> {
        let (server, public_key) = authenticated_server(name, seed)?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let addr = tcp.local_addr()?;
        let attachments = Arc::new(AtomicUsize::new(0));
        let creates = Arc::new(AtomicUsize::new(0));
        let submits = Arc::new(AtomicUsize::new(0));
        let gate = Gate {
            title: name,
            attachments: attachments.clone(),
            creates: creates.clone(),
            submits: submits.clone(),
            create_fault,
            turn_fault,
        };
        let task = tokio::spawn(async move {
            server
                .serve_upgradable(tcp, gate, std::future::pending())
                .await
                .expect("fixture node transport");
        });
        Ok(Self {
            name,
            public_key,
            addr,
            attachments,
            creates,
            submits,
            task,
        })
    }

    pub(super) fn direct_profile(&self, onion: Option<&str>) -> TestResult<ConnectionProfile> {
        profile(self.name, &self.public_key, Some(self.addr), onion)
    }

    pub(super) fn wrong_pin(&self) -> TestResult<ConnectionProfile> {
        profile(self.name, &client_key(12)?, Some(self.addr), None)
    }

    pub(super) fn attachments(&self) -> usize {
        self.attachments.load(Ordering::SeqCst)
    }

    pub(super) fn creates(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }

    pub(super) fn submits(&self) -> usize {
        self.submits.load(Ordering::SeqCst)
    }

    #[cfg(feature = "onion")]
    pub(super) fn onion_profile(&self, onion: &str) -> TestResult<ConnectionProfile> {
        profile(self.name, &self.public_key, None, Some(onion))
    }

    #[cfg(feature = "onion")]
    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn profile(
    name: &str,
    key: &[u8],
    addr: Option<SocketAddr>,
    onion: Option<&str>,
) -> TestResult<ConnectionProfile> {
    Ok(ConnectionProfile::from_json(
        &json!({
            "version": 1,
            "label": name,
            "server_node_id": name,
            "server_public_key_hex": hex::encode(key),
            "endpoint": addr.map(|addr| addr.to_string()).unwrap_or_default(),
            "onion": onion,
        })
        .to_string(),
    )?)
}
