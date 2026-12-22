//! Hermetic transport/dispatch regression. NodeTransport and the Assistant
//! WebSocket dispatcher run unchanged. A fixture application handler stands
//! in for the Owner writer. This test neither mints physical Onion admission
//! nor replaces the real Owner recall and receipt acceptance tests.

use super::*;
use std::{
    convert::Infallible,
    future::{Ready, ready},
    io,
    path::PathBuf,
    pin::Pin,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_node_transport::{
    ClientOptions, LocalNode, NodeIdentity, NodeSigner, NodeTransportClient, NodeTransportServer,
    PinnedPeers, ServerOptions, SignFuture, SignerError, TranscriptWrappedSigner,
    TranscriptWrappedVerifier, node_key_fingerprint, owner_process_channel_binding_of,
};
use harw_onion::rotation::LocatorGeneration;
use harw_protocol::{
    FrameSource, PortFuture, SessionPort,
    channel::{
        CLIENT_ONION_SERVICE, ClientChannel, ONION_LOCATOR_GENERATION_HEADER,
        ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
    },
    session_wire::*,
    uia::{
        AssistantHistoryPage as WirePage, AssistantHistoryRequest, AssistantInstanceId,
        AssistantInstanceKey, AssistantPresentationSnapshot, AssistantScope, AssistantSubmitStatus,
        AssistantSubmitStatusReply, AssistantSubmitStatusRequest, CoordinatorRef,
    },
};
use harw_session_ws::{
    WsLimits,
    conn::serve_scoped_connection_until,
    dispatch::{
        AssistantPresentationPort, AssistantSubmissionResponse, CarrierDecisionGate, Ports,
    },
    response_guard::{PrivateResponse, PrivateResponseGuard},
    upgrade,
};
use harw_types::{ItemId, NodeId, TenantId};
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf},
    sync::Notify,
};

use crate::{
    AssistantSubmitStatusConnection, assistant_presentation::AssistantPresentationConnection,
    assistant_submit_receipt::AssistantReceiptSource,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const WAIT: Duration = Duration::from_secs(8);
const MESSAGE: &str = "one explicit synthetic submit";
const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

struct Signer(PqdsaKeyPair);

impl NodeSigner for Signer {
    fn sign<'a>(&'a self, bytes: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            let mut signature = vec![0; harw_node_transport::ML_DSA_65_SIGNATURE_LEN];
            let length = self
                .0
                .sign(bytes, &mut signature)
                .map_err(|_| SignerError::new("fixture signature"))?;
            signature.truncate(length);
            Ok(signature)
        })
    }
}

fn node(name: &str, seed: u8) -> TestResult<LocalNode> {
    let signer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
        .map_err(|_| "fixture signing seed")?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: signer.public_key().as_ref().to_vec(),
        key_ref: "test".into(),
    };
    Ok(LocalNode::new(
        identity,
        Arc::new(TranscriptWrappedSigner::new(Signer(signer))),
    ))
}

fn pin(nodes: &[&LocalNode]) -> TestResult<TranscriptWrappedVerifier<PinnedPeers>> {
    let mut peers = PinnedPeers::new();
    for node in nodes {
        peers.pin_identity(&node.identity)?;
    }
    Ok(TranscriptWrappedVerifier::new(peers))
}

#[derive(Default)]
struct Fault {
    armed: AtomicBool,
    wrote_after_arm: AtomicBool,
    guarded_reply: AtomicUsize,
}

struct CutResponse {
    io: DuplexStream,
    fault: Arc<Fault>,
}

