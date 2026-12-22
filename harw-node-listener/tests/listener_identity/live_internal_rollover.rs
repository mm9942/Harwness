//! Exercise the real readiness and signed successor intake on three temporary
//! publications. A fixture controller retains observations in local files.
//! An independent Client job reads the retained Commit receipt. This does
//! not run the CLI scheduler or grant an Internal work route.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::ML_DSA_87_SIGNING;
use harw_node_listener::internal_probe::{INTERNAL_PROBE_PATH, InternalProbeIntake};
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, NodeBody, TranscriptWrappedVerifier, full_body,
};
use harw_onion::{AcceptLimits, IsolationScope};
use harw_protocol::{
    SessionFrame,
    channel::CLIENT_ONION_SERVICE,
    internal_probe::{InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE},
    onion_rollover::{
        COMMITTED_PATH, CandidateChallenge, CandidateResponse, CommittedAck, DecisionKind,
        INTERNAL_STAGE_QUERY, INTERNAL_STAGED_QUERY, MAX_ROLLOVER_MESSAGE,
        ML_DSA_87_SIGNATURE_BYTES, PROBE_PATH, RolloverPlane, RouteDecision, RouteOffer,
        RouteScope, RouteVersion, SignedDecision, SignedOffer, VERSION, digest,
    },
    session_wire::{AttachParams, CreateParams, HostedState, SubmitParams, SubmitResult},
};
use harw_session_host::driver::DriverEvent;
use harw_session_remote::{
    ConnectOptions, RemotePort,
    internal_probe::{InternalProbeDialer, InternalProbeTarget, probe_internal},
};
use harw_session_store::{
    ClaimRequest, CompleteRequest, JobEventSink, JobLifecycleEvent, JobStore,
};
use harw_types::WorkId;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Limited};

#[path = "live_internal_receipt.rs"]
mod attempt_receipt;

const WIRE_STEP: Duration = Duration::from_secs(12);
const JOB_LEASE: Duration = Duration::from_secs(30 * 60);

// The Internal inlet has no work API. A single, harmless Client turn owns
// the durable job and observes the receipt through the local fixture store.
struct ReceiptWorker {
    root: std::path::PathBuf,
    work_id: WorkId,
    starts: AtomicUsize,
    release: tokio::sync::Notify,
}

struct JobFrames(Arc<dyn EventSink>);

impl JobEventSink for JobFrames {
    fn publish(&self, event: JobLifecycleEvent) {
        let Ok(serde_json::Value::String(state)) = serde_json::to_value(event.state) else {
            return;
        };
        self.0.emit(DriverEvent::Job {
            work_id: event.work_id.to_string(),
            kind: "worker".into(),
            state,
            summary: None,
        });
    }
}

