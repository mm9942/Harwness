//! Opt-in integration through the real Onion candidate publisher.

use super::*;
use aws_lc_rs::signature::ML_DSA_87_SIGNING;
use harw_node_listener::rollover::RolloverProbeOwner;
use harw_node_transport::{full_body, node_key_fingerprint};
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    AcceptLimits, OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane, OnionServer,
    OnionServerConfig, OnionServiceId, OnionServiceManager, OnionServiceSpec,
};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::*;
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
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
                let _ = intake.serve_onion(stream, HANDSHAKE).await;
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
    let (owner, route) = RolloverProbeOwner::authorize(
        &scope,
        authority.public_key().as_ref(),
        root,
        SignedOffer {
            offer: offer.clone(),
            signature,
        },
    )?;
    let intake = listener.intake();
    let candidate = inventory.start_candidate(
        &primary_pub,
        LocatorGeneration::FIRST,
        candidate_spec,
        |_| {},
        move |stream| {
            let (intake, route) = (intake.clone(), route.clone());
            async move {
                let _ = intake
                    .serve_rollover_candidate(stream, route, HANDSHAKE)
                    .await;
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
        scope,
        candidate: offer.candidate.clone(),
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        probe_nonce: offer.probe_nonce,
        staged_checkpoint: offer.staged_checkpoint(root)?,
        challenge: [8; 32],
    };
    let connect = |node: &TestNode| {
        let identity = node.local.clone();
        let client = client.clone();
        let publication = candidate_pub.clone();
        let expected_gateway = rig.gateway.id.clone();
        let verifier = &rig.client_verifier;
        async move {
            let io = client.dial(publication.locator(), NETWORK).await?;
            let transport = NodeTransportClient::connect_over(
                io,
                &identity,
                &expected_gateway,
                verifier,
                &ClientOptions::default(),
            )
            .await?;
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
    let mut transport = connect(&rig.enrolled).await?;
    let response = transport.send_request(probe(&expected)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
        .collect()
        .await?
        .to_bytes();
    CandidateResponse::verify_wire(&body, &expected)?;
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
        transport.send_request(probe(&expected)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    expected.candidate.generation -= 1;
    let mut wrong_peer = connect(&rig.unknown).await?;
    assert_eq!(
        wrong_peer.send_request(probe(&expected)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    DeviceRegistry::new(rig._dir.path()).mark_revoked(&member.device)?;
    assert!(
        staging
            .receipt(offer.commitment()?, &candidate_pub)
            .await
            .is_none()
    );
    assert_eq!(
        transport.send_request(probe(&expected)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    owner.withdraw();
    candidate.stop_and_join().await;
    assert!(!candidate_pub.is_live());
    assert!(primary_pub.is_live());
    primary.stop_and_join().await;
    Ok(())
}
