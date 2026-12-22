//! Real pinned NodeTransport and WebSocket upgrade on a loopback fixture.
//! The peer can vary its hello and reply, without any FCM traffic.

use super::*;
use crate::RemotePort;
use harw_protocol::{
    SessionPort,
    dod::{OverviewRequest, WakeReply, WakeRequest},
    methods::{METHOD_DOD_WAKE, METHOD_SESSION_HELLO},
    session_wire::{HelloAck, HelloParams, SESSION_WIRE_MINOR, error_codes, features},
};
use harw_session_ws::codec::{error_response, ok_response};
use tokio::time::timeout;

pub(super) type Socket =
    harw_session_ws::WebSocketStream<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>;

fn ack() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        host_epoch: 7,
        features: vec![features::DOD_WAKE_V1.into()],
        granted: ClientCaps::OBSERVE,
    }
}

async fn request(ws: &mut Socket) -> TestResult<harw_protocol::RequestEnvelope> {
    let message = timeout(WAIT, ws.next()).await?.ok_or("missing request")??;
    let Inbound::Request(request) = decode(message, &WsLimits::default())? else {
        return Err("expected request".into());
    };
    Ok(request)
}

async fn inspect(
    port: &RemotePort,
    socket: &mut Socket,
    revision: u64,
    expires_unix: Option<i64>,
) -> TestResult {
    let expected = WakeReply {
        authority: "a".repeat(64),
        revision,
        expires_unix,
    };
    let peer = async {
        let frame = request(socket).await?;
        assert_eq!(frame.method, METHOD_DOD_WAKE);
        let query: WakeRequest = serde_json::from_value(frame.params)?;
        assert!(matches!(query, WakeRequest::Inspect));
        let response = ok_response(frame.id, serde_json::to_value(&expected)?);
        socket.send(encode_response(&response)?).await?;
        TestResult::<()>::Ok(())
    };
    let (observed, reply) = timeout(WAIT, async {
        tokio::join!(port.dod_wake(WakeRequest::Inspect), peer)
    })
    .await?;
    reply?;
    assert!(observed? == expected);
    Ok(())
}

async fn open(
    hello: HelloAck,
    route: &ConnectCancellation,
) -> TestResult<(Fixture, Result<RemoteConnection, ConnectFailure>, Socket)> {
    let device = node("wake-device", 4)?;
    let worker = node("wake-worker", 5)?;
    let key = node_key_fingerprint(&worker.identity.public_key).ok_or("worker pin")?;
    let verifier = pinned(&[&worker])?;
    let locator: OnionLocator = ONION.parse()?;
    let locator_generation = LocatorGeneration::new(2)?;
    let mut server = Fixture::new(&worker, &device, None, false)?;
    let (uplink, mut socket) = tokio::sync::mpsc::channel(1);
    server.gate.wake = Some(uplink);
    let io = tokio::net::TcpStream::connect(server.listen().await?).await?;
    let mut options = ConnectOptions::new("wake fixture");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = vec![features::DOD_WAKE_V1.into()];
    let dial = async {
        connect_isolated_channel(
            Box::pin(io),
            &locator,
            ClientChannel::Dod,
            PinnedOnionPublication {
                node: worker.node_id(),
                key_fingerprint: key,
                locator: &locator,
                locator_generation,
            },
            &device,
            &verifier,
            options,
            &ClientOptions::default(),
            &ConnectCancellation::new(),
            ChannelLiveness::new(route.clone(), None),
        )
        .await
    };
    let peer = async {
        let mut ws = socket.recv().await.ok_or("no upgrade")?;
        let hello_request = request(&mut ws).await?;
        assert_eq!(hello_request.method, METHOD_SESSION_HELLO);
        let params: HelloParams = serde_json::from_value(hello_request.params)?;
        assert!(ClientChannel::Dod.dod_wake_hello(
            params.wire_minor,
            params.requested_caps,
            &params.features,
        ));
        let reply = ok_response(hello_request.id, serde_json::to_value(hello)?);
        ws.send(encode_response(&reply)?).await?;
        TestResult::<Socket>::Ok(ws)
    };
    let (result, socket) = timeout(WAIT, async { tokio::join!(dial, peer) }).await?;
    Ok((server, result, socket?))
}

