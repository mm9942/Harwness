//! Loopback verification of the private physical-adapter boundary.

use super::*;
use crate::{
    ChannelLiveness,
    channel_manager::{ChannelKey, ChannelManager, ClientChannelScope},
};
use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use futures_util::{SinkExt, StreamExt};
use harw_node_transport::{
    ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeTransportServer, PinnedPeers,
    ServerOptions, SignFuture, SignerError, TranscriptWrappedSigner, TranscriptWrappedVerifier,
};
use harw_protocol::ClientCaps;
use harw_session_ws::codec::{CloseReason, Inbound, decode, encode_response};
use harw_session_ws::{Message, WsLimits, upgrade};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tokio::sync::watch;

#[path = "wake_tests.rs"]
mod wake;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const WAIT: Duration = Duration::from_secs(10);
const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

struct SeedSigner(PqdsaKeyPair);

impl NodeSigner for SeedSigner {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
            let written = self
                .0
                .sign(transcript, &mut signature)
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

#[derive(Clone)]
struct Gate {
    calls: Arc<AtomicUsize>,
    wake: Option<tokio::sync::mpsc::Sender<wake::Socket>>,
    deny: bool,
    locator_generation: u64,
    end_hello: Option<CloseReason>,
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
        if self.deny || harw_node_transport::peer_of(&request).is_err() {
            return std::future::ready(Ok(denied));
        }
        use harw_protocol::channel::{
            CLIENT_ONION_SERVICE, ClientChannel, ONION_LOCATOR_GENERATION_HEADER,
            ONION_PUBLICATION_GENERATION_HEADER, ONION_SERVICE_HEADER,
        };
        let Some((path, protocol)) = ClientChannel::Dod.session_wire_route() else {
            return std::future::ready(Ok(denied));
        };
        let end = self.end_hello;
        let wake = self.wake.clone();
        let upgraded = upgrade::upgrade_server_for(
            request,
            WsLimits::default().tungstenite_config(),
            path,
            protocol,
            move |mut ws| async move {
                if let Some(peer) = wake {
                    let _ = peer.send(ws).await;
                    return;
                }
                let Some(Ok(message)) = ws.next().await else {
                    return;
                };
                let Ok(Inbound::Request(request)) = decode(message, &WsLimits::default()) else {
                    return;
                };
                if let Some(end) = end {
                    let _ = ws.send(Message::Close(Some(end.to_close_frame()))).await;
                    return;
                }
                let ack = harw_protocol::session_wire::HelloAck {
                    wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
                    features: Vec::new(),
                    host_epoch: 0,
                    granted: ClientCaps::OBSERVE,
                };
                if let Ok(value) = serde_json::to_value(ack)
                    && let Ok(response) =
                        encode_response(&harw_session_ws::codec::ok_response(request.id, value))
                {
                    let _ = ws.send(response).await;
                }
                let _ = ws.next().await;
            },
        );
        let response = match upgraded {
            Ok(mut response) => {
                let headers = response.headers_mut();
                headers.insert(
                    ONION_SERVICE_HEADER,
                    http::HeaderValue::from_static(CLIENT_ONION_SERVICE),
                );
                if let Ok(value) = http::HeaderValue::try_from(self.locator_generation.to_string())
                {
                    headers.insert(ONION_LOCATOR_GENERATION_HEADER, value);
                }
                headers.insert(
                    ONION_PUBLICATION_GENERATION_HEADER,
                    http::HeaderValue::from_static("1"),
                );
                response.map(|_| Full::new(Bytes::new()))
            }
            Err(rejection) => upgrade::rejection_response(&rejection),
        };
        return std::future::ready(Ok(response));
    }
}

struct Fixture {
    transport: NodeTransportServer,
    gate: Gate,
    stop: watch::Sender<bool>,
}

impl Fixture {
    fn new(
        worker: &LocalNode,
        device: &LocalNode,
        end_hello: Option<CloseReason>,
        deny: bool,
    ) -> TestResult<Self> {
        let (stop, _) = watch::channel(false);
        Ok(Self {
            transport: NodeTransportServer::new(
                worker.clone(),
                Arc::new(pinned(&[device])?),
                ServerOptions::default(),
            )?,
            gate: Gate {
                calls: Arc::new(AtomicUsize::new(0)),
                wake: None,
                deny,
                locator_generation: 2,
                end_hello,
            },
            stop,
        })
    }

    async fn listen(&self) -> TestResult<SocketAddr> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let mut stop = self.stop.subscribe();
        let transport = self.transport.clone();
        let gate = self.gate.clone();
        tokio::spawn(async move {
            let _ = transport
                .serve_upgradable(listener, gate, async move {
                    let _ = stop.changed().await;
                })
                .await;
        });
        Ok(address)
    }
}

