//! Exercise the real read-only ServiceHandshake surface. The receiving peer
//! independently checks the exact signed transition before acknowledging it.

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_fsutil::{AtomicWriteOptions, write_atomic};
use harw_node_transport::{
    ClientOptions, NodeTransportClient, PinnedPeers, TranscriptWrappedVerifier, empty_body,
    full_body,
};
use harw_onion::{IsolationScope, OnionLocator};
use harw_protocol::{
    internal_probe::{INTERNAL_PROBE_PATH, InternalProbeReply},
    onion_rollover::{
        CandidateResponse, DecisionKind, INTERNAL_STAGE_QUERY, INTERNAL_STAGED_QUERY,
        MAX_ROLLOVER_MESSAGE, PROBE_PATH, SignedOffer,
    },
};
use harw_session_remote::{ConnectCancellation, internal_probe::InternalProbeDialer};
use http::{Request, StatusCode};
use http_body_util::{BodyExt as _, Limited};

use super::{fixture::Deployment, *};

async fn open(
    setup: &Deployment,
    dial: &OnionClient,
    locator: &OnionLocator,
) -> TestResult<NodeTransportClient> {
    let scope = IsolationScope::from_label(b"fixture.cli.internal.signed")?;
    let io = dial.dial_isolated(locator, scope, DIAL).await?;
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&setup.server)?;
    Ok(timeout(
        RPC,
        NodeTransportClient::connect_over(
            io,
            &setup.peer,
            &setup.server.node_id,
            &TranscriptWrappedVerifier::for_service(pins),
            &ClientOptions::default(),
        ),
    )
    .await??)
}

async fn exchange(
    channel: &mut NodeTransportClient,
    path: &str,
    body: Option<Vec<u8>>,
    expected: StatusCode,
) -> TestResult<Vec<u8>> {
    let mut request = match body {
        Some(bytes) => Request::post(path)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(full_body(bytes))?,
        None => Request::get(path).body(empty_body())?,
    };
    request.headers_mut().insert(
        http::header::HOST,
        http::HeaderValue::from_static("localhost"),
    );
    timeout(RPC, async {
        let reply = channel.send_request(request).await?;
        assert_eq!(reply.status(), expected);
        let bytes = Limited::new(reply.into_body(), MAX_ROLLOVER_MESSAGE)
            .collect()
            .await?
            .to_bytes();
        Ok(bytes.to_vec())
    })
    .await?
}

async fn readiness(
    channel: &mut NodeTransportClient,
    service: &str,
    locator_generation: u64,
    publication_generation: u64,
) -> TestResult {
    let bytes = exchange(channel, INTERNAL_PROBE_PATH, None, StatusCode::OK).await?;
    let reply: InternalProbeReply = serde_json::from_slice(&bytes)?;
    assert_eq!(reply.service, service);
    assert_eq!(reply.locator_generation, locator_generation);
    assert_eq!(reply.publication_generation, publication_generation);
    Ok(())
}

async fn stage(
    setup: &Deployment,
    dial: &OnionClient,
    primary: &OnionPublication,
    signed: &SignedOffer,
) -> TestResult<(CandidateResponse, CommittedAck)> {
    let offer = &signed.offer;
    // Warm up descriptor discovery before opening the predecessor's
    // short-lived control channel. This read-only preflight cannot stage.
    let mut warm = open(setup, dial, setup.next()?).await?;
    exchange(&mut warm, INTERNAL_PROBE_PATH, None, StatusCode::NOT_FOUND).await?;
    drop(warm);
    let started = Instant::now();
    let mut prior = open(setup, dial, primary.locator()).await?;
    readiness(&mut prior, &offer.scope.service, 1, primary.generation()).await?;
    let old = prior
        .owner_process_channel_binding()
        .ok_or("missing predecessor binding")?;
    assert!(old.is_live() && primary.is_live());
    let staged = setup
        .recipient()?
        .synchronize(
            &InternalProbeDialer::Onion(dial),
            &setup.peer,
            Duration::from_secs(120),
            &ConnectCancellation::new(),
        )
        .await?;
    assert!(staged.stage_confirmed && staged.confirmed_commit.is_none());
    assert_eq!(staged.snapshot.active().generation().get(), 1);
    let response = setup.retained_stage()?;
    assert_eq!(response.challenge.offer_digest, offer.commitment()?);

    let installed = setup.decision(signed).await?;
    let signed = installed
        .decision
        .as_ref()
        .ok_or("missing signed decision")?;
    let decision = &signed.decision;
    ParsedPublicKey::new(&ML_DSA_87, &setup.authority)?
        .verify_sig(&decision.transcript()?, &signed.signature)?;
    assert!(offer.is_live(decision.decided_at_ms));
    assert_eq!(decision.decision_epoch, 1);
    let DecisionKind::Commit { drain_until_ms } = decision.kind else {
        return Err("Internal controller aborted".into());
    };
    assert_eq!(
        drain_until_ms.checked_sub(decision.decided_at_ms),
        Some(DRAIN_MS)
    );
    let ack = CommittedAck::from_transition(offer, decision, setup.anchor)?;

    // The intake must retire its authenticated predecessor while the
    // old physical publication is still live, before the drain deadline.
    let stale = Request::get(INTERNAL_PROBE_PATH)
        .header(http::header::HOST, "localhost")
        .body(empty_body())?;
    if let Ok(reply) = timeout(RPC, prior.send_request(stale)).await? {
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    }
    timeout(RPC, old.retired()).await?;
    // The ordinary Internal connection expires on its own at 30 s. Do
    // not count an idle timeout as evidence of controller retirement.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(!old.is_live() && primary.is_live());
    drop(prior);
    let path = setup.receipt.with_extension("handover");
    let bytes = serde_json::to_vec(&installed)?;
    tokio::task::spawn_blocking(move || write_atomic(&path, &bytes, AtomicWriteOptions::private()))
        .await??;
    Ok((response, ack))
}

