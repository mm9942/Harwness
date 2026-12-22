//! Exercise the real transport exporter on two independent, authenticated
//! duplex connections. The same principals and approvals are current on both.
use super::*;
use harw_node_transport::{
    ClientOptions, LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner,
    NodeTransportClient, NodeTransportServer, PinnedPeers, ServerOptions, SignFuture, SignerError,
    TranscriptWrappedSigner, TranscriptWrappedVerifier, empty_body, node_key_fingerprint,
    owner_process_channel_binding_of,
};
use harw_protocol::internal_probe::runtime::{
    Observation, Reply, Request, ResultBody, Route, Stage,
};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use std::{
    convert::Infallible,
    future::{Ready, ready},
    num::NonZeroU64,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc;

const LIMIT: Duration = Duration::from_secs(10);

struct Key(PqdsaKeyPair);
impl NodeSigner for Key {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
            let length = self
                .0
                .sign(transcript, &mut signature)
                .map_err(|_| SignerError::new("signing fixture"))?;
            signature.truncate(length);
            Ok(signature)
        })
    }
}

fn node(name: &str, seed: u8) -> TestResult<LocalNode> {
    let signer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])?;
    Ok(LocalNode::new(
        NodeIdentity {
            node_id: NodeId::try_from_str(name)?,
            key_ref: format!("fixture/{name}"),
            public_key: signer.public_key().as_ref().to_vec(),
        },
        Arc::new(TranscriptWrappedSigner::new(Key(signer))),
    ))
}

fn verifier(node: &LocalNode) -> TestResult<TranscriptWrappedVerifier<PinnedPeers>> {
    let mut peers = PinnedPeers::new();
    peers.pin_identity(&node.identity)?;
    Ok(TranscriptWrappedVerifier::new(peers))
}

#[derive(Clone)]
struct Capture(mpsc::UnboundedSender<OwnerProcessChannelBinding>);
impl tower_service::Service<http::Request<Incoming>> for Capture {
    type Response = http::Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<Incoming>) -> Self::Future {
        if let Some(binding) = owner_process_channel_binding_of(&request) {
            let _ = self.0.send(binding);
        }
        ready(Ok(http::Response::new(Full::new(Bytes::new()))))
    }
}

async fn connect(
    local: &LocalNode,
    remote: &LocalNode,
) -> TestResult<(NodeTransportClient, OwnerProcessChannelBinding)> {
    let server = NodeTransportServer::new(
        remote.clone(),
        Arc::new(verifier(local)?),
        ServerOptions::default(),
    )?;
    let (writer, reader) = tokio::io::duplex(128 * 1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _ = server.serve_io(reader, Capture(tx), LIMIT).await;
    });
    let mut transport = NodeTransportClient::connect_over(
        writer,
        local,
        remote.node_id(),
        &verifier(remote)?,
        &ClientOptions::default(),
    )
    .await?;
    let request = http::Request::get("/")
        .header(http::header::HOST, "localhost")
        .body(empty_body())?;
    transport
        .send_request(request)
        .await?
        .into_body()
        .collect()
        .await?;
    let incoming = tokio::time::timeout(LIMIT, rx.recv())
        .await?
        .ok_or("server witness")?;
    Ok((transport, incoming))
}

