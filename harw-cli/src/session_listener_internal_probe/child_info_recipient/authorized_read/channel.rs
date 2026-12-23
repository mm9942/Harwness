//! One disposable Internal publisher. Each request gets a fresh authenticated
//! channel and must probe that exact publication before sending a sealed frame.

use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt as _, sync::Arc, time::Duration};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use bytes::Bytes;
use harw_node_listener::internal_probe::InternalProbeIntake;
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, ClientOptions, LocalNode, ML_DSA_65_SIGNATURE_LEN,
    NodeIdentity, NodeSigner, NodeTransportClient, PinnedPeers, SignFuture, SignerError,
    TranscriptWrappedSigner, TranscriptWrappedVerifier, empty_body, full_body,
    node_key_fingerprint,
};
use harw_onion::{
    AcceptLimits, IsolationScope, OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane,
    OnionServer, OnionServerConfig, OnionServiceId, OnionServiceManager, OnionServiceSpec,
    OnionSupervisor,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_protocol::{
    channel::{
        INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE, INTERNAL_CHILD_INFO_RECEIPT_PATH,
        INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE, INTERNAL_SEALED_CHILD_INFO_PATH,
    },
    e2ee::receipt::SEALED_CHILD_INFO_RECEIPT_BYTES,
    internal_probe::{INTERNAL_PROBE_PATH, InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE},
};
use harw_types::NodeId;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use tokio::time::timeout;

use super::{Paths, TestResult};

const NETWORK: Duration = Duration::from_secs(300);
const RPC: Duration = Duration::from_secs(15);

struct TestSigner(PqdsaKeyPair);

impl NodeSigner for TestSigner {
    fn sign<'a>(&'a self, message: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
            let size = self
                .0
                .sign(message, &mut signature)
                .map_err(|_| SignerError::new("fixture signature failed"))?;
            signature.truncate(size);
            Ok(signature)
        })
    }
}

// The intake wraps the service transcript and verifies the returned signature.
struct TestHub(LocalNode);

impl AuthHubSign for TestHub {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            if namespace != AuthHubNodeSigner::service_key_namespace()
                || id != self.0.node_id().as_str()
            {
                return Err(SignerError::new("unexpected fixture service key"));
            }
            self.0.signer.sign(&message).await
        })
    }
}

fn identity(name: &str) -> TestResult<(NodeIdentity, TestSigner)> {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: "test-only/internal".into(),
    };
    Ok((identity, TestSigner(key)))
}

pub(super) fn identities() -> TestResult<(LocalNode, LocalNode)> {
    let (source, sender) = identity("ac15-source")?;
    let (target, receiver) = identity("ac15-target")?;
    Ok((
        LocalNode::new(
            source,
            Arc::new(TranscriptWrappedSigner::for_service(sender)),
        ),
        LocalNode::new(target, Arc::new(receiver)),
    ))
}

pub(super) struct Channel {
    intake: InternalProbeIntake,
    publisher: OnionSupervisor,
    client: OnionClient,
    target: NodeIdentity,
    version: LocatorVersion,
    expected: InternalProbeReply,
}

pub(super) async fn launch(
    paths: &Paths,
    source: &LocalNode,
    target: &LocalNode,
) -> TestResult<Channel> {
    if std::env::var("HARW_TEST_LIVE_INTERNAL_ONION").as_deref() != Ok("1") {
        return Err("live Internal Onion fixture was not explicitly enabled".into());
    }
    let id = OnionServiceId::new("ac15-internal")?;
    let mut config = OnionServerConfig::new(
        paths.target.join("internal/state"),
        paths.target.join("internal/cache"),
    );
    config.nickname = id.as_str().into();
    config.limits = AcceptLimits {
        max_circuits: 4,
        max_streams: 6,
        max_streams_per_circuit: 4,
        ..AcceptLimits::default()
    };
    let dial = OnionClientConfig::new(
        paths.source.join("dial/state"),
        paths.source.join("dial/cache"),
    );
    let (config, dial, locator) = tokio::task::spawn_blocking(move || -> TestResult<_> {
        for dir in [
            &config.state_dir,
            &config.cache_dir,
            &dial.state_dir,
            &dial.cache_dir,
        ] {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let locator = OnionServer::provision_identity(&config)?;
        config.expected_locator = Some(locator.clone());
        Ok((config, dial, locator))
    })
    .await??;
    let version = LocatorVersion::new(LocatorGeneration::FIRST, locator);

    // The intake requires separate Client and fixed peer identities. Neither
    // signer is retained. Only the dynamic attempt may admit the source.
    let (gateway, _) = identity("ac15-client")?;
    let (fixed, _) = identity("ac15-readiness")?;
    let fixed_key = node_key_fingerprint(&fixed.public_key).ok_or("invalid readiness pin")?;
    let intake = InternalProbeIntake::new(
        id.clone(),
        version.clone(),
        target.identity.clone(),
        Arc::new(TestHub(target.clone())),
        &gateway,
        [(fixed.node_id.clone(), fixed.public_key)],
        move |node, key| node == &fixed.node_id && key == fixed_key,
    )?;
    let key = node_key_fingerprint(&source.identity.public_key).ok_or("invalid fixture source")?;
    assert!(!intake.admits_peer_pin(source.node_id(), key));
    let startup = config.bootstrap_timeout + NETWORK;
    let manager = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: config.limits.max_circuits,
            streams: config.limits.max_streams,
        },
        [OnionServiceSpec {
            id: id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: version.generation(),
            config,
        }],
    )?;
    let client = OnionClient::launch(&dial)?;
    let server = intake.clone();
    let publisher = manager.start(
        &id,
        |_| {},
        move |stream| {
            let server = server.clone();
            async move {
                let _ = server.serve_onion(stream, Duration::from_secs(5)).await;
            }
        },
    )?;
    let Some(active) = publisher.wait_published(startup).await else {
        publisher.stop_and_join().await;
        return Err("temporary Internal service did not publish".into());
    };
    let expected = InternalProbeReply {
        service: id.as_str().into(),
        locator_generation: version.generation().get(),
        publication_generation: active.generation(),
    };
    Ok(Channel {
        intake,
        publisher,
        client,
        target: target.identity.clone(),
        version,
        expected,
    })
}

