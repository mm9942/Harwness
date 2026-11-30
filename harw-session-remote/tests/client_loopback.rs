//! Client core against the real server stack: `harw-session-remote` →
//! HTTP/1 upgrade (`harw.session.v1`) → `harw-session-ws` → `SessionHost`
//! (memory transcripts and approvals) → a scripted turn driver. The transport
//! is an in-memory duplex (`connect_io`) or a real Unix socket
//! (`connect_unix`). No test panics: every failure is an `Err`.

use std::sync::Arc;
use std::time::Duration;

use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, CreateParams, DEFAULT_TAIL_ITEMS, HelloParams,
    HistoryParams, InterruptParams, SetEffortParams, SetModeParams, SetModelParams, StreamProfile,
    SubmitParams, SubmitResult,
};
use harw_protocol::{
    ClientCaps, FrameEnvelope, FrameSource, PortError, SessionFrame, SessionPort, TurnEvent,
};
use harw_session_host::approvals::MemoryApprovals;
use harw_session_host::driver::{
    CancelSignal, DriverEvent, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
};
use harw_session_host::replay::MemoryTranscripts;
use harw_session_host::{ClientIdentity, ConnectionId, HostConfig, SessionHost, caps_for_tier};
use harw_session_remote::{ConnectOptions, RemotePort, connect_io, connect_unix};
use harw_session_ws::{WsLimits, serve_connection, upgrade};
use harw_types::{
    ApprovalActor, ApprovalId, AuthStrength, IngressSurface, PermissionTier, Principal,
    PrincipalKind, ReviewDecision, SessionId, ThreadId, TrustZone, TurnId,
};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(10);

/// Emits `TurnStarted` and then `deltas` assistant deltas whose text is
/// `<submitted text>#<index>`.
struct ScriptDriver {
    deltas: usize,
}

impl TurnDriver for ScriptDriver {
    // This test double performs no privileged runtime/tool effects.
    fn prepare_execution(
        &self,
        _: &harw_types::SessionId,
        _: harw_session_host::driver::ExecutionAdmission,
    ) -> harw_session_host::driver::DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn run_turn(
        &self,
        input: TurnInput,
        _: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        let deltas = self.deltas;
        Box::pin(async move {
            let turn_id = TurnId::new();
            sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: turn_id.clone(),
                thread_id: ThreadId::new(),
            }));
            for index in 0..deltas {
                sink.emit(DriverEvent::Turn(TurnEvent::AssistantDelta {
                    turn_id: turn_id.clone(),
                    text: format!("{}#{index}", input.text),
                }));
            }
            Ok(TurnOutcome::Completed)
        })
    }
    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }
    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn identity() -> ClientIdentity {
    ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            "uid:1000",
            IngressSurface::Tui,
            PermissionTier::Operator,
        ),
        tenant: None,
        caps: caps_for_tier(PermissionTier::Operator),
        device: None,
        authenticated_node: None,
        authenticated_key_fingerprint: None,
        actor: ApprovalActor::Operator {
            id: "uid:1000".into(),
        },
        label: "loopback".into(),
        zone: TrustZone::Local,
        strength: AuthStrength::PeerCredential,
        connection: ConnectionId::next(),
        agent: None,
    }
}

fn open_host(dir: &std::path::Path, deltas: usize) -> TestResult<SessionHost> {
    Ok(SessionHost::open(
        HostConfig::new(dir.to_path_buf()),
        Arc::new(ScriptDriver { deltas }),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?)
}

/// Serve one HTTP/1 connection whose only route upgrades into the session
/// control plane for a fixed, already-authenticated identity.
fn serve<S>(io: S, host: SessionHost, shutdown: watch::Receiver<bool>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let service = service_fn(move |request: hyper::Request<Incoming>| {
            let response = session_upgrade(request, host.clone(), shutdown.clone());
            std::future::ready(Ok::<_, std::convert::Infallible>(response))
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), service)
            .with_upgrades()
            .await;
    });
}

