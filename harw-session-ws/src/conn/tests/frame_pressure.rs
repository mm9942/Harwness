use super::super::frames::FrameQueue;
use super::*;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(2);

async fn terminal(id: &SessionId, n: u64) -> TestResult<Box<dyn FrameSource>> {
    let (writer, reader) = mpsc::channel(1);
    let mut last = frame(id, n);
    last.frame = SessionFrame::Revoked;
    writer.send(last).await?;
    Ok(Box::new(ChannelSource(reader)))
}

#[tokio::test]
async fn replacement_cannot_double_the_queue_or_reuse_an_active_writers_budget() -> TestResult {
    let id = session("first")?;
    let (queue, mut receiver) = FrameQueue::new(&WsLimits {
        max_attachments: 1,
        attachment_buffer: 1,
        max_message_bytes: 4096,
        ..WsLimits::default()
    });
    let old = queue.spawn(id.clone(), 1, terminal(&id, 1).await?, false);
    timeout(LIMIT, old).await??;
    assert_eq!(receiver.capacity(), 0);
    let held = receiver.recv().await.ok_or("lost terminal frame")?;
    assert_eq!(held.epoch, 1);
    assert_eq!(held.terminal, Some(CloseReason::Revoked));
    let bytes = held.message.as_ref().map_err(|_| "bad encoding")?.len();
    assert_eq!(queue.free_bytes(), 4096 - bytes);
    let newer = queue.spawn(id.clone(), 2, terminal(&id, 2).await?, false);
    tokio::task::yield_now().await;
    assert!(receiver.try_recv().is_err());
    drop(held);
    timeout(LIMIT, newer).await??;
    let current = receiver.recv().await.ok_or("successor missing")?;
    assert_eq!(current.epoch, 2);
    drop(current);
    assert_eq!(queue.free_bytes(), 4096);
    Ok(())
}

#[tokio::test]
async fn oversized_frame_is_an_ordered_epoch_scoped_error() -> TestResult {
    let id = session("big")?;
    let (queue, mut receiver) = FrameQueue::new(&WsLimits {
        max_message_bytes: 1,
        ..WsLimits::default()
    });
    timeout(
        LIMIT,
        queue.spawn(id.clone(), 9, terminal(&id, 1).await?, false),
    )
    .await??;
    let rejected = receiver.recv().await.ok_or("missing error")?;
    assert_eq!(rejected.session, id);
    assert_eq!(rejected.epoch, 9);
    assert!(matches!(rejected.message, Err(CloseReason::MessageTooBig)));
    Ok(())
}

#[tokio::test]
async fn pending_attachment_consumes_capacity_before_the_host_replies() -> TestResult {
    let (client_io, server_io) = tokio::io::duplex(8192);
    let mut client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let (_writer, reader) = mpsc::channel(1);
    let port = Arc::new(FakePort {
        sources: Mutex::new(vec![reader]),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OPERATE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let (stop, current) = watch::channel(false);
    let driver = tokio::spawn(serve_connection(
        server,
        port.clone(),
        WsLimits {
            max_attachments: 1,
            ..WsLimits::default()
        },
        current,
    ));
    say_hello(&mut client).await?;
    let blocked = port.sources.lock().await;
    for id in ["first", "second"] {
        client
            .send(request(
                id,
                METHOD_SESSION_ATTACH,
                serde_json::json!({"session_id": id}),
            )?)
            .await?;
    }
    let busy = timeout(LIMIT, response(&mut client)).await??;
    assert_eq!(busy.id, "second");
    assert_eq!(busy.error.map(|err| err.code), Some(error_codes::BUSY));
    drop(blocked);
    let first = timeout(LIMIT, response(&mut client)).await??;
    assert_eq!(first.id, "first");
    assert!(first.error.is_none());
    stop.send(true)?;
    let _end = timeout(LIMIT, driver).await??;
    Ok(())
}