impl AsyncRead for CutResponse {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for CutResponse {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.fault.armed.load(Ordering::Acquire) {
            self.fault.wrote_after_arm.store(true, Ordering::Release);
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A fixture application record. Identity comes from authenticated
/// NodeTransport, never from received RPC parameters or a wire header.
#[derive(Serialize, Deserialize)]
struct StoredReceipt {
    device: NodeId,
    key: [u8; 32],
    request_id: String,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    text_digest: ContentDigest,
    status: AssistantSubmitStatus,
}

struct Reader {
    instance: AssistantInstanceRef,
    device: NodeId,
    key: [u8; 32],
    receipt: PathBuf,
    one_use: AtomicBool,
    gate: Mutex<Option<CarrierDecisionGate>>,
    submit_calls: Arc<AtomicUsize>,
    status_calls: Arc<AtomicUsize>,
    fault: Option<Arc<Fault>>,
    hold: Option<Arc<Held>>,
}

/// Keeps a submission running until its exact stop, storing no receipt.
#[derive(Default)]
struct Held {
    running: Mutex<Option<String>>,
    started: Notify,
    stop: Notify,
    ended: Notify,
    cancels: AtomicUsize,
}

fn request_proof() -> AssistantSubmitProof {
    AssistantSubmitProof::from_opaque_digest(ContentDigest::of(b"test history proof"))
}

fn allow_delivery() -> PrivateResponseGuard {
    PrivateResponseGuard::new(|write| write())
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(ready(Err(PortError::NotFound)))
    }

    fn history_available(&self) -> bool {
        true
    }

    fn history(
        &self,
        request: AssistantHistoryRequest,
        submit: bool,
    ) -> PortFuture<'_, PrivateResponse<WirePage>> {
        Box::pin(async move {
            if request.instance_id != self.instance.key.instance_id
                || request.config_revision != NonZeroU64::MIN
                || request.before.is_some()
            {
                return Err(PortError::NotFound);
            }
            Ok(PrivateResponse {
                value: WirePage {
                    instance: self.instance.clone(),
                    config_revision: request.config_revision,
                    messages: vec![crate::AssistantHistoryMessage {
                        id: ItemId::from_str("previous-reply"),
                        role: crate::AssistantHistoryRole::Assistant,
                        text: "x".repeat(harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES),
                        truncated: true,
                    }],
                    next: None,
                    submit_proof: submit.then(request_proof),
                },
                guard: allow_delivery(),
            })
        })
    }

    fn submit_available(&self) -> bool {
        self.gate.lock().is_ok_and(|gate| gate.is_some())
    }

    fn submit(
        &self,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmissionResponse> {
        self.submit_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if request.instance_id != self.instance.key.instance_id
                || request.config_revision != NonZeroU64::MIN
                || request.proof != request_proof()
                || request.text != MESSAGE
                || !self.one_use.swap(false, Ordering::AcqRel)
            {
                return Err(PortError::Revoked);
            }
            if let Some(hold) = &self.hold {
                *hold.running.lock().map_err(|_| PortError::Revoked)? = Some(request.request_id);
                hold.started.notify_one();
                hold.stop.notified().await;
                hold.ended.notify_one();
                return Ok(AssistantSubmissionResponse::RefreshRequired);
            }

            let user_message = ItemId::from_str("fixture-user-row");
            let assistant_message = ItemId::from_str("fixture-assistant-row");
            let stored = StoredReceipt {
                device: self.device.clone(),
                key: self.key,
                request_id: request.request_id,
                instance: self.instance.clone(),
                config_revision: request.config_revision,
                text_digest: ContentDigest::of(request.text.as_bytes()),
                status: AssistantSubmitStatus::Completed {
                    user_message: user_message.clone(),
                    assistant_message: assistant_message.clone(),
                },
            };
            let bytes = serde_json::to_vec(&stored).map_err(|_| PortError::NotFound)?;
            let gate = self
                .gate
                .lock()
                .map_err(|_| PortError::Revoked)?
                .clone()
                .ok_or(PortError::Revoked)?;
            gate(&mut || {
                harw_fsutil::write_atomic(
                    &self.receipt,
                    &bytes,
                    harw_fsutil::AtomicWriteOptions::private(),
                )
                .map_err(|_| PortError::Transport("fixture receipt write failed".into()))?;
                Ok(())
            })?;

            let fault = self.fault.clone();
            Ok(AssistantSubmissionResponse::Completed {
                user_message,
                assistant_message,
                guard: PrivateResponseGuard::new(move |write| {
                    if let Some(fault) = &fault
                        && !fault.armed.swap(true, Ordering::AcqRel)
                    {
                        fault.guarded_reply.fetch_add(1, Ordering::SeqCst);
                    }
                    write()
                }),
            })
        })
    }

