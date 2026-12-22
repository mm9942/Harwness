use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, NodeIdentity};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{RolloverPlane, RouteDecision, RouteOffer, VERSION};

use super::*;

pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
const C: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535";

pub(super) fn fixture() -> TestResult<(RolloverEnrollment, PqdsaKeyPair)> {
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

pub(super) fn signed_offer(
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

pub(super) fn signed_abort(
    offer: &SignedOffer,
    signer: &PqdsaKeyPair,
) -> TestResult<SignedDecision> {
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

pub(super) fn sign(signer: &PqdsaKeyPair, data: &[u8]) -> TestResult<Vec<u8>> {
    let mut buffer = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = signer.sign(data, &mut buffer)?;
    buffer.truncate(length);
    Ok(buffer)
}

#[test]
fn fresh_second_generation_rejects_old_recipient_and_cannot_reseed_existing_pins() -> TestResult {
    let (old, signer) = fixture()?;
    let directory = tempfile::tempdir()?;
    let old_path = directory.path().join("old");
    let original = RoutePinStore::provision(&old_path, old.clone())?;
    let first = original.current()?;
    let previous = signed_offer(&old, &first, 2, B, &signer)?;
    let before = std::fs::read(old_path.join("routes-v1.json"))?;

    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let authority = LocatorAuthority::from_trusted_key(
        "additional".into(),
        1,
        key.public_key().as_ref().to_vec(),
    )?;
    let peer = NodeIdentity {
        node_id: NodeId::try_from_str("device-two")?,
        public_key: vec![3; ML_DSA_65_PUBLIC_KEY_LEN],
        key_ref: "second-device".into(),
    };
    let mut scope = old.scope.clone();
    scope.recipient_node = peer.node_id.as_str().to_owned();
    scope.recipient_fingerprint = node_key_fingerprint(&peer.public_key).ok_or("fingerprint")?;
    scope.authority_id = "additional".to_owned();
    scope.authority_version = 1;
    scope.enrollment_revision = 10;
    scope.policy_revision = 10;
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version":1,"label":"second","server_node_id":"node",
            "server_public_key_hex":hex::encode(&old.remote_key),"onion":B,
        })
        .to_string(),
    )?;
    let generation = LocatorGeneration::new(2)?;
    assert!(
        RolloverEnrollment::from_trusted_profile_at(
            scope.clone(),
            &profile,
            &peer,
            authority.clone(),
            generation,
            LocatorGeneration::FIRST,
        )
        .is_err()
    );
    let fresh = RolloverEnrollment::from_trusted_profile_at(
        scope.clone(),
        &profile,
        &peer,
        authority.clone(),
        generation,
        generation,
    )?;
    assert!(RoutePinStore::provision(&old_path, fresh.clone()).is_err());
    let path = directory.path().join("fresh");
    let pins = RoutePinStore::provision(&path, fresh.clone())?;
    let second = pins.current()?;
    assert_eq!(second.active().generation().get(), 2);
    assert_eq!(second.high_water().get(), 2);
    assert_ne!(second.active_record(), first.active_record());
    assert!(pins.stage_at(second.revision(), previous, 125).is_err());
    let third = signed_offer(&fresh, &second, 3, C, &key)?;
    assert!(
        original
            .stage_at(first.revision(), third.clone(), 125)
            .is_err()
    );
    // The independently approved floor can exceed the current locator
    // generation after Abort. No previous recipient history is imported.
    let with_floor = RolloverEnrollment::from_trusted_profile_at_floor(
        scope,
        &profile,
        &peer,
        authority,
        generation,
        LocatorGeneration::new(3)?,
        generation,
    )?;
    let joined_path = directory.path().join("after-abort");
    let late = RoutePinStore::provision(&joined_path, with_floor.clone())?;
    let join = late.current()?;
    assert_eq!(join.active().generation().get(), 2);
    assert_eq!(join.high_water().get(), 3);
    assert_ne!(join.active_record(), second.active_record());
    assert!(late.stage_at(join.revision(), third.clone(), 125).is_err());
    let fourth = signed_offer(&with_floor, &join, 4, C, &key)?;
    let staged = late.stage_at(join.revision(), fourth, 125)?;
    drop(late);
    assert!(RoutePinStore::open(&joined_path, fresh.clone(), staged.checkpoint()).is_err());
    let resumed = RoutePinStore::open(&joined_path, with_floor, staged.checkpoint())?;
    assert_eq!(resumed.current()?.high_water().get(), 4);
    let reservation = pins.stage_at(second.revision(), third.clone(), 125)?;
    let decision = signed_abort(&third, &key)?;
    let (record, route) = fresh.verify_client_publication([(&third, &decision)], None)?;
    assert_eq!(record, second.active_record());
    assert_eq!(route.generation, 2);
    assert_eq!(route.locator, B);
    let aborted = pins.abort_at(reservation.revision(), decision, 350)?;
    drop(pins);
    let restarted = RoutePinStore::open(&path, fresh, aborted.checkpoint())?;
    assert_eq!(restarted.current()?.high_water().get(), 3);
    assert_eq!(std::fs::read(old_path.join("routes-v1.json"))?, before);
    Ok(())
}