async fn bounded_body(response: Response<Incoming>, limit: usize) -> TestResult<Bytes> {
    let body = Limited::new(response.into_body(), limit).collect().await?;
    assert!(body.trailers().is_none());
    Ok(body.to_bytes())
}

impl Channel {
    pub(super) fn intake(&self) -> &InternalProbeIntake {
        &self.intake
    }

    pub(super) async fn lookup(
        &self,
        source: &LocalNode,
        frame: &Bytes,
    ) -> TestResult<(StatusCode, Bytes)> {
        self.exchange(source, frame, INTERNAL_CHILD_INFO_RECEIPT_PATH)
            .await
    }

    pub(super) async fn submit(
        &self,
        source: &LocalNode,
        frame: &Bytes,
    ) -> TestResult<(StatusCode, Bytes)> {
        self.exchange(source, frame, INTERNAL_SEALED_CHILD_INFO_PATH)
            .await
    }

    async fn exchange(
        &self,
        source: &LocalNode,
        frame: &Bytes,
        path: &'static str,
    ) -> TestResult<(StatusCode, Bytes)> {
        let scope = IsolationScope::from_label(b"fixture.cli.internal.receipt")?;
        let io = self
            .client
            .dial_isolated(self.version.locator(), scope, NETWORK)
            .await?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&self.target)?;
        let mut channel = NodeTransportClient::connect_over(
            io,
            source,
            &self.target.node_id,
            &TranscriptWrappedVerifier::for_service(pins),
            &ClientOptions::default(),
        )
        .await?;
        let witness = channel
            .owner_process_channel_binding()
            .ok_or("missing receipt channel")?;
        timeout(RPC, async {
            let probe = Request::get(INTERNAL_PROBE_PATH)
                .header(header::HOST, "localhost")
                .body(empty_body())?;
            let reply = channel.send_request(probe).await?;
            // With the attempt withdrawn even a fresh readiness visit must fail.
            if path == INTERNAL_CHILD_INFO_RECEIPT_PATH && reply.status() == StatusCode::FORBIDDEN {
                return Ok((StatusCode::FORBIDDEN, bounded_body(reply, 0).await?));
            }
            assert_eq!(reply.status(), StatusCode::OK);
            let body = bounded_body(reply, MAX_INTERNAL_PROBE_RESPONSE).await?;
            assert_eq!(
                serde_json::from_slice::<InternalProbeReply>(&body)?,
                self.expected
            );

            let request = Request::post(path)
                .header(header::HOST, "localhost")
                .header(
                    header::CONTENT_TYPE,
                    INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
                )
                .body(full_body(frame.clone()))?;
            let response = channel.send_request(request).await?;
            let status = response.status();
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let limit = if status == StatusCode::OK {
                assert_eq!(path, INTERNAL_CHILD_INFO_RECEIPT_PATH);
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE,
                );
                SEALED_CHILD_INFO_RECEIPT_BYTES
            } else {
                0
            };
            let body = bounded_body(response, limit).await?;
            assert_eq!(body.len(), limit);
            witness.retired().await;
            assert!(!witness.is_live());
            Ok((status, body))
        })
        .await?
    }

    pub(super) async fn stop(mut self) {
        assert!(self.publisher.stop_and_confirm().await.is_ok());
    }
}