    fn submit_cancel_available(&self) -> bool {
        self.hold.is_some()
    }

    fn submit_cancel(
        &self,
        request: AssistantSubmitCancelRequest,
    ) -> PortFuture<'_, AssistantSubmitCancelReply> {
        Box::pin(async move {
            let hold = self.hold.as_ref().ok_or(PortError::NotFound)?;
            hold.cancels.fetch_add(1, Ordering::SeqCst);
            let stopped = request.instance_id == self.instance.key.instance_id
                && request.config_revision == NonZeroU64::MIN
                && hold
                    .running
                    .lock()
                    .is_ok_and(|running| running.as_deref() == Some(request.request_id.as_str()));
            if stopped {
                hold.stop.notify_one();
            }
            Ok(AssistantSubmitCancelReply {
                request_id: request.request_id,
                stopped,
            })
        })
    }

    fn submit_status_available(&self) -> bool {
        true
    }

    fn historical_receipt_available(&self) -> bool {
        true
    }

    fn submit_status(
        &self,
        request: AssistantSubmitStatusRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantSubmitStatusReply>> {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if request.instance != self.instance || request.config_revision != NonZeroU64::MIN {
                return Err(PortError::NotFound);
            }
            let bytes = tokio::fs::read(&self.receipt)
                .await
                .map_err(|_| PortError::NotFound)?;
            let stored: StoredReceipt =
                serde_json::from_slice(&bytes).map_err(|_| PortError::NotFound)?;
            let history_matches = if request.instance == stored.instance {
                request.historical.is_none()
            } else {
                request.instance.key == stored.instance.key
                    && request.instance.coordinator.node == stored.instance.coordinator.node
                    && request.instance.coordinator.key_fingerprint
                        == stored.instance.coordinator.key_fingerprint
                    && request.historical.is_some_and(|witness| {
                        witness.original_epoch == stored.instance.coordinator.epoch
                            && witness.text_digest == stored.text_digest
                    })
            };
            let status = if self.device == stored.device
                && self.key == stored.key
                && request.request_id == stored.request_id
                && request.config_revision == stored.config_revision
                && history_matches
            {
                stored.status
            } else {
                AssistantSubmitStatus::Unknown
            };
            Ok(PrivateResponse {
                value: AssistantSubmitStatusReply {
                    instance: self.instance.clone(),
                    config_revision: request.config_revision,
                    request_id: request.request_id,
                    status,
                },
                guard: allow_delivery(),
            })
        })
    }
}

struct HelloOnly(NonZeroU64);

macro_rules! never_dispatched {
    ($(fn $method:ident($input:ty) -> $output:ty;)*) => {
        $(fn $method(&self, _: $input) -> PortFuture<'_, $output> {
            Box::pin(ready(Err(PortError::NotFound)))
        })*
    };
}

impl SessionPort for HelloOnly {
    fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(ready(Ok(HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: Vec::new(),
            host_epoch: self.0.get(),
            granted: params.requested_caps.unwrap_or(ClientCaps::OBSERVE),
        })))
    }

    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(ready(Err(PortError::NotFound)))
    }

    never_dispatched! {
        fn create(CreateParams) -> SessionSummary;
        fn attach(AttachParams) -> (AttachAck, Box<dyn FrameSource>);
        fn detach(SessionId) -> ();
        fn history(HistoryParams) -> Vec<FrameEnvelope>;
        fn submit(SubmitParams) -> SubmitResult;
        fn interrupt(InterruptParams) -> ();
        fn resume(SessionId) -> ();
        fn close(SessionId) -> ();
        fn respond(ApprovalRespondParams) -> RespondResult;
        fn set_model(SetModelParams) -> ();
        fn set_mode(SetModeParams) -> ();
        fn set_effort(SetEffortParams) -> ();
    }
}