fn session_upgrade(
    request: hyper::Request<Incoming>,
    host: SessionHost,
    shutdown: watch::Receiver<bool>,
) -> http::Response<Full<Bytes>> {
    let limits = WsLimits::default();
    match upgrade::upgrade_server(
        request,
        limits.tungstenite_config(),
        move |ws| async move {
            let Ok(port) = host.connect(identity()) else {
                return;
            };
            let _ = serve_connection(ws, Arc::new(port), limits, shutdown).await;
        },
    ) {
        Ok(response) => response.map(|_| Full::new(Bytes::new())),
        Err(rejection) => upgrade::rejection_response(&rejection),
    }
}

/// A client port over an in-memory duplex to a fresh host.
async fn connect(
    host: SessionHost,
    options: ConnectOptions,
) -> TestResult<(Arc<RemotePort>, watch::Sender<bool>)> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    serve(server_io, host, shutdown_rx);
    let connection = connect_io(client_io, options).await?;
    Ok((Arc::new(RemotePort::new(connection)), shutdown_tx))
}

fn attach_params(session: &SessionId) -> AttachParams {
    AttachParams {
        session_id: session.clone(),
        from: None,
        profile: StreamProfile::Full,
        tail_items: DEFAULT_TAIL_ITEMS,
    }
}

fn titled(title: &str) -> CreateParams {
    CreateParams {
        workspace: None,
        title: Some(title.to_owned()),
        fork_from: None,
    }
}

async fn next_frame(frames: &mut Box<dyn FrameSource>) -> TestResult<FrameEnvelope> {
    let frame = tokio::time::timeout(WAIT, frames.next()).await??;
    Ok(frame.ok_or("frame stream ended")?)
}

/// Read frames of `session` until the assistant delta `expected` shows up.
/// Any frame of another session on this stream is an error.
async fn wait_delta(
    frames: &mut Box<dyn FrameSource>,
    session: &SessionId,
    expected: &str,
) -> TestResult<FrameEnvelope> {
    for _ in 0..512 {
        let frame = next_frame(frames).await?;
        if &frame.session_id != session {
            return Err(format!(
                "frame of session {} on the stream of {}",
                frame.session_id.as_str(),
                session.as_str()
            )
            .into());
        }
        if let SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) = &frame.frame
            && text == expected
        {
            return Ok(frame);
        }
    }
    Err(format!("delta {expected:?} never arrived").into())
}

/// The call reached the host and was answered (success or a host refusal),
/// i.e. it is neither a transport failure nor a client wire error.
fn answered<T>(result: &Result<T, PortError>) -> bool {
    !matches!(
        result,
        Err(PortError::Transport(_) | PortError::Protocol(_))
    )
}

/// One of the overlapping callers: its response must be its own.
async fn create_then_set_model(port: Arc<RemotePort>, index: usize) -> TestResult {
    let title = format!("t{index}");
    let created = port.create(titled(&title)).await?;
    if created.title.as_deref() != Some(title.as_str()) {
        return Err(format!(
            "response mixed up: asked for {title:?}, got {:?}",
            created.title
        )
        .into());
    }
    // A second, dependent call on the new session.
    let model = port
        .set_model(SetModelParams {
            session_id: created.session_id,
            model: format!("m{index}"),
        })
        .await;
    if answered(&model) {
        Ok(())
    } else {
        Err(format!("set_model: {model:?}").into())
    }
}

#[tokio::test]
async fn hello_reports_granted_caps_and_epoch() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (port, _shutdown) = connect(open_host(dir.path(), 0)?, ConnectOptions::new("t")).await?;
    let ack = port.connection().hello_ack().clone();
    assert!(ack.granted.observe);
    assert!(ack.wire_minor >= 1);
    // `hello` on the port is the acknowledgement of the connect-time hello.
    let again = port
        .hello(HelloParams {
            client_label: "ignored".into(),
            wire_minor: 1,
            features: Vec::new(),
            requested_caps: None,
        })
        .await?;
    assert_eq!(again, ack);
    Ok(())
}

#[tokio::test]
async fn requested_caps_can_only_narrow() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut options = ConnectOptions::new("observer");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    let (port, _shutdown) = connect(open_host(dir.path(), 0)?, options).await?;
    let granted = port.connection().hello_ack().granted;
    assert!(granted.observe);
    assert!(!granted.steer);
    assert!(!granted.control);
    Ok(())
}

