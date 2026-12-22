//! Read an existing ChildInfo receipt over the real pinned Internal inlet.
//! The fixture supplies an opaque envelope and terminal receipt. No endpoint
//! decrypts, enqueues, or executes work over this read-only path.

use super::*;
use std::num::NonZeroU32;
use std::sync::atomic::AtomicBool;

use aws_lc_rs::signature::{ML_DSA_65, ParsedPublicKey};
use harw_node_listener::internal_probe::{
    InternalPeerAdmission as AttemptAdmission, InternalSealedChildInfoHandler,
    SealedChildInfoIntakeOutcome, SealedChildInfoReceiptOutcome,
};
use harw_protocol::{
    channel::{
        INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE, INTERNAL_CHILD_INFO_RECEIPT_PATH,
        INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
    },
    e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, SealedControlFrame, SealedControlHeader,
        SealedControlPlane,
        child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION},
        context::{ControlFence, SealedControlContext},
        receipt::{
            ChildInfoReceipt, SEALED_CHILD_INFO_RECEIPT_BYTES, SealedChildInfoOutcome,
            SignedChildInfoReceipt,
        },
        sealed_control_signature_transcript,
    },
};
use harw_types::ContentDigest;
use http_body_util::BodyExt as _;
use tokio::sync::Notify;

struct Reader {
    sender: NodeIdentity,
    recipient: NodeIdentity,
    frame: Bytes,
    path: std::path::PathBuf,
    reads: AtomicUsize,
    submissions: AtomicUsize,
    hold: AtomicBool,
    loaded: Notify,
    release: Notify,
}

impl InternalSealedChildInfoHandler for Reader {
    fn accept<'a>(
        &'a self,
        _: &'a AttemptAdmission,
        _: Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoIntakeOutcome> + Send + 'a>> {
        self.submissions.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(SealedChildInfoIntakeOutcome::Rejected))
    }

    fn receipt<'a>(
        &'a self,
        peer: &'a AttemptAdmission,
        frame: Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoReceiptOutcome> + Send + 'a>> {
        Box::pin(async move {
            use SealedChildInfoReceiptOutcome::{Found, Rejected, Unavailable};
            self.reads.fetch_add(1, Ordering::SeqCst);
            if !peer.is_live()
                || peer.publication().plane() != OnionPlane::Internal
                || peer.node_id() != &self.sender.node_id
                || peer.local_node_id() != &self.recipient.node_id
                || Some(peer.key_fingerprint()) != node_key_fingerprint(&self.sender.public_key)
                || Some(peer.local_key_fingerprint())
                    != node_key_fingerprint(&self.recipient.public_key)
                || frame != self.frame
            {
                return Rejected;
            }
            let Ok(bytes) = std::fs::read(&self.path) else {
                return Unavailable;
            };
            if self.hold.load(Ordering::Acquire) {
                self.loaded.notify_one();
                self.release.notified().await;
            }
            Found(bytes.into())
        })
    }
}

struct Endpoint<'a> {
    client: &'a OnionClient,
    version: &'a LocatorVersion,
    server: &'a NodeIdentity,
    expected: InternalProbeReply,
}

impl Endpoint<'_> {
    async fn lookup(&self, peer: &LocalNode, frame: &Bytes) -> TestResult<(StatusCode, Bytes)> {
        self.read_on_fresh_channel(peer, frame, true).await
    }

    async fn read_on_fresh_channel(
        &self,
        peer: &LocalNode,
        frame: &Bytes,
        probe_first: bool,
    ) -> TestResult<(StatusCode, Bytes)> {
        let mut channel = internal_dial(self.client, self.version, peer, self.server).await?;
        tokio::time::timeout(WIRE_STEP, async {
            let witness = channel
                .owner_process_channel_binding()
                .ok_or("missing authenticated receipt channel")?;
            if probe_first {
                let probe = request(Method::GET, INTERNAL_PROBE_PATH, empty_body())?;
                let reply = channel.send_request(probe).await?;
                assert_eq!(reply.status(), StatusCode::OK);
                let bytes = Limited::new(reply.into_body(), MAX_INTERNAL_PROBE_RESPONSE)
                    .collect()
                    .await?
                    .to_bytes();
                assert_eq!(
                    serde_json::from_slice::<InternalProbeReply>(&bytes)?,
                    self.expected
                );
            }
            let query = Request::post(INTERNAL_CHILD_INFO_RECEIPT_PATH)
                .header(http::header::HOST, "localhost")
                .header(
                    http::header::CONTENT_TYPE,
                    INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
                )
                .body(full_body(frame.clone()))?;
            let reply = channel.send_request(query).await?;
            let status = reply.status();
            assert_eq!(reply.headers()[http::header::CACHE_CONTROL], "no-store");
            if status == StatusCode::OK {
                assert_eq!(
                    reply.headers()[http::header::CONTENT_TYPE],
                    INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE,
                );
            }
            let bytes = Limited::new(reply.into_body(), SEALED_CHILD_INFO_RECEIPT_BYTES)
                .collect()
                .await?
                .to_bytes();
            // The one-use route must close before we drop our own client.
            witness.retired().await;
            assert!(!witness.is_live());
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((status, bytes))
        })
        .await?
    }
}

