use super::*;

#[test]
fn handover_selectors_require_one_canonical_digest() {
    let digest = [0xab; 32];
    let offer = handover_state_path(digest);
    let lineage = handover_lineage_path(digest);
    let offer_query = offer.split_once('?').map(|(_, query)| query);
    let lineage_query = lineage.split_once('?').map(|(_, query)| query);
    assert_eq!(offer_query.and_then(handover_offer_id), Some(digest));
    assert_eq!(lineage_query.and_then(handover_lineage), Some(digest));
    assert_eq!(offer_query.and_then(handover_lineage), None);
    assert_eq!(
        handover_lineage(&format!("after={}", "AB".repeat(32))),
        None
    );
    assert_eq!(
        handover_offer_id(&format!("offer={}&after=0", "ab".repeat(32))),
        None
    );
}

#[test]
fn committed_and_aborted_decisions_have_separate_canonical_domains() -> Result<(), ShapeError> {
    let mut decision = RouteDecision {
        version: VERSION,
        offer_digest: [1; 32],
        rotation_id: [2; 16],
        candidate_generation: 2,
        decided_at_ms: 100,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: 200,
        },
    };
    let commit = decision.transcript()?;
    decision.kind = DecisionKind::Abort;
    let abort = decision.transcript()?;
    assert!(commit.starts_with(b"harw:onion-rollover:commit:v1\0"));
    assert!(abort.starts_with(b"harw:onion-rollover:abort:v1\0"));
    assert_ne!(commit, abort);
    let mut golden = b"harw:onion-rollover:abort:v1\0\x00\x01".to_vec();
    golden.extend([1; 32]);
    golden.extend([2; 16]);
    golden.extend([0, 0, 0, 0, 0, 0, 0, 2]);
    golden.extend([0, 0, 0, 0, 0, 0, 0, 100]);
    golden.extend([0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(abort, golden);
    Ok(())
}

#[test]
fn probe_requires_exact_scope_generation_reservation_and_nonce()
-> Result<(), Box<dyn std::error::Error>> {
    let expected = CandidateChallenge {
        version: VERSION,
        scope: RouteScope {
            deployment: "deployment".into(),
            service: "service".into(),
            plane: RolloverPlane::Client,
            node: "node".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "device".into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 3,
            policy_revision: 4,
            authority_id: "authority".into(),
            authority_version: 1,
        },
        candidate: RouteVersion {
            generation: 7,
            locator: "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443".into(),
        },
        offer_digest: [5; 32],
        rotation_id: [6; 16],
        probe_nonce: [7; 32],
        staged_checkpoint: [9; 32],
        challenge: [8; 32],
    };
    let valid = CandidateResponse {
        challenge: expected.clone(),
        publication_generation: 9,
    };
    CandidateResponse::verify_wire(&serde_json::to_vec(&valid)?, &expected)?;
    let changes: [fn(&mut CandidateResponse); 10] = [
        |r| r.challenge.scope.plane = RolloverPlane::Internal,
        |r| r.challenge.scope.service.push('X'),
        |r| r.challenge.scope.recipient_fingerprint = [9; 32],
        |r| r.challenge.candidate.generation += 1,
        |r| r.challenge.rotation_id = [9; 16],
        |r| r.challenge.offer_digest = [9; 32],
        |r| r.challenge.probe_nonce = [9; 32],
        |r| r.challenge.staged_checkpoint = [10; 32],
        |r| r.challenge.challenge = [9; 32],
        |r| r.publication_generation = 0,
    ];
    for changed in changes {
        let mut reply = valid.clone();
        changed(&mut reply);
        assert!(CandidateResponse::verify_wire(&serde_json::to_vec(&reply)?, &expected).is_err());
    }
    let mut unknown = serde_json::to_value(&valid)?;
    unknown["unexpected"] = serde_json::json!(true);
    assert!(CandidateResponse::verify_wire(&serde_json::to_vec(&unknown)?, &expected).is_err());
    assert!(
        CandidateResponse::verify_wire(&vec![b' '; MAX_ROLLOVER_MESSAGE + 1], &expected).is_err()
    );
    Ok(())
}

#[test]
fn expires_at_is_exclusive_and_reservation_can_only_advance_exactly_once() {
    assert!(live_window(100, 200, 100));
    assert!(live_window(100, 200, 199));
    assert!(!live_window(100, 200, 200));
    assert!(!live_window(100, 200, 99));
    assert!(next_reservation(2, 3));
    assert!(!next_reservation(2, 2));
    assert!(!next_reservation(2, 4));
    assert!(!next_reservation(u64::MAX, 1));
}

#[test]
fn committed_ack_readback_identifies_the_exact_current_decision()
-> Result<(), Box<dyn std::error::Error>> {
    let scope = RouteScope {
        deployment: "deployment".into(),
        service: "service".into(),
        plane: RolloverPlane::Client,
        node: "node".into(),
        transport_fingerprint: [1; 32],
        tenant: "tenant".into(),
        recipient_node: "device".into(),
        recipient_fingerprint: [2; 32],
        enrollment_revision: 3,
        policy_revision: 4,
        authority_id: "authority".into(),
        authority_version: 1,
    };
    let offer = RouteOffer {
        version: VERSION,
        scope,
        prior: RouteVersion {
            generation: 1,
            locator: "prior".into(),
        },
        prior_record: [3; 32],
        prior_lineage: [4; 32],
        prior_high_water: 1,
        candidate: RouteVersion {
            generation: 2,
            locator: "candidate".into(),
        },
        rotation_id: [5; 16],
        probe_nonce: [6; 32],
        not_before_ms: 10,
        expires_at_ms: 100,
    };
    let mut decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        candidate_generation: 2,
        decided_at_ms: 20,
        decision_epoch: 1,
        kind: DecisionKind::Commit { drain_until_ms: 80 },
    };
    let committed = CommittedAck::from_transition(&offer, &decision, [8; 32])?;
    let id = committed.commitment()?;
    let path = committed.read_path()?;
    let query = path
        .split_once('?')
        .ok_or("missing exact receipt locator")?
        .1;
    assert_eq!(committed_receipt_id(query), Some(id));
    assert_eq!(committed_receipt_id(&format!("{query}&other=1")), None);
    assert!(CommittedAck::from_wire(&serde_json::to_vec(&committed)?)? == committed);
    decision.kind = DecisionKind::Abort;
    assert!(CommittedAck::from_transition(&offer, &decision, [8; 32]).is_err());
    decision.kind = DecisionKind::Commit { drain_until_ms: 81 };
    assert_ne!(
        CommittedAck::from_transition(&offer, &decision, [8; 32])?.commitment()?,
        id
    );
    Ok(())
}