#[tokio::test]
async fn unix_socket_connect_hello_create_list() -> TestResult {
    let dir = tempfile::tempdir()?;
    let host = open_host(dir.path(), 0)?;
    let path = dir.path().join("s.sock");
    let listener = tokio::net::UnixListener::bind(&path)?;
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            serve(stream, host.clone(), shutdown_rx.clone());
        }
    });

    let connection = connect_unix(path, ConnectOptions::new("uds")).await?;
    let port = RemotePort::new(connection);
    assert!(port.list().await?.is_empty());
    let created = port.create(titled("over uds")).await?;
    assert_eq!(created.title.as_deref(), Some("over uds"));
    let listed = port.list().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, created.session_id);
    Ok(())
}

#[tokio::test]
async fn attach_submit_receives_turn_events_then_detach_ends_the_stream() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (port, _shutdown) = connect(open_host(dir.path(), 1)?, ConnectOptions::new("t")).await?;
    let created = port.create(titled("turns")).await?;
    let session = created.session_id.clone();

    let (ack, mut frames) = port.attach(attach_params(&session)).await?;
    assert_eq!(ack.session.session_id, session);

    let submitted = port
        .submit(SubmitParams {
            files: Vec::new(),
            session_id: session.clone(),
            text: "hi".into(),
            expect_head: ack.head,
            client_msg_id: "m1".into(),
            force: false,
            images: Vec::new(),
            rewind_before: None,
        })
        .await?;
    assert!(
        matches!(submitted, SubmitResult::Accepted { .. }),
        "{submitted:?}"
    );
    wait_delta(&mut frames, &session, "hi#0").await?;

    port.detach(session.clone()).await?;
    // Frames queued before the detach drain first; then the stream ends.
    for _ in 0..256 {
        if tokio::time::timeout(WAIT, frames.next()).await??.is_none() {
            return Ok(());
        }
    }
    Err("stream did not end after detach".into())
}