#[ignore = "requires explicit fixture opt-in and one disposable live Tor publication"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_internal_receipt_requires_the_registered_running_attempt() -> TestResult {
    if std::env::var("HARW_TEST_LIVE_INTERNAL_ONION").as_deref() != Ok("1") {
        return Err("set HARW_TEST_LIVE_INTERNAL_ONION=1 to run this disposable fixture".into());
    }
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let host = open_host(root.path())?;
    let epoch = NonZeroU64::new(host.epoch()).ok_or("missing owner epoch")?;
    let client_identity = node_from_seed("fixture-client", &fresh_bytes()?)?;
    let fixed = service_node("fixture-readiness")?;
    let worker = service_node("fixture-worker")?;
    let (owner, hub) = internal_identity("fixture-receipt-owner")?;
    let config = server_config(root.path(), "internal-receipt")?;
    let id = OnionServiceId::new("fixture-internal-receipt")?;
    let version = LocatorVersion::new(
        LocatorGeneration::FIRST,
        config.expected_locator.clone().ok_or("missing locator")?,
    );
    let intake = InternalProbeIntake::new(
        id.clone(),
        version.clone(),
        owner.clone(),
        hub,
        &client_identity.identity,
        [(fixed.node_id().clone(), fixed.identity.public_key.clone())],
        {
            let node = fixed.node_id().clone();
            let key = node_key_fingerprint(&fixed.identity.public_key).ok_or("fixed key")?;
            move |peer, fingerprint| peer == &node && fingerprint == key
        },
    )?;
    // A cold bootstrap alone may consume NETWORK_TIMEOUT. Allow a separate
    // network step for descriptor publication before creating any job lease.
    let startup_budget = config.bootstrap_timeout + NETWORK_TIMEOUT;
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
    let mut publisher = manager.start(&id, |_| {}, {
        let intake = intake.clone();
        move |stream| {
            let intake = intake.clone();
            async move {
                let _ = intake.serve_onion(stream, TASK_TIMEOUT).await;
            }
        }
    })?;
    let result: TestResult = async {
        let active = publisher
            .wait_published(startup_budget)
            .await
            .ok_or_else(|| {
                use harw_onion::OnionPublisherStatus as Status;

                // Report only the supervisor stage. A publication includes a locator.
                let state = publisher.status().borrow().clone();
                let phase = match state {
                    Status::Failed(stage) => {
                        return format!("receipt publisher failed at {stage:?}");
                    }
                    Status::Stopped => return "receipt publisher stopped".to_owned(),
                    Status::Starting => "starting",
                    Status::Publishing(_) => "publishing descriptor",
                    Status::Recovering => "recovering",
                    Status::Published(_) => "publication changed",
                };
                format!("receipt publication unavailable after up to {startup_budget:?} ({phase})")
            })?;
        // Match the signed cutover fixture's startup order.
        let client = OnionClient::launch(&OnionClientConfig::new(
            root.path().join("dial/state"),
            root.path().join("dial/cache"),
        ))?;
        let endpoint = Endpoint {
            client: &client,
            version: &version,
            server: &owner,
            expected: InternalProbeReply {
                service: id.as_str().into(),
                locator_generation: version.generation().get(),
                publication_generation: active.generation(),
            },
        };
        let work = WorkId::new();
        let store = JobStore::new(root.path());
        let claim_request = ClaimRequest {
            worker_id: worker.node_id().to_string(),
            now: SystemTime::now().try_into()?,
            lease_ttl: JOB_LEASE.try_into()?,
        };
        let record = serde_json::from_value(serde_json::json!({
            "job": {
                "id": work, "kind": "worker", "state": "ready", "attempts": 0,
                "budget": {
                    "max_tokens": 0, "max_wall": claim_request.lease_ttl, "max_tool_calls": 0
                },
                "usage": {"tokens": 0, "wall": "0s", "tool_calls": 0},
                "retry": {"max_attempts": 1, "base_delay": "1s", "factor": 2.0, "max_delay": "1s"},
                "created_at": claim_request.now, "updated_at": claim_request.now
            },
            "scope": {"tenant": "acme", "workspace": "fixture",
                "submitter": ApprovalActor::Operator { id: "fixture-owner".into() }},
            "input": {"operation": "read-child-info-receipt"},
            "submitted_at": claim_request.now, "not_before": claim_request.now,
            "lease_epoch": 0, "revision": 0
        }))?;
        store.admit(&record)?;
        let claim = store.claim_exact(&record, &claim_request)?;
        let attempt = claim
            .job
            .attempts
            .checked_add(1)
            .ok_or("attempt overflow")?;
        let running = store.get(&work)?;

        let sender = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
        let recipient = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
        let context_id = fresh_bytes()?;
        let message_id = fresh_bytes()?;
        let envelope = fresh_bytes::<32>()?;
        let issued_at_ms = now_ms()?;
        let internal = SealedControlPlane::AgentInternal;
        let context = SealedControlContext {
            context_id,
            plane: internal,
            deployment: "fixture",
            tenant: claim.scope.tenant().as_str(),
            workspace: claim.scope.workspace().as_str(),
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: ContentDigest::of(sender.public_key().as_ref()),
            recipient_credential: ContentDigest::of(recipient.public_key().as_ref()),
            sender_signing_version: NonZeroU32::MIN,
            recipient_kem_version: NonZeroU32::MIN,
            grant_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::MIN,
            fence: ControlFence::Work {
                work_id: work.as_str(),
                attempt: NonZeroU32::new(attempt).ok_or("attempt")?,
                owner_epoch: epoch,
            },
        };
        let approved = context.commitment().map_err(|_| "owner context")?;
        let frame = |id: &WorkId, tenant: &str, attempt, owner_epoch, plane| -> TestResult<Bytes> {
            let context = SealedControlContext {
                tenant,
                fence: ControlFence::Work {
                    work_id: id.as_str(),
                    attempt: NonZeroU32::new(attempt).ok_or("attempt")?,
                    owner_epoch,
                },
                ..context
            };
            let header = SealedControlHeader {
                plane,
                message_id,
                issued_at_ms,
                expires_at_ms: issued_at_ms + 1_800_000,
                sequence: 0,
                envelope_len: u32::try_from(envelope.len())?,
                context_commitment: *context.commitment().map_err(|_| "context")?.as_bytes(),
                sender_credential: *context.sender_credential.as_bytes(),
                recipient_credential: *context.recipient_credential.as_bytes(),
            };
            let transcript = sealed_control_signature_transcript(&header, &envelope)
                .map_err(|_| "frame transcript")?;
            let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
            assert_eq!(sender.sign(&transcript, &mut signature)?, signature.len());
            Ok(SealedControlFrame::encode(&header, &envelope, &signature)
                .map_err(|_| "frame")?
                .into())
        };
        let wire = frame(&work, "acme", attempt, epoch, internal)?;
        let receipt =
            ChildInfoReceipt::from_frame(&wire, SealedChildInfoOutcome::Consumed, now_ms()?)
                .map_err(|_| "receipt")?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        let transcript = receipt
            .signature_transcript()
            .map_err(|_| "receipt transcript")?;
        assert_eq!(
            recipient.sign(&transcript, &mut signature)?,
            signature.len()
        );
        let retained =
            SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| "receipt encoding")?;
        let path = root.path().join("receipt.bin");
        harw_fsutil::write_atomic(&path, &retained, harw_fsutil::AtomicWriteOptions::private())?;
        let reader = Arc::new(Reader {
            sender: worker.identity.clone(),
            recipient: owner.clone(),
            frame: wire.clone(),
            path,
            reads: AtomicUsize::new(0),
            submissions: AtomicUsize::new(0),
            hold: AtomicBool::new(false),
            loaded: Notify::new(),
            release: Notify::new(),
        });
        let _registration = intake.register_child_info_attempt(
            worker.node_id().clone(),
            worker.identity.public_key.clone(),
            approved,
            reader.clone(),
            {
                let jobs = JobStore::new(root.path());
                let work = work.clone();
                let proof = claim.token.endpoint_commitment();
                let lease_epoch = claim.token.epoch;
                let scope = claim.scope.clone();
                move || {
                    host.admits_owner_epoch(epoch)
                        && matches!(
                            jobs.with_admitted_endpoint_attempt(
                                &work,
                                attempt,
                                lease_epoch,
                                proof,
                                |job| job.scope == scope,
                            ),
                            Ok(Some(true))
                        )
                }
            },
        )?;
        // A fixed readiness pin carries no attempt grant. A dynamic
        // registration likewise cannot become a fixed readiness pin.
        assert!(!intake.admits_peer_pin(
            worker.node_id(),
            node_key_fingerprint(&worker.identity.public_key).ok_or("worker key")?,
        ));
        let denied = (StatusCode::FORBIDDEN, Bytes::new());
        assert_eq!(endpoint.lookup(&fixed, &wire).await?, denied);
        for other in [
            frame(&WorkId::new(), "acme", attempt, epoch, internal)?,
            frame(&work, "acme", attempt + 1, epoch, internal)?,
            frame(&work, "other", attempt, epoch, internal)?,
            frame(
                &work,
                "acme",
                attempt,
                epoch.checked_add(1).ok_or("epoch")?,
                internal,
            )?,
            // Keep the correct Internal commitment and change only the header plane.
            frame(&work, "acme", attempt, epoch, SealedControlPlane::Client)?,
        ] {
            assert_eq!(
                endpoint.lookup(&worker, &other).await?,
                (StatusCode::BAD_REQUEST, Bytes::new()),
            );
        }
        assert_eq!(reader.reads.load(Ordering::SeqCst), 0);
        for delivered in 0..2 {
            if delivered == 1 {
                // A successful probe on the first channel cannot authorize
                // the same worker and exact signed frame on a new channel.
                let unprobed = endpoint
                    .read_on_fresh_channel(&worker, &wire, false)
                    .await?;
                assert_eq!(unprobed, denied);
                assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
            }
            let (status, bytes) = endpoint.lookup(&worker, &wire).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(bytes.as_ref(), retained.as_slice());
            let signed = SignedChildInfoReceipt::decode(&bytes).map_err(|_| "receipt reply")?;
            assert!(signed.receipt == receipt);
            ParsedPublicKey::new(&ML_DSA_65, recipient.public_key().as_ref())?
                .verify_sig(&transcript, signed.signature)?;
        }
        assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
        assert!(store.get(&work)? == running);

        // Complete after the handler reads the bytes, before the listener
        // releases them. A fresh probe and a live channel are insufficient.
        reader.hold.store(true, Ordering::Release);
        let pending = endpoint.lookup(&worker, &wire);
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => return Err("receipt lookup ended before the read barrier".into()),
            () = reader.loaded.notified() => {}
        }
        store.complete(
            &work,
            &CompleteRequest {
                token: claim.token,
                completed_at: SystemTime::now().try_into()?,
                outcome: serde_json::from_value(serde_json::json!({
                    "kind": "succeeded", "detail": {"result": ContentDigest::of(&retained)}
                }))?,
            },
        )?;
        reader.release.notify_one();
        assert_eq!(
            pending.await?,
            (StatusCode::SERVICE_UNAVAILABLE, Bytes::new())
        );
        // The registration is still held and the service is still live.
        // The same transport key must no longer receive even a probe reply.
        let mut stale = internal_dial(&client, &version, &worker, &owner).await?;
        let probe = request(Method::GET, INTERNAL_PROBE_PATH, empty_body())?;
        let response = tokio::time::timeout(WIRE_STEP, stale.send_request(probe)).await??;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            Limited::new(response.into_body(), 0)
                .collect()
                .await?
                .to_bytes()
                .is_empty()
        );
        assert_eq!(reader.reads.load(Ordering::SeqCst), 3);
        assert_eq!(reader.submissions.load(Ordering::SeqCst), 0);
        assert!(active.is_live());
        Ok(())
    }
    .await;
    publisher.stop_and_confirm().await?;
    result
}
