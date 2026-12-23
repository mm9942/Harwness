//! Opt-in integration through the real Onion candidate publisher.

use super::*;
use aws_lc_rs::signature::ML_DSA_87_SIGNING;
use harw_node_listener::rollover::{
    CommitReceiptAction, CommittedRoutes, RolloverAdmissionOwner, RolloverProbeOwner,
};
use harw_node_transport::{full_body, node_key_fingerprint};
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    AcceptLimits, OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane, OnionServer,
    OnionServerConfig, OnionServiceId, OnionServiceManager, OnionServiceSpec,
};
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::*;
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, ConnectionProfile, OnionConnector,
    rollover::{LocatorAuthority, RolloverEnrollment, RoutePinStore},
};
use http::{StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use std::os::unix::fs::DirBuilderExt as _;
use std::time::{SystemTime, UNIX_EPOCH};

const NETWORK: Duration = Duration::from_secs(500);
const HANDSHAKE: Duration = Duration::from_secs(15);

struct MemberMapper {
    registry: RegistryIdentityMapper,
    member: VerifiedUserMembership,
}

impl IdentityMapper for MemberMapper {
    fn client_domain_identity_current(&self, identity: &ClientIdentity) -> bool {
        identity.authenticated_node.as_ref() == Some(&self.member.node)
            && identity.authenticated_key_fingerprint == Some(self.member.key_fingerprint)
            && self.registry.enrolled_human_identity(identity)
    }

    fn with_human_policy(
        &self,
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        let _policy = self.registry.try_lock_human_policy()?;
        write()
    }

    fn map(&self, peer: &AuthenticatedPeer, id: ConnectionId) -> harw_node_listener::MapFuture<'_> {
        let mapped = self.registry.map(peer, id);
        Box::pin(async move {
            let mut identity = mapped.await?;
            if identity.authenticated_node.as_ref() == Some(&self.member.node) {
                identity.authenticated_key_fingerprint = Some(self.member.key_fingerprint);
            }
            Ok(identity)
        })
    }
}

impl UserMembershipResolver for MemberMapper {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, harw_session_host::HostError> {
        Ok(self
            .registry
            .enrolled_human_identity(identity)
            .then(|| self.member.clone()))
    }

    fn resolve_rollover(
        &self,
        identity: &ClientIdentity,
        policy_revision: u64,
    ) -> Result<Option<VerifiedUserMembership>, harw_session_host::HostError> {
        if policy_revision != 1 {
            return Ok(None);
        }
        self.resolve_current(identity)
    }
}

fn spec(base: &std::path::Path, tag: &str, generation: u64) -> TestResult<OnionServiceSpec> {
    let mut config =
        OnionServerConfig::new(base.join(tag).join("state"), base.join(tag).join("cache"));
    config.nickname = tag.into();
    config.limits = AcceptLimits {
        max_circuits: 4,
        max_streams: 4,
        ..AcceptLimits::default()
    };
    for path in [&config.state_dir, &config.cache_dir] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    Ok(OnionServiceSpec {
        id: OnionServiceId::new(CLIENT_ONION_SERVICE)?,
        plane: OnionPlane::Client,
        locator_generation: LocatorGeneration::new(generation)?,
        config,
    })
}