#[tokio::test]
async fn each_direction_binds_the_original_stream_operation_signer_and_current_enrollment()
-> TestResult {
    let child = node("worker", 1)?;
    let parent = node("owner", 2)?;
    let issuer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x11; 32])?;
    let runtime_key = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x22; 32])?;
    let owner_key = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x23; 32])?;
    let mut source = example()?;
    source.plane = SealedControlPlane::AgentInternal;
    source.logical_id = "child".to_owned();
    source.node_id = child.node_id().as_str().to_owned();
    source.transport_fingerprint =
        node_key_fingerprint(&child.identity.public_key).ok_or("child key")?;
    source.role = EndpointRole::Runtime {
        instance: "instance".into(),
        work_id: "work".into(),
        attempt: 1,
        owner_epoch: 5,
    };
    let mut target = example()?;
    target.plane = source.plane;
    target.node_id = parent.node_id().as_str().to_owned();
    target.transport_fingerprint =
        node_key_fingerprint(&parent.identity.public_key).ok_or("owner key")?;
    target.signing_public_key = owner_key.public_key().try_into()?;
    let source_wire = signed_record(&issuer, &source)?;
    let target_wire = signed_record(&issuer, &target)?;
    let expected_runtime = sealed_enrollment(&source, child.node_id(), &source_wire);
    let expected_owner = sealed_enrollment(&target, parent.node_id(), &target_wire);
    let pin = EndpointIssuerPin::from_public_key(
        expected_runtime.scope,
        &source.issuer,
        NonZeroU32::MIN,
        issuer.public_key().as_ref().try_into()?,
    )?;
    let runtime = pin.verify(&source_wire, &expected_runtime, EndpointUse::Direct, 120)?;
    let owner = pin.verify(&target_wire, &expected_owner, EndpointUse::Direct, 120)?;
    assert!(
        pin.verify(
            &source_wire,
            &expected_runtime,
            EndpointUse::SealedControl,
            120
        )
        .is_err()
    );
    let sender = AttemptEndpoints {
        runtime: &runtime,
        owner: &owner,
        signer: &runtime_key,
    };
    let receiver = AttemptEndpoints {
        runtime: &runtime,
        owner: &owner,
        signer: &owner_key,
    };

    let (first, inlet) = connect(&child, &parent).await?;
    let (second, other_inlet) = connect(&child, &parent).await?;
    let dialer = first.owner_process_channel_binding().ok_or("dialer")?;
    let other = second.owner_process_channel_binding().ok_or("other")?;
    let request = Request {
        scope: ContentDigest::of(b"policy"),
        operation: ContentDigest::of(b"operation"),
        sequence: NonZeroU32::MIN,
        route: Route::PeerControl,
        offset: 0,
        valid_until_ms: NonZeroU64::new(190).ok_or("expiry")?,
        worker: None,
    };
    let mut proof = sender
        .sign_request(&dialer, 120, request)
        .ok_or("request proof")?;
    assert!(receiver.verifies_request(&inlet, 120, &proof));
    assert!(!receiver.verifies_request(&other_inlet, 120, &proof));
    assert!(!receiver.verifies_request(&inlet, 175, &proof));
    assert!(receiver.sign_request(&dialer, 120, request).is_none());
    proof.payload.scope = ContentDigest::of(b"another policy");
    assert!(!receiver.verifies_request(&inlet, 120, &proof));

    let reply = Reply {
        request,
        body: ResultBody::Receipt {
            observation: Observation {
                operation: request.operation,
                stage: Stage::Consumed,
                evidence: Some(expected_owner.credential_digest),
                work: None,
                choice: None,
            },
        },
    };
    let mut proof = receiver
        .sign_reply(&inlet, 120, reply)
        .ok_or("reply proof")?;
    assert!(sender.verifies_reply(&dialer, 120, &request, &proof));
    assert!(!sender.verifies_reply(&other, 120, &request, &proof));
    assert!(!sender.verifies_reply(&dialer, 175, &request, &proof));
    let lookup = |challenge| Request {
        route: Route::OwnerCoordination,
        worker: Some(
            harw_protocol::internal_probe::runtime::WorkerOperation::Refresh {
                nonce: ContentDigest::of(b"native process"),
                challenge,
            },
        ),
        ..request
    };
    let first_query = lookup(ContentDigest::of(b"initial readiness"));
    let next_query = lookup(ContentDigest::of(b"provider admission"));
    let confirmation = receiver
        .sign_reply(
            &inlet,
            120,
            Reply {
                request: first_query,
                body: proof.payload.body.clone(),
            },
        )
        .ok_or("owner confirmation")?;
    assert!(sender.verifies_reply(&dialer, 120, &first_query, &confirmation));
    assert!(!sender.verifies_reply(&dialer, 120, &next_query, &confirmation));
    if let ResultBody::Receipt { observation } = &mut proof.payload.body {
        observation.stage = Stage::Declined;
    }
    assert!(!sender.verifies_reply(&dialer, 120, &request, &proof));
    drop(first);
    tokio::time::timeout(LIMIT, inlet.retired()).await?;
    assert!(receiver.sign_reply(&inlet, 120, proof.payload).is_none());
    Ok(())
}
