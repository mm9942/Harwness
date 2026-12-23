//! Connection driver tests (W00 §9: WS-02, WS-03, WS-05, WS-06, WS-07,
//! REV-01 at the transport level; R18 TG-11/TG-12 at the transport level)
//! over an in-memory duplex socket.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use harw_protocol::channel::ClientChannel;
use harw_protocol::cloud_files_v2::{
    CLOUD_FILES_V2_FEATURE, MAX_FILE_FRAMES_IN_FLIGHT, MAX_SEALED_FILE_FRAME, SealedFileFrame,
};
use harw_protocol::methods::{
    METHOD_GATEWAY_STATUS, METHOD_SESSION_ATTACH, METHOD_SESSION_HELLO, METHOD_SESSION_LIST,
    METHOD_TOOL_CALL, METHOD_TURN_SUBMIT,
};
use harw_protocol::session_wire::features::CLOUD_FILES_V1;
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, AttachParams, CreateParams, GatewayConnectionsResult,
    GatewayDrainParams, GatewayListenerInfo, GatewayListenerSetParams, GatewayListenersResult,
    GatewayRevokeParams, GatewayRevokeResult, GatewayStatus, GatewayToolRights,
    GatewayToolRightsParams, GatewayToolsResult, HelloAck, HelloParams, HistoryParams,
    InterruptParams, RespondResult, SessionSummary, SetEffortParams, SetModeParams, SetModelParams,
    SubmitParams, SubmitResult, error_codes,
};
use harw_protocol::{
    ClientCaps, Cursor, FrameEnvelope, FrameSource, GatewayPort, HostedState, PortError,
    PortFuture, ProtocolVersion, RequestEnvelope, ResponseEnvelope, SessionFrame, SessionPort,
    WireMessage,
};
use harw_types::SessionId;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::{ConnectionEnd, serve_connection, serve_connection_with};
use crate::codec::CloseReason;
use crate::dispatch::Ports;
use crate::limits::{RenewalLimits, WsLimits};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

mod domain_pressure;
mod frame_pressure;
mod plan_status;
mod wake;

struct ChannelSource(mpsc::Receiver<FrameEnvelope>);

impl FrameSource for ChannelSource {
    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
        Box::pin(async move { Ok(self.0.recv().await) })
    }
}

/// Port whose attach hands out test-controlled frame channels and whose
/// submit blocks until released.
struct FakePort {
    sources: Mutex<Vec<mpsc::Receiver<FrameEnvelope>>>,
    history: Vec<FrameEnvelope>,
    release: Arc<Notify>,
    hello_caps: ClientCaps,
    hellos: AtomicUsize,
    creates: AtomicUsize,
    file_pulls: AtomicUsize,
}

fn summary(session_id: SessionId) -> SessionSummary {
    SessionSummary {
        session_id,
        title: None,
        tenant: None,
        state: HostedState::Idle,
        attached: 1,
        updated_at: jiff::Timestamp::UNIX_EPOCH,
        model: None,
    }
}