#[derive(Clone)]
struct Endpoint {
    instance: AssistantInstanceRef,
    receipt: PathBuf,
    submit_calls: Arc<AtomicUsize>,
    status_calls: Arc<AtomicUsize>,
    fault: Option<Arc<Fault>>,
    hold: Option<Arc<Held>>,
}

impl tower_service::Service<Request<Incoming>> for Endpoint {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let Some(channel) = owner_process_channel_binding_of(&request)
            .filter(|channel| channel.is_live() && !channel.is_dialer())
        else {
            return ready(Ok(refused()));
        };
        let Some(key) = channel.verified_peer_key_fingerprint() else {
            return ready(Ok(refused()));
        };
        let Some((path, protocol)) = ClientChannel::Assistant.session_wire_route() else {
            return ready(Ok(refused()));
        };
        let reader = Arc::new(Reader {
            instance: self.instance.clone(),
            device: channel.peer().node_id.clone(),
            key,
            receipt: self.receipt.clone(),
            one_use: AtomicBool::new(true),
            gate: Mutex::new(None),
            submit_calls: Arc::clone(&self.submit_calls),
            status_calls: Arc::clone(&self.status_calls),
            fault: self.fault.clone(),
            hold: self.hold.clone(),
        });
        let epoch = self.instance.coordinator.epoch;
        // The limit of a listener with a mounted submission.
        let limits = WsLimits {
            max_in_flight: 2,
            ..WsLimits::default()
        };
        let upgraded = upgrade::upgrade_server_for(
            request,
            limits.tungstenite_config(),
            path,
            protocol,
            move |ws| async move {
                let binding = Arc::clone(&reader);
                let ports = Ports::assistant_with_carrier_gate(
                    Arc::new(HelloOnly(epoch)),
                    reader,
                    move |gate| {
                        if let Ok(mut installed) = binding.gate.lock() {
                            *installed = Some(gate);
                        }
                    },
                );
                let _ = serve_scoped_connection_until(
                    ws,
                    ports,
                    limits,
                    std::future::pending(),
                    |method| ClientChannel::Assistant.session_method_allowed(method),
                )
                .await;
            },
        );
        let response = match upgraded {
            Ok(response) => {
                let mut response = response.map(|_| Full::new(Bytes::new()));
                // Only this fixture WebSocket supplies the expected header
                // shape. No application ingress token has been manufactured.
                response.headers_mut().insert(
                    ONION_SERVICE_HEADER,
                    HeaderValue::from_static(CLIENT_ONION_SERVICE),
                );
                response.headers_mut().insert(
                    ONION_LOCATOR_GENERATION_HEADER,
                    HeaderValue::from_static("1"),
                );
                response.headers_mut().insert(
                    ONION_PUBLICATION_GENERATION_HEADER,
                    HeaderValue::from_static("1"),
                );
                response
            }
            Err(error) => upgrade::rejection_response(&error),
        };
        ready(Ok(response))
    }
}

fn refused() -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

async fn connect(
    local: &LocalNode,
    server: &LocalNode,
    transport: &NodeTransportServer,
    endpoint: Endpoint,
    options: ConnectOptions,
) -> TestResult<AssistantPresentationConnection> {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server = server.clone();
    let expected_key = node_key_fingerprint(&server.identity.public_key).ok_or("server pin")?;
    let node = server.node_id().clone();
    let verifier = pin(&[&server])?;
    let server_transport = transport.clone();
    let drop_ack = endpoint.fault.clone().unwrap_or_default();
    tokio::spawn(async move {
        let _ = server_transport
            .serve_upgradable_io(
                CutResponse {
                    io: server_io,
                    fault: drop_ack,
                },
                endpoint,
                WAIT,
            )
            .await;
    });
    let client = NodeTransportClient::connect_over(
        client_io,
        local,
        &node,
        &verifier,
        &ClientOptions::default(),
    )
    .await?;
    let witness = client
        .owner_process_channel_binding()
        .ok_or("server channel")?;
    assert_eq!(witness.verified_peer_key_fingerprint(), Some(expected_key));
    let (ws, authenticated) = crate::conn::open_node_socket_for(
        client,
        &options,
        ClientChannel::Assistant,
        LocatorGeneration::FIRST,
    )
    .await
    .map_err(|error| error.to_string())?;
    let connection = crate::conn::start(ws, &options, Some(authenticated), false).await?;
    assert!(crate::assistant_presentation::negotiated_connection(
        &connection,
        &options
    ));
    let route = ONION.parse()?;
    Ok(AssistantPresentationConnection::new(
        connection,
        node,
        expected_key,
        AssistantReceiptSource::pinned(&local.identity, &route),
    ))
}