#[tokio::test]
async fn many_sessions_share_one_connection() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (port, _shutdown) = connect(open_host(dir.path(), 1)?, ConnectOptions::new("t")).await?;

    let mut attached = Vec::new();
    for name in ["a", "b", "c"] {
        let created = port.create(titled(name)).await?;
        let (ack, frames) = port.attach(attach_params(&created.session_id)).await?;
        attached.push((name, created.session_id, ack.head, frames));
    }
    for (name, session, head, _) in &attached {
        let result = port
            .submit(SubmitParams {
                files: Vec::new(),
                session_id: session.clone(),
                text: (*name).to_owned(),
                expect_head: *head,
                client_msg_id: format!("m-{name}"),
                force: false,
                images: Vec::new(),
                rewind_before: None,
            })
            .await?;
        assert!(
            matches!(result, SubmitResult::Accepted { .. }),
            "{result:?}"
        );
    }
    for (name, session, _, frames) in &mut attached {
        wait_delta(frames, session, &format!("{name}#0")).await?;
    }
    assert_eq!(port.list().await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn responses_correlate_under_interleaving() -> TestResult {
    let dir = tempfile::tempdir()?;
    // Every turn emits 300 deltas: a busy stream runs while requests overlap.
    let (port, _shutdown) = connect(open_host(dir.path(), 300)?, ConnectOptions::new("t")).await?;
    let busy = port.create(titled("busy")).await?;
    let busy_session = busy.session_id.clone();
    let (ack, mut frames) = port.attach(attach_params(&busy_session)).await?;

    let reader = tokio::spawn(async move {
        wait_delta(&mut frames, &busy_session, "flood#299")
            .await
            .map(|_| ())
    });
    port.submit(SubmitParams {
        files: Vec::new(),
        session_id: busy.session_id.clone(),
        text: "flood".into(),
        expect_head: ack.head,
        client_msg_id: "flood".into(),
        force: false,
        images: Vec::new(),
        rewind_before: None,
    })
    .await?;

    let mut tasks = Vec::new();
    for index in 0..16 {
        tasks.push(tokio::spawn(create_then_set_model(
            Arc::clone(&port),
            index,
        )));
    }
    for task in tasks {
        let outcome: TestResult = tokio::time::timeout(WAIT, task).await??;
        outcome?;
    }
    tokio::time::timeout(WAIT, reader).await???;
    assert_eq!(port.list().await?.len(), 17);
    Ok(())
}

#[tokio::test]
async fn every_port_method_reaches_the_host() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (port, _shutdown) = connect(open_host(dir.path(), 1)?, ConnectOptions::new("t")).await?;
    let created = port.create(titled("all")).await?;
    let session = created.session_id.clone();
    let (ack, _frames) = port.attach(attach_params(&session)).await?;

    let history = port
        .history(HistoryParams {
            session_id: session.clone(),
            before: ack.head,
            limit: 10,
        })
        .await;
    assert!(answered(&history), "{history:?}");
    let interrupt = port
        .interrupt(InterruptParams {
            session_id: session.clone(),
            turn_id: None,
        })
        .await;
    assert!(answered(&interrupt), "{interrupt:?}");
    let model = port
        .set_model(SetModelParams {
            session_id: session.clone(),
            model: "m".into(),
        })
        .await;
    assert!(answered(&model), "{model:?}");
    let mode = port
        .set_mode(SetModeParams {
            session_id: session.clone(),
            mode: "plan".into(),
        })
        .await;
    assert!(answered(&mode), "{mode:?}");
    let effort = port
        .set_effort(SetEffortParams {
            session_id: session.clone(),
            effort: "high".into(),
        })
        .await;
    assert!(answered(&effort), "{effort:?}");
    let respond = port
        .respond(ApprovalRespondParams {
            request_id: ApprovalId::try_from_str("missing").map_err(|e| e.to_string())?,
            decision: ReviewDecision::Approved,
            reason: None,
        })
        .await;
    assert!(answered(&respond), "{respond:?}");
    let resume = port.resume(session.clone()).await;
    assert!(answered(&resume), "{resume:?}");
    let close = port.close(session.clone()).await;
    assert!(answered(&close), "{close:?}");

    // Host refusals are typed, not transport errors.
    let unknown = SessionId::try_from_str("no-such-session").map_err(|e| e.to_string())?;
    let refused = port
        .set_model(SetModelParams {
            session_id: unknown,
            model: "m".into(),
        })
        .await;
    assert!(
        matches!(refused, Err(PortError::NotFound | PortError::Denied(_))),
        "{refused:?}"
    );
    Ok(())
}

mod authenticated_connector {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_node_transport::{
        LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeTransportServer,
        PinnedPeers, ServerOptions, SignFuture, SignerError, TranscriptWrappedSigner,
        TranscriptWrappedVerifier, owner_process_channel_binding_of, peer_of,
    };
    use harw_session_remote::{
        ConnectCancellation, ConnectFailureKind, ConnectStage, ConnectionProfile, DirectConnector,
        RoutePolicy,
    };
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use futures_util::{SinkExt, StreamExt};
    use harw_session_ws::codec::CloseReason;
    use harw_session_ws::Message;

    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    struct SeedSigner(PqdsaKeyPair);