impl SessionPort for FakePort {
    fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
        self.hellos.fetch_add(1, Ordering::Release);
        Box::pin(async move {
            Ok(HelloAck {
                wire_minor: params.wire_minor,
                features: params
                    .features
                    .into_iter()
                    .filter(|f| {
                        use harw_protocol::session_wire::features;
                        f == features::CLOUD_FILES_V1
                            || f == CLOUD_FILES_V2_FEATURE
                            || (f == features::PLAN_STATUS_V1 && self.hello_caps.observe)
                            || (f == features::BACKGROUND_RESULTS_V1 && self.hello_caps.observe)
                    })
                    .collect(),
                host_epoch: 1,
                granted: self.hello_caps,
            })
        })
    }
    fn plan_status(
        &self,
        query: harw_protocol::plan_status::PlanStatusRequest,
    ) -> PortFuture<'_, harw_protocol::plan_status::PlanStatusReply> {
        Box::pin(async move { plan_status::fixture(query) })
    }

    fn while_plan_status_current(
        &self,
        query: &harw_protocol::plan_status::PlanStatusRequest,
        reply: &harw_protocol::plan_status::PlanStatusReply,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        reply.validate_for(query)?;
        if query.session_id.as_str() == "revoked" {
            return Err(PortError::Revoked);
        }
        write()
    }

    fn cloud_file_chunk(
        &self,
        request: harw_protocol::cloud_files::ChunkRequest,
    ) -> PortFuture<'_, harw_protocol::cloud_files::FileChunk> {
        Box::pin(async move {
            self.file_pulls.fetch_add(1, Ordering::Release);
            Ok(harw_protocol::cloud_files::FileChunk {
                offset: request.offset,
                bytes: vec![0, 255],
                final_sha256: Some([42; 32]),
            })
        })
    }
    /// The first payload byte decides: 0 refuses, `n` echoes the frame after
    /// `n` times 10 ms.
    fn cloud_files_frame(&self, frame: SealedFileFrame) -> PortFuture<'_, SealedFileFrame> {
        self.file_pulls.fetch_add(1, Ordering::Release);
        Box::pin(async move {
            match frame.as_bytes().first().copied() {
                None | Some(0) => Err(PortError::Busy("fixture refusal".into())),
                Some(delay) => {
                    tokio::time::sleep(Duration::from_millis(u64::from(delay) * 10)).await;
                    Ok(frame)
                }
            }
        })
    }
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn create(&self, _: CreateParams) -> PortFuture<'_, SessionSummary> {
        self.creates.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(PortError::Denied("no".into())) })
    }
    fn attach(&self, params: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
        Box::pin(async move {
            let receiver = self.sources.lock().await.pop().ok_or(PortError::NotFound)?;
            let ack = AttachAck {
                session: summary(params.session_id),
                granted: ClientCaps::OPERATE,
                head: Cursor::default(),
                replay_from: Cursor::default(),
                host_epoch: 1,
            };
            Ok((
                ack,
                Box::new(ChannelSource(receiver)) as Box<dyn FrameSource>,
            ))
        })
    }
    fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn history(&self, params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
        Box::pin(async move {
            Ok(self
                .history
                .iter()
                .filter(|row| row.session_id == params.session_id)
                .cloned()
                .collect())
        })
    }
    fn submit(&self, _: SubmitParams) -> PortFuture<'_, SubmitResult> {
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            release.notified().await;
            Ok(SubmitResult::Accepted { position: 0 })
        })
    }
    fn interrupt(&self, _: InterruptParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn resume(&self, _: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self, _: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn respond(&self, _: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
        Box::pin(async { Ok(RespondResult::Resolved) })
    }
    fn set_model(&self, _: SetModelParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn set_mode(&self, _: SetModeParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn set_effort(&self, _: SetEffortParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct Harness {
    client: WebSocketStream<tokio::io::DuplexStream>,
    server: tokio::task::JoinHandle<ConnectionEnd>,
    senders: Vec<mpsc::Sender<FrameEnvelope>>,
    release: Arc<Notify>,
    _shutdown: watch::Sender<bool>,
}

async fn harness(limits: WsLimits, attachments: usize, capacity: usize) -> Harness {
    harness_with_history(limits, attachments, capacity, Vec::new()).await
}

async fn harness_with_history(
    limits: WsLimits,
    attachments: usize,
    capacity: usize,
    history: Vec<FrameEnvelope>,
) -> Harness {
    // A small socket buffer: bytes already handed to the socket are outside
    // the multiplexer's control, so the fairness test must bound them.
    let (client_io, server_io) = tokio::io::duplex(8 * 1024);
    let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let mut senders = Vec::new();
    let mut receivers = Vec::new();
    for _ in 0..attachments {
        let (tx, rx) = mpsc::channel(capacity);
        senders.push(tx);
        receivers.push(rx);
    }
    receivers.reverse();
    let release = Arc::new(Notify::new());
    let port = Arc::new(FakePort {
        sources: Mutex::new(receivers),
        history,
        release: Arc::clone(&release),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(serve_connection(server, port, limits, shutdown_rx));
    Harness {
        client,
        server,
        senders,
        release,
        _shutdown: shutdown_tx,
    }
}

fn request(id: &str, method: &str, params: serde_json::Value) -> TestResult<Message> {
    let envelope = RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: id.into(),
        method: method.into(),
        params,
        protocol: ProtocolVersion::default(),
    };
    Ok(Message::text(serde_json::to_string(&envelope)?))
}

enum Received {
    Response(ResponseEnvelope),
    Frame(FrameEnvelope),
    Closed(Option<u16>),
}

async fn receive(client: &mut WebSocketStream<tokio::io::DuplexStream>) -> TestResult<Received> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await?
            .ok_or("stream ended")??;
        match message {
            Message::Text(text) => match serde_json::from_str::<WireMessage>(text.as_str())? {
                WireMessage::Response(response) => return Ok(Received::Response(response)),
                WireMessage::Notification(notification) => {
                    let frame = serde_json::from_value(notification.params)?;
                    return Ok(Received::Frame(frame));
                }
                WireMessage::Request(_) => return Err("server sent a request".into()),
            },
            Message::Close(frame) => {
                return Ok(Received::Closed(frame.map(|frame| u16::from(frame.code))));
            }
            _ => {}
        }
    }
}

async fn response(
    client: &mut WebSocketStream<tokio::io::DuplexStream>,
) -> TestResult<ResponseEnvelope> {
    loop {
        match receive(client).await? {
            Received::Response(response) => return Ok(response),
            Received::Frame(_) => {}
            Received::Closed(code) => return Err(format!("closed: {code:?}").into()),
        }
    }
}

async fn say_hello(client: &mut WebSocketStream<tokio::io::DuplexStream>) -> TestResult {
    client
        .send(request(
            "h",
            METHOD_SESSION_HELLO,
            serde_json::json!({"client_label": "t", "wire_minor": 1}),
        )?)
        .await?;
    let ack = response(client).await?;
    assert!(ack.error.is_none(), "{ack:?}");
    Ok(())
}

#[tokio::test]
async fn file_bytes_use_one_correlated_binary_frame_only_after_negotiation() -> TestResult {
    use harw_protocol::{
        cloud_files::WIRE_MINOR, methods::METHOD_CLOUD_FILE_CHUNK, session_wire::features,
    };
    for enabled in [false, true] {
        let mut rig = harness(WsLimits::default(), 0, 1).await;
        let flags: Vec<_> = enabled
            .then_some(features::CLOUD_FILES_V1)
            .into_iter()
            .collect();
        rig.client
            .send(request(
                "hello",
                METHOD_SESSION_HELLO,
                serde_json::json!({
                    "client_label": "fixture", "wire_minor": WIRE_MINOR, "features": flags,
                }),
            )?)
            .await?;
        assert!(response(&mut rig.client).await?.error.is_none());
        rig.client
            .send(request(
                "pull",
                METHOD_CLOUD_FILE_CHUNK,
                serde_json::json!({"ticket":"test","offset":8}),
            )?)
            .await?;
        if enabled {
            let frame = tokio::time::timeout(Duration::from_secs(5), rig.client.next())
                .await?
                .ok_or("closed")??;
            let Message::Binary(data) = frame else {
                return Err("expected binary file response".into());
            };
            let (id, part) = crate::file_chunk::decode(&data)?;
            assert_eq!(id, "pull");
            assert_eq!(part.offset, 8);
            assert_eq!(part.bytes, [0, 255]);
            assert_eq!(part.final_sha256, Some([42; 32]));
        } else {
            assert_eq!(
                response(&mut rig.client)
                    .await?
                    .error
                    .ok_or("expected denial")?
                    .code,
                error_codes::DENIED
            );
        }
    }
    Ok(())
}

type Client = WebSocketStream<tokio::io::DuplexStream>;

struct SealedRig {
    client: Client,
    server: tokio::task::JoinHandle<ConnectionEnd>,
    port: Arc<FakePort>,
}

impl SealedRig {
    /// A connection without hello, limited to the methods `allowed` admits.
    async fn new(allowed: impl Fn(&str) -> bool + Send + 'static) -> Self {
        let (client_io, server_io) = tokio::io::duplex(8 * 1024);
        let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let port = Arc::new(FakePort {
            sources: Mutex::new(Vec::new()),
            history: Vec::new(),
            release: Arc::new(Notify::new()),
            hello_caps: ClientCaps::NONE,
            hellos: AtomicUsize::new(0),
            creates: AtomicUsize::new(0),
            file_pulls: AtomicUsize::new(0),
        });
        let server = tokio::spawn(super::serve_scoped_connection_until(
            server,
            Ports::session_only(port.clone()),
            WsLimits::default(),
            std::future::pending::<CloseReason>(),
            allowed,
        ));
        Self {
            client,
            server,
            port,
        }
    }

    /// An open connection with v1 and v2 granted.
    async fn negotiated() -> TestResult<Self> {
        let mut rig = Self::new(|_| true).await;
        say_files_hello(&mut rig.client, &[CLOUD_FILES_V1, CLOUD_FILES_V2_FEATURE]).await?;
        Ok(rig)
    }

    async fn send(&mut self, id: &str, payload: Vec<u8>) -> TestResult {
        self.client.send(sealed(id, payload)?).await?;
        Ok(())
    }

    async fn list(&mut self, id: &str) -> TestResult {
        self.client
            .send(request(id, METHOD_SESSION_LIST, serde_json::Value::Null)?)
            .await?;
        Ok(())
    }

    async fn expect_close(&mut self, reason: CloseReason) -> TestResult {
        match receive(&mut self.client).await? {
            Received::Closed(Some(code)) if code == reason.code() => Ok(()),
            Received::Closed(code) => Err(format!("closed as {code:?}").into()),
            Received::Response(_) | Received::Frame(_) => Err("expected a close".into()),
        }
    }

    fn calls(&self) -> usize {
        self.port.file_pulls.load(Ordering::Acquire)
    }
}

fn sealed(id: &str, payload: Vec<u8>) -> TestResult<Message> {
    Ok(crate::file_chunk::encode_sealed(
        id,
        &SealedFileFrame::new(payload)?,
    )?)
}

/// Says hello for `features` and requires that all of them are granted.
async fn say_files_hello(client: &mut Client, features: &[&str]) -> TestResult {
    client
        .send(request(
            "h",
            METHOD_SESSION_HELLO,
            serde_json::json!({
                "client_label": "files",
                "wire_minor": harw_protocol::cloud_files::WIRE_MINOR,
                "features": features,
            }),
        )?)
        .await?;
    let ack = response(client).await?.result.ok_or("hello refused")?;
    let ack: HelloAck = serde_json::from_value(ack)?;
    assert_eq!(ack.features, features);
    Ok(())
}

/// The next application message, binary ones included.
async fn next_message(client: &mut Client) -> TestResult<Message> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await?
            .ok_or("stream ended")??;
        if !matches!(message, Message::Ping(_) | Message::Pong(_)) {
            return Ok(message);
        }
    }
}

async fn next_sealed(client: &mut Client) -> TestResult<(String, Vec<u8>)> {
    let Message::Binary(data) = next_message(client).await? else {
        return Err("expected a sealed answer".into());
    };
    let (id, frame) = crate::file_chunk::decode_sealed(&data)?;
    Ok((id, frame.into_bytes()))
}

#[tokio::test]
async fn sealed_frames_need_negotiation_and_the_files_channel() -> TestResult {
    let both = [CLOUD_FILES_V1, CLOUD_FILES_V2_FEATURE];
    let mut early = SealedRig::new(|_| true).await;
    early.send("early", vec![1]).await?;
    early.expect_close(CloseReason::BinaryRefused).await?;
    assert_eq!(early.calls(), 0);

    let mut only_v1 = SealedRig::new(|_| true).await;
    say_files_hello(&mut only_v1.client, &both[..1]).await?;
    only_v1.send("v1", vec![1]).await?;
    only_v1.expect_close(CloseReason::BinaryRefused).await?;
    assert_eq!(only_v1.calls(), 0);

    // The grant alone is not enough on another channel.
    for channel in [ClientChannel::Session, ClientChannel::Dod] {
        let mut other = SealedRig::new(move |method| channel.admits_on_visit(method, false)).await;
        say_files_hello(&mut other.client, &both).await?;
        other.send("other", vec![1]).await?;
        other.expect_close(CloseReason::BinaryRefused).await?;
        assert_eq!(other.calls(), 0);
    }

    let mut files =
        SealedRig::new(|method| ClientChannel::Files.admits_on_visit(method, true)).await;
    say_files_hello(&mut files.client, &both).await?;
    files.send("files", vec![1, 9]).await?;
    assert_eq!(
        next_sealed(&mut files.client).await?,
        ("files".to_owned(), vec![1, 9])
    );
    assert_eq!(files.calls(), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn eight_sealed_frames_are_answered_in_the_order_they_finish() -> TestResult {
    let mut rig = SealedRig::negotiated().await?;
    let mut sent = Vec::new();
    for delay in (1..=8_u8).rev() {
        let (id, payload) = (format!("f{delay}"), vec![delay, 100 + delay]);
        rig.send(&id, payload.clone()).await?;
        sent.push((id, payload));
    }
    assert_eq!(sent.len(), MAX_FILE_FRAMES_IN_FLIGHT);
    for expected in sent.iter().rev() {
        assert_eq!(&next_sealed(&mut rig.client).await?, expected);
    }
    assert_eq!(rig.calls(), MAX_FILE_FRAMES_IN_FLIGHT);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn excess_duplicate_malformed_and_oversized_frames_end_the_connection() -> TestResult {
    let mut excess = SealedRig::negotiated().await?;
    for n in 0..=MAX_FILE_FRAMES_IN_FLIGHT {
        excess.send(&format!("f{n}"), vec![255]).await?;
    }
    excess.expect_close(CloseReason::ProtocolError).await?;
    assert!(excess.calls() <= MAX_FILE_FRAMES_IN_FLIGHT);

    let mut duplicate = SealedRig::negotiated().await?;
    duplicate.send("same", vec![255]).await?;
    duplicate.send("same", vec![255]).await?;
    duplicate.expect_close(CloseReason::ProtocolError).await?;
    assert!(duplicate.calls() <= 1);

    let mut oversized = b"HCF2\x01f".to_vec();
    oversized.resize(oversized.len() + MAX_SEALED_FILE_FRAME + 1, 1);
    for (data, reason) in [
        (
            b"HCF1\x01c\0\0\0\0\0\0\0\0\0x".to_vec(),
            CloseReason::ProtocolError,
        ),
        (vec![1, 2, 3], CloseReason::ProtocolError),
        (oversized, CloseReason::MessageTooBig),
    ] {
        let mut rig = SealedRig::negotiated().await?;
        rig.client.send(Message::binary(data)).await?;
        rig.expect_close(reason).await?;
        assert_eq!(rig.calls(), 0);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_sealed_frame_is_a_json_error_and_frees_its_slot() -> TestResult {
    let mut rig = SealedRig::negotiated().await?;
    rig.send("refused", vec![0]).await?;
    let refused = response(&mut rig.client).await?;
    assert_eq!(refused.id, "refused");
    assert_eq!(
        refused.error.map(|error| error.code),
        Some(error_codes::BUSY)
    );
    // The id and all eight slots are free again.
    rig.send("refused", vec![9]).await?;
    for n in 1..MAX_FILE_FRAMES_IN_FLIGHT {
        rig.send(&format!("f{n}"), vec![9]).await?;
    }
    for _ in 0..MAX_FILE_FRAMES_IN_FLIGHT {
        next_sealed(&mut rig.client).await?;
    }
    rig.list("after").await?;
    assert_eq!(response(&mut rig.client).await?.id, "after");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_slowly_read_part_restarts_the_idle_clock_but_an_unread_one_ends() -> TestResult {
    let mut part = vec![1; 64 * 1024];
    let mut rig = SealedRig::negotiated().await?;
    rig.send("slow", part.clone()).await?;
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(next_sealed(&mut rig.client).await?.1, part);
    // 65 seconds after the last message of the client, 25 after the write.
    tokio::time::sleep(Duration::from_secs(25)).await;
    rig.list("alive").await?;
    let alive = response(&mut rig.client).await?;
    assert_eq!(alive.id, "alive");
    assert!(alive.error.is_none());

    part[1] = 2;
    let started = tokio::time::Instant::now();
    rig.send("unread", part).await?;
    let end = tokio::time::timeout(Duration::from_secs(55), &mut rig.server).await??;
    assert!(matches!(end, ConnectionEnd::Transport(_)), "{end:?}");
    assert!(started.elapsed() >= super::SEALED_FILE_WRITE_TIMEOUT);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_reply_overtakes_sealed_answers_that_are_ready() -> TestResult {
    let mut rig = SealedRig::negotiated().await?;
    for n in 0..MAX_FILE_FRAMES_IN_FLIGHT {
        rig.send(&format!("f{n}"), vec![100; 64 * 1024]).await?;
    }
    // All answers are ready and the first one blocks on the unread socket.
    tokio::time::sleep(Duration::from_secs(2)).await;
    rig.list("control").await?;
    let mut parts = 0;
    let mut parts_before_reply = None;
    while parts < MAX_FILE_FRAMES_IN_FLIGHT || parts_before_reply.is_none() {
        match next_message(&mut rig.client).await? {
            Message::Binary(_) => parts += 1,
            Message::Text(_) => parts_before_reply = Some(parts),
            other => return Err(format!("unexpected message {other:?}").into()),
        }
    }
    assert!(parts_before_reply.is_some_and(|parts| parts <= 2));
    assert_eq!(parts, MAX_FILE_FRAMES_IN_FLIGHT);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lost_client_ends_the_connection_without_repeating_its_frame() -> TestResult {
    let SealedRig {
        mut client,
        server,
        port,
    } = SealedRig::negotiated().await?;
    client.send(sealed("lost", vec![1; 64 * 1024])?).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    drop(client);
    let end = tokio::time::timeout(Duration::from_secs(5), server).await??;
    assert!(matches!(
        end,
        ConnectionEnd::PeerClosed | ConnectionEnd::Transport(_)
    ));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(port.file_pulls.load(Ordering::Acquire), 1);
    Ok(())
}

fn session(id: &str) -> TestResult<SessionId> {
    Ok(SessionId::try_from_str(id)?)
}

fn frame(session_id: &SessionId, n: u64) -> FrameEnvelope {
    FrameEnvelope {
        session_id: session_id.clone(),
        cursor: Cursor {
            generation: 0,
            durable: n,
            live: 0,
        },
        frame: SessionFrame::Heartbeat,
    }
}

#[tokio::test]
async fn calls_before_hello_are_refused() -> TestResult {
    // WS-02
    let mut h = harness(WsLimits::default(), 0, 1).await;
    h.client
        .send(request("1", METHOD_SESSION_LIST, serde_json::Value::Null)?)
        .await?;
    let refused = response(&mut h.client).await?;
    assert_eq!(
        refused.error.map(|e| e.code),
        Some(error_codes::HELLO_REQUIRED)
    );
    say_hello(&mut h.client).await?;
    h.client
        .send(request("2", METHOD_SESSION_LIST, serde_json::Value::Null)?)
        .await?;
    assert!(response(&mut h.client).await?.error.is_none());
    Ok(())
}

#[tokio::test]
async fn missing_hello_times_out() -> TestResult {
    let limits = WsLimits {
        hello_timeout: Duration::from_millis(50),
        ..WsLimits::default()
    };
    let mut h = harness(limits, 0, 1).await;
    let closed = receive(&mut h.client).await?;
    assert!(
        matches!(closed, Received::Closed(Some(code)) if code == CloseReason::HelloTimeout.code())
    );
    assert_eq!(
        h.server.await?,
        ConnectionEnd::Closed(CloseReason::HelloTimeout)
    );
    Ok(())
}

#[tokio::test]
async fn binary_and_oversized_messages_close_the_connection() -> TestResult {
    // WS-03
    let mut h = harness(WsLimits::default(), 0, 1).await;
    h.client.send(Message::binary(vec![1_u8, 2, 3])).await?;
    assert!(matches!(
        receive(&mut h.client).await?,
        Received::Closed(Some(code)) if code == CloseReason::BinaryRefused.code()
    ));

    let limits = WsLimits {
        max_message_bytes: 64,
        ..WsLimits::default()
    };
    let mut h = harness(limits, 0, 1).await;
    h.client.send(Message::text("x".repeat(1024))).await?;
    assert!(matches!(
        receive(&mut h.client).await?,
        Received::Closed(Some(_))
    ));
    Ok(())
}

#[tokio::test]
async fn duplicate_in_flight_id_is_refused_and_client_responses_close() -> TestResult {
    // WS-05
    let mut h = harness(WsLimits::default(), 0, 1).await;
    say_hello(&mut h.client).await?;
    let params = serde_json::json!({
        "session_id": "s", "text": "x",
        "expect_head": {"generation": 0, "durable": 0, "live": 0},
        "client_msg_id": "m"
    });
    h.client
        .send(request("dup", METHOD_TURN_SUBMIT, params.clone())?)
        .await?;
    h.client
        .send(request("dup", METHOD_TURN_SUBMIT, params)?)
        .await?;
    let refused = response(&mut h.client).await?;
    assert_eq!(refused.id, "dup");
    assert_eq!(
        refused.error.map(|e| e.code),
        Some(error_codes::INVALID_PARAMS)
    );
    h.release.notify_one();
    assert!(response(&mut h.client).await?.error.is_none());

    let stray = ResponseEnvelope {
        jsonrpc: "2.0".into(),
        id: "never-sent".into(),
        result: Some(serde_json::Value::Null),
        error: None,
    };
    h.client
        .send(Message::text(serde_json::to_string(&stray)?))
        .await?;
    assert!(matches!(
        receive(&mut h.client).await?,
        Received::Closed(Some(code)) if code == CloseReason::ProtocolError.code()
    ));
    Ok(())
}

#[tokio::test]
async fn two_attachments_both_make_progress() -> TestResult {
    // WS-06
    let mut h = harness(WsLimits::default(), 2, 64).await;
    say_hello(&mut h.client).await?;
    let (a, b) = (session("a")?, session("b")?);
    for (id, s) in [("1", &a), ("2", &b)] {
        h.client
            .send(request(
                id,
                METHOD_SESSION_ATTACH,
                serde_json::json!({"session_id": s.as_str()}),
            )?)
            .await?;
        assert!(response(&mut h.client).await?.error.is_none());
    }
    for n in 0..5 {
        h.senders[0].send(frame(&a, n)).await?;
        h.senders[1].send(frame(&b, n)).await?;
    }
    let (mut seen_a, mut seen_b) = (0, 0);
    while seen_a < 5 || seen_b < 5 {
        if let Received::Frame(frame) = receive(&mut h.client).await? {
            if frame.session_id == a {
                seen_a += 1;
            } else if frame.session_id == b {
                seen_b += 1;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn delta_flood_does_not_starve_a_response() -> TestResult {
    // WS-07
    let limits = WsLimits::default();
    let buffer = limits.attachment_buffer;
    let mut h = harness(limits, 1, 4096).await;
    say_hello(&mut h.client).await?;
    let flooded = session("flood")?;
    h.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id": flooded.as_str()}),
        )?)
        .await?;
    assert!(response(&mut h.client).await?.error.is_none());
    for n in 0..4000 {
        h.senders[0].send(frame(&flooded, n)).await?;
    }
    h.client
        .send(request("q", METHOD_SESSION_LIST, serde_json::Value::Null)?)
        .await?;
    let mut frames_before = 0usize;
    loop {
        match receive(&mut h.client).await? {
            Received::Frame(_) => frames_before += 1,
            Received::Response(response) => {
                assert_eq!(response.id, "q");
                break;
            }
            Received::Closed(code) => return Err(format!("closed {code:?}").into()),
        }
    }
    assert!(
        frames_before <= buffer * 4 + 64,
        "response waited behind {frames_before} frames"
    );
    Ok(())
}

#[tokio::test]
async fn revoked_frame_closes_the_connection() -> TestResult {
    // REV-01 (transport side)
    let mut h = harness(WsLimits::default(), 1, 8).await;
    say_hello(&mut h.client).await?;
    let s = session("r")?;
    h.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id": s.as_str()}),
        )?)
        .await?;
    assert!(response(&mut h.client).await?.error.is_none());
    h.senders[0]
        .send(FrameEnvelope {
            session_id: s.clone(),
            cursor: Cursor::default(),
            frame: SessionFrame::Revoked,
        })
        .await?;
    assert!(matches!(receive(&mut h.client).await?, Received::Frame(_)));
    assert!(matches!(
        receive(&mut h.client).await?,
        Received::Closed(Some(code)) if code == CloseReason::Revoked.code()
    ));
    assert_eq!(h.server.await?, ConnectionEnd::Closed(CloseReason::Revoked));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn age_limit_closes_as_draining_without_answering_a_running_submit() -> TestResult {
    let limits = WsLimits {
        renewal: Some(RenewalLimits {
            max_age: Duration::from_secs(1),
            ..RenewalLimits::DEFAULT
        }),
        ..WsLimits::default()
    };
    let mut h = harness(limits, 1, 8).await;
    say_hello(&mut h.client).await?;
    h.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id": "aged"}),
        )?)
        .await?;
    assert!(response(&mut h.client).await?.error.is_none());
    h.client
        .send(request(
            "running",
            METHOD_TURN_SUBMIT,
            serde_json::json!({
                "session_id": "aged", "text": "x",
                "expect_head": {"generation": 0, "durable": 0, "live": 0},
                "client_msg_id": "m"
            }),
        )?)
        .await?;
    // The outcome of the submit stays open; nothing may stand in for it.
    assert!(matches!(
        receive(&mut h.client).await?,
        Received::Closed(Some(code)) if code == CloseReason::Draining.code()
    ));
    assert_eq!(
        h.server.await?,
        ConnectionEnd::Closed(CloseReason::Draining)
    );
    Ok(())
}

#[tokio::test]
async fn outgoing_frames_count_towards_the_byte_limit() -> TestResult {
    const QUEUED: u64 = 64;
    let limits = WsLimits {
        renewal: Some(RenewalLimits {
            max_bytes: 4096,
            ..RenewalLimits::DEFAULT
        }),
        ..WsLimits::default()
    };
    let mut h = harness(limits, 1, 64).await;
    say_hello(&mut h.client).await?;
    let s = session("busy")?;
    h.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id": s.as_str()}),
        )?)
        .await?;
    assert!(response(&mut h.client).await?.error.is_none());
    for n in 0..QUEUED {
        h.senders[0].try_send(frame(&s, n))?;
    }
    let mut delivered = 0;
    let code = loop {
        match receive(&mut h.client).await? {
            Received::Frame(_) => delivered += 1,
            Received::Response(response) => {
                return Err(format!("unexpected response {}", response.id).into());
            }
            Received::Closed(code) => break code,
        }
    };
    assert_eq!(code, Some(CloseReason::Draining.code()));
    assert!((1..QUEUED).contains(&delivered), "{delivered} frames");
    assert_eq!(
        h.server.await?,
        ConnectionEnd::Closed(CloseReason::Draining)
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_connection_without_a_policy_has_no_age_limit() -> TestResult {
    let quiet = Duration::from_secs(24 * 60 * 60);
    let limits = WsLimits {
        hello_timeout: quiet,
        ping_interval: quiet,
        idle_timeout: quiet,
        renewal: None,
        ..WsLimits::default()
    };
    let mut h = harness(limits, 0, 1).await;
    say_hello(&mut h.client).await?;
    tokio::time::sleep(RenewalLimits::DEFAULT.max_age * 2).await;
    h.client
        .send(request("l", METHOD_SESSION_LIST, serde_json::Value::Null)?)
        .await?;
    let listed = response(&mut h.client).await?;
    assert_eq!(listed.id, "l");
    assert!(listed.error.is_none());
    Ok(())
}

/// Gateway port that counts calls and answers every one `NotFound`.
#[derive(Default)]
struct CountingGateway {
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingGateway {
    fn miss<T: Send + 'static>(&self) -> PortFuture<'_, T> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn count(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl GatewayPort for CountingGateway {
    fn status(&self) -> PortFuture<'_, GatewayStatus> {
        self.miss()
    }
    fn connections(&self) -> PortFuture<'_, GatewayConnectionsResult> {
        self.miss()
    }
    fn sessions(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        self.miss()
    }
    fn listeners(&self) -> PortFuture<'_, GatewayListenersResult> {
        self.miss()
    }
    fn tools(&self) -> PortFuture<'_, GatewayToolsResult> {
        self.miss()
    }
    fn revoke_connection(&self, _: GatewayRevokeParams) -> PortFuture<'_, GatewayRevokeResult> {
        self.miss()
    }
    fn drain(&self, _: GatewayDrainParams) -> PortFuture<'_, GatewayStatus> {
        self.miss()
    }
    fn set_listener(&self, _: GatewayListenerSetParams) -> PortFuture<'_, GatewayListenerInfo> {
        self.miss()
    }
    fn grant_tools(&self, _: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights> {
        self.miss()
    }
    fn narrow_tools(&self, _: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights> {
        self.miss()
    }
}

/// TG-12 at the transport level: the caps the host granted at hello gate
/// `gateway.*` before the port; `tool.*` without a tool port is
/// `METHOD_NOT_FOUND`; nothing R18 passes the hello gate.
#[tokio::test]
async fn r18_methods_follow_the_caps_granted_at_hello() -> TestResult {
    let cases = [
        (ClientCaps::OPERATE, error_codes::DENIED, 0),
        (
            ClientCaps::OPERATE.with(ClientCaps::GATEWAY_READ),
            error_codes::NOT_FOUND,
            1,
        ),
    ];
    for (caps, expected, port_calls) in cases {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let session = Arc::new(FakePort {
            sources: Mutex::new(Vec::new()),
            history: Vec::new(),
            release: Arc::new(Notify::new()),
            hello_caps: caps,
            hellos: AtomicUsize::new(0),
            creates: AtomicUsize::new(0),
            file_pulls: AtomicUsize::new(0),
        });
        let gateway = Arc::new(CountingGateway::default());
        let ports = Ports {
            session,
            tools: None,
            gateway: Some(Arc::clone(&gateway) as Arc<dyn GatewayPort>),
            agent_tools: None,
            assistant_presentation: None,
            dod_carrier: None,
        };
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let _server = tokio::spawn(serve_connection_with(
            server,
            ports,
            WsLimits::default(),
            shutdown_rx,
        ));

        client
            .send(request(
                "0",
                METHOD_GATEWAY_STATUS,
                serde_json::Value::Null,
            )?)
            .await?;
        let early = response(&mut client).await?;
        assert_eq!(
            early.error.map(|e| e.code),
            Some(error_codes::HELLO_REQUIRED)
        );
        say_hello(&mut client).await?;
        client
            .send(request(
                "1",
                METHOD_GATEWAY_STATUS,
                serde_json::Value::Null,
            )?)
            .await?;
        let status = response(&mut client).await?;
        assert_eq!(status.error.map(|e| e.code), Some(expected));
        client
            .send(request("2", METHOD_TOOL_CALL, serde_json::json!({}))?)
            .await?;
        let tool = response(&mut client).await?;
        assert_eq!(
            tool.error.map(|e| e.code),
            Some(error_codes::METHOD_NOT_FOUND)
        );
        assert_eq!(gateway.count(), port_calls);
    }
    Ok(())
}

struct TestAdmission(watch::Receiver<bool>);

impl super::ConnectionAdmission for TestAdmission {
    fn admit_request(&self) -> Result<(), CloseReason> {
        if *self.0.borrow() {
            Err(CloseReason::Draining)
        } else {
            Ok(())
        }
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.admit_request()
    }

    fn retired(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CloseReason> + Send + '_>> {
        let mut retired = self.0.clone();
        Box::pin(async move {
            let _ = retired.wait_for(|retired| *retired).await;
            CloseReason::Draining
        })
    }
}

#[tokio::test]
async fn queued_dispatch_checks_exact_admission_before_first_effect() -> TestResult {
    use tokio::sync::Semaphore;

    let port = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let ports = Ports::session_only(port.clone());
    let (retire, live) = watch::channel(false);
    let gate: Arc<dyn super::ConnectionAdmission> = Arc::new(TestAdmission(live));
    let in_flight = Arc::new(Semaphore::new(1));
    let (done_tx, mut done_rx) = mpsc::channel(1);
    let (denial_tx, denials) = watch::channel(None);
    let outcome = super::admit_request(
        RequestEnvelope {
            jsonrpc: "2.0".into(),
            id: "queued-create".into(),
            protocol: ProtocolVersion::default(),
            method: harw_protocol::methods::METHOD_SESSION_CREATE.into(),
            params: serde_json::to_value(CreateParams::default())?,
        },
        &ports,
        ClientCaps::OPERATE,
        false,
        &WsLimits::default(),
        &in_flight,
        &done_tx,
        &denial_tx,
        &mut Default::default(),
        &mut None,
        true,
        0,
        Some(&gate),
    );
    assert!(outcome.is_none());
    assert_eq!(in_flight.available_permits(), 0);
    // The test runtime is current-thread and the dispatch cannot first poll
    // before this exact retirement.
    retire.send_replace(true);
    let _finished = tokio::time::timeout(Duration::from_secs(2), in_flight.acquire()).await??;
    assert_eq!(port.creates.load(Ordering::Relaxed), 0);
    assert!(done_rx.try_recv().is_err());
    assert_eq!(*denials.borrow(), Some(CloseReason::Draining));
    Ok(())
}

// Models a supported enabled-bit transition without an event on the permanent
// owner retirement future.
#[derive(Default)]
struct EnabledBit {
    disabled: AtomicBool,
    checked: Notify,
    denials: AtomicUsize,
}

impl EnabledBit {
    fn check(&self) -> Result<(), CloseReason> {
        self.checked.notify_one();
        if self.disabled.swap(false, Ordering::AcqRel) {
            self.denials.fetch_add(1, Ordering::Release);
            return Err(CloseReason::Draining);
        }
        Ok(())
    }
}

impl super::ConnectionAdmission for EnabledBit {
    fn admit_request(&self) -> Result<(), CloseReason> {
        self.check()
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.check()
    }

    fn retired(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CloseReason> + Send + '_>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn transient_denial_of_queued_hello_ends_the_driver_and_its_request_ids() -> TestResult {
    let (client, server) = tokio::io::duplex(8192);
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let gate = Arc::new(EnabledBit::default());
    let initial_handoff = gate.clone();
    let port = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let server = tokio::spawn(super::serve_admitted_scoped_connection_until(
        server,
        Ports::session_only(port),
        WsLimits::default(),
        gate.clone(),
        move |_| {
            initial_handoff.disabled.store(true, Ordering::Release);
            true
        },
    ));
    client
        .send(request(
            "same-id",
            METHOD_SESSION_HELLO,
            serde_json::json!({
                "client_label": "transient denial fixture", "wire_minor": 1, "features": [],
            }),
        )?)
        .await?;
    let message = tokio::time::timeout(Duration::from_secs(2), client.next())
        .await?
        .ok_or("driver abandoned the hello without ending the carrier")??;
    assert!(matches!(message, Message::Close(Some(frame))
        if u16::from(frame.code) == CloseReason::Draining.code()));
    assert_eq!(gate.denials.load(Ordering::Acquire), 1);
    assert!(!gate.disabled.load(Ordering::Acquire));
    assert!(matches!(
        server.await?,
        ConnectionEnd::Closed(CloseReason::Draining)
    ));
    Ok(())
}

#[tokio::test]
async fn first_detached_denial_fences_all_other_queued_effects() -> TestResult {
    let gate = Arc::new(EnabledBit::default());
    let admission: Arc<dyn super::ConnectionAdmission> = gate.clone();
    let port = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let ports = Ports::session_only(port.clone());
    let in_flight = Arc::new(tokio::sync::Semaphore::new(2));
    let (done_tx, mut done_rx) = mpsc::channel(2);
    let (denial_tx, denials) = watch::channel(None);
    let mut ids = std::collections::HashSet::new();
    for id in ["first", "second"] {
        let outcome = super::admit_request(
            RequestEnvelope {
                jsonrpc: "2.0".into(),
                id: id.into(),
                protocol: ProtocolVersion::default(),
                method: harw_protocol::methods::METHOD_SESSION_CREATE.into(),
                params: serde_json::to_value(CreateParams::default())?,
            },
            &ports,
            ClientCaps::OPERATE,
            false,
            &WsLimits::default(),
            &in_flight,
            &done_tx,
            &denial_tx,
            &mut ids,
            &mut None,
            true,
            0,
            Some(&admission),
        );
        assert!(outcome.is_none());
    }
    assert_eq!(ids.len(), 2);
    assert_eq!(in_flight.available_permits(), 0);

    // Both tasks first poll after the temporary disable. The first records
    // the denial and restores the external enabled bit. No driver consumes
    // retirement until after both tasks have had a chance to dispatch.
    gate.disabled.store(true, Ordering::Release);
    let _finished =
        tokio::time::timeout(Duration::from_secs(2), in_flight.acquire_many(2)).await??;
    assert!(!gate.disabled.load(Ordering::Acquire));
    assert_eq!(gate.denials.load(Ordering::Acquire), 1);
    assert_eq!(*denials.borrow(), Some(CloseReason::Draining));
    assert_eq!(port.creates.load(Ordering::Acquire), 0);
    assert!(done_rx.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn transient_denial_after_reply_reservation_discards_all_waiting_replies() -> TestResult {
    use crate::dispatch::Dispatched;

    let gate = Arc::new(EnabledBit::default());
    let admission: Arc<dyn super::ConnectionAdmission> = gate.clone();
    let port = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let ports = Ports::session_only(port.clone());
    let in_flight = Arc::new(tokio::sync::Semaphore::new(2));
    let (done_tx, mut done_rx) = mpsc::channel(1);
    let (denial_tx, denials) = watch::channel(None);
    let mut ids = std::collections::HashSet::new();
    done_tx
        .send(super::Finished {
            request_id: "already-buffered".into(),
            _slot: Arc::new(tokio::sync::Semaphore::new(1)).try_acquire_owned()?,
            dispatched: Dispatched::Response(crate::codec::ok_response(
                "already-buffered".into(),
                serde_json::Value::Null,
            )),
        })
        .await
        .map_err(|_| "fixture response queue closed")?;

    for (id, method, params) in [
        (
            "pull",
            harw_protocol::methods::METHOD_CLOUD_FILE_CHUNK,
            serde_json::json!({"ticket": "fixture-ticket", "offset": 0}),
        ),
        (
            "create",
            harw_protocol::methods::METHOD_SESSION_CREATE,
            serde_json::to_value(CreateParams::default())?,
        ),
    ] {
        let outcome = super::admit_request(
            RequestEnvelope {
                jsonrpc: "2.0".into(),
                id: id.into(),
                protocol: ProtocolVersion::default(),
                method: method.into(),
                params,
            },
            &ports,
            ClientCaps::OPERATE,
            false,
            &WsLimits::default(),
            &in_flight,
            &done_tx,
            &denial_tx,
            &mut ids,
            &mut None,
            true,
            0,
            Some(&admission),
        );
        assert!(outcome.is_none());
        tokio::time::timeout(Duration::from_secs(2), gate.checked.notified()).await?;
    }
    assert_eq!(in_flight.available_permits(), 0);
    assert_eq!(port.file_pulls.load(Ordering::Acquire), 1);
    assert_eq!(port.creates.load(Ordering::Acquire), 1);
    assert_eq!(ids.len(), 2);
    assert_eq!(gate.denials.load(Ordering::Acquire), 0);

    gate.disabled.store(true, Ordering::Release);
    assert!(matches!(done_rx.recv().await, Some(done) if done.request_id == "already-buffered"));
    // Both deliveries have a chance to take the queue slot. Only the first
    // observes the disabled bit, which is restored before the next admission.
    let _finished =
        tokio::time::timeout(Duration::from_secs(2), in_flight.acquire_many(2)).await??;
    assert!(!gate.disabled.load(Ordering::Acquire));
    assert_eq!(gate.denials.load(Ordering::Acquire), 1);
    assert_eq!(*denials.borrow(), Some(CloseReason::Draining));
    assert!(
        done_rx.try_recv().is_err(),
        "no private result may enter the writer queue"
    );
    Ok(())
}

#[tokio::test]
async fn retirement_stops_a_private_reply_already_blocked_on_io() -> TestResult {
    use super::ConnectionAdmission as _;
    use std::future::{Future as _, poll_fn};
    use std::task::Poll;

    let (server, client) = tokio::io::duplex(1);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (retire, live) = watch::channel(false);
    let gate = TestAdmission(live);
    let (retirement, _retired) = watch::channel(None);
    let result = {
        let mut retired = gate.retired();
        let mut writing = std::pin::pin!(super::send(
            &mut server,
            Ok(Message::Text("private reply".into())),
            Duration::from_secs(2),
            Some(&gate),
            &retirement,
            retired.as_mut(),
        ));
        poll_fn(|cx| {
            assert!(writing.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        retire.send_replace(true);
        writing.await
    };
    assert!(matches!(
        result,
        Err(ConnectionEnd::Closed(CloseReason::Draining))
    ));
    drop(server);
    assert!(!matches!(client.next().await, Some(Ok(Message::Text(_)))));
    Ok(())
}

#[tokio::test]
async fn revocation_before_the_first_send_poll_reports_the_close_code() -> TestResult {
    let (server, client) = tokio::io::duplex(8192);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (retirement, retired) = watch::channel(None);
    let mut shutdown = std::pin::pin!(std::future::ready(CloseReason::Revoked));

    let result = super::send(
        &mut server,
        Ok(Message::Text("private reply".into())),
        Duration::from_secs(2),
        None,
        &retirement,
        shutdown.as_mut(),
    )
    .await;
    assert!(matches!(
        result,
        Err(ConnectionEnd::Closed(CloseReason::Revoked))
    ));
    assert_eq!(*retired.borrow(), Some(CloseReason::Revoked));
    assert!(matches!(
        client.next().await,
        Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == CloseReason::Revoked.code()
    ));
    Ok(())
}

#[tokio::test]
async fn stale_private_reply_never_flushes_retained_payload() -> TestResult {
    use super::PrivateResponseGuard;
    use std::{
        future::{Future as _, poll_fn},
        task::Poll,
    };

    for block_first_poll in [false, true] {
        let (server, client) = tokio::io::duplex(1);
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let authority = Arc::new(std::sync::Mutex::new(block_first_poll));
        let current = authority.clone();
        let guard = PrivateResponseGuard::new(move |transmit| {
            let allowed = current
                .try_lock()
                .map_err(|_| harw_protocol::PortError::Revoked)?;
            if *allowed {
                transmit()
            } else {
                Err(harw_protocol::PortError::Revoked)
            }
        });
        let (retirement, retired) = watch::channel(None);
        let result = {
            let mut shutdown = std::pin::pin!(std::future::pending());
            let mut writing = std::pin::pin!(super::send_with_guard(
                &mut server,
                Ok(Message::Text(
                    "private Assistant history and receipt".into()
                )),
                Duration::from_secs(2),
                None,
                &retirement,
                shutdown.as_mut(),
                Some(&guard),
            ));
            if block_first_poll {
                poll_fn(|cx| {
                    assert!(writing.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                let mut live = authority.try_lock().expect("authority released on Pending");
                *live = false;
            }
            writing.await
        };
        assert!(matches!(
            result,
            Err(ConnectionEnd::Closed(CloseReason::Revoked))
        ));
        assert_eq!(*retired.borrow(), Some(CloseReason::Revoked));
        drop(server);
        assert!(!matches!(client.next().await, Some(Ok(Message::Text(_)))));
    }
    Ok(())
}

#[tokio::test]
async fn contended_private_reply_rechecks_authority_and_sends_once() -> TestResult {
    use std::task::Poll;

    for (capacity, conflict_at) in [(1024, 0), (8, 1)] {
        // With a small buffer, the first authorized write stalls partway
        // through a frame. The next check must resume that exact send.
        let (server, client) = tokio::io::duplex(capacity);
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let checks = Arc::new(AtomicUsize::new(0));
        let observed = checks.clone();
        let guard = super::PrivateResponseGuard::new_polling(move |transmit| {
            if observed.fetch_add(1, Ordering::SeqCst) == conflict_at {
                return Ok(Poll::Pending);
            }
            transmit()?;
            Ok(Poll::Ready(()))
        });
        let (retirement, retired) = watch::channel(None);
        let mut shutdown = std::pin::pin!(std::future::pending());
        let reply = Message::text("private receipt");
        let writing = super::send_with_guard(
            &mut server,
            Ok(reply.clone()),
            Duration::from_secs(2),
            None,
            &retirement,
            shutdown.as_mut(),
            Some(&guard),
        );
        let (result, first) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(writing, client.next())
        })
        .await?;
        assert_eq!(result, Ok(()));
        assert!(checks.load(Ordering::SeqCst) >= conflict_at + 2);
        assert_eq!(*retired.borrow(), None);
        assert_eq!(first.transpose()?, Some(reply));
        tokio::time::timeout(Duration::from_secs(1), server.close(None)).await??;
        assert!(matches!(client.next().await, Some(Ok(Message::Close(_)))));
    }
    Ok(())
}

#[tokio::test]
async fn contended_private_reply_stops_on_revocation_even_after_socket_pending() -> TestResult {
    use std::future::{Future as _, poll_fn};
    use std::task::Poll;
    use tokio::io::AsyncReadExt as _;

    for (staged, conflict_at) in [(false, 0), (true, 1)] {
        let (server, mut peer) = tokio::io::duplex(1);
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let checks = Arc::new(AtomicUsize::new(0));
        let observed = checks.clone();
        let guard = super::PrivateResponseGuard::new_polling(move |transmit| {
            match observed.fetch_add(1, Ordering::SeqCst) {
                0 if staged => {
                    // The socket stalls after one byte. Its authority was granted.
                    transmit()?;
                    Ok(Poll::Ready(()))
                }
                n if n == conflict_at => Ok(Poll::Pending),
                _ => Err(PortError::Revoked),
            }
        });
        let (retirement, retired) = watch::channel(None);
        let result = {
            let mut shutdown = std::pin::pin!(std::future::pending());
            let mut writing = std::pin::pin!(super::send_with_guard(
                &mut server,
                Ok(Message::text("private receipt")),
                Duration::from_secs(2),
                None,
                &retirement,
                shutdown.as_mut(),
                Some(&guard),
            ));
            if staged {
                poll_fn(|cx| {
                    assert!(writing.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                // Make the socket writable before the next authority decision.
                tokio::time::timeout(Duration::from_secs(1), peer.read_u8()).await??;
            }
            writing.await
        };
        assert_eq!(result, Err(ConnectionEnd::Closed(CloseReason::Revoked)));
        assert_eq!(*retired.borrow(), Some(CloseReason::Revoked));
        assert_eq!(checks.load(Ordering::SeqCst), conflict_at + 2);
        drop(server);
        assert_eq!(peer.read(&mut [0]).await?, 0, "flushed after revocation");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn contended_private_reply_keeps_one_write_deadline() -> TestResult {
    use std::task::Poll;
    use tokio::io::AsyncReadExt as _;
    use tokio::time::{Instant, timeout};

    let (server, mut peer) = tokio::io::duplex(1024);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let checks = Arc::new(AtomicUsize::new(0));
    let observed = checks.clone();
    let guard = super::PrivateResponseGuard::new_polling(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(Poll::Pending)
    });
    let (retirement, _retired) = watch::channel(None);
    let mut shutdown = std::pin::pin!(std::future::pending());
    let budget = Duration::from_millis(15);
    let start = Instant::now();
    let writing = super::send_with_guard(
        &mut server,
        Ok(Message::text("private receipt")),
        budget,
        None,
        &retirement,
        shutdown.as_mut(),
        Some(&guard),
    );
    let result = timeout(Duration::from_secs(1), writing).await?;
    assert!(matches!(
        result,
        Err(ConnectionEnd::Transport(reason)) if reason.contains("timed out")
    ));
    // A 2 ms retry timer must wake the writer before the absolute deadline.
    assert!((2..=8).contains(&checks.load(Ordering::SeqCst)));
    assert!((budget..=budget + Duration::from_millis(1)).contains(&start.elapsed()));
    drop(server);
    assert_eq!(peer.read(&mut [0]).await?, 0);
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupts_private_reply_waiting_for_authority() -> TestResult {
    use std::task::Poll;
    use tokio::io::AsyncReadExt as _;

    let (server, mut peer) = tokio::io::duplex(1024);
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let stop = Arc::new(Notify::new());
    let signal = stop.clone();
    let guard = super::PrivateResponseGuard::new_polling(move |_| {
        signal.notify_one();
        Ok(Poll::Pending)
    });
    let (retirement, _retired) = watch::channel(None);
    let mut shutdown = std::pin::pin!(async {
        stop.notified().await;
        CloseReason::Draining
    });
    let result = super::send_with_guard(
        &mut server,
        Ok(Message::text("private receipt")),
        Duration::from_secs(2),
        None,
        &retirement,
        shutdown.as_mut(),
        Some(&guard),
    )
    .await;
    assert_eq!(result, Err(ConnectionEnd::Closed(CloseReason::Draining)));
    drop(server);
    assert_eq!(peer.read(&mut [0]).await?, 0);
    Ok(())
}

/// A temporary synchronous denial restores the next authority check, while
/// the carrier's permanent retirement future deliberately remains pending.
struct DriverDenial {
    deny_reply: bool,
    requests: AtomicUsize,
    all_tasks_dropped: Option<tokio::sync::oneshot::Sender<()>>,
}

impl super::ConnectionAdmission for DriverDenial {
    fn admit_request(&self) -> Result<(), CloseReason> {
        let previous = self.requests.fetch_add(1, Ordering::AcqRel);
        if !self.deny_reply && previous == 1 {
            Err(CloseReason::Draining)
        } else {
            Ok(())
        }
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        if self.deny_reply {
            Err(CloseReason::Draining)
        } else {
            Ok(())
        }
    }

    fn retired(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CloseReason> + Send + '_>> {
        Box::pin(std::future::pending())
    }
}

impl Drop for DriverDenial {
    fn drop(&mut self) {
        if let Some(done) = self.all_tasks_dropped.take() {
            let _ = done.send(());
        }
    }
}

async fn driver_denial_fences_queued_hello(deny_reply: bool, queue_second: bool) -> TestResult {
    use std::future::{Future as _, poll_fn};
    use std::task::Poll;

    // Both inbound requests fit before the server starts; its close frame
    // cannot flush into the separately bounded, unread one-byte output.
    let (client_write, server_read) = tokio::io::duplex(8192);
    let (server_write, client_read) = tokio::io::duplex(1);
    let mut client = WebSocketStream::from_raw_socket(
        tokio::io::join(client_read, client_write),
        Role::Client,
        None,
    )
    .await;
    let server = WebSocketStream::from_raw_socket(
        tokio::io::join(server_read, server_write),
        Role::Server,
        None,
    )
    .await;
    client
        .send(request(
            "queued-hello",
            METHOD_SESSION_HELLO,
            serde_json::json!({
                "client_label": "driver denial fixture", "wire_minor": 1, "features": [],
            }),
        )?)
        .await?;
    if queue_second {
        client
            .send(request(
                "denied-by-driver",
                "fixture.denied",
                serde_json::Value::Null,
            )?)
            .await?;
    }
    let port = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let (tasks_dropped, dropped) = tokio::sync::oneshot::channel();
    {
        let mut driver = std::pin::pin!(super::serve_admitted_scoped_connection_until(
            server,
            Ports::session_only(port.clone()),
            WsLimits::default(),
            Arc::new(DriverDenial {
                deny_reply,
                requests: AtomicUsize::new(0),
                all_tasks_dropped: Some(tasks_dropped),
            }),
            |method| method == METHOD_SESSION_HELLO,
        ));
        // Polling the actual driver once queues hello, then observes the
        // second request's synchronous denial before detached dispatch runs.
        let first = poll_fn(|cx| Poll::Ready(driver.as_mut().poll(cx))).await;
        if deny_reply && queue_second {
            assert!(matches!(
                first,
                Poll::Ready(ConnectionEnd::Closed(CloseReason::Draining))
            ));
        } else {
            assert!(first.is_pending(), "the close frame must be backpressured");
        }
        assert_eq!(port.hellos.load(Ordering::Acquire), 0);
    }
    // No scheduling sleeps: the final admission owner drops only after the
    // detached task has either dispatched or observed sticky retirement.
    tokio::time::timeout(Duration::from_secs(2), dropped).await??;
    assert_eq!(
        port.hellos.load(Ordering::Acquire),
        0,
        "a queued domain effect started after the driver denied this carrier"
    );
    Ok(())
}

#[tokio::test]
async fn driver_request_denial_fences_effects_while_close_is_blocked() -> TestResult {
    driver_denial_fences_queued_hello(false, true).await
}

#[tokio::test]
async fn driver_reply_denial_fences_effects_after_writer_exits() -> TestResult {
    driver_denial_fences_queued_hello(true, true).await
}

#[tokio::test]
async fn driver_drop_fences_queued_effects_without_shutdown_signal() -> TestResult {
    driver_denial_fences_queued_hello(true, false).await
}

mod assistant_cycle;
mod assistant_discovery;
mod assistant_persona_revision;
mod endpoint;
mod legacy_background;

#[tokio::test]
async fn dod_decision_gate_closes_when_websocket_peer_disconnects() -> TestResult {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let session = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::NONE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let (gate_tx, mut gate_rx) = mpsc::unbounded_channel();
    let ports = Ports::session_only(session).with_dod_carrier(move |gate| {
        let _ = gate_tx.send(gate);
    });
    let (_shutdown, shutdown) = watch::channel(false);
    let task = tokio::spawn(serve_connection_with(
        server,
        ports,
        WsLimits::default(),
        shutdown,
    ));
    let gate = gate_rx
        .recv()
        .await
        .ok_or("carrier did not bind DoD gate")?;
    let mut decisions = 0;
    let mut decide = || {
        decisions += 1;
        Ok(())
    };
    gate(&mut decide)?;

    drop(client);
    let end = tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
    assert!(matches!(
        end,
        ConnectionEnd::PeerClosed | ConnectionEnd::Transport(_)
    ));
    assert!(matches!(gate(&mut decide), Err(PortError::Revoked)));
    assert_eq!(decisions, 1);
    Ok(())
}