fn selection(server: &LocalNode) -> TestResult<AssistantInstanceRef> {
    let key = node_key_fingerprint(&server.identity.public_key).ok_or("fixture coordinator pin")?;
    Ok(AssistantInstanceRef {
        key: AssistantInstanceKey {
            instance_id: AssistantInstanceId::parse("uia-1")?,
            scope: AssistantScope {
                issuer: server.node_id().clone(),
                issuer_key_fingerprint: key,
                tenant: TenantId::try_from_str("fixture-tenant")?,
                user_id: "fixture-owner".into(),
            },
        },
        coordinator: CoordinatorRef {
            node: server.node_id().clone(),
            key_fingerprint: key,
            epoch: NonZeroU64::MIN,
        },
    })
}

#[tokio::test]
async fn stop_passes_a_pending_submit_over_the_real_dispatcher() -> TestResult {
    tokio::time::timeout(WAIT, stop_pending_submit()).await?
}

async fn stop_pending_submit() -> TestResult {
    let (mut conversation, instance, hold) = held_conversation().await?;
    let cancel = ConnectCancellation::new();
    let intent = conversation.prepare_submit(&instance, NonZeroU64::MIN, MESSAGE)?;
    let stop = AssistantSubmitStop::new();
    let (outcome, stopped) = tokio::join!(
        conversation.submit_prepared_with_stop(intent, &stop, &cancel),
        async {
            hold.started.notified().await;
            stop.request();
            stop.outcome().await
        }
    );
    assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));
    assert!(stopped);
    assert_eq!(hold.cancels.load(Ordering::SeqCst), 1);
    assert!(conversation.can_stop_submit());
    Ok(())
}

#[tokio::test]
async fn losing_the_connection_does_not_stop_a_running_submit() -> TestResult {
    tokio::time::timeout(WAIT, lose_running_submit()).await?
}

async fn lose_running_submit() -> TestResult {
    let (mut conversation, instance, hold) = held_conversation().await?;
    let cancel = ConnectCancellation::new();
    let intent = conversation.prepare_submit(&instance, NonZeroU64::MIN, MESSAGE)?;
    let stop = AssistantSubmitStop::new();
    tokio::select! {
        _ = conversation.submit_prepared_with_stop(intent, &stop, &cancel) => {
            return Err("submit must stay pending".into());
        }
        () = hold.started.notified() => {}
    }
    drop(conversation);
    assert!(!stop.outcome().await);
    assert_eq!(hold.cancels.load(Ordering::SeqCst), 0);
    // The turn is still running and ends only on its own.
    hold.stop.notify_one();
    hold.ended.notified().await;
    Ok(())
}