impl ReceiptWorker {
    async fn run(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> TestResult {
        if input.client_msg_id != "read-internal-confirmation" {
            return Err("unexpected fixture request".into());
        }
        if self.starts.fetch_add(1, Ordering::SeqCst) != 0 {
            return Err("the Client started the receipt worker twice".into());
        }
        // Start the wait budget before claiming. Reserve a step for the
        // receipt read and durable completion under the original lease.
        let release_by = tokio::time::Instant::now() + (JOB_LEASE - WIRE_STEP);
        let root = self.root.clone();
        let id = self.work_id.clone();
        let (store, claim) = tokio::task::spawn_blocking(move || {
            let store = JobStore::new_with_event_sink(&root, Arc::new(JobFrames(sink)));
            let request = ClaimRequest {
                worker_id: "internal-cutover-reader".into(),
                now: SystemTime::now().try_into()?,
                lease_ttl: JOB_LEASE.try_into()?,
            };
            // Use the store's serialized admission schema. The store itself
            // creates the lease, fencing epoch and lifecycle notifications.
            let record = serde_json::from_value(serde_json::json!({
                "job": {
                    "id": id, "kind": "worker", "state": "ready", "attempts": 0,
                    "budget": {"max_tokens": 0, "max_wall": request.lease_ttl, "max_tool_calls": 0},
                    "usage": {"tokens": 0, "wall": "0s", "tool_calls": 0},
                    "retry": {"max_attempts": 1, "base_delay": "1s", "factor": 2.0, "max_delay": "1s"},
                    "created_at": request.now, "updated_at": request.now
                },
                "scope": {"tenant": "acme", "workspace": "fixture", "submitter": input.actor},
                "input": {"session": input.session_id, "operation": "read-commit-receipt"},
                "submitted_at": request.now, "not_before": request.now,
                "lease_epoch": 0, "revision": 0
            }))?;
            store.admit(&record)?;
            let claim = store.claim_exact(&record, &request)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((store, claim))
        })
        .await??;

        tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => return Err("Client turn cancelled during Internal cutover".into()),
            result = tokio::time::timeout_at(release_by, self.release.notified()) => result?,
        }
        let receipt = self.root.join("confirmed.json");
        tokio::task::spawn_blocking(move || {
            let record = store.get(&claim.job.id)?;
            if record.lease.as_ref() != Some(&claim.lease) || record.job.attempts != 0 {
                return Err("the Internal rotation changed the running job lease".into());
            }
            let ack = CommittedAck::from_wire(&std::fs::read(receipt)?)?;
            let request = CompleteRequest {
                token: claim.token,
                completed_at: SystemTime::now().try_into()?,
                outcome: serde_json::from_value(serde_json::json!({
                    "kind": "succeeded", "detail": {"result": ack.commitment()?}
                }))?,
            };
            store.complete(&claim.job.id, &request)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await?
    }
}

impl TurnDriver for ReceiptWorker {
    fn prepare_execution(
        &self,
        _: &SessionId,
        _: harw_session_host::driver::ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            Ok(match self.run(input, cancel, sink).await {
                Ok(()) => TurnOutcome::Completed,
                Err(error) => TurnOutcome::Failed(error.to_string()),
            })
        })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Failed("unexpected approval".into())) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

async fn expect_job(
    frames: &mut dyn harw_protocol::FrameSource,
    session: &SessionId,
    id: &WorkId,
    expected: &str,
) -> TestResult {
    tokio::time::timeout(WIRE_STEP, async {
        loop {
            let frame = frames
                .next()
                .await?
                .ok_or("Client Chat attachment closed")?;
            assert_eq!(&frame.session_id, session);
            match frame.frame {
                SessionFrame::Holder { .. } => continue,
                SessionFrame::Job {
                    work_id,
                    kind,
                    state,
                    summary,
                } => {
                    assert!(
                        summary.is_none(),
                        "unexpected job payload on the Client stream"
                    );
                    assert_eq!(work_id, id.as_str());
                    assert_eq!(kind, "worker");
                    assert_eq!(state, expected);
                    return Ok(());
                }
                other => {
                    return Err(
                        format!("expected job {expected}, received {}", other.kind()).into(),
                    );
                }
            }
        }
    })
    .await?
}

fn fresh_bytes<const N: usize>() -> TestResult<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

struct FixtureAuthHub {
    owner: NodeId,
    signer: TestSigner,
}

impl AuthHubSign for FixtureAuthHub {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        key_id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            if namespace != AuthHubNodeSigner::service_key_namespace()
                || key_id != self.owner.as_str()
            {
                return Err(SignerError::new("fixture ServiceHandshake pin mismatch"));
            }
            self.signer.sign(&message).await
        })
    }
}

fn internal_identity(name: &str) -> TestResult<(NodeIdentity, Arc<dyn AuthHubSign>)> {
    let owner = NodeId::try_from_str(name)?;
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
    let identity = NodeIdentity {
        node_id: owner.clone(),
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: "test-only".into(),
    };
    Ok((
        identity,
        Arc::new(FixtureAuthHub {
            owner,
            signer: TestSigner { key },
        }),
    ))
}

fn server_config(root: &std::path::Path, label: &str) -> TestResult<OnionServerConfig> {
    let mut config = OnionServerConfig::new(
        root.join(label).join("state"),
        root.join(label).join("cache"),
    );
    config.nickname = label.into();
    config.limits = AcceptLimits {
        max_circuits: 4,
        max_streams: 6,
        ..AcceptLimits::default()
    };
    for directory in [&config.state_dir, &config.cache_dir] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
    }
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    Ok(config)
}

