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
    use harw_protocol::session_wire::{
        ManualCloudWorkCommandV1 as Work, ManualCloudWorkReplyV1 as Receipt, PageParams,
        ProjectsParams, features,
    };
    use harw_session_host::{
        HostError, ProfileIndex, ProfileRow, ProfileShare, ShareMode, ShareSettings,
        index::{ProfilePage, ProjectPage, ResolvedProject},
        tool_host::ToolHost,
    };
    use harw_session_ws::codec::{CloseReason, Inbound, decode, encode_response};
    use harw_session_ws::dispatch::{Dispatched, dispatch};
    use harw_session_ws::{Message, WebSocketStream};
    use harw_types::{DeviceId, TenantId};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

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
    enum SocketEnd {
        Close(CloseReason),
        OversizedFrame,
        Disconnect,
    }

    type FixtureSocket = WebSocketStream<harw_node_transport::UpgradedIo>;

    impl SocketEnd {
        async fn send(self, ws: &mut FixtureSocket) -> TestResult {
            match self {
                Self::Close(reason) => {
                    ws.send(Message::Close(Some(reason.to_close_frame())))
                        .await?
                }
                Self::OversizedFrame => ws.send(Message::Binary(vec![0; 8192].into())).await?,
                Self::Disconnect => {}
            }
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum ReceiptFault {
        LoseAfterCommit(SocketEnd),
        RefuseBeforeCommit,
    }

    #[derive(Clone)]
    struct ReceiptFixture {
        tenant: TenantId,
        first_connection: Arc<Mutex<Option<ReceiptFault>>>,
    }

    impl ReceiptFixture {
        async fn serve(
            self,
            mut ws: FixtureSocket,
            host: SessionHost,
            peer: harw_node_transport::AuthenticatedPeer,
            key: Option<[u8; 32]>,
        ) -> TestResult {
            let fault = self
                .first_connection
                .lock()
                .map_err(|_| "receipt fixture poisoned")?
                .take();
            let device = DeviceId::try_from_str(peer.node_id.as_str())?;
            let device_principal = format!("device:{}", device.as_str());
            let mut identity = identity();
            identity.principal = Principal::trusted_ingress(
                PrincipalKind::Human,
                &device_principal,
                IngressSurface::Web,
                PermissionTier::Operator,
            );
            identity.actor = ApprovalActor::Operator {
                id: device_principal,
            };
            identity.zone = TrustZone::Remote;
            identity.strength = AuthStrength::MutualTls;
            identity.authenticated_node = Some(peer.node_id);
            identity.authenticated_key_fingerprint =
                Some(key.ok_or("fixture peer key unverified")?);
            identity.device = Some(device);
            identity.tenant = Some(self.tenant);
            let connection = identity.connection;
            let port = host.connect(identity)?;

            while let Some(frame) = ws.next().await {
                let Inbound::Request(request) = decode(frame?, &WsLimits::default())? else {
                    continue;
                };
                let creating = request.method == harw_protocol::methods::METHOD_MANUAL_CLOUD_WORK
                    && matches!(
                        serde_json::from_value::<Work>(request.params.clone())?,
                        Work::CreateEmpty { .. }
                    );
                if creating && matches!(fault, Some(ReceiptFault::RefuseBeforeCommit)) {
                    host.revoke_connection(connection);
                }
                let Dispatched::Response(reply) = dispatch(&port, request).await else {
                    return Err("fixture expected a response".into());
                };
                if creating
                    && reply.error.is_none()
                    && let Some(ReceiptFault::LoseAfterCommit(end)) = fault
                {
                    return end.send(&mut ws).await;
                }
                ws.send(encode_response(&reply)?).await?;
            }
            Ok(())
        }
    }

    /// The receipt fixture has no external profile sessions to read.
    struct EmptyProfileIndex(PathBuf);

    impl ProfileIndex for EmptyProfileIndex {
        fn sessions_root(&self) -> &Path {
            &self.0
        }

        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Ok(ProjectPage {
                projects: Vec::new(),
                next_cursor: None,
            })
        }

        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            Ok(ProfilePage {
                rows: Vec::new(),
                next_cursor: None,
            })
        }

        fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(None)
        }

        fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
            Ok(Vec::new())
        }

        fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
            Ok(None)
        }

        fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(None)
        }
    }

    #[derive(Clone)]
    struct Gate {
        host: SessionHost,
        shutdown: watch::Receiver<bool>,
        calls: Arc<AtomicUsize>,
        witnesses:
            tokio::sync::mpsc::UnboundedSender<harw_node_transport::OwnerProcessChannelBinding>,
        deny: bool,
        #[cfg(feature = "onion-files")]
        locator_generation: Option<u64>,
        end_hello: Option<SocketEnd>,
        receipts: Option<ReceiptFixture>,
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
            let Ok(peer) = peer_of(&request) else {
                return std::future::ready(Ok(denied));
            };
            if self.deny {
                return std::future::ready(Ok(denied));
            }
            #[cfg(feature = "onion-files")]
            if let Some(generation) = self.locator_generation {
                use harw_protocol::channel::{
                    CLIENT_ONION_SERVICE, ClientChannel, ONION_LOCATOR_GENERATION_HEADER,
                    ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
                };
                let Some((path, protocol)) = ClientChannel::Dod.session_wire_route() else {
                    return std::future::ready(Ok(denied));
                };
                let end = self.end_hello;
                let upgraded = upgrade::upgrade_server_for(
                    request, WsLimits::default().tungstenite_config(), path, protocol,
                    move |mut ws| async move {
                        let Some(Ok(message)) = ws.next().await else { return };
                        let Ok(Inbound::Request(request)) = decode(message, &WsLimits::default()) else { return };
                        if let Some(end) = end {
                            let _ = end.send(&mut ws).await;
                            return;
                        }
                        let ack = harw_protocol::session_wire::HelloAck {
                            wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
                            features: Vec::new(),
                            host_epoch: 0,
                            granted: ClientCaps::OBSERVE,
                        };
                        if let Ok(value) = serde_json::to_value(ack)
                            && let Ok(response) = encode_response(&harw_session_ws::codec::ok_response(request.id, value))
                        {
                            let _ = ws.send(response).await;
                        }
                        let _ = ws.next().await;
                    },
                );
                let response = match upgraded {
                    Ok(mut response) => {
                        let headers = response.headers_mut();
                        headers.insert(ONION_SERVICE_HEADER, http::HeaderValue::from_static(CLIENT_ONION_SERVICE));
                        if let Ok(value) = http::HeaderValue::try_from(generation.to_string()) {
                            headers.insert(ONION_LOCATOR_GENERATION_HEADER, value);
                        }
                        headers.insert(ONION_PUBLICATION_GENERATION_HEADER, http::HeaderValue::from_static("1"));
                        response.map(|_| Full::new(Bytes::new()))
                    }
                    Err(rejection) => upgrade::rejection_response(&rejection),
                };
                return std::future::ready(Ok(response));
            }
            let fingerprint = owner_process_channel_binding_of(&request).and_then(|witness| {
                let key = witness.verified_peer_key_fingerprint();
                let _ = self.witnesses.send(witness);
                key
            });
            let response = match (self.end_hello, self.receipts.clone()) {
                (None, None) => session_upgrade(request, self.host.clone(), self.shutdown.clone()),
                (end_hello, receipts) => {
                    let host = self.host.clone();
                    match upgrade::upgrade_server(
                        request,
                        WsLimits::default().tungstenite_config(),
                        move |mut ws| async move {
                            if let Some(end) = end_hello {
                                if matches!(ws.next().await, Some(Ok(Message::Text(_)))) {
                                    let _ = end.send(&mut ws).await;
                                }
                            } else if let Some(receipts) = receipts {
                                let _ = receipts.serve(ws, host, peer, fingerprint).await;
                            }
                        },
                    ) {
                        Ok(response) => response.map(|_| Full::new(Bytes::new())),
                        Err(rejection) => upgrade::rejection_response(&rejection),
                    }
                }
            };
            std::future::ready(Ok(response))
        }
    }

    struct Fixture {
        transport: NodeTransportServer,
        gate: Gate,
        temp: tempfile::TempDir,
        _shutdown: watch::Sender<bool>,
        witnesses:
            tokio::sync::mpsc::UnboundedReceiver<harw_node_transport::OwnerProcessChannelBinding>,
    }

    impl Fixture {
        fn new(server: &LocalNode, client: &LocalNode) -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let (shutdown, rx) = watch::channel(false);
            let (tx, witnesses) = tokio::sync::mpsc::unbounded_channel();
            Ok(Self {
                transport: NodeTransportServer::new(
                    server.clone(),
                    Arc::new(pinned(&[client])?),
                    ServerOptions::default(),
                )?,
                gate: Gate {
                    host: open_host(temp.path(), 0)?,
                    shutdown: rx,
                    calls: Arc::new(AtomicUsize::new(0)),
                    witnesses: tx,
                    deny: false,
                    #[cfg(feature = "onion-files")]
                    locator_generation: None,
                    end_hello: None,
                    receipts: None,
                },
                temp,
                _shutdown: shutdown,
                witnesses,
            })
        }

        fn with_receipts(mut self, fault: ReceiptFault) -> TestResult<Self> {
            let tenant = TenantId::try_from_str("receipt-tenant")?;
            self.gate.host = SessionHost::open_with_profile(
                HostConfig::new(self.temp.path().join("receipts")),
                Arc::new(ScriptDriver { deltas: 0 }),
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
                ToolHost::disabled(),
                ProfileShare {
                    settings: ShareSettings {
                        mode: ShareMode::Continue,
                        tenant: tenant.clone(),
                        legacy_rows: 0,
                        listener_tier: PermissionTier::Operator,
                    },
                    index: Arc::new(EmptyProfileIndex(self.temp.path().to_path_buf())),
                },
            )?;
            self.gate.receipts = Some(ReceiptFixture {
                tenant,
                first_connection: Arc::new(Mutex::new(Some(fault))),
            });
            Ok(self)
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
            (SocketEnd::Close(CloseReason::Revoked), ConnectFailureKind::AuthorityRevoked),
            (SocketEnd::Close(CloseReason::ProtocolError), ConnectFailureKind::Protocol),
            (SocketEnd::OversizedFrame, ConnectFailureKind::Protocol),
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
        let failure = failed_hello(SocketEnd::Disconnect).await?;
        assert_eq!(failure.stage(), ConnectStage::SessionHello);
        assert_eq!(failure.kind(), ConnectFailureKind::Unavailable);
        assert!(failure.is_retryable());
        Ok(())
    }

    async fn failed_hello(termination: SocketEnd) -> TestResult<harw_session_remote::ConnectFailure> {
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

    #[cfg(feature = "onion-files")]
    #[tokio::test]
    async fn optional_channel_requires_the_exact_publication_and_keeps_authority_verdicts() -> TestResult {
        use harw_node_transport::{ClientOptions, node_key_fingerprint};
        use harw_onion::rotation::LocatorGeneration;
        use harw_protocol::channel::ClientChannel;
        use harw_session_remote::{
            ChannelLiveness, ConnectFailure, IsolatedOnionChannel, PinnedOnionPublication,
            channel_manager::{ChannelKey, ChannelManager, ClientChannelScope},
            connect_onion_channel_over,
        };

        let device = node("device", 1)?;
        let worker = node("worker", 2)?;
        let node_key = node_key_fingerprint(&worker.identity.public_key).ok_or("missing worker pin")?;
        let device_key = node_key_fingerprint(&device.identity.public_key).ok_or("missing device pin")?;
        let pinset = Arc::new(pinned(&[&worker])?);
        let locator: harw_onion::OnionLocator = ONION.parse()?;
        let mut server = Fixture::new(&worker, &device)?;
        server.gate.locator_generation = Some(2);
        let address = server.listen().await?;
        let manager = ChannelManager::default();
        let make_dial = |address, expected| {
            let device = device.clone();
            let worker = worker.clone();
            let pinset = pinset.clone();
            let locator = locator.clone();
            move |attempt: ConnectCancellation| {
                let (device, worker, pinset, locator) = (device.clone(), worker.clone(), pinset.clone(), locator.clone());
                async move {
                    // Loopback fixture exercises real NodeTransport and the fixed
                    // authenticated upgrade/hello. It does not claim live Tor.
                    let io = tokio::net::TcpStream::connect(address).await
                        .map_err(|_| ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Unavailable))?;
                    connect_onion_channel_over(
                        IsolatedOnionChannel::Dod(Box::pin(io)),
                        PinnedOnionPublication {
                            node: worker.node_id(), key_fingerprint: node_key,
                            locator: &locator, locator_generation: expected,
                        },
                        &device, pinset.as_ref(), ConnectOptions::new("optional fixture"),
                        &ClientOptions::default(), &attempt,
                        ChannelLiveness::new(ConnectCancellation::new(), None),
                    ).await
                }
            }
        };
        let key = |expected| ChannelKey::client(
            device_key, worker.node_id().clone(), node_key, locator.clone(), ClientChannel::Dod,
            ClientChannelScope {
                profile_revision: std::num::NonZeroU64::MIN,
                locator_generation: expected,
                network_generation: manager.network_generation(),
                purpose: b"exact optional route",
            },
            &ConnectOptions::new("optional fixture"),
        );
        let cancellation = ConnectCancellation::new();
        let deadline = tokio::time::Instant::now() + WAIT;
        let old = LocatorGeneration::FIRST;
        let current = LocatorGeneration::new(2)?;
        let mismatch = manager.acquire(key(old)?, deadline, &cancellation, make_dial(address, old)).await
            .expect_err("generation 2 must not be accepted under generation 1");
        assert_eq!(mismatch.kind(), ConnectFailureKind::PinMismatch);
        let established = manager.acquire(key(current)?, deadline, &cancellation, make_dial(address, current)).await?;
        let cached = manager.acquire(key(current)?, deadline, &cancellation, |_| async {
            panic!("a second physical channel must not replace the exact ready key")
        }).await?;
        assert!(Arc::ptr_eq(&established, &cached));
        assert_eq!(server.gate.calls.load(Ordering::SeqCst), 2);

        for (deny, termination, stage, kind) in [
            (true, None, ConnectStage::Upgrade, ConnectFailureKind::AuthorityDenied),
            (false, Some(SocketEnd::Close(CloseReason::Revoked)), ConnectStage::SessionHello, ConnectFailureKind::AuthorityRevoked),
        ] {
            let mut denied = Fixture::new(&worker, &device)?;
            denied.gate.locator_generation = Some(2);
            denied.gate.deny = deny;
            denied.gate.end_hello = termination;
            let response = make_dial(denied.listen().await?, current)(cancellation.clone()).await
                .expect_err("the authority verdict must terminate the negotiation");
            assert_eq!(response.stage(), stage);
            assert_eq!(response.kind(), kind);
            assert!(!response.is_retryable());
        }
        Ok(())
    }

    #[tokio::test]
    async fn manual_work_lost_receipt_can_be_resolved_on_the_original_host() -> TestResult {
        for end in [
            SocketEnd::Close(CloseReason::Revoked),
            SocketEnd::Close(CloseReason::ProtocolError),
            SocketEnd::OversizedFrame,
        ] {
            let (port, connector, target, _server) =
                manual_work_connection(ReceiptFault::LoseAfterCommit(end)).await?;
            const ID: &str = "lost-receipt";
            let result = port
                .manual_cloud_work(Work::CreateEmpty {
                    operation_id: ID.into(),
                })
                .await;
            assert!(matches!(result, Err(PortError::Transport(_))), "{result:?}");
            let later = port.list().await;
            match end {
                SocketEnd::Close(CloseReason::Revoked) => {
                    assert!(matches!(later, Err(PortError::Revoked)))
                }
                _ => assert!(matches!(later, Err(PortError::Protocol(_)))),
            }

            // Resolve the original operation at exactly the same locator and
            // pin. This recovery sends no second CreateEmpty request.
            let recovered = connect_manual_work(&connector, &target).await?;
            let Receipt::Created { session } = recovered
                .manual_cloud_work(Work::Resolve {
                    operation_id: ID.into(),
                })
                .await?
            else {
                return Err("committed operation receipt is missing".into());
            };
            let sessions = recovered.list().await?;
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].session_id, session.session_id);
        }
        Ok(())
    }

    #[tokio::test]
    async fn manual_work_explicit_revocation_is_a_conclusive_refusal() -> TestResult {
        let (port, connector, target, _server) =
            manual_work_connection(ReceiptFault::RefuseBeforeCommit).await?;
        const ID: &str = "revoked-before-commit";
        let result = port
            .manual_cloud_work(Work::CreateEmpty {
                operation_id: ID.into(),
            })
            .await;
        assert!(matches!(result, Err(PortError::Revoked)), "{result:?}");

        let recovered = connect_manual_work(&connector, &target).await?;
        assert_eq!(
            recovered
                .manual_cloud_work(Work::Resolve {
                    operation_id: ID.into()
                })
                .await?,
            Receipt::Missing,
        );
        assert!(recovered.list().await?.is_empty());
        Ok(())
    }

    async fn manual_work_connection(
        fault: ReceiptFault,
    ) -> TestResult<(RemotePort, DirectConnector, ConnectionProfile, Fixture)> {
        let device = node("device", 1)?;
        let worker = node("worker", 2)?;
        let server = Fixture::new(&worker, &device)?.with_receipts(fault)?;
        let target = profile(&worker, Some(server.listen().await?), None)?;
        let connector = DirectConnector::new(device, Arc::new(pinned(&[&worker])?));
        let port = connect_manual_work(&connector, &target).await?;
        Ok((port, connector, target, server))
    }

    async fn connect_manual_work(
        connector: &DirectConnector,
        target: &ConnectionProfile,
    ) -> TestResult<RemotePort> {
        let mut options = ConnectOptions::new("receipt fixture");
        options.features.push(features::MANUAL_CLOUD_WORK_V1.into());
        options.limits.max_frame_bytes = 4096;
        let conn = connector
            .connect(
                target,
                RoutePolicy::DirectOptIn,
                options,
                &ConnectCancellation::new(),
            )
            .await?;
        assert!(
            conn.hello_ack()
                .features
                .iter()
                .any(|f| f == features::MANUAL_CLOUD_WORK_V1)
        );
        Ok(RemotePort::new(conn))
    }
}