/// A conversation with a reviewed newest page on a server that holds submits.
async fn held_conversation() -> TestResult<(
    AssistantConversationConnection,
    AssistantInstanceRef,
    Arc<Held>,
)> {
    let server = node("fixture-owner", 31)?;
    let phone = node("fixture-phone-a", 32)?;
    let transport = NodeTransportServer::new(
        server.clone(),
        Arc::new(pin(&[&phone])?),
        ServerOptions::default(),
    )?;
    let instance = selection(&server)?;
    let hold = Arc::new(Held::default());
    let endpoint = Endpoint {
        instance: instance.clone(),
        receipt: PathBuf::new(),
        submit_calls: Arc::new(AtomicUsize::new(0)),
        status_calls: Arc::new(AtomicUsize::new(0)),
        fault: None,
        hold: Some(Arc::clone(&hold)),
    };
    let options = connect_options();
    assert_eq!(options.limits.max_in_flight, 2);
    let channel = connect(&phone, &server, &transport, endpoint, options).await?;
    let mut conversation =
        AssistantConversationConnection::new(AssistantHistoryConnection::new(channel));
    assert!(conversation.can_stop_submit());
    let page = conversation
        .history(
            &instance,
            NonZeroU64::MIN,
            None,
            NonZeroU16::MIN,
            &ConnectCancellation::new(),
        )
        .await?;
    assert!(page.can_submit);
    Ok((conversation, instance, hold))
}

#[tokio::test]
async fn lost_assistant_submit_reply_is_recovered_once_for_the_original_authenticated_device()
-> TestResult {
    tokio::time::timeout(WAIT, exercise()).await?
}

