use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, NodeIdentity};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{RolloverPlane, RouteDecision, RouteOffer, VERSION};

use super::*;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
const C: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535";

fn fixture() -> TestResult<(RolloverEnrollment, PqdsaKeyPair)> {
    let signer = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let authority = LocatorAuthority::from_trusted_key(
        "locator-authority".into(),
        3,
        signer.public_key().as_ref().to_vec(),
    )?;
    let remote_key = vec![1; ML_DSA_65_PUBLIC_KEY_LEN];
    let recipient = NodeIdentity {
        node_id: NodeId::try_from_str("device")?,
        public_key: vec![2; ML_DSA_65_PUBLIC_KEY_LEN],
        key_ref: "test-device".into(),
    };
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1,
            "label": "test",
            "server_node_id": "node",
            "server_public_key_hex": hex::encode(&remote_key),
            "onion": A,
        })
        .to_string(),
    )?;
    let scope = RouteScope {
        deployment: "deployment".into(),
        service: CLIENT_ONION_SERVICE.into(),
        plane: RolloverPlane::Client,
        node: "node".into(),
        transport_fingerprint: node_key_fingerprint(&remote_key).ok_or("invalid test key")?,
        tenant: "tenant".into(),
        recipient_node: "device".into(),
        recipient_fingerprint: node_key_fingerprint(&recipient.public_key)
            .ok_or("invalid test key")?,
        enrollment_revision: 4,
        policy_revision: 9,
        authority_id: "locator-authority".into(),
        authority_version: 3,
    };
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope,
        &profile,
        &recipient,
        authority,
        LocatorGeneration::FIRST,
    )?;
    Ok((enrollment, signer))
}

fn signed_offer(
    enrollment: &RolloverEnrollment,
    state: &PinSnapshot,
    generation: u64,
    target: &str,
    signer: &PqdsaKeyPair,
) -> TestResult<SignedOffer> {
    let offer = RouteOffer {
        version: VERSION,
        scope: enrollment.scope().clone(),
        prior: RouteVersion {
            generation: state.active().generation().get(),
            locator: state.active().locator().to_string(),
        },
        prior_record: state.active_record(),
        prior_lineage: state.lineage(),
        prior_high_water: generation - 1,
        candidate: RouteVersion {
            generation,
            locator: target.into(),
        },
        rotation_id: [u8::try_from(generation)?; 16],
        probe_nonce: [4; 32],
        not_before_ms: 100,
        expires_at_ms: 200,
    };
    let signature = sign(signer, &offer.transcript()?)?;
    Ok(SignedOffer { offer, signature })
}

fn signed_abort(offer: &SignedOffer, signer: &PqdsaKeyPair) -> TestResult<SignedDecision> {
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.offer.commitment()?,
        rotation_id: offer.offer.rotation_id,
        candidate_generation: offer.offer.candidate.generation,
        decided_at_ms: 300,
        decision_epoch: offer.offer.candidate.generation,
        kind: DecisionKind::Abort,
    };
    let signature = sign(signer, &decision.transcript()?)?;
    Ok(SignedDecision {
        decision,
        signature,
    })
}

fn sign(signer: &PqdsaKeyPair, data: &[u8]) -> TestResult<Vec<u8>> {
    let mut buffer = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = signer.sign(data, &mut buffer)?;
    buffer.truncate(length);
    Ok(buffer)
}

#[test]
fn abort_consumes_a_reservation_and_a_stale_writer_cannot_replace_it() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pins");
    let store = RoutePinStore::provision(&path, enrollment.clone())?;
    let initial = store.current()?;
    let competing = RoutePinStore::open(&path, enrollment.clone(), initial.checkpoint())?;
    let first = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let skipped = signed_offer(&enrollment, &initial, 3, C, &signer)?;
    assert!(matches!(
        store.stage_at(initial.revision(), skipped, 150),
        Err(RolloverError::Stale)
    ));
    let staged = store.stage_at(initial.revision(), first.clone(), 150)?;
    assert!(matches!(
        competing.stage_at(initial.revision(), first.clone(), 150),
        Err(RolloverError::Stale)
    ));
    let closed = store.abort_at(staged.revision(), signed_abort(&first, &signer)?, 301)?;
    assert!(closed.pending().is_none());
    assert_eq!(closed.active(), initial.active());
    assert_eq!(closed.high_water().get(), 2);
    assert_ne!(closed.lineage(), initial.lineage());
    let reopened = RoutePinStore::open(&path, enrollment.clone(), closed.checkpoint())?;
    let reused_host = signed_offer(&enrollment, &closed, 3, B, &signer)?;
    assert!(matches!(
        reopened.stage_at(closed.revision(), reused_host, 150),
        Err(RolloverError::Conflict)
    ));
    let next = signed_offer(&enrollment, &closed, 3, C, &signer)?;
    assert_eq!(
        reopened
            .stage_at(closed.revision(), next, 150)?
            .high_water()
            .get(),
        3
    );
    Ok(())
}