fn now_ms() -> TestResult<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn sign(signer: &PqdsaKeyPair, message: &[u8]) -> TestResult<Vec<u8>> {
    let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = signer.sign(message, &mut signature)?;
    signature.truncate(length);
    Ok(signature)
}

async fn internal_dial(
    client: &OnionClient,
    version: &LocatorVersion,
    agent: &LocalNode,
    server: &NodeIdentity,
) -> TestResult<NodeTransportClient> {
    let isolation = IsolationScope::from_label(b"fixture.internal.signed-proof")?;
    let io = client
        .dial_isolated(version.locator(), isolation, NETWORK_TIMEOUT)
        .await?;
    authenticate_internal(io, agent, server).await
}

async fn authenticate_internal(
    io: harw_onion::OnionStream,
    agent: &LocalNode,
    server: &NodeIdentity,
) -> TestResult<NodeTransportClient> {
    let mut peers = PinnedPeers::new();
    peers.pin_identity(server)?;
    let verifier = TranscriptWrappedVerifier::for_service(peers);
    Ok(NodeTransportClient::connect_over(
        io,
        agent,
        &server.node_id,
        &verifier,
        &ClientOptions::default(),
    )
    .await?)
}

fn request(method: Method, path: &str, body: NodeBody) -> TestResult<Request<NodeBody>> {
    Ok(Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, "localhost")
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)?)
}