async fn exercise() -> TestResult {
    let storage = tempfile::tempdir()?;
    let server = node("fixture-owner", 31)?;
    let alice = node("fixture-phone-a", 32)?;
    let bob = node("fixture-phone-b", 33)?;
    let make_server = || -> TestResult<NodeTransportServer> {
        Ok(NodeTransportServer::new(
            server.clone(),
            Arc::new(pin(&[&alice, &bob])?),
            ServerOptions::default(),
        )?)
    };
    let transport = make_server()?;
    let initial = selection(&server)?;
    let revision = NonZeroU64::MIN;
    let cancel = ConnectCancellation::new();
    let fault = Arc::new(Fault::default());
    let endpoint = Endpoint {
        instance: initial.clone(),
        receipt: storage.path().join("receipt.json"),
        submit_calls: Arc::new(AtomicUsize::new(0)),
        status_calls: Arc::new(AtomicUsize::new(0)),
        fault: None,
        hold: None,
    };
    let interactive = connect(
        &alice,
        &server,
        &transport,
        Endpoint {
            fault: Some(Arc::clone(&fault)),
            ..endpoint.clone()
        },
        connect_options(),
    )
    .await?;
    // This dispatcher supports history and submit, but no fragment reads or stop.
    assert!(!interactive.has_feature(ASSISTANT_HISTORY_PART_FEATURE));
    assert!(!interactive.has_feature(ASSISTANT_SUBMIT_CANCEL_FEATURE));
    let original_source = interactive.receipt_recovery_scope()?;
    let mut conversation =
        AssistantConversationConnection::new(AssistantHistoryConnection::new(interactive));
    let page = conversation
        .history_with_parts(&initial, revision, None, NonZeroU16::MIN, &cancel)
        .await?;
    assert!(matches!(page.history.messages.as_slice(), [message] if message.truncated));
    assert!(matches!(page.history.continuations.as_slice(), [None]));
    assert!(page.can_submit);
    let intent = conversation.prepare_submit(&initial, revision, MESSAGE)?;
    let original = intent.receipt_handle();
    let checkpoint = conversation.encode_submit_checkpoint(&initial, revision, &intent)?;
    let expected = original.encode_recovery_checkpoint(
        &initial,
        revision,
        original_source.binding_digest(),
    )?;
    assert!(checkpoint == expected);
    assert!(!String::from_utf8_lossy(&checkpoint).contains(MESSAGE));
    assert!(
        conversation
            .encode_submit_checkpoint(
                &initial,
                revision.checked_add(1).ok_or("revision")?,
                &intent
            )
            .is_err()
    );
    assert!(matches!(
        conversation.submit_prepared(intent, &cancel).await?,
        AssistantSubmitOutcome::RefreshRequired,
    ));
    assert!(!conversation.can_submit());
    assert!(original.is_recoverable());
    assert!(!original.has_owner_work_reference());
    assert_eq!(fault.guarded_reply.load(Ordering::SeqCst), 1);
    assert!(
        fault.wrote_after_arm.load(Ordering::Acquire),
        "response must reach the transport cutoff"
    );
    assert_eq!(endpoint.submit_calls.load(Ordering::SeqCst), 1);
    drop(conversation);

    let durable = tokio::fs::read(&endpoint.receipt).await?;
    let stored: StoredReceipt = serde_json::from_slice(&durable)?;
    let persisted_checkpoint: serde_json::Value = serde_json::from_slice(&checkpoint)?;
    assert_eq!(
        persisted_checkpoint["request"]["request_id"],
        stored.request_id.as_str()
    );
    assert_eq!(stored.device, *alice.node_id());
    assert!(stored.key == node_key_fingerprint(&alice.identity.public_key).ok_or("device pin")?);
    assert_eq!(stored.text_digest, ContentDigest::of(MESSAGE.as_bytes()));

    let reader = connect(
        &alice,
        &server,
        &transport,
        endpoint.clone(),
        crate::assistant_submit_receipt::connect_options(),
    )
    .await?;
    let reader = AssistantSubmitStatusConnection::new(reader);
    let recovered = reader
        .lookup_receipt(&initial, revision, &original, &cancel)
        .await?;
    assert!(recovered == stored.status);
    drop(reader);
    drop(transport);

    let successor = make_server()?;
    let mut rebuilt = endpoint.clone();
    rebuilt.instance.coordinator.epoch = NonZeroU64::MIN.checked_add(1).ok_or("next epoch")?;
    let current = &rebuilt.instance;
    let options = crate::assistant_submit_receipt::connect_options;
    let alice_status = connect(&alice, &server, &successor, rebuilt.clone(), options()).await?;
    let bob_status = connect(&bob, &server, &successor, rebuilt.clone(), options()).await?;
    let alice_source = alice_status.receipt_recovery_scope()?;
    let alice_status = AssistantSubmitStatusConnection::new(alice_status);
    // Checking before reopening the saved selection must send no RPC and
    // must keep the original handle and checkpoint available for recovery.
    assert!(matches!(
        alice_status
            .lookup_receipt(&initial, revision, &original, &cancel)
            .await,
        Err(PortError::Denied(_)),
    ));
    assert!(original.is_recoverable());
    assert_eq!(
        original.encode_recovery_checkpoint(
            &initial,
            revision,
            original_source.binding_digest()
        )?,
        checkpoint,
    );
    assert_eq!(endpoint.status_calls.load(Ordering::SeqCst), 1);
    original.purge();
    let bob_source = bob_status.receipt_recovery_scope()?;
    assert!(
        bob_source
            .restore_after_reselection(current, revision, &checkpoint)
            .is_err()
    );
    let mut same_request = persisted_checkpoint;
    same_request["source"] = serde_json::to_value(bob_source.binding_digest())?;
    // Exercise the server check as well as local checkpoint binding. B has the
    // same test request ID and digest, but its own verified transport key.
    let bob_handle = bob_source.restore_after_reselection(
        current,
        revision,
        &serde_json::to_vec(&same_request)?,
    )?;
    let alice_handle = alice_source.restore_after_reselection(current, revision, &checkpoint)?;
    let bob_status = AssistantSubmitStatusConnection::new(bob_status);
    let (alice_reply, bob_reply) = tokio::try_join!(
        alice_status.lookup_receipt(current, revision, &alice_handle, &cancel),
        bob_status.lookup_receipt(current, revision, &bob_handle, &cancel),
    )?;
    assert!(alice_reply == stored.status);
    assert!(matches!(bob_reply, AssistantSubmitStatus::Unknown));
    assert_eq!(endpoint.status_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        endpoint.submit_calls.load(Ordering::SeqCst),
        1,
        "no automatic resubmit"
    );
    assert_eq!(tokio::fs::read(&endpoint.receipt).await?, durable);
    Ok(())
}