#[tokio::test]
async fn optional_channel_requires_the_exact_publication_and_keeps_authority_verdicts() -> TestResult
{
    let device = node("device", 1)?;
    let worker = node("worker", 2)?;
    let node_key = node_key_fingerprint(&worker.identity.public_key).ok_or("missing worker pin")?;
    let device_key =
        node_key_fingerprint(&device.identity.public_key).ok_or("missing device pin")?;
    let pinset = Arc::new(pinned(&[&worker])?);
    let locator: harw_onion::OnionLocator = ONION.parse()?;
    let server = Fixture::new(&worker, &device, None, false)?;
    let address = server.listen().await?;
    let manager = ChannelManager::default();
    let make_dial = |address, expected, dialed: OnionLocator| {
        let device = device.clone();
        let worker = worker.clone();
        let pinset = pinset.clone();
        let locator = locator.clone();
        move |attempt: ConnectCancellation| {
            let (device, worker, pinset, locator, dialed) = (
                device.clone(),
                worker.clone(),
                pinset.clone(),
                locator.clone(),
                dialed.clone(),
            );
            async move {
                // Loopback fixture exercises real NodeTransport and the fixed
                // authenticated upgrade/hello. It does not claim live Tor.
                let io = tokio::net::TcpStream::connect(address).await.map_err(|_| {
                    ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Unavailable)
                })?;
                connect_isolated_channel(
                    Box::pin(io),
                    &dialed,
                    ClientChannel::Dod,
                    PinnedOnionPublication {
                        node: worker.node_id(),
                        key_fingerprint: node_key,
                        locator: &locator,
                        locator_generation: expected,
                    },
                    &device,
                    pinset.as_ref(),
                    ConnectOptions::new("optional fixture"),
                    &ClientOptions::default(),
                    &attempt,
                    ChannelLiveness::new(ConnectCancellation::new(), None),
                )
                .await
            }
        }
    };
    let key = |expected| {
        ChannelKey::client(
            device_key,
            worker.node_id().clone(),
            node_key,
            locator.clone(),
            ClientChannel::Dod,
            ClientChannelScope {
                profile_revision: std::num::NonZeroU64::MIN,
                locator_generation: expected,
                network_generation: manager.network_generation(),
                purpose: b"exact optional route",
            },
            &ConnectOptions::new("optional fixture"),
        )
    };
    let cancellation = ConnectCancellation::new();
    let deadline = tokio::time::Instant::now() + WAIT;
    let old = LocatorGeneration::FIRST;
    let current = LocatorGeneration::new(2)?;
    // A different physical endpoint has the same service identity, node
    // key and generation in this fixture. It must never reach the upgrade.
    for wrong in [
        "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443".parse()?,
        format!("{}:444", locator.host()).parse()?,
    ] {
        let wrong_route = make_dial(address, current, wrong)(cancellation.clone())
            .await
            .expect_err("the observed dial locator must exactly match the selected endpoint");
        assert_eq!(wrong_route.stage(), ConnectStage::Trust);
        assert_eq!(wrong_route.kind(), ConnectFailureKind::PinMismatch);
    }
    assert_eq!(server.gate.calls.load(Ordering::SeqCst), 0);
    let mismatch = manager
        .acquire(
            key(old)?,
            deadline,
            &cancellation,
            make_dial(address, old, locator.clone()),
        )
        .await
        .expect_err("generation 2 must not be accepted under generation 1");
    assert_eq!(mismatch.kind(), ConnectFailureKind::PinMismatch);
    let established = manager
        .acquire(
            key(current)?,
            deadline,
            &cancellation,
            make_dial(address, current, locator.clone()),
        )
        .await?;
    let cached = manager
        .acquire(key(current)?, deadline, &cancellation, |_| async {
            panic!("a second physical channel must not replace the exact ready key")
        })
        .await?;
    assert!(Arc::ptr_eq(&established, &cached));
    assert_eq!(server.gate.calls.load(Ordering::SeqCst), 2);

    for (deny, termination, stage, kind) in [
        (
            true,
            None,
            ConnectStage::Upgrade,
            ConnectFailureKind::AuthorityDenied,
        ),
        (
            false,
            Some(CloseReason::Revoked),
            ConnectStage::SessionHello,
            ConnectFailureKind::AuthorityRevoked,
        ),
    ] {
        let denied = Fixture::new(&worker, &device, termination, deny)?;
        let response =
            make_dial(denied.listen().await?, current, locator.clone())(cancellation.clone())
                .await
                .expect_err("the authority verdict must terminate the negotiation");
        assert_eq!(response.stage(), stage);
        assert_eq!(response.kind(), kind);
        assert!(!response.is_retryable());
    }
    Ok(())
}