#[test]
fn a_floor_above_the_generation_is_bound_to_the_plane_of_its_service() -> Result<(), ShapeError> {
    let scope = |plane: RolloverPlane, service: &str| RouteScope {
        deployment: "deployment".into(),
        service: service.into(),
        plane,
        node: "node".into(),
        transport_fingerprint: [1; 32],
        tenant: "tenant".into(),
        recipient_node: "device".into(),
        recipient_fingerprint: [2; 32],
        enrollment_revision: 3,
        policy_revision: 4,
        authority_id: "authority".into(),
        authority_version: 1,
    };
    let genesis = RouteVersion {
        generation: 3,
        locator: "genesis".into(),
    };
    let key = [5; 32];
    let client = crate::channel::CLIENT_ONION_SERVICE;
    let planes: [(RolloverPlane, &str, &[u8]); 2] = [
        (
            RolloverPlane::Client,
            client,
            b"harw:onion-rollover:client-anchor-floor:v1\0",
        ),
        (
            RolloverPlane::Internal,
            "agent-internal",
            b"harw:onion-rollover:internal-anchor-floor:v1\0",
        ),
    ];
    for (plane, service, domain) in planes {
        let scope = scope(plane, service);
        let anchor = genesis.anchor(&scope, key)?;
        assert_eq!(genesis.anchor_at_floor(&scope, key, 3)?, anchor);
        let mut bytes = domain.to_vec();
        bytes.extend(anchor);
        bytes.extend(5_u64.to_be_bytes());
        assert_eq!(genesis.anchor_at_floor(&scope, key, 5)?, digest(&bytes));
        assert_eq!(
            genesis.anchor_at_floor(&scope, key, 2),
            Err(ShapeError::Generation)
        );
    }
    for (plane, service) in [
        (RolloverPlane::Client, "agent-internal"),
        (RolloverPlane::Internal, client),
    ] {
        assert_eq!(
            genesis.anchor_at_floor(&scope(plane, service), key, 5),
            Err(ShapeError::Generation)
        );
    }
    Ok(())
}
