use super::super::{ConnectionAdmission, admit_request, serve_admitted_connection_until};
use super::*;
use harw_protocol::{
    channel::{ClientChannel, DOMAIN_WIRE_MINOR},
    methods::METHOD_SESSION_PROJECTS,
};
use tokio::sync::Semaphore;

struct Query(TestAdmission);

impl ConnectionAdmission for Query {
    fn admit_request(&self) -> Result<(), CloseReason> {
        self.0.admit_request()
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.0.admit_reply()
    }

    fn retired(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CloseReason> + Send + '_>> {
        self.0.retired()
    }

    fn isolated_domain(&self) -> Option<ClientChannel> {
        Some(ClientChannel::SessionQuery)
    }
}

fn port() -> Arc<FakePort> {
    Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OBSERVE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn permit_covers_the_queued_reply_until_the_writer_is_finished() -> TestResult {
    let ports = Ports::session_only(port());
    let (retire, live) = watch::channel(false);
    let gate: Arc<dyn ConnectionAdmission> = Arc::new(Query(TestAdmission(live)));
    let in_flight = Arc::new(Semaphore::new(1));
    let (done_tx, mut done_rx) = mpsc::channel(2);
    let (denial_tx, denials) = watch::channel(None);
    let mut ids = std::collections::HashSet::new();
    let mut submit = |id: &str, max_message_bytes| {
        admit_request(
            RequestEnvelope {
                jsonrpc: "2.0".into(),
                id: id.into(),
                protocol: ProtocolVersion::default(),
                method: METHOD_SESSION_LIST.into(),
                params: serde_json::Value::Null,
            },
            &ports,
            ClientCaps::OBSERVE,
            false,
            &WsLimits {
                max_message_bytes,
                ..WsLimits::default()
            },
            &in_flight,
            &done_tx,
            &denial_tx,
            &mut ids,
            &mut None,
            true,
            0,
            Some(&gate),
        )
    };
    assert!(submit("first", 1024).is_none());
    let reply = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
        .await?
        .ok_or("no reply")?;
    assert_eq!(in_flight.available_permits(), 0);
    assert_eq!(
        submit("second", 1024)
            .and_then(|row| row.error)
            .map(|row| row.code),
        Some(error_codes::BUSY)
    );
    assert!(done_rx.try_recv().is_err());
    drop(reply);
    assert_eq!(in_flight.available_permits(), 1);
    // The full envelope, including its response ID, must fit the byte cap.
    assert!(submit("oversized", 1).is_none());
    let _finished = tokio::time::timeout(Duration::from_secs(2), in_flight.acquire()).await??;
    assert_eq!(*denials.borrow(), Some(CloseReason::MessageTooBig));
    assert!(done_rx.try_recv().is_err());
    drop(retire);
    Ok(())
}

#[tokio::test]
async fn isolated_query_upgrade_checks_minor_features_and_declared_method() -> TestResult {
    for version in [DOMAIN_WIRE_MINOR, DOMAIN_WIRE_MINOR - 1] {
        let (client_io, server_io) = tokio::io::duplex(8192);
        let mut client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (retire, live) = watch::channel(false);
        let fake = port();
        let server = tokio::spawn(serve_admitted_connection_until(
            server,
            Ports::session_only(fake.clone()),
            WsLimits::default(),
            Arc::new(Query(TestAdmission(live))),
        ));
        client
            .send(request(
                "hello",
                METHOD_SESSION_HELLO,
                serde_json::json!({
                    "client_label": "query", "wire_minor": version,
                    "requested_caps": ClientCaps::OBSERVE, "features": [],
                }),
            )?)
            .await?;
        if version == DOMAIN_WIRE_MINOR {
            assert!(response(&mut client).await?.error.is_none());
            for method in [
                METHOD_SESSION_PROJECTS,
                harw_protocol::methods::METHOD_SESSION_CREATE,
                "unexpected",
            ] {
                client
                    .send(request("denied", method, serde_json::json!({}))?)
                    .await?;
                assert_eq!(
                    response(&mut client).await?.error.map(|error| error.code),
                    Some(error_codes::METHOD_NOT_FOUND)
                );
            }
            assert_eq!(fake.creates.load(Ordering::Acquire), 0);
            client
                .send(request(
                    "list",
                    METHOD_SESSION_LIST,
                    serde_json::Value::Null,
                )?)
                .await?;
            assert!(response(&mut client).await?.error.is_none());
            client
                .send(request(
                    &"x".repeat(129),
                    METHOD_SESSION_LIST,
                    serde_json::Value::Null,
                )?)
                .await?;
        }
        assert!(
            matches!(receive(&mut client).await?, Received::Closed(Some(code))
            if code == CloseReason::ProtocolError.code())
        );
        assert_eq!(
            server.await?,
            ConnectionEnd::Closed(CloseReason::ProtocolError)
        );
        drop(retire);
    }
    Ok(())
}