#[tokio::test]
#[ignore = "requires Tor reachability and temporary local Arti publishers"]
async fn actual_candidate_checks_authenticated_member_and_sealed_ingress_before_reply() -> TestResult
{
    let rig = Rig::new()?;
    let member = VerifiedUserMembership {
        user_id: "fixture".into(),
        tenant: harw_types::TenantId::try_from_str("acme")?,
        device: harw_types::DeviceId::try_from_str("dev-1")?,
        node: rig.enrolled.id.clone(),
        key_fingerprint: node_key_fingerprint(&rig.enrolled.identity.public_key)
            .ok_or("device key")?,
        issued_revision: 10,
    };
    let mapper = Arc::new(MemberMapper {
        registry: RegistryIdentityMapper::new(rig._dir.path()),
        member: member.clone(),
    });
    rig.host.install_user_memberships(mapper.clone())?;
    let mut peers = PinnedPeers::new();
    peers.pin_identity(&rig.enrolled.identity)?;
    peers.pin_identity(&rig.unknown.identity)?;
    let listener = NodeListener::new(
        NodeTransportServer::new(
            rig.gateway.local.clone(),
            Arc::new(peers),
            ServerOptions::default(),
        )?,
        rig.host.clone(),
        mapper,
        WsLimits::default(),
    );
    let _activation = listener.activate_accepted()?;
    let primary_spec = spec(rig._dir.path(), "rollover-primary", 1)?;
    let candidate_spec = spec(rig._dir.path(), "rollover-candidate", 2)?;
    let inventory = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 8,
            streams: 8,
        },
        [primary_spec.clone()],
    )?;
    let intake = listener.intake();
    let primary = inventory.start(
        &primary_spec.id,
        |_| {},
        move |stream| {
            let intake = intake.clone();
            async move {
                if let Err(error) = intake.serve_onion(stream, HANDSHAKE).await {
                    eprintln!("primary serve_onion failed: {error:?}");
                }
            }
        },
    )?;
    let primary_pub = primary
        .wait_published(NETWORK)
        .await
        .ok_or("primary publication")?;
    let authority = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let scope = RouteScope {
        deployment: "fixture".into(),
        service: primary_pub.service_id().as_str().into(),
        plane: RolloverPlane::Client,
        node: rig.gateway.id.to_string(),
        transport_fingerprint: node_key_fingerprint(&rig.gateway.identity.public_key)
            .ok_or("server key")?,
        tenant: member.tenant.to_string(),
        recipient_node: member.node.to_string(),
        recipient_fingerprint: member.key_fingerprint,
        enrollment_revision: member.issued_revision,
        policy_revision: 1,
        authority_id: "fixture-locator".into(),
        authority_version: 1,
    };
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let prior = RouteVersion {
        generation: 1,
        locator: primary_pub.locator().to_string(),
    };
    let root = prior.anchor(&scope, digest(authority.public_key().as_ref()))?;
    let offer = RouteOffer {
        version: VERSION,
        scope: scope.clone(),
        prior,
        prior_record: root,
        prior_lineage: root,
        prior_high_water: 1,
        candidate: RouteVersion {
            generation: 2,
            locator: candidate_spec
                .config
                .expected_locator
                .as_ref()
                .ok_or("candidate locator")?
                .to_string(),
        },
        rotation_id: [3; 16],
        probe_nonce: [4; 32],
        not_before_ms: now,
        expires_at_ms: now + 30 * 60 * 1000,
    };
    let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = authority.sign(&offer.transcript()?, &mut signature)?;
    signature.truncate(length);
    let signed = SignedOffer {
        offer: offer.clone(),
        signature,
    };
    let (owner, route) = RolloverProbeOwner::authorize(
        &scope,
        authority.public_key().as_ref(),
        root,
        signed.clone(),
    )?;
    let (admission, gate, mut receipts) = RolloverAdmissionOwner::from_durable_routes(
        scope.clone(),
        primary_pub.locator().clone(),
        CommittedRoutes {
            active: offer.prior.clone(),
            admit_mutations: true,
            candidate: Some(offer.candidate.clone()),
            draining: None,
            handover: None,
            completed: Arc::from([]),
        },
    )?;
    let intake = listener.intake();
    let candidate = inventory.start_candidate(
        &primary_pub,
        LocatorGeneration::FIRST,
        candidate_spec,
        |_| {},
        move |stream| {
            let (intake, route, gate) = (intake.clone(), route.clone(), gate.clone());
            async move {
                if let Err(error) = intake
                    .serve_managed_rollover(stream, gate, Some(route), HANDSHAKE)
                    .await
                {
                    eprintln!("candidate serve_managed_rollover failed: {error:?}");
                }
            }
        },
    )?;
    let candidate_pub = candidate
        .wait_published(NETWORK)
        .await
        .ok_or("candidate publication")?;
    let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        rig._dir.path().join("dial/state"),
        rig._dir.path().join("dial/cache"),
    ))?);
    let mut expected = CandidateChallenge {
        version: VERSION,
        scope: scope.clone(),
        candidate: offer.candidate.clone(),
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        probe_nonce: offer.probe_nonce,
        staged_checkpoint: offer.staged_checkpoint(root)?,
        challenge: [8; 32],
    };
    let connect = |node: &TestNode| {
        let node_id = node.id.clone();
        let identity = node.local.clone();
        let client = client.clone();
        let publication = candidate_pub.clone();
        let expected_gateway = rig.gateway.id.clone();
        let verifier = &rig.client_verifier;
        async move {
            let io = client
                .dial(publication.locator(), NETWORK)
                .await
                .map_err(|error| format!("candidate Onion dial for {node_id}: {error:?}"))?;
            let transport = NodeTransportClient::connect_over(
                io,
                &identity,
                &expected_gateway,
                verifier,
                &ClientOptions::default(),
            )
            .await
            .map_err(|error| format!("candidate node authentication for {node_id}: {error:?}"))?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(transport)
        }
    };
    let probe = |challenge: &CandidateChallenge| {
        let body = serde_json::to_vec(challenge)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            http::Request::post(PROBE_PATH)
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(full_body(body))?,
        )
    };
    let dedicated_paths: Vec<&str> = [
        #[cfg(feature = "onion-terminal")]
        harw_protocol::terminal::TERMINAL_WS_PATH,
        #[cfg(feature = "onion-operator-command")]
        harw_protocol::operator_command::PATH,
    ]
    .into();
    let dedicated_request = |path| {
        http::Request::get(path)
            .header(header::HOST, "localhost")
            .body(harw_node_transport::empty_body())
    };
    // A pin and a matching candidate locator alone do not authorize a
    // staged proof. The controller must also publish this exact signed
    // offer, still pending, in the durable handover projection.
    let mut premature = expected.clone();
    premature.challenge = [9; 32];
    let mut before_offer = connect(&rig.enrolled).await?;
    let refused = before_offer
        .send_request(probe(&premature)?)
        .await
        .map_err(|error| format!("probe before durable offer: {error:?}"))?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(
        Limited::new(refused.into_body(), MAX_ROLLOVER_MESSAGE)
            .collect()
            .await?
            .to_bytes()
            .is_empty()
    );
    assert!(owner.staged().is_none());
    drop(before_offer);
    admission.replace_durable_routes(CommittedRoutes {
        active: offer.prior.clone(),
        admit_mutations: true,
        candidate: Some(offer.candidate.clone()),
        draining: None,
        handover: Some(HandoverState {
            offer: signed.clone(),
            decision: None,
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        }),
        completed: Arc::from([]),
    });

    let mut transport = connect(&rig.enrolled).await?;
    for path in &dedicated_paths {
        let response = transport
            .send_request(dedicated_request(*path)?)
            .await
            .map_err(|error| format!("staged candidate dedicated request {path}: {error:?}"))?;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "staged {path}"
        );
    }
    let response = transport
        .send_request(probe(&expected)?)
        .await
        .map_err(|error| format!("enrolled candidate probe request: {error:?}"))?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "enrolled candidate probe"
    );
    let body = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
        .collect()
        .await
        .map_err(|error| format!("enrolled candidate probe response body: {error:?}"))?
        .to_bytes();
    CandidateResponse::verify_wire(&body, &expected)
        .map_err(|error| format!("enrolled candidate probe proof: {error:?}"))?;
    let staging = owner.staged().ok_or("sealed staged observation")?;
    let (observed_challenge, checkpoint, _) = staging
        .receipt(offer.commitment()?, &candidate_pub)
        .await
        .ok_or("current staged observation")?;
    assert_eq!(observed_challenge, expected.challenge);
    assert_eq!(checkpoint, expected.staged_checkpoint);
    assert_eq!(
        serde_json::from_slice::<CandidateResponse>(&body)?.publication_generation,
        candidate_pub.generation()
    );
    expected.candidate.generation += 1;
    assert_eq!(
        transport
            .send_request(probe(&expected)?)
            .await
            .map_err(|error| format!("wrong-generation candidate probe: {error:?}"))?
            .status(),
        StatusCode::FORBIDDEN,
        "wrong-generation candidate probe"
    );
    expected.candidate.generation -= 1;
    drop(transport);
    let mut wrong_peer = connect(&rig.unknown).await?;
    assert_eq!(
        wrong_peer
            .send_request(probe(&expected)?)
            .await
            .map_err(|error| format!("unknown-member candidate probe: {error:?}"))?
            .status(),
        StatusCode::FORBIDDEN,
        "unknown-member candidate probe"
    );
    drop(wrong_peer);

    let receipt_path = rig._dir.path().join("recorded-commit.json");
    let persisted = receipt_path.clone();
    let (observed, operations) = std::sync::mpsc::sync_channel(8);
    let writer = tokio::spawn({
        async move {
            while let Some(request) = receipts.recv().await {
                let (action, outcome) = request.into_parts();
                match action {
                    CommitReceiptAction::Confirm(evidence) => {
                        let Some(ack) = evidence.verify().await else {
                            eprintln!("fixture commit receipt evidence verification failed");
                            let _ = outcome.send(Err(()));
                            continue;
                        };
                        let verified = serde_json::to_vec(ack).ok().is_some_and(|bytes| {
                            harw_fsutil::write_atomic(
                                &receipt_path,
                                &bytes,
                                harw_fsutil::AtomicWriteOptions::private(),
                            )
                            .is_ok()
                        });
                        if !verified {
                            eprintln!("fixture commit receipt encoding or persistence failed");
                            let _ = outcome.send(Err(()));
                            continue;
                        }
                        let Ok(id) = ack.commitment() else {
                            let _ = outcome.send(Err(()));
                            continue;
                        };
                        if observed.try_send(("write", id)).is_err() {
                            break;
                        }
                        // Drop the reply only after persistence. The client must
                        // resolve this uncertainty by reading on a fresh stream.
                        drop(outcome);
                    }
                    CommitReceiptAction::Read(id) => {
                        let receipt = std::fs::read(&receipt_path)
                            .ok()
                            .and_then(|bytes| CommittedAck::from_wire(&bytes).ok())
                            .filter(|ack| ack.commitment().ok() == Some(id));
                        let kind = if receipt.is_some() { "hit" } else { "miss" };
                        if observed.try_send((kind, id)).is_err() {
                            break;
                        }
                        let _ = outcome.send(Ok(receipt));
                    }
                }
            }
        }
    });
    let public = rig
        .gateway
        .identity
        .public_key
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1, "label": "fixture", "server_node_id": rig.gateway.id.as_str(),
            "server_public_key_hex": public, "onion": offer.prior.locator,
        })
        .to_string(),
    )?;
    let enrolled_authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        authority.public_key().as_ref().to_vec(),
    )?;
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope,
        &profile,
        &rig.enrolled.identity,
        enrolled_authority,
        LocatorGeneration::FIRST,
    )?;
    let journal = Arc::new(RoutePinStore::provision(
        &rig._dir.path().join("client-pin"),
        enrollment,
    )?);
    let staged = journal.stage(journal.current()?.revision(), signed.clone())?;
    let connector = OnionConnector::with_client(
        rig.enrolled.local.clone(),
        Arc::new(rig.client_verifier.clone()),
        client.clone(),
    );
    let managed = connector.manage_rollover(journal)?;
    let cancellation = ConnectCancellation::new();
    managed
        .probe_staged(staged.revision(), &cancellation)
        .await
        .map_err(|error| format!("managed staged candidate probe: {error:?}"))?;
    let decided_at_ms = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        candidate_generation: 2,
        decided_at_ms,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: decided_at_ms + 15_000,
        },
    };
    let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = authority.sign(&decision.transcript()?, &mut signature)?;
    signature.truncate(length);
    let decision = SignedDecision {
        decision,
        signature,
    };
    let committed_handover = HandoverState {
        offer: signed,
        decision: Some(decision.clone()),
        progress: HandoverProgress {
            required: 1,
            staged: 1,
            committed: 0,
        },
    };
    admission.replace_durable_routes(CommittedRoutes {
        active: offer.candidate.clone(),
        admit_mutations: true,
        candidate: None,
        draining: None,
        handover: Some(committed_handover.clone()),
        completed: Arc::from([committed_handover]),
    });
    let committed = managed
        .commit(staged.revision(), decision, &cancellation)
        .await
        .map_err(|error| format!("managed candidate commit: {error:?}"))?;
    assert_eq!(committed.active().generation().get(), 2);
    assert!(
        managed
            .acknowledge_committed(committed.revision(), &cancellation)
            .await
            .map_err(|error| format!("automatic commit receipt recovery: {error:?}"))?,
        "the first call must resolve the lost response using the stored receipt"
    );
    let original = std::fs::read(&persisted)?;
    let id = CommittedAck::from_wire(&original)?.commitment()?;
    assert_eq!(
        operations.try_iter().collect::<Vec<_>>(),
        [("miss", id), ("write", id), ("hit", id)],
        "one initial lookup, one durable commit and one exact recovery read"
    );
    assert!(
        managed
            .acknowledge_committed(committed.revision(), &cancellation)
            .await
            .map_err(|error| format!("managed commit receipt recovery: {error:?}"))?,
        "managed commit receipt recovery did not confirm the original"
    );
    assert_eq!(operations.try_iter().collect::<Vec<_>>(), [("hit", id)]);
    assert_eq!(std::fs::read(&persisted)?, original);
    let current = managed
        .acquire_channel(
            ClientChannel::Session,
            b"fixture",
            ConnectOptions::new("fixture"),
            tokio::time::Instant::now() + NETWORK,
            &cancellation,
        )
        .await
        .map_err(|error| format!("managed committed session acquisition: {error:?}"))?;
    assert_eq!(current.authenticated_node(), Some(&rig.gateway.id));
    // Separate Tor dials may outlast the HTTP/1 idle header deadline.
    if !dedicated_paths.is_empty() {
        let mut committed_control = connect(&rig.enrolled)
            .await
            .map_err(|error| format!("committed candidate control connection: {error}"))?;
        for path in &dedicated_paths {
            let response = committed_control
                .send_request(dedicated_request(*path)?)
                .await
                .map_err(|error| {
                    format!("committed candidate dedicated request {path}: {error:?}")
                })?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "committed {path}");
            assert!(
                response
                    .headers()
                    .get(harw_protocol::channel::ONION_SERVICE_HEADER)
                    .is_none()
            );
        }
    }
    let mut revoked_member = connect(&rig.enrolled)
        .await
        .map_err(|error| format!("pre-revocation candidate connection: {error}"))?;
    DeviceRegistry::new(rig._dir.path()).mark_revoked(&member.device)?;
    assert!(
        staging
            .receipt(offer.commitment()?, &candidate_pub)
            .await
            .is_none()
    );
    assert_eq!(
        revoked_member
            .send_request(probe(&expected)?)
            .await
            .map_err(|error| format!("revoked-member candidate probe: {error:?}"))?
            .status(),
        StatusCode::FORBIDDEN,
        "revoked-member candidate probe"
    );
    owner.withdraw();
    candidate.stop_and_join().await;
    writer.abort();
    assert!(!candidate_pub.is_live());
    assert!(primary_pub.is_live());
    primary.stop_and_join().await;
    Ok(())
}