#[test]
fn internal_floor_failure_requires_reconciliation_and_a_commit_still_needs_live_proof() -> TestResult
{
    use crate::internal_probe::InternalRecipient;
    use harw_protocol::onion_rollover::{
        CandidateChallenge, CandidateResponse, HandoverProgress, HandoverState,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    #[derive(Default)]
    struct Owner {
        floor: Mutex<Option<PinCheckpoint>>,
        fail: AtomicBool,
    }

    impl CheckpointOwner for Owner {
        fn current(&self, _: &RouteScope) -> Result<Option<PinCheckpoint>> {
            Ok(*self.floor.lock().map_err(|_| RolloverError::Checkpoint)?)
        }
        fn compare_and_set(
            &self,
            _: &RouteScope,
            expected: Option<PinCheckpoint>,
            next: PinCheckpoint,
        ) -> Result<()> {
            let mut floor = self.floor.lock().map_err(|_| RolloverError::Checkpoint)?;
            if self.fail.load(Ordering::Acquire) || *floor != expected {
                return Err(RolloverError::Checkpoint);
            }
            *floor = Some(next);
            Ok(())
        }
    }

    let (mut enrollment, signer) = fixture()?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("internal");
    let owner = Arc::new(Owner::default());
    let mount = |enrollment: RolloverEnrollment, mode: PinMount| {
        InternalRecipient::mount(&path, enrollment, owner.clone(), mode)
    };
    assert!(matches!(
        mount(enrollment.clone(), PinMount::ProvisionIfAbsent),
        Err(RolloverError::Scope)
    ));
    enrollment.scope.plane = RolloverPlane::Internal;
    enrollment.scope.service = "internal-main".into();
    enrollment.root_digest = enrollment
        .root
        .anchor(&enrollment.scope, enrollment.authority.fingerprint)?;
    let mut recipient = mount(enrollment.clone(), PinMount::ProvisionIfAbsent)?;
    let initial = recipient.current()?;
    let image = std::fs::read(path.join("routes-v1.json"))?;
    let mut offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let now = now_ms()?;
    offer.offer.not_before_ms = now - 100;
    offer.offer.expires_at_ms = now + 60_000;
    offer.signature = sign(&signer, &offer.offer.transcript()?)?;
    let mut state = HandoverState {
        offer: offer.clone(),
        decision: None,
        progress: HandoverProgress {
            required: 1,
            staged: 0,
            committed: 0,
        },
    };
    let pending = recipient.ingest(&state)?;
    assert!(owner.current(enrollment.scope())? == Some(pending.checkpoint()));
    assert!(matches!(
        mount(enrollment.clone(), PinMount::Existing),
        Err(RolloverError::Conflict)
    ));
    drop(recipient);

    // Simulate process loss immediately before delivering the original
    // persisted stage request. A foreign challenge cannot replace it.
    let pins = RoutePinStore::open(&path, enrollment.clone(), pending.checkpoint())?;
    let mut response = CandidateResponse {
        challenge: CandidateChallenge {
            version: VERSION,
            scope: enrollment.scope.clone(),
            candidate: offer.offer.candidate.clone(),
            offer_digest: offer.offer.commitment()?,
            rotation_id: offer.offer.rotation_id,
            probe_nonce: offer.offer.probe_nonce,
            staged_checkpoint: offer.offer.staged_checkpoint(enrollment.root_digest)?,
            challenge: [0; 32],
        },
        publication_generation: 3,
    };
    assert!(
        pins.retain_internal_probe(pending.revision(), response.clone())
            .is_err()
    );
    response.challenge.challenge = [9; 32];
    let staged = pins.retain_internal_probe(pending.revision(), response.clone())?;
    assert!(
        pins.retain_internal_probe(staged.revision(), response.clone())
            .is_err()
    );
    drop(pins);
    let mut recipient = mount(enrollment.clone(), PinMount::Existing)?;
    assert!(recipient.current()?.internal_stage == Some(response));
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.offer.commitment()?,
        rotation_id: offer.offer.rotation_id,
        candidate_generation: 2,
        decided_at_ms: now,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: now + 50_000,
        },
    };
    let mut commit = SignedDecision {
        signature: sign(&signer, &decision.transcript()?)?,
        decision,
    };
    commit.signature[0] ^= 1;
    state.decision = Some(commit.clone());
    assert!(matches!(
        recipient.ingest(&state),
        Err(RolloverError::Signature)
    ));
    assert!(recipient.current()?.revision() == staged.revision());
    commit.signature[0] ^= 1;
    state.decision = Some(commit);
    owner.fail.store(true, Ordering::Release);
    assert!(matches!(
        recipient.ingest(&state),
        Err(RolloverError::Checkpoint)
    ));
    assert!(recipient.current().is_err());
    drop(recipient);
    owner.fail.store(false, Ordering::Release);
    assert!(matches!(
        mount(enrollment.clone(), PinMount::Existing),
        Err(RolloverError::Checkpoint)
    ));
    assert!(matches!(
        mount(enrollment.clone(), PinMount::ProvisionIfAbsent),
        Err(RolloverError::Checkpoint)
    ));
    let recipient = mount(enrollment.clone(), PinMount::ReconcileExisting)?;
    let plan = recipient.current()?;
    assert!(plan.is_recovering() && plan.committed.is_none());
    assert_eq!(plan.active(), initial.active());
    assert!(owner.current(enrollment.scope())? == Some(plan.checkpoint()));
    drop(recipient);
    std::fs::write(path.join("routes-v1.json"), image)?;
    assert!(mount(enrollment, PinMount::ReconcileExisting).is_err());
    Ok(())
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