    impl NodeSigner for SeedSigner {
        fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
            Box::pin(async move {
                let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
                let written = self.0.sign(transcript, &mut signature)
                    .map_err(|_| SignerError::new("fixture signer failed"))?;
                signature.truncate(written);
                Ok(signature)
            })
        }
    }

    fn node(name: &str, seed: u8) -> TestResult<LocalNode> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
            .map_err(|_| "fixture node seed")?;
        Ok(LocalNode::new(
            NodeIdentity {
                node_id: harw_types::NodeId::try_from_str(name)?,
                key_ref: format!("fixture/{name}"),
                public_key: key.public_key().as_ref().to_vec(),
            },
            Arc::new(TranscriptWrappedSigner::new(SeedSigner(key))),
        ))
    }

    fn pinned(nodes: &[&LocalNode]) -> TestResult<TranscriptWrappedVerifier<PinnedPeers>> {
        let mut pins = PinnedPeers::new();
        for node in nodes {
            pins.pin_identity(&node.identity)?;
        }
        Ok(TranscriptWrappedVerifier::new(pins))
    }

    fn profile(node: &LocalNode, direct: Option<SocketAddr>, onion: Option<&str>) -> TestResult<ConnectionProfile> {
        let json = serde_json::json!({
            "version": 1,
            "label": "loopback worker",
            "server_node_id": node.node_id().as_str(),
            "server_public_key_hex": hex::encode(&node.identity.public_key),
            "endpoint": direct.map(|addr| addr.to_string()).unwrap_or_default(),
            "onion": onion,
        });
        Ok(ConnectionProfile::from_json(&json.to_string())?)
    }

    #[derive(Clone, Copy)]
    enum HelloEnd {
        Close(CloseReason),
        OversizedFrame,
        Disconnect,
    }

    #[derive(Clone)]
    struct Gate {
        host: SessionHost,
        shutdown: watch::Receiver<bool>,
        calls: Arc<AtomicUsize>,
        witnesses: tokio::sync::mpsc::UnboundedSender<harw_node_transport::OwnerProcessChannelBinding>,
        deny: bool,
        end_hello: Option<HelloEnd>,
    }

    impl tower_service::Service<hyper::Request<Incoming>> for Gate {
        type Response = http::Response<Full<Bytes>>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: hyper::Request<Incoming>) -> Self::Future {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut denied = http::Response::new(Full::new(Bytes::new()));
            *denied.status_mut() = http::StatusCode::FORBIDDEN;
            if self.deny || peer_of(&request).is_err() {
                return std::future::ready(Ok(denied));
            }
            if let Some(witness) = owner_process_channel_binding_of(&request) {
                let _ = self.witnesses.send(witness);
            }
            let response = match self.end_hello {
                Some(termination) => match upgrade::upgrade_server(
                    request,
                    WsLimits::default().tungstenite_config(),
                    move |mut ws| async move {
                        let Some(Ok(Message::Text(_))) = ws.next().await else { return };
                        match termination {
                            HelloEnd::Close(reason) => {
                                let _ = ws.send(Message::Close(Some(reason.to_close_frame()))).await;
                            }
                            HelloEnd::OversizedFrame => {
                                let _ = ws.send(Message::Binary(vec![0; 8192].into())).await;
                            }
                            HelloEnd::Disconnect => {}
                        }
                    },
                ) {
                    Ok(response) => response.map(|_| Full::new(Bytes::new())),
                    Err(rejection) => upgrade::rejection_response(&rejection),
                },
                None => session_upgrade(request, self.host.clone(), self.shutdown.clone()),
            };
            std::future::ready(Ok(response))
        }
    }

    struct Fixture {
        transport: NodeTransportServer,
        gate: Gate,
        _temp: tempfile::TempDir,
        _shutdown: watch::Sender<bool>,
        witnesses: tokio::sync::mpsc::UnboundedReceiver<harw_node_transport::OwnerProcessChannelBinding>,
    }

    impl Fixture {
        fn new(server: &LocalNode, client: &LocalNode) -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let (shutdown, rx) = watch::channel(false);
            let (tx, witnesses) = tokio::sync::mpsc::unbounded_channel();
            Ok(Self {
                transport: NodeTransportServer::new(
                    server.clone(), Arc::new(pinned(&[client])?), ServerOptions::default(),
                )?,
                gate: Gate {
                    host: open_host(temp.path(), 0)?,
                    shutdown: rx,
                    calls: Arc::new(AtomicUsize::new(0)),
                    witnesses: tx,
                    deny: false,
                    end_hello: None,
                },
                _temp: temp,
                _shutdown: shutdown,
                witnesses,
            })
        }

        async fn listen(&self) -> TestResult<SocketAddr> {
            let tcp = TcpListener::bind("127.0.0.1:0").await?;
            let addr = tcp.local_addr()?;
            let transport = self.transport.clone();
            let gate = self.gate.clone();
            let mut shutdown = self.gate.shutdown.clone();
            tokio::spawn(async move {
                let _ = transport.serve_upgradable(tcp, gate, async move {
                    let _ = shutdown.changed().await;
                }).await;
            });
            Ok(addr)
        }
    }

    #[tokio::test]
    async fn one_connector_selects_two_authenticated_session_hosts() -> TestResult {
        let device = node("device", 1)?;
        let a = node("worker-a", 2)?;
        let b = node("worker-b", 3)?;
        let mut server_a = Fixture::new(&a, &device)?;
        let server_b = Fixture::new(&b, &device)?;
        let profile_a = profile(&a, Some(server_a.listen().await?), None)?;
        let profile_b = profile(&b, Some(server_b.listen().await?), None)?;
        let connector = DirectConnector::new(device, Arc::new(pinned(&[&a, &b])?));
        let cancellation = ConnectCancellation::new();
        let connect = |p| connector.connect(
            p, RoutePolicy::DirectOptIn, ConnectOptions::new("fleet test"), &cancellation,
        );
        let (one, two) = tokio::try_join!(connect(&profile_a), connect(&profile_b))?;
        assert_eq!(one.authenticated_node(), Some(a.node_id()));
        assert_eq!(two.authenticated_node(), Some(b.node_id()));
        let witness = server_a.witnesses.recv().await.ok_or("missing HTTP witness")?;
        assert!(!witness.is_live(), "old HTTP proof witness survived upgrade");
        let one = RemotePort::new(one);
        let two = RemotePort::new(two);
        assert!(one.connection().hello_ack().granted.observe);
        assert!(two.connection().hello_ack().granted.observe);
        one.create(titled("only on worker A")).await?;
        two.create(titled("only on worker B")).await?;
        assert_eq!(one.list().await?[0].title.as_deref(), Some("only on worker A"));
        assert_eq!(two.list().await?[0].title.as_deref(), Some("only on worker B"));
        Ok(())
    }

    #[tokio::test]
    async fn wrong_pin_and_untrusted_profile_are_terminal_before_upgrade() -> TestResult {
        let device = node("device", 1)?;
        let expected = node("worker", 2)?;
        let replacement = node("worker", 3)?;
        let server = Fixture::new(&replacement, &device)?;
        let locator = Some(server.listen().await?);
        let cancellation = ConnectCancellation::new();
        let trusted = DirectConnector::new(device.clone(), Arc::new(pinned(&[&expected])?));
        let untrusted = DirectConnector::new(device, Arc::new(pinned(&[])?));

        for (connector, target, stage, kind) in [
            (&trusted, profile(&expected, locator, None)?, ConnectStage::NodeHandshake, ConnectFailureKind::PinMismatch),
            (&trusted, profile(&replacement, locator, None)?, ConnectStage::Trust, ConnectFailureKind::PinMismatch),
            (&untrusted, profile(&replacement, locator, None)?, ConnectStage::Trust, ConnectFailureKind::UnknownPeer),
        ] {
            let error = connector.connect(
                &target, RoutePolicy::DirectOptIn, ConnectOptions::new("pin test"), &cancellation,
            ).await.expect_err("the selected store and peer must agree on the exact pin");
            assert_eq!(error.stage(), stage);
            assert_eq!(error.kind(), kind);
            assert!(!error.is_retryable());
        }
        assert_eq!(server.gate.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn route_policy_and_cancellation_stop_direct_dialing() -> TestResult {
        let device = node("device", 1)?;
        let worker = node("worker", 2)?;
        let idle_listener = TcpListener::bind("127.0.0.1:0").await?;
        let location = idle_listener.local_addr()?;
        let dual = profile(&worker, Some(location), Some(ONION))?;
        let connector = DirectConnector::new(device, Arc::new(pinned(&[&worker])?));
        let cancelled = ConnectCancellation::new();
        cancelled.cancel();
        let active = ConnectCancellation::new();
        for (route, target, token, requested_kind) in [
            (RoutePolicy::OnionOnly, dual.clone(), &active, ConnectFailureKind::UnsupportedRoute),
            (RoutePolicy::DirectOptIn, profile(&worker, None, Some(ONION))?, &active, ConnectFailureKind::MissingRoute),
            (RoutePolicy::DirectOptIn, dual.clone(), &cancelled, ConnectFailureKind::Cancelled),
        ] {
            let error = connector.connect(&target, route, ConnectOptions::new("route test"), token)
                .await.expect_err("route must be refused before dial");
            assert_eq!(error.kind(), requested_kind);
        }
        assert!(tokio::time::timeout(Duration::from_millis(20), idle_listener.accept()).await.is_err());

        let connecting = connector.connect(
            &dual, RoutePolicy::DirectOptIn, ConnectOptions::new("cancel test"), &active,
        );
        let interrupt = async {
            let (mut connection, _) = idle_listener.accept().await?;
            // Wait until real TLS bytes are on the socket and the node handshake
            // needs the peer. Keep draining after cancellation until EOF.
            connection.read_u8().await?;
            active.cancel();
            connection.read_to_end(&mut Vec::new()).await?;
            Ok::<_, std::io::Error>(())
        };
        let (result, interrupted) = tokio::time::timeout(WAIT, async { tokio::join!(connecting, interrupt) }).await?;
        interrupted?;
        let error = result.expect_err("in-flight handshake should be cancelled");
        assert_eq!(error.kind(), ConnectFailureKind::Cancelled);
        assert_eq!(error.stage(), ConnectStage::NodeHandshake);
        assert!(!error.is_retryable());
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_http_authority_refusal_is_terminal() -> TestResult {
        let device = node("device", 1)?;
        let worker = node("worker", 2)?;
        let mut server = Fixture::new(&worker, &device)?;
        server.gate.deny = true;
        let target = profile(&worker, Some(server.listen().await?), None)?;
        let connector = DirectConnector::new(device, Arc::new(pinned(&[&worker])?));
        let error = connector.connect(
            &target, RoutePolicy::DirectOptIn, ConnectOptions::new("refused"), &ConnectCancellation::new(),
        ).await.expect_err("authenticated transport alone does not grant sessions");
        assert_eq!(error.stage(), ConnectStage::Upgrade);
        assert_eq!(error.kind(), ConnectFailureKind::AuthorityDenied);
        assert!(!error.is_retryable());
        Ok(())
    }
    #[tokio::test]
    async fn hello_close_frames_preserve_terminal_revocation_and_protocol_errors() -> TestResult {
        for (termination, expected) in [
            (HelloEnd::Close(CloseReason::Revoked), ConnectFailureKind::AuthorityRevoked),
            (HelloEnd::Close(CloseReason::ProtocolError), ConnectFailureKind::Protocol),
            (HelloEnd::OversizedFrame, ConnectFailureKind::Protocol),
        ] {
            let failure = failed_hello(termination).await?;
            assert_eq!(failure.stage(), ConnectStage::SessionHello);
            assert_eq!(failure.kind(), expected);
            assert!(!failure.is_retryable());
        }
        Ok(())
    }

    #[tokio::test]
    async fn hello_disconnect_without_a_close_frame_is_retryable() -> TestResult {
        let failure = failed_hello(HelloEnd::Disconnect).await?;
        assert_eq!(failure.stage(), ConnectStage::SessionHello);
        assert_eq!(failure.kind(), ConnectFailureKind::Unavailable);
        assert!(failure.is_retryable());
        Ok(())
    }

    async fn failed_hello(termination: HelloEnd) -> TestResult<harw_session_remote::ConnectFailure> {
        let device = node("device", 1)?;
        let worker = node("worker", 2)?;
        let mut server = Fixture::new(&worker, &device)?;
        server.gate.end_hello = Some(termination);
        let target = profile(&worker, Some(server.listen().await?), None)?;
        let connector = DirectConnector::new(device, Arc::new(pinned(&[&worker])?));
        let mut options = ConnectOptions::new("hello termination");
        options.limits.max_frame_bytes = 4096;
        let failure = connector.connect(
            &target, RoutePolicy::DirectOptIn, options, &ConnectCancellation::new(),
        ).await.expect_err("the fixture terminates before hello succeeds");
        Ok(failure)
    }

}