#[tokio::test]
async fn wake_requires_an_exclusive_unfiltered_current_ack() -> TestResult {
    for rejected in [
        HelloAck {
            features: vec![features::DOD_READ_V1.into()],
            ..ack()
        },
        HelloAck {
            features: vec![
                features::DOD_WAKE_V1.into(),
                features::CLOUD_FILES_V1.into(),
            ],
            ..ack()
        },
        HelloAck {
            granted: ClientCaps::OPERATE,
            ..ack()
        },
        HelloAck {
            host_epoch: 0,
            ..ack()
        },
    ] {
        let (server, result, _socket) = open(rejected, &ConnectCancellation::new()).await?;
        let failure = result.expect_err("mixed, unpinned or downgraded grant");
        assert_eq!(failure.kind(), ConnectFailureKind::UnsupportedRoute);
        assert_eq!(server.gate.calls.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn wake_is_private_bounded_and_never_replayed_after_retirement() -> TestResult {
    let route = ConnectCancellation::new();
    let (server, result, mut socket) = open(ack(), &route).await?;
    let port = RemotePort::new(result?);
    assert!(!format!("{port:?}").contains(features::DOD_WAKE_V1));
    assert!(matches!(
        port.dod_snapshot(Default::default()).await,
        Err(PortError::Denied(_))
    ));
    assert!(matches!(
        port.dod_overview(OverviewRequest::Bind {}).await,
        Err(PortError::Denied(_))
    ));
    assert!(matches!(port.list().await, Err(PortError::Denied(_))));
    let token = "private-fixture-bearer".repeat(4);
    for malformed in [false, true] {
        let register = WakeRequest::Register {
            expected_authority: "a".repeat(64),
            expected_revision: 0,
            token: token.clone(),
        };
        // No preflight and no reuse after the preceding refused write.
        assert!(matches!(
            port.clone().dod_wake(register.clone()).await,
            Err(PortError::Denied(_))
        ));
        inspect(&port, &mut socket, 0, None).await?;
        let peer = async {
            let frame = request(&mut socket).await?;
            assert_eq!(frame.method, METHOD_DOD_WAKE);
            let request: WakeRequest = serde_json::from_value(frame.params)?;
            assert!(
                matches!(request, WakeRequest::Register { expected_revision: 0, token: ref value, .. } if value == &token)
            );
            let response = if malformed {
                ok_response(
                    frame.id,
                    serde_json::json!({"authority": "a".repeat(64), "revision": token, "expires_unix": null}),
                )
            } else {
                error_response(frame.id, error_codes::DENIED, token.clone())
            };
            socket.send(encode_response(&response)?).await?;
            TestResult::<()>::Ok(())
        };
        let (reply, result) =
            timeout(WAIT, async { tokio::join!(port.dod_wake(register), peer) }).await?;
        result?;
        let error = reply.err().ok_or("invalid result was accepted")?;
        assert!(!format!("{error:?}").contains(&token));
        assert!(matches!(
            (malformed, error),
            (true, PortError::Protocol(_)) | (false, PortError::Denied(_))
        ));
    }
    inspect(&port, &mut socket, 1, None).await?;
    let pending = port.dod_wake(WakeRequest::Withdraw {
        expected_authority: "a".repeat(64),
        expected_revision: 1,
    });
    tokio::pin!(pending);
    let frame = tokio::select! {
        _ = &mut pending => return Err("unconfirmed operation returned early".into()),
        received = request(&mut socket) => received?,
    };
    assert_eq!(frame.method, METHOD_DOD_WAKE);
    assert!(matches!(
        port.dod_wake(WakeRequest::Inspect).await,
        Err(PortError::Busy(_))
    ));
    route.cancel();
    assert!(matches!(
        timeout(WAIT, pending).await?,
        Err(PortError::Transport(_))
    ));
    assert!(port.connection().route_retired());
    assert!(port.dod_wake(WakeRequest::Inspect).await.is_err());
    assert_eq!(server.gate.calls.load(Ordering::SeqCst), 1);
    assert!(!matches!(
        timeout(WAIT, socket.next()).await?,
        Some(Ok(Message::Text(_)))
    ));
    Ok(())
}

#[tokio::test]
async fn wake_validates_the_authority_and_cancellation_retires_the_private_writer() -> TestResult {
    let (_server, result, mut socket) = open(ack(), &ConnectCancellation::new()).await?;
    let port = RemotePort::new(result?);
    let invalid = WakeRequest::Register {
        expected_authority: "a".repeat(64),
        expected_revision: 0,
        token: "short".into(),
    };
    assert!(matches!(
        port.dod_wake(invalid).await,
        Err(PortError::Protocol(_))
    ));
    let withdraw = |authority: &str, revision| WakeRequest::Withdraw {
        expected_authority: authority.repeat(64),
        expected_revision: revision,
    };
    for changed in [withdraw("b", 1), withdraw("a", 0)] {
        inspect(&port, &mut socket, 1, None).await?;
        assert!(matches!(
            port.clone().dod_wake(changed).await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            port.dod_wake(withdraw("a", 1)).await,
            Err(PortError::Denied(_))
        ));
    }
    inspect(&port, &mut socket, 1, None).await?;
    let peer = async {
        let frame = request(&mut socket).await?;
        let query: WakeRequest = serde_json::from_value(frame.params)?;
        assert!(matches!(
            query,
            WakeRequest::Withdraw { expected_authority, expected_revision: 1 } if expected_authority == "a".repeat(64)
        ));
        let foreign = WakeReply {
            authority: "b".repeat(64),
            revision: 2,
            expires_unix: None,
        };
        socket
            .send(encode_response(&ok_response(
                frame.id,
                serde_json::to_value(foreign)?,
            ))?)
            .await?;
        TestResult::<()>::Ok(())
    };
    let client = async {
        assert!(matches!(
            port.dod_wake(withdraw("a", 1)).await,
            Err(PortError::Protocol(_))
        ));
        TestResult::<()>::Ok(())
    };
    timeout(WAIT, async { tokio::try_join!(peer, client) }).await??;
    let mut pending = port.dod_wake(WakeRequest::Inspect);
    tokio::select! {
        _ = &mut pending => return Err("unconfirmed operation returned early".into()),
        received = request(&mut socket) => assert_eq!(received?.method, METHOD_DOD_WAKE),
    }
    drop(pending);
    assert!(port.connection().check_session_link(WAIT).is_err());
    assert!(!matches!(
        timeout(WAIT, socket.next()).await?,
        Some(Ok(Message::Text(_)))
    ));
    Ok(())
}

#[tokio::test]
async fn rotation_cannot_extend_the_observed_grant() -> TestResult {
    let (_server, result, mut socket) = open(ack(), &ConnectCancellation::new()).await?;
    let port = RemotePort::new(result?);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let expiry = i64::try_from(now.as_secs())? + 600;
    inspect(&port, &mut socket, 1, Some(expiry)).await?;
    let rotate = WakeRequest::Register {
        expected_authority: "a".repeat(64),
        expected_revision: 1,
        token: "fixture-wake".repeat(4),
    };
    let peer = async {
        let frame = request(&mut socket).await?;
        assert_eq!(frame.method, METHOD_DOD_WAKE);
        let query = serde_json::from_value::<WakeRequest>(frame.params)?;
        assert!(matches!(query, WakeRequest::Register { .. }));
        let longer = WakeReply {
            authority: "a".repeat(64),
            revision: 2,
            expires_unix: Some(expiry + 60),
        };
        longer.validate_for(&query)?;
        let response = ok_response(frame.id, serde_json::to_value(longer)?);
        socket.send(encode_response(&response)?).await?;
        TestResult::<()>::Ok(())
    };
    let (reply, result) =
        timeout(WAIT, async { tokio::join!(port.dod_wake(rotate), peer) }).await?;
    result?;
    assert!(matches!(reply, Err(PortError::Protocol(_))));
    Ok(())
}