#[cfg(feature = "onion")]
#[test]
fn validated_recovery_chain_resumes_after_its_abort_prefix() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let dir = tempfile::tempdir()?;
    let store = RoutePinStore::provision(&dir.path().join("recovering"), enrollment.clone())?;
    let source = RoutePinStore::provision(&dir.path().join("source"), enrollment.clone())?;
    let current = store.current()?;
    let abandoned = signed_offer(&enrollment, &current, 2, B, &signer)?;
    let abort = signed_abort(&abandoned, &signer)?;
    let source_initial = source.current()?;
    let after_abort = source.replay_aborted_at(
        source_initial.revision(),
        &[(abandoned.clone(), abort.clone())],
        301,
    )?;
    let mut offer = signed_offer(&enrollment, &after_abort, 3, C, &signer)?;
    offer.offer.not_before_ms = 400;
    offer.offer.expires_at_ms = 500;
    offer.signature = sign(&signer, &offer.offer.transcript()?)?;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.offer.commitment()?,
        rotation_id: offer.offer.rotation_id,
        candidate_generation: 3,
        decided_at_ms: 450,
        decision_epoch: 3,
        kind: DecisionKind::Commit {
            drain_until_ms: 475,
        },
    };
    let commit = SignedDecision {
        signature: sign(&signer, &decision.transcript()?)?,
        decision,
    };
    let chain = [(abandoned, abort), (offer.clone(), commit.clone())];
    let mut tampered = chain.clone();
    tampered[1].1.signature[0] ^= 1;
    assert!(matches!(
        store.recovery_suffix(current.revision(), &tampered),
        Err(RolloverError::Signature)
    ));
    assert_eq!(store.recovery_suffix(current.revision(), &chain)?.len(), 2);
    assert!(store.current()?.revision() == current.revision());

    let applied = store.replay_aborted(current.revision(), &chain[..1])?;
    assert!(store.recovery_suffix(applied.revision(), &chain)? == &chain[1..]);
    let staged = store.stage_committed(applied.revision(), offer, &commit)?;
    assert!(store.recovery_suffix(staged.revision(), &chain)? == &chain[1..]);
    assert_eq!(staged.active(), current.active());
    Ok(())
}