pub(super) async fn cutover(
    setup: &Deployment,
    dial: &OnionClient,
    primary: &OnionPublication,
    manager: &OnionServiceManager,
    offer: SignedOffer,
) -> TestResult<CommittedAck> {
    let (proof, ack) = stage(setup, dial, primary, &offer).await?;
    let mut active = open(setup, dial, setup.next()?).await?;
    readiness(
        &mut active,
        &ack.scope.service,
        2,
        proof.publication_generation,
    )
    .await?;
    let bytes = serde_json::to_vec(&proof)?;
    exchange(
        &mut active,
        &format!("{PROBE_PATH}?{INTERNAL_STAGED_QUERY}"),
        Some(bytes.clone()),
        StatusCode::NO_CONTENT,
    )
    .await?;
    exchange(
        &mut active,
        &format!("{PROBE_PATH}?{INTERNAL_STAGE_QUERY}"),
        Some(bytes),
        StatusCode::FORBIDDEN,
    )
    .await?;
    let lookup = ack.read_path()?;
    exchange(&mut active, &lookup, None, StatusCode::NOT_FOUND).await?;
    drop(active);
    // Drop the stage owner and deliberately withhold the exchange file.
    // A fresh recipient must discover the exact signed decision on the
    // successor and advance its independent floor before posting the ACK.
    let confirmed = setup
        .recipient()?
        .synchronize(
            &InternalProbeDialer::Onion(dial),
            &setup.peer,
            Duration::from_secs(120),
            &ConnectCancellation::new(),
        )
        .await?;
    assert!(confirmed.confirmed_commit.as_ref() == Some(&ack));
    let committed = setup.recipient()?.current()?;
    assert!(committed.checkpoint() == confirmed.snapshot.checkpoint());
    assert_eq!(committed.active_record(), ack.decision_digest);

    // Reacquiring the shared turn requires physical promotion or teardown.
    // A fresh authenticated lookup on the exact same successor distinguishes them.
    timeout(Duration::from_secs(90), async {
        primary.retired().await;
        manager.wait_candidate_turn().await
    })
    .await??;
    let mut reopened = open(setup, dial, setup.next()?).await?;
    readiness(
        &mut reopened,
        &ack.scope.service,
        2,
        proof.publication_generation,
    )
    .await?;
    exchange(&mut reopened, &lookup, None, StatusCode::NO_CONTENT).await?;
    drop(reopened);
    let replay = setup
        .recipient()?
        .synchronize(
            &InternalProbeDialer::Onion(dial),
            &setup.peer,
            Duration::from_secs(120),
            &ConnectCancellation::new(),
        )
        .await?;
    assert!(replay.confirmed_commit.as_ref() == Some(&ack));
    assert!(replay.snapshot.revision() == committed.revision());
    let path = setup.receipt.clone();
    let bytes = serde_json::to_vec(&ack)?;
    tokio::task::spawn_blocking(move || write_atomic(&path, &bytes, AtomicWriteOptions::private()))
        .await??;
    Ok(ack)
}