#[test]
fn enrollment_and_dedicated_signer_are_both_required() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let store = RoutePinStore::provision(&temp.path().join("pins"), enrollment.clone())?;
    let initial = store.current()?;
    let wrong_key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let offer = signed_offer(&enrollment, &initial, 2, B, &wrong_key)?;
    assert!(matches!(
        store.stage_at(initial.revision(), offer, 150),
        Err(RolloverError::Signature)
    ));
    let mut offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    offer.offer.scope.authority_version += 1;
    offer.signature = sign(&signer, &offer.offer.transcript()?)?;
    assert!(matches!(
        store.stage_at(initial.revision(), offer, 150),
        Err(RolloverError::Scope)
    ));
    let mut offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    offer.offer.scope.enrollment_revision += 1;
    offer.signature = sign(&signer, &offer.offer.transcript()?)?;
    assert!(matches!(
        store.stage_at(initial.revision(), offer, 150),
        Err(RolloverError::Scope)
    ));
    let offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    assert!(matches!(
        store.stage_at(initial.revision(), offer, 200),
        Err(RolloverError::Expired)
    ));
    assert!(store.current()?.pending().is_none());
    Ok(())
}

#[test]
fn a_returning_peer_must_replay_the_signed_reservation_and_abort_before_skipping() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let store = RoutePinStore::provision(&temp.path().join("pins"), enrollment.clone())?;
    let initial = store.current()?;
    let offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let mut abort = signed_abort(&offer, &signer)?;
    abort.signature[0] ^= 1;
    assert!(matches!(
        store.replay_aborted_at(initial.revision(), &[(offer.clone(), abort)], 301),
        Err(RolloverError::Signature)
    ));
    let abort = signed_abort(&offer, &signer)?;
    let new = store.replay_aborted_at(initial.revision(), &[(offer, abort)], 301)?;
    assert_eq!(new.high_water().get(), 2);
    assert_eq!(new.active(), initial.active());
    assert_ne!(new.lineage(), initial.lineage());
    Ok(())
}

#[test]
fn interrupted_write_reconciles_either_original_image_and_refuses_a_rollback() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pins");
    let state_path = path.join("routes-v1.json");
    let marker_path = path.join("transition-v1.pending");
    let store = RoutePinStore::provision(&path, enrollment.clone())?;
    let initial = store.current()?;
    let before = std::fs::read(&state_path)?;
    let offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let staged = store.stage_at(initial.revision(), offer.clone(), 150)?;
    let after = std::fs::read(&state_path)?;
    let marker = serde_json::to_vec(&serde_json::json!({
        "root": enrollment.root_digest, "before": digest(&before), "after": digest(&after),
    }))?;
    drop(store);

    write_private(&marker_path, &marker)?;
    let uncertain = RoutePinStore::open(&path, enrollment.clone(), initial.checkpoint())?;
    assert!(matches!(
        uncertain.current(),
        Err(RolloverError::OutcomeUncertain)
    ));
    assert!(matches!(
        uncertain.stage_at(initial.revision(), offer, 150),
        Err(RolloverError::OutcomeUncertain)
    ));
    assert!(uncertain.reconcile()?.checkpoint() == staged.checkpoint());
    assert_eq!(std::fs::read(&state_path)?, after);
    drop(uncertain);

    write_private(&marker_path, &marker)?;
    std::fs::write(&state_path, &before)?;
    let original = RoutePinStore::open(&path, enrollment.clone(), initial.checkpoint())?;
    assert!(original.reconcile()?.checkpoint() == initial.checkpoint());
    assert_eq!(std::fs::read(&state_path)?, before);
    assert!(matches!(
        RoutePinStore::open(&path, enrollment, staged.checkpoint()),
        Err(RolloverError::Stale)
    ));
    Ok(())
}

#[test]
fn corrupt_state_and_unknown_write_outcome_fail_closed() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pins");
    let state_path = path.join("routes-v1.json");
    let marker_path = path.join("transition-v1.pending");
    let store = RoutePinStore::provision(&path, enrollment.clone())?;
    let initial = store.current()?;
    let offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let staged = store.stage_at(initial.revision(), offer, 150)?;
    let valid = std::fs::read(&state_path)?;
    let marker = serde_json::to_vec(&serde_json::json!({
        "root": enrollment.root_digest, "before": ([1_u8; 32]), "after": ([2_u8; 32]),
    }))?;
    write_private(&marker_path, &marker)?;
    assert!(matches!(
        store.reconcile(),
        Err(RolloverError::OutcomeUncertain)
    ));
    assert_eq!(std::fs::read(&state_path)?, valid);
    std::fs::remove_file(marker_path)?;
    let altered = std::str::from_utf8(&valid)?.replacen(B, C, 1);
    std::fs::write(state_path, altered)?;
    assert!(matches!(
        RoutePinStore::open(&path, enrollment, staged.checkpoint()),
        Err(RolloverError::Signature)
    ));
    Ok(())
}

#[cfg(feature = "onion")]
#[test]
fn carrier_lease_is_exclusive_across_store_handles_until_owner_drops() -> TestResult {
    let (enrollment, _) = fixture()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pins");
    let store = RoutePinStore::provision(&path, enrollment.clone())?;
    let other = RoutePinStore::open(&path, enrollment, store.current()?.checkpoint())?;
    let lease = store.lease_carrier()?;
    assert!(matches!(
        other.lease_carrier(),
        Err(RolloverError::Conflict)
    ));
    drop(lease);
    other.lease_carrier()?;
    Ok(())
}

fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)
}