#[ignore = "requires explicit fixture opt-in and three disposable live Tor publications"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_internal_signed_cutover_preserves_independent_client_chat() -> TestResult {
    if std::env::var("HARW_TEST_LIVE_INTERNAL_ONION").as_deref() != Ok("1") {
        return Err("set HARW_TEST_LIVE_INTERNAL_ONION=1 to run this disposable fixture".into());
    }
    let root = tempfile::tempdir()?;
    // Keep the live Client pins separate from the deterministic local tests.
    let gateway = node_from_seed("gateway", &fresh_bytes()?)?;
    let enrolled = node_from_seed("node-a", &fresh_bytes()?)?;
    DeviceRegistry::new(root.path()).enroll(&record(
        "node-a",
        "dev-1",
        PermissionTier::Operator,
    ))?;
    let mut server_pins = PinnedPeers::new();
    server_pins.pin_identity(&enrolled.identity)?;
    let mut client_verifier = PinnedPeers::new();
    client_verifier.pin_identity(&gateway.identity)?;
    let worker = Arc::new(ReceiptWorker {
        root: root.path().to_owned(),
        work_id: WorkId::new(),
        starts: AtomicUsize::new(0),
        release: tokio::sync::Notify::new(),
    });
    let host = Arc::new(SessionHost::open(
        HostConfig::new(root.path().join("host")),
        worker.clone(),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?);
    let listener = NodeListener::new(
        NodeTransportServer::new(
            gateway.local.clone(),
            Arc::new(server_pins),
            ServerOptions::default(),
        )?,
        host.clone(),
        Arc::new(RegistryIdentityMapper::new(root.path())),
        WsLimits::default(),
    );
    let _active = listener.activate_accepted()?;
    let (processor, processor_signer) = internal_identity("fixture-internal-processor")?;
    let (agent, agent_signer) = internal_identity("fixture-internal-enrolled")?;
    let agent_key = node_key_fingerprint(&agent.public_key).ok_or("fixture recipient key")?;
    let processor_key = node_key_fingerprint(&processor.public_key).ok_or("fixture service key")?;
    let active_config = server_config(root.path(), "internal-predecessor")?;
    let successor_config = server_config(root.path(), "internal-successor")?;
    let chat_config = server_config(root.path(), "client-chat")?;
    let id = OnionServiceId::new("fixture-agent-internal")?;
    let chat_id = OnionServiceId::new(CLIENT_ONION_SERVICE)?;
    let prior = LocatorVersion::new(
        LocatorGeneration::FIRST,
        active_config
            .expected_locator
            .clone()
            .ok_or("predecessor locator")?,
    );
    let next = LocatorVersion::new(
        LocatorGeneration::new(2)?,
        successor_config
            .expected_locator
            .clone()
            .ok_or("successor locator")?,
    );
    let chat_locator = chat_config
        .expected_locator
        .clone()
        .ok_or("Client locator")?;
    let intake = InternalProbeIntake::new(
        id.clone(),
        prior.clone(),
        processor.clone(),
        processor_signer,
        &gateway.identity,
        [(agent.node_id.clone(), agent.public_key.clone())],
        {
            let agent = agent.node_id.clone();
            move |node, key| node == &agent && key == agent_key
        },
    )?;
    let signer = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let authority = signer.public_key().as_ref();
    let scope = RouteScope {
        deployment: "internal-cutover-fixture".into(),
        service: id.as_str().into(),
        plane: RolloverPlane::Internal,
        node: processor.node_id.to_string(),
        transport_fingerprint: processor_key,
        tenant: "fixture-tenant".into(),
        recipient_node: agent.node_id.to_string(),
        recipient_fingerprint: agent_key,
        enrollment_revision: 1,
        policy_revision: 1,
        authority_id: "fixture-internal-authority".into(),
        authority_version: 1,
    };
    let genesis = RouteVersion {
        generation: prior.generation().get(),
        locator: prior.locator().to_string(),
    };
    let anchor = genesis.anchor(&scope, digest(authority))?;
    let now = now_ms()?;
    let offer = RouteOffer {
        version: VERSION,
        scope: scope.clone(),
        prior: genesis,
        prior_record: anchor,
        prior_lineage: anchor,
        prior_high_water: prior.generation().get(),
        candidate: RouteVersion {
            generation: next.generation().get(),
            locator: next.locator().to_string(),
        },
        rotation_id: fresh_bytes()?,
        probe_nonce: fresh_bytes()?,
        not_before_ms: now,
        expires_at_ms: now + 30 * 60 * 1000,
    };
    let signed = SignedOffer {
        signature: sign(&signer, &offer.transcript()?)?,
        offer,
    };
    let wrong_key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    assert!(
        intake
            .authorize_rollover_candidate(
                &scope,
                wrong_key.public_key().as_ref(),
                anchor,
                signed.clone(),
                || true,
            )
            .is_err()
    );
    let wrong_plane = RouteScope {
        plane: RolloverPlane::Client,
        ..scope.clone()
    };
    // Sign a consistent Client offer so a scope mismatch cannot mask a missing plane check.
    let client_anchor = signed.offer.prior.anchor(&wrong_plane, digest(authority))?;
    let client_offer = RouteOffer {
        scope: wrong_plane.clone(),
        prior_record: client_anchor,
        prior_lineage: client_anchor,
        ..signed.offer.clone()
    };
    let client_signed = SignedOffer {
        signature: sign(&signer, &client_offer.transcript()?)?,
        offer: client_offer,
    };
    assert!(
        intake
            .authorize_rollover_candidate(
                &wrong_plane,
                authority,
                client_anchor,
                client_signed,
                || true,
            )
            .is_err()
    );
    let (mut owner, route) =
        intake.authorize_rollover_candidate(&scope, authority, anchor, signed.clone(), || true)?;

    let manager = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 12,
            streams: 18,
        },
        [
            OnionServiceSpec {
                id: id.clone(),
                plane: OnionPlane::Internal,
                locator_generation: prior.generation(),
                config: active_config,
            },
            OnionServiceSpec {
                id: chat_id.clone(),
                plane: OnionPlane::Client,
                locator_generation: LocatorGeneration::FIRST,
                config: chat_config,
            },
        ],
    )?;
    let (refused, mut refusals) = tokio::sync::mpsc::channel(1);
    let mut predecessor = manager.start(&id, |_| {}, {
        let intake = intake.clone();
        move |stream| {
            let intake = intake.clone();
            let refused = refused.clone();
            async move {
                if matches!(
                    intake.serve_onion(stream, TASK_TIMEOUT).await,
                    Err(ListenerError::UnknownPeer)
                ) {
                    let _ = refused.try_send(());
                }
            }
        }
    })?;
    let chat_service = manager.start(&chat_id, |_| {}, {
        let intake = listener.intake();
        move |stream| {
            let intake = intake.clone();
            async move {
                let _ = intake.serve_onion(stream, TASK_TIMEOUT).await;
            }
        }
    })?;
    let primary = predecessor
        .wait_published(NETWORK_TIMEOUT)
        .await
        .ok_or("predecessor publication")?;
    let chat_pub = chat_service
        .wait_published(NETWORK_TIMEOUT)
        .await
        .ok_or("Client publication")?;
    let candidate = manager.start_candidate(
        &primary,
        prior.generation(),
        OnionServiceSpec {
            id: id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: next.generation(),
            config: successor_config,
        },
        |_| {},
        {
            let (intake, route) = (intake.clone(), route.clone());
            move |stream| {
                let (intake, route) = (intake.clone(), route.clone());
                async move {
                    let _ = intake.serve_rollover_candidate(stream, route).await;
                }
            }
        },
    )?;
    let successor = candidate
        .wait_published(NETWORK_TIMEOUT)
        .await
        .ok_or("Internal successor publication")?;
    let client = OnionClient::launch(&OnionClientConfig::new(
        root.path().join("dial/state"),
        root.path().join("dial/cache"),
    ))?;
    let agent_node = LocalNode::new(
        agent.clone(),
        Arc::new(
            AuthHubNodeSigner::for_service(agent_signer.clone(), &agent.node_id)?
                .with_self_check(agent.public_key.clone())?,
        ),
    );
    let cancel = ConnectCancellation::new();
    let probe_target = |locator| {
        InternalProbeTarget::new(
            id.clone(),
            locator,
            processor.node_id.clone(),
            processor.public_key.clone(),
        )
    };
    let active = probe_internal(
        &InternalProbeDialer::Onion(&client),
        &probe_target(prior.clone())?,
        agent.clone(),
        agent_signer.clone(),
        Duration::from_secs(120),
        &cancel,
    )
    .await?;
    assert_eq!(active.locator_generation, prior.generation().get());
    assert_eq!(active.publication_generation, primary.generation());

    let io = client
        .dial_with_retry(&chat_locator, NETWORK_TIMEOUT)
        .await?;
    let chat = harw_session_remote::conn::connect_node_over(
        io,
        &gateway.id,
        &enrolled.local,
        &client_verifier,
        ConnectOptions::new("independent Client Chat"),
        &ClientOptions::default(),
    )
    .await?;
    let chat = RemotePort::new(chat);
    let session = chat.create(CreateParams::default()).await?.session_id;
    let (attached, mut chat_frames) = chat
        .attach(AttachParams {
            session_id: session.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 1,
        })
        .await?;
    assert_eq!(attached.session.session_id, session);
    assert_eq!(attached.host_epoch, host.epoch());
    let ready = tokio::time::timeout(WIRE_STEP, chat_frames.next())
        .await??
        .ok_or("Client Chat closed before cutover")?;
    assert_eq!(ready.session_id, session);
    assert!(matches!(ready.frame, SessionFrame::Presence { .. }));

    let mut connection = internal_dial(&client, &next, &agent_node, &processor).await?;
    let closed = connection
        .send_request(request(Method::GET, INTERNAL_PROBE_PATH, empty_body())?)
        .await?;
    assert_eq!(
        closed.status(),
        StatusCode::NOT_FOUND,
        "candidate exposed readiness before Commit"
    );
    let challenge = CandidateChallenge {
        version: VERSION,
        scope,
        candidate: signed.offer.candidate.clone(),
        offer_digest: signed.offer.commitment()?,
        rotation_id: signed.offer.rotation_id,
        probe_nonce: signed.offer.probe_nonce,
        staged_checkpoint: signed.offer.staged_checkpoint(anchor)?,
        challenge: fresh_bytes()?,
    };
    let response = connection
        .send_request(request(
            Method::POST,
            PROBE_PATH,
            full_body(serde_json::to_vec(&challenge)?),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
        .collect()
        .await?
        .to_bytes();
    let response: CandidateResponse = serde_json::from_slice(&bytes)?;
    assert!(response.challenge == challenge);
    assert_eq!(response.publication_generation, successor.generation());

    let retain = async {
        let pending = owner
            .next_stage()
            .await
            .ok_or("missing bound stage request")?;
        let (nonce, checkpoint, observed) = pending
            .receipt(challenge.offer_digest, &successor)
            .ok_or("stage request not issued on live candidate")?;
        assert_eq!(nonce, challenge.challenge);
        assert_eq!(checkpoint, challenge.staged_checkpoint);
        assert!(observed.is_some());
        harw_fsutil::write_atomic(
            &root.path().join("stage.json"),
            &bytes,
            harw_fsutil::AtomicWriteOptions::private(),
        )?;
        pending.finish(true);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let record = request(
        Method::POST,
        &format!("{PROBE_PATH}?{INTERNAL_STAGE_QUERY}"),
        full_body(bytes.to_vec()),
    )?;
    tokio::time::timeout(WIRE_STEP, async {
        let (result, ()) = tokio::try_join!(
            async {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    connection.send_request(record).await?,
                )
            },
            retain,
        )?;
        assert_eq!(result.status(), StatusCode::NO_CONTENT);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    drop(connection);

    // Start through the already attached Client, after staging and before
    // opening the short-lived predecessor control channel.
    let submit = SubmitParams {
        session_id: session.clone(),
        text: "Read the retained Internal confirmation".into(),
        client_msg_id: "read-internal-confirmation".into(),
        expect_head: attached.head,
        force: false,
        images: Vec::new(),
        files: Vec::new(),
        rewind_before: None,
    };
    assert!(matches!(
        tokio::time::timeout(WIRE_STEP, chat.submit(submit)).await??,
        SubmitResult::Accepted { position: 0 }
    ));
    expect_job(&mut *chat_frames, &session, &worker.work_id, "running").await?;
    let read_job = || {
        let job = worker.clone();
        tokio::task::spawn_blocking(move || JobStore::new(&job.root).get(&job.work_id))
    };
    let running = read_job().await??;
    assert_eq!(serde_json::to_value(&running.job.kind)?, "worker");
    assert_eq!(serde_json::to_value(running.job.state)?, "running");
    assert_eq!(running.revision, 1);
    // Attempts count failures. The lease epoch identifies this one claim.
    assert_eq!(running.job.attempts, 0);
    assert_eq!(running.lease_epoch, 1);
    assert_eq!(running.input["session"], serde_json::to_value(&session)?);
    assert!(running.lease.is_some());
    assert!(running.completion.is_none());

    // Keep an actual authenticated connection on the old publication across
    // activation. Readiness is the only application method on this inlet.
    let mut old = internal_dial(&client, &prior, &agent_node, &processor).await?;
    let reply = old
        .send_request(request(Method::GET, INTERNAL_PROBE_PATH, empty_body())?)
        .await?;
    assert_eq!(reply.status(), StatusCode::OK);
    // Dropping an unread HTTP body can close the connection before retirement.
    let readiness = Limited::new(reply.into_body(), MAX_INTERNAL_PROBE_RESPONSE)
        .collect()
        .await?
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<InternalProbeReply>(&readiness)?,
        active
    );
    let old_channel = old
        .owner_process_channel_binding()
        .ok_or("missing authenticated predecessor channel")?;
    let decided_at_ms = now_ms()?;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: challenge.offer_digest,
        rotation_id: challenge.rotation_id,
        candidate_generation: next.generation().get(),
        decided_at_ms,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: decided_at_ms + 30_000,
        },
    };
    let wrong = SignedDecision {
        signature: sign(&wrong_key, &decision.transcript()?)?,
        decision: decision.clone(),
    };
    assert!(owner.activate(&successor, &wrong).is_err());
    let stale = RouteDecision {
        candidate_generation: prior.generation().get(),
        ..decision.clone()
    };
    let stale = SignedDecision {
        signature: sign(&signer, &stale.transcript()?)?,
        decision: stale,
    };
    assert!(owner.activate(&successor, &stale).is_err());
    let decision = SignedDecision {
        signature: sign(&signer, &decision.transcript()?)?,
        decision,
    };
    assert!(
        owner.activate(&chat_pub, &decision).is_err(),
        "Client publication cannot activate Internal"
    );
    harw_fsutil::write_atomic(
        &root.path().join("commit.json"),
        &serde_json::to_vec(&decision)?,
        harw_fsutil::AtomicWriteOptions::private(),
    )?;
    assert!(
        old_channel.is_live(),
        "predecessor closed before retirement"
    );
    intake.retire_publication();
    owner.activate(&successor, &decision)?;
    assert!(
        owner.activate(&successor, &decision).is_err(),
        "replaying Commit must not reactivate"
    );
    assert!(
        primary.is_live(),
        "old publisher must still be live when its intake is tested"
    );
    let stale = request(Method::GET, INTERNAL_PROBE_PATH, empty_body())?;
    if let Ok(reply) = tokio::time::timeout(TASK_TIMEOUT, old.send_request(stale)).await? {
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    }
    tokio::time::timeout(WIRE_STEP, old_channel.retired()).await?;

    // The operation must still hold the very same lease while the old
    // publisher is reachable and the new Internal generation is active.
    let during = read_job().await??;
    assert!(during.lease == running.lease);
    assert_eq!(during.lease_epoch, running.lease_epoch);
    assert_eq!(during.revision, running.revision);
    assert_eq!(worker.starts.load(Ordering::SeqCst), 1);
    assert!(chat_pub.is_live());
    assert!(!chat.connection().peer_revoked());

    // Confirm Tor can still reach the exact predecessor publication. The
    // resumed service handshake must fail at the retired application intake.
    assert!(refusals.is_empty());
    let stale_io = client
        .dial_isolated(
            prior.locator(),
            IsolationScope::from_label(b"fixture.internal.signed-proof")?,
            NETWORK_TIMEOUT,
        )
        .await?;
    assert!(primary.is_live());
    let stale = tokio::time::timeout(
        WIRE_STEP,
        authenticate_internal(stale_io, &agent_node, &processor),
    )
    .await?;
    assert!(
        stale.is_err(),
        "predecessor admitted a fresh ServiceHandshake"
    );

    // Require rejection by the still-live listener even if the dialer saw an I/O error.
    tokio::time::timeout(WIRE_STEP, refusals.recv())
        .await?
        .ok_or("predecessor stopped before refusing the new stream")?;
    assert!(primary.is_live());
    let mut active = internal_dial(&client, &next, &agent_node, &processor).await?;
    let staged = active
        .send_request(request(
            Method::POST,
            &format!("{PROBE_PATH}?{INTERNAL_STAGED_QUERY}"),
            full_body(bytes.to_vec()),
        )?)
        .await?;
    assert_eq!(staged.status(), StatusCode::NO_CONTENT);
    let replayed = active
        .send_request(request(
            Method::POST,
            &format!("{PROBE_PATH}?{INTERNAL_STAGE_QUERY}"),
            full_body(bytes.to_vec()),
        )?)
        .await?;
    assert_eq!(replayed.status(), StatusCode::FORBIDDEN);
    let ack = CommittedAck::from_transition(&signed.offer, &decision.decision, anchor)?;
    let receipt_path = root.path().join("confirmed.json");
    let persist = async {
        let pending = owner
            .next_confirmation()
            .await
            .ok_or("missing bound Commit confirmation")?;
        assert!(!pending.is_lookup());
        let observed = pending
            .acknowledgement()
            .ok_or("inactive Commit confirmation channel")?;
        assert!(observed == &ack);
        harw_fsutil::write_atomic(
            &receipt_path,
            &serde_json::to_vec(observed)?,
            harw_fsutil::AtomicWriteOptions::private(),
        )?;
        pending.finish(true);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let confirm = request(
        Method::POST,
        COMMITTED_PATH,
        full_body(serde_json::to_vec(&ack)?),
    )?;
    tokio::time::timeout(WIRE_STEP, async {
        let (result, ()) = tokio::try_join!(
            async {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    active.send_request(confirm).await?,
                )
            },
            persist,
        )?;
        assert_eq!(result.status(), StatusCode::NO_CONTENT);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;

    drop(active);
    predecessor.stop_and_confirm().await?;
    assert!(!primary.is_live());
    candidate.promote(&successor)?;
    let read = probe_internal(
        &InternalProbeDialer::Onion(&client),
        &probe_target(next.clone())?,
        agent,
        agent_signer,
        Duration::from_secs(120),
        &cancel,
    )
    .await?;
    assert_eq!(read.locator_generation, next.generation().get());
    assert_eq!(read.publication_generation, successor.generation());

    // Reconnect and read the exact receipt retained by the fixture
    // controller. A new lookup may observe the Commit without restaging it.
    let mut fresh = internal_dial(&client, &next, &agent_node, &processor).await?;
    let lookup = request(Method::GET, &ack.read_path()?, empty_body())?;
    let read_receipt = async {
        let pending = owner
            .next_confirmation()
            .await
            .ok_or("missing bound Commit lookup")?;
        assert!(pending.is_lookup());
        assert!(pending.acknowledgement() == Some(&ack));
        // Keep this authenticated lookup pending until the original Client
        // attachment reports the still-running turn on the same host.
        let sessions = chat.list().await?;
        assert!(sessions.iter().any(|entry| {
            entry.session_id == session
                && entry.attached == 1
                && entry.state == HostedState::Running
        }));
        assert_eq!(host.epoch(), attached.host_epoch);
        assert!(pending.acknowledgement() == Some(&ack));
        let retained = CommittedAck::from_wire(&std::fs::read(&receipt_path)?)?;
        pending.finish_lookup(Ok(retained == ack));
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    tokio::time::timeout(WIRE_STEP, async {
        let (result, ()) = tokio::try_join!(
            async {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(fresh.send_request(lookup).await?)
            },
            read_receipt,
        )?;
        assert_eq!(result.status(), StatusCode::NO_CONTENT);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;

    // The host has no heartbeat timer. This frame must cross the original
    // attachment after the Internal predecessor is gone.
    assert!(chat_pub.is_live());
    host.heartbeat();
    let frame = tokio::time::timeout(WIRE_STEP, chat_frames.next())
        .await??
        .ok_or("original Client Chat attachment closed during cutover")?;
    assert_eq!(frame.session_id, session);
    assert_eq!(frame.cursor, attached.head);
    assert!(matches!(frame.frame, SessionFrame::Heartbeat));
    // Only the fresh, authenticated lookup above releases the original job.
    // Its result must name the exact signed transition, with no second claim.
    worker.release.notify_one();
    expect_job(&mut *chat_frames, &session, &worker.work_id, "completed").await?;
    let completed = read_job().await??;
    assert_eq!(completed.job.id, worker.work_id);
    assert_eq!(completed.job.kind, running.job.kind);
    assert_eq!(serde_json::to_value(completed.job.state)?, "completed");
    assert_eq!(completed.revision, 2);
    assert_eq!(completed.job.attempts, 0);
    assert_eq!(completed.lease_epoch, running.lease_epoch);
    assert!(completed.lease.is_none());
    assert!(completed.cancellation.is_none());
    assert_eq!(worker.starts.load(Ordering::SeqCst), 1);
    let terminal = completed
        .completion
        .ok_or("missing durable worker result")?;
    assert_eq!(
        serde_json::to_value(terminal.outcome)?,
        serde_json::json!({"kind": "succeeded", "detail": {"result": ack.commitment()?}})
    );
    drop(chat_frames);
    drop(chat);
    drop(fresh);
    candidate.stop_and_join().await;
    chat_service.stop_and_join().await;
    Ok(())
}