#[cfg(feature = "onion")]
#[test]
fn expired_offer_can_be_staged_with_its_on_time_commit_for_a_fresh_probe() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let store = RoutePinStore::provision(&temp.path().join("pins"), enrollment.clone())?;
    let initial = store.current()?;
    let offer = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.offer.commitment()?,
        rotation_id: offer.offer.rotation_id,
        candidate_generation: 2,
        decided_at_ms: 150,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: 175,
        },
    };
    let commit = SignedDecision {
        signature: sign(&signer, &decision.transcript()?)?,
        decision,
    };
    assert!(matches!(
        store.stage(initial.revision(), offer.clone()),
        Err(RolloverError::Expired)
    ));
    let staged = store.stage_committed(initial.revision(), offer.clone(), &commit)?;
    assert_eq!(staged.active(), initial.active());
    assert!(store.pending_commit(staged.revision(), &commit)? == offer);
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
fn competing_carrier_cannot_clear_an_interrupted_write() -> TestResult {
    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pins");
    let state_path = path.join("routes-v1.json");
    let marker_path = path.join("transition-v1.pending");
    let store = RoutePinStore::provision(&path, enrollment.clone())?;
    let incumbent = store.lease_carrier()?;
    let original = store.current()?;
    let before = std::fs::read(&state_path)?;
    let offer = signed_offer(&enrollment, &original, 2, B, &signer)?;
    let staged = store.stage_at(original.revision(), offer, 150)?;
    let after = std::fs::read(&state_path)?;
    let marker = serde_json::to_vec(&serde_json::json!({
        "root": enrollment.root_digest, "before": digest(&before), "after": digest(&after),
    }))?;
    write_private(&marker_path, &marker)?;

    let contender = RoutePinStore::open(&path, enrollment, original.checkpoint())?;
    assert!(matches!(
        contender.lease_carrier_snapshot(true),
        Err(RolloverError::Conflict)
    ));
    assert_eq!(std::fs::read(&marker_path)?, marker);
    assert!(matches!(
        store.current(),
        Err(RolloverError::OutcomeUncertain)
    ));

    drop(incumbent);
    let (_lease, restored) = contender.lease_carrier_snapshot(true)?;
    assert!(restored.checkpoint() == staged.checkpoint());
    assert!(!marker_path.exists());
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

#[test]
fn hub_observer_history_rejects_an_abort_as_a_live_client_route() -> TestResult {
    use harw_protocol::onion_rollover::hub_observer::{
        HUB_OBSERVER_VERSION, HubObserverCheckpoint, HubObserverScope,
    };

    let (enrollment, signer) = fixture()?;
    let temp = tempfile::tempdir()?;
    let store = RoutePinStore::provision(&temp.path().join("pins"), enrollment.clone())?;
    let initial = store.current()?;
    let first = signed_offer(&enrollment, &initial, 2, B, &signer)?;
    let aborted = signed_abort(&first, &signer)?;
    let staged = store.stage_at(initial.revision(), first.clone(), 150)?;
    let after_abort = store.abort_at(staged.revision(), aborted.clone(), 301)?;
    let second = signed_offer(&enrollment, &after_abort, 3, C, &signer)?;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: second.offer.commitment()?,
        rotation_id: second.offer.rotation_id,
        candidate_generation: 3,
        decided_at_ms: 150,
        decision_epoch: 3,
        kind: DecisionKind::Commit {
            drain_until_ms: 200,
        },
    };
    let signature = sign(&signer, &decision.transcript()?)?;
    let committed = SignedDecision {
        decision,
        signature,
    };
    let shape = |transitions: &[(SignedOffer, SignedDecision)]| -> TestResult<RecoveryBundle> {
        let wire = serde_json::json!({
            "version": VERSION,
            "transitions": transitions.iter()
                .map(|(offer, decision)| serde_json::json!({"offer": offer, "decision": decision}))
                .collect::<Vec<_>>(),
        });
        Ok(RecoveryBundle::from_json(&serde_json::to_vec(&wire)?)?)
    };
    let bundle = shape(&[
        (first.clone(), aborted.clone()),
        (second.clone(), committed.clone()),
    ])?;
    let history = enrollment.verify_hub_observer_history(Some(&bundle))?;
    let scope = HubObserverScope {
        deployment: enrollment.scope().deployment.clone(),
        client_scope: enrollment.scope().commitment()?,
        client_authority_key: digest(signer.public_key().as_ref()),
        owner_node: enrollment.scope().node.clone(),
        owner_transport_key: enrollment.scope().transport_fingerprint,
        owner_process_key: [3; 32],
        hub_node: "hub".into(),
        hub_transport_key: [4; 32],
        hub_onion: format!("{}.onion:443", "r".repeat(56)),
        observer_authority_id: "observer".into(),
        observer_authority_version: 1,
        observer_authority_key: [5; 32],
    };
    let mut checkpoint = HubObserverCheckpoint {
        version: HUB_OBSERVER_VERSION,
        scope: scope.commitment()?,
        prior: None,
        owner_route: enrollment.root.clone(),
        client_record: initial.active_record(),
    };
    history.contains(&scope, &checkpoint)?;
    assert!(history.matches_latest(&scope, &checkpoint).is_err());
    checkpoint.owner_route = first.offer.candidate.clone();
    checkpoint.client_record = aborted.decision.commitment()?;
    assert!(history.contains(&scope, &checkpoint).is_err());
    checkpoint.owner_route = second.offer.candidate.clone();
    checkpoint.client_record = committed.decision.commitment()?;
    history.matches_latest(&scope, &checkpoint)?;
    let skipped = shape(&[(second, committed)])?;
    assert!(
        enrollment
            .verify_hub_observer_history(Some(&skipped))
            .is_err()
    );
    let mut wrong = scope.clone();
    wrong.client_authority_key = [9; 32];
    assert!(history.matches_latest(&wrong, &checkpoint).is_err());
    Ok(())
}
