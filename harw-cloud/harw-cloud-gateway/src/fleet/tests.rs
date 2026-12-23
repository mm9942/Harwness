use super::*;
use harw_protocol::fleet_turn::{FleetTurnReceipt, FleetTurnRequest, FleetWorkerPeer};
use harw_protocol::session_wire::SubmitResult;

fn peer(node: &str, fingerprint: u8) -> PeerBinding {
    PeerBinding {
        node: node.into(),
        fingerprint: [fingerprint; 32],
        onion: format!("{}.onion:443", node),
    }
}

fn admin(tenant: &str) -> Member {
    Member {
        tenant: tenant.into(),
        user: "user".into(),
        device: "device".into(),
        node: "owner-device".into(),
        fingerprint: [42; 32],
        issued_revision: 1,
    }
}

fn grant(role: Role, endpoint: &PeerBinding) -> RoleGrant {
    RoleGrant {
        role,
        host: admin("tenant"),
        endpoint: endpoint.clone(),
        worker_epoch: (role == Role::Worker).then_some(epoch()),
    }
}

// Machine fixtures exercise durable decision sequencing. The native crypto
// fixture exercises the actual signer/verifier separately.
fn proof() -> SurrenderProof {
    SurrenderProof {
        key_version: NonZeroU32::new(1).unwrap(),
        signature: vec![7; SURRENDER_SIGNATURE_BYTES],
    }
}

fn epoch() -> NonZeroU64 {
    NonZeroU64::new(11).unwrap()
}

fn assignment(endpoint: &PeerBinding) -> WorkerObligation {
    WorkerObligation {
        endpoint: endpoint.clone(),
        epoch: epoch(),
        retire: false,
    }
}

struct Fleet {
    old: HubJournal,
    candidate: HubJournal,
    worker: WorkerJournal,
    request: TransferRequest,
    candidate_peer: PeerBinding,
    worker_peer: PeerBinding,
}

fn fleet() -> Fleet {
    let candidate_peer = peer("candidate", 2);
    let worker_peer = peer("worker", 3);
    let mut old = HubJournal::genesis("fleet".into(), peer("old", 1), admin("tenant")).unwrap();
    old.apply_membership(
        &admin("tenant"),
        1,
        "grant-candidate",
        [1; 32],
        MembershipChange::Grant(grant(Role::HubCandidate, &candidate_peer)),
    )
    .unwrap();
    old.apply_membership(
        &admin("tenant"),
        2,
        "grant-worker",
        [2; 32],
        MembershipChange::Grant(grant(Role::Worker, &worker_peer)),
    )
    .unwrap();
    let expected = old.active().unwrap().clone();
    let worker = WorkerJournal::enrolled(
        "fleet".into(),
        "tenant".into(),
        worker_peer.clone(),
        expected.clone(),
        epoch(),
    )
    .unwrap();
    old.record_enrollment(&worker_peer, &worker.enrollment().unwrap())
        .unwrap();
    let mut candidate = HubJournal::candidate("fleet".into(), candidate_peer.clone()).unwrap();
    let preparation = candidate
        .prepare_local(&expected, &admin("tenant"), "prep", [61; 32])
        .unwrap();
    let request = TransferRequest {
        id: "move".into(),
        digest: [3; 32],
        expected,
        preparation,
    };
    Fleet {
        old,
        candidate,
        worker,
        request,
        candidate_peer,
        worker_peer,
    }
}

#[cfg(feature = "hub-fleet-onion")]
#[test]
fn candidate_authority_view_keeps_the_exact_original_binding_during_fencing() {
    let mut setup = fleet();
    let arbitrary = peer("different-candidate", 9);
    assert_eq!(
        setup.old.candidate_authority_origin(&arbitrary),
        Ok(&setup.request.expected)
    );
    assert_eq!(
        setup
            .candidate
            .candidate_authority_origin(&setup.candidate_peer),
        Err(FleetError::Denied)
    );
    assert!(!setup.candidate.all_worker_adoptions_recorded());
    assert!(setup.old.all_worker_adoptions_recorded());
    setup
        .old
        .reserve(&admin("tenant"), setup.request.clone())
        .unwrap();
    assert_eq!(
        setup.old.candidate_authority_origin(&setup.candidate_peer),
        Ok(&setup.request.expected)
    );
    assert_eq!(
        setup.old.candidate_authority_origin(&arbitrary),
        Err(FleetError::Denied)
    );
    assert!(!setup.old.all_worker_adoptions_recorded());
}

#[test]
fn hosted_turn_placement_and_acceptance_survive_replay_without_new_execution() {
    let mut fleet = fleet();
    let owner = admin("tenant");
    let session = "same-session".try_into().unwrap();
    let origin = PlacementObservation {
        worker: FleetWorkerPeer {
            node: fleet.worker_peer.node.clone(),
            fingerprint: fleet.worker_peer.fingerprint,
            onion: fleet.worker_peer.onion.clone(),
        },
        worker_epoch: epoch(),
        instance: "owner-instance".into(),
        owner_epoch: NonZeroU64::new(23).unwrap(),
        onion: "session.onion:443".into(),
        session,
    };
    let route = fleet.old.record_hosted_placement(&owner, &origin).unwrap();
    assert_eq!(route.generation.get(), 1);
    assert_eq!(
        fleet.old.record_hosted_placement(&owner, &origin),
        Ok(route.clone())
    );
    let original = FleetTurnRequest {
        route,
        id: "turn-id".into(),
        text: "fixed input".into(),
        expect_head: harw_protocol::Cursor::start(0),
    };
    let digest = original.payload_digest().unwrap();
    let reservation = fleet
        .old
        .reserve_hosted_turn(&owner, &original.route, &original.id, digest, 100)
        .unwrap();
    let hub = reservation.control.hub.endpoint.clone();
    assert_eq!(
        fleet.worker.accept_hosted_turn(&hub, &reservation, true),
        Ok(Ok(()))
    );
    assert_eq!(
        fleet.worker.accept_hosted_turn(&hub, &reservation, true),
        Ok(Err(FleetTurnReceipt::OutcomeUnknown))
    );
    let result = SubmitResult::Accepted { position: 0 };
    assert!(
        fleet
            .worker
            .finish_hosted_turn(&reservation.control, result.clone())
            .is_ok()
    );
    assert_eq!(
        fleet.worker.accept_hosted_turn(&hub, &reservation, true),
        Ok(Err(FleetTurnReceipt::Recorded(result.clone())))
    );

    let mut changed = original.clone();
    changed.text.push('!');
    assert_eq!(
        fleet.old.reserve_hosted_turn(
            &owner,
            &changed.route,
            &changed.id,
            changed.payload_digest().unwrap(),
            101
        ),
        Err(FleetError::Conflict)
    );
    assert_eq!(
        fleet
            .old
            .lookup_hosted_turn(&fleet.worker_peer, &owner, &original.id, digest, 400),
        Err(FleetError::Stale)
    );
    assert_eq!(
        fleet
            .old
            .reserve_hosted_turn(&owner, &original.route, &original.id, digest, 400),
        Ok(reservation.clone())
    );

    let receipt = commit_prepared(&mut fleet);
    assert_eq!(
        fleet
            .worker
            .hosted_turn_result(&owner, &original.id, digest),
        Err(FleetError::Frozen)
    );
    assert_eq!(
        fleet
            .worker
            .read_hosted_turn_result(&owner, &original.id, digest),
        Ok(Some(FleetTurnReceipt::Recorded(result.clone())))
    );
    let mut other_key = owner.clone();
    other_key.fingerprint[0] ^= 1;
    assert_eq!(
        fleet
            .worker
            .read_hosted_turn_result(&other_key, &original.id, digest),
        Ok(None)
    );
    assert_eq!(
        fleet
            .old
            .lookup_hosted_turn(&fleet.worker_peer, &owner, &original.id, digest, 101),
        Err(FleetError::Withdrawn)
    );
    let ack = fleet
        .worker
        .adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment(&fleet.worker_peer),
            |_| Ok([8; 32]),
        )
        .unwrap();
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &ack)
        .unwrap();
    let recovered = fleet
        .candidate
        .lookup_hosted_turn(&fleet.worker_peer, &owner, &original.id, digest, 101)
        .unwrap();
    assert_eq!(recovered.control.hub.endpoint, fleet.candidate_peer);
    assert_eq!(
        fleet.worker.accept_hosted_turn(&hub, &reservation, true),
        Err(FleetError::Stale)
    );
    assert_eq!(
        fleet
            .worker
            .accept_hosted_turn(&fleet.candidate_peer, &recovered, true),
        Ok(Err(FleetTurnReceipt::Recorded(result)))
    );

    let mut replacement = origin;
    replacement.owner_epoch = NonZeroU64::new(24).unwrap();
    replacement.instance = "replacement-instance".into();
    assert_eq!(
        fleet
            .candidate
            .record_hosted_placement(&owner, &replacement)
            .unwrap()
            .generation
            .get(),
        2
    );
    assert_eq!(
        fleet
            .candidate
            .reserve_hosted_turn(&owner, &original.route, "old-placement", digest, 102),
        Err(FleetError::Stale)
    );
}

#[test]
fn equal_session_ids_keep_distinct_worker_placement_and_reservation_scope() {
    let mut fleet = fleet();
    let caller = admin("tenant");
    let other = peer("second-worker", 9);
    let previous = fleet.old.active().unwrap().revision;
    fleet
        .old
        .apply_membership(
            &caller,
            previous,
            "other-worker",
            [67; 32],
            MembershipChange::Grant(grant(Role::Worker, &other)),
        )
        .unwrap();
    let other_journal = WorkerJournal::enrolled(
        "fleet".into(),
        "tenant".into(),
        other.clone(),
        fleet.old.active().unwrap().clone(),
        epoch(),
    )
    .unwrap();
    fleet
        .old
        .record_enrollment(&other, &other_journal.enrollment().unwrap())
        .unwrap();

    let observe = |worker: &PeerBinding, instance: &str| PlacementObservation {
        worker: FleetWorkerPeer {
            node: worker.node.clone(),
            fingerprint: worker.fingerprint,
            onion: worker.onion.clone(),
        },
        worker_epoch: epoch(),
        session: "same-session".into(),
        instance: instance.into(),
        owner_epoch: NonZeroU64::MIN,
        onion: format!("{instance}.onion:443"),
    };
    let first = fleet
        .old
        .record_hosted_placement(&caller, &observe(&fleet.worker_peer, "one-instance"))
        .unwrap();
    let second = fleet
        .old
        .record_hosted_placement(&caller, &observe(&other, "two-instance"))
        .unwrap();
    assert_eq!(first.session, second.session);
    assert_ne!(first.worker, second.worker);
    assert_eq!(fleet.old.snapshot(&caller).unwrap().placements.len(), 2);
    assert!(
        fleet
            .old
            .reserve_hosted_turn(&caller, &first, "first-id", [55; 32], 100)
            .is_ok()
    );
    assert_eq!(
        fleet
            .old
            .lookup_hosted_turn(&other, &caller, "first-id", [55; 32], 101),
        Err(FleetError::Denied)
    );
    assert_eq!(
        fleet
            .old
            .reserve_hosted_turn(&caller, &second, "first-id", [55; 32], 101),
        Err(FleetError::Conflict)
    );
    assert_eq!(
        fleet
            .old
            .reserve_hosted_turn(&admin("wrong-tenant"), &first, "foreign-id", [55; 32], 101),
        Err(FleetError::Denied)
    );
}

#[test]
fn exact_manager_binding_and_receipt_scope_precede_revision_check() {
    let mut fleet = fleet();
    let operation = MembershipChange::Revoke(Role::Worker, fleet.worker_peer);
    assert_eq!(
        fleet
            .old
            .apply_membership(&admin("foreign"), 3, "revoke", [4; 32], operation.clone()),
        Err(FleetError::Denied)
    );
    assert_eq!(
        fleet
            .old
            .apply_membership(&admin("tenant"), 2, "revoke", [4; 32], operation.clone()),
        Err(FleetError::Stale)
    );
    assert_eq!(
        fleet
            .old
            .apply_membership(&admin("tenant"), 3, "revoke", [4; 32], operation.clone()),
        Ok(4)
    );
    assert_eq!(
        fleet
            .old
            .apply_membership(&admin("tenant"), 3, "revoke", [4; 32], operation.clone()),
        Ok(4)
    );
    assert_eq!(
        fleet
            .old
            .apply_membership(&admin("tenant"), 3, "revoke", [5; 32], operation),
        Err(FleetError::Conflict)
    );
    let mut replaced_device = admin("tenant");
    replaced_device.issued_revision = 2;
    assert_eq!(
        fleet.old.snapshot(&replaced_device),
        Err(FleetError::Denied)
    );
}

#[test]
fn fixed_process_reservation_preserves_input_receipt_and_expiry_through_handover() {
    use harw_protocol::fleet_process::ProcessPlacement;
    use harw_protocol::operator_command::Receipt;

    let mut fleet = fleet();
    let caller = admin("tenant");
    let placement = ProcessPlacement {
        fleet: "fleet".into(),
        tenant: "tenant".into(),
        worker: FleetWorkerPeer {
            node: fleet.worker_peer.node.clone(),
            fingerprint: fleet.worker_peer.fingerprint,
            onion: fleet.worker_peer.onion.clone(),
        },
        worker_epoch: epoch(),
        owner_epoch: NonZeroU64::MIN,
        owner_instance: "process-owner".into(),
        owner_onion: "command.onion:443".into(),
        profile: "fixed".into(),
        account: "nonroot".into(),
        profile_fingerprint: [21; 32],
        receipt: Receipt {
            request_id: "00000000000000000000000000000001".into(),
            digest: [22; 32],
        },
    };
    let original = fleet.old.reserve_process(&caller, &placement, 100).unwrap();
    let old_hub = original.control.hub.endpoint.clone();
    assert_eq!(
        fleet.worker.accept(&old_hub, &original.control, true),
        Ok(Admission::New)
    );
    assert_eq!(
        fleet.worker.accept(&old_hub, &original.control, true),
        Ok(Admission::Existing)
    );
    let mut changed = placement.clone();
    changed.account = "other-nonroot".into();
    assert_eq!(
        fleet.old.reserve_process(&caller, &changed, 101),
        Err(FleetError::Conflict)
    );
    assert_eq!(
        fleet.old.reserve_process(&caller, &placement, 120),
        Ok(original.clone())
    );

    let committed = commit_prepared(&mut fleet);
    let ack = fleet
        .worker
        .adopt(
            &fleet.candidate_peer,
            &committed,
            &assignment(&fleet.worker_peer),
            |_| Ok([8; 32]),
        )
        .unwrap();
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &ack)
        .unwrap();
    let current = fleet
        .candidate
        .lookup_process(&fleet.worker_peer, &caller, &placement, 121)
        .unwrap();
    assert_eq!(current.expires_at, original.expires_at);
    assert_eq!(
        fleet.worker.accept(&old_hub, &original.control, true),
        Err(FleetError::Stale)
    );
    assert_eq!(
        fleet
            .worker
            .accept(&fleet.candidate_peer, &current.control, true),
        Ok(Admission::Existing)
    );
    assert_eq!(
        fleet
            .candidate
            .lookup_process(&fleet.worker_peer, &caller, &placement, current.expires_at),
        Err(FleetError::Stale)
    );
}

#[test]
fn reservation_freezes_mutations_and_rejects_competing_candidate() {
    let mut fleet = fleet();
    let intent = fleet
        .old
        .reserve(&admin("tenant"), fleet.request.clone())
        .unwrap();
    assert_eq!(fleet.old.active(), Err(FleetError::Frozen));
    let mut competitor = fleet.request.clone();
    competitor.id = "another".into();
    competitor.preparation.endpoint = peer("other", 8);
    assert_eq!(
        fleet.old.reserve(&admin("tenant"), competitor),
        Err(FleetError::Frozen)
    );
    assert_eq!(
        fleet.old.reserve(&admin("tenant"), fleet.request.clone()),
        Ok(intent)
    );
    fleet.request.digest = [9; 32];
    assert_eq!(
        fleet.old.reserve(&admin("tenant"), fleet.request),
        Err(FleetError::Conflict)
    );
    assert_eq!(fleet.old.checkpoint(), Err(FleetError::AwaitingWorkerFence));
    assert_eq!(fleet.candidate.active(), Err(FleetError::Unavailable));
}

#[test]
fn revoked_workers_remain_barrier_obligations_until_their_real_fence() {
    let mut fleet = fleet();
    fleet
        .old
        .apply_membership(
            &admin("tenant"),
            3,
            "revoke",
            [4; 32],
            MembershipChange::Revoke(Role::Worker, fleet.worker_peer.clone()),
        )
        .unwrap();
    let expected = fleet.old.active().unwrap().clone();
    fleet.request.preparation = fleet
        .candidate
        .prepare_local(&expected, &admin("tenant"), "after-revoke", [61; 32])
        .unwrap();
    fleet.request.expected = expected;
    let intent = fleet.old.reserve(&admin("tenant"), fleet.request).unwrap();
    let mut retiring = assignment(&fleet.worker_peer);
    retiring.retire = true;
    assert_eq!(intent.obligations, vec![retiring]);
    assert_eq!(fleet.old.checkpoint(), Err(FleetError::AwaitingWorkerFence));
    let ack = fleet
        .worker
        .pre_fence(&intent.previous.endpoint, &intent)
        .unwrap();
    assert_eq!(
        fleet.old.record_fence(&peer("imposter", 9), ack.clone()),
        Err(FleetError::Denied)
    );
    fleet
        .old
        .record_fence(&fleet.worker_peer, ack.clone())
        .unwrap();
    fleet.old.record_fence(&fleet.worker_peer, ack).unwrap();
    assert!(fleet.old.checkpoint().is_ok());
}

#[test]
fn stage_and_surrender_require_exact_checkpoint_and_predecessor() {
    let mut fleet = fleet();
    let intent = fleet.old.reserve(&admin("tenant"), fleet.request).unwrap();
    let ack = fleet
        .worker
        .pre_fence(&intent.previous.endpoint, &intent)
        .unwrap();
    fleet.old.record_fence(&fleet.worker_peer, ack).unwrap();
    let checkpoint = fleet.old.checkpoint().unwrap();
    let mut invalid = checkpoint.clone();
    invalid.snapshot.revision -= 1;
    assert_eq!(
        fleet
            .candidate
            .stage(&intent.previous.endpoint, invalid, [5; 32], [8; 32]),
        Err(FleetError::Invalid)
    );
    let stage = fleet
        .candidate
        .stage(&intent.previous.endpoint, checkpoint, [5; 32], [8; 32])
        .unwrap();
    let mut wrong_stage = stage.clone();
    wrong_stage.checkpoint_digest = [6; 32];
    assert_eq!(
        fleet
            .old
            .surrender(&fleet.candidate_peer, wrong_stage, [5; 32], [8; 32]),
        Err(FleetError::Conflict)
    );
    assert_eq!(fleet.candidate.active(), Err(FleetError::Unavailable));
    let decision = fleet
        .old
        .surrender(&fleet.candidate_peer, stage.clone(), [5; 32], [8; 32])
        .unwrap();
    assert_eq!(
        fleet
            .old
            .surrender(&fleet.candidate_peer, stage, [5; 32], [8; 32]),
        Ok(decision.clone())
    );
    assert_eq!(fleet.old.active(), Err(FleetError::Withdrawn));
    let artifact = fleet
        .old
        .record_surrender_proof(&admin("tenant"), &decision, proof())
        .unwrap();
    assert_eq!(
        fleet
            .candidate
            .commit(&fleet.candidate_peer, &artifact, |_| Ok(())),
        Err(FleetError::Denied)
    );
    assert_eq!(
        fleet
            .candidate
            .commit(&intent.previous.endpoint, &artifact, |_| Err(
                FleetError::Denied
            )),
        Err(FleetError::Denied)
    );
    assert_eq!(fleet.candidate.active(), Err(FleetError::Unavailable));
    let receipt = fleet
        .candidate
        .commit(&intent.previous.endpoint, &artifact, |_| Ok(()))
        .unwrap();
    assert_eq!(receipt.current.generation, 2);
    assert_eq!(
        fleet
            .candidate
            .commit(&intent.previous.endpoint, &artifact, |_| Ok(())),
        Ok(receipt.clone())
    );
    assert_eq!(
        fleet.candidate.outcome(&admin("tenant"), "missing"),
        Ok(TransferOutcome::Unknown)
    );
    assert_eq!(
        fleet.candidate.outcome(&admin("tenant"), "move"),
        Ok(TransferOutcome::Committed(receipt.clone()))
    );
    assert_eq!(
        fleet.old.outcome(&admin("tenant"), "move"),
        Ok(TransferOutcome::Surrendered(decision))
    );
    fleet
        .old
        .record_commit(&admin("tenant"), &fleet.candidate_peer, receipt.clone())
        .unwrap();
    assert_eq!(
        fleet.old.outcome(&admin("tenant"), "move"),
        Ok(TransferOutcome::Committed(receipt))
    );
}

#[test]
fn accepted_worker_effect_survives_fence_and_adoption_but_old_control_stops() {
    let mut fleet = fleet();
    let scope = Control {
        fleet: "fleet".into(),
        actor: admin("tenant"),
        worker: fleet.worker_peer.clone(),
        worker_epoch: epoch(),
        id: "job-1".into(),
        digest: [7; 32],
        hub: fleet.request.expected.clone(),
    };
    fleet
        .old
        .reserve_control(&admin("tenant"), scope.clone())
        .unwrap();
    assert_eq!(
        fleet.worker.accept(&scope.hub.endpoint, &scope, true),
        Ok(Admission::New)
    );
    let intent = fleet.old.reserve(&admin("tenant"), fleet.request).unwrap();
    let ack = fleet
        .worker
        .pre_fence(&scope.hub.endpoint, &intent)
        .unwrap();
    assert_eq!(
        fleet.worker.pre_fence(&scope.hub.endpoint, &intent),
        Ok(ack.clone())
    );
    fleet.old.record_fence(&fleet.worker_peer, ack).unwrap();
    let mut delayed = scope.clone();
    delayed.id = "job-2".into();
    assert_eq!(
        fleet.worker.accept(&scope.hub.endpoint, &delayed, true),
        Err(FleetError::Frozen)
    );
    assert_eq!(
        fleet.worker.accept(&scope.hub.endpoint, &scope, true),
        Ok(Admission::Existing)
    );
    let checkpoint = fleet.old.checkpoint().unwrap();
    let stage = fleet
        .candidate
        .stage(&scope.hub.endpoint, checkpoint, [5; 32], [8; 32])
        .unwrap();
    let decision = fleet
        .old
        .surrender(&fleet.candidate_peer, stage, [5; 32], [8; 32])
        .unwrap();
    let artifact = fleet
        .old
        .record_surrender_proof(&admin("tenant"), &decision, proof())
        .unwrap();
    let receipt = fleet
        .candidate
        .commit(&scope.hub.endpoint, &artifact, |_| Ok(()))
        .unwrap();
    assert!(!fleet.candidate.worker_adopted(&fleet.worker_peer));
    assert_eq!(
        fleet.worker.adopt(
            &fleet.candidate_peer,
            &receipt,
            &WorkerObligation {
                epoch: NonZeroU64::new(13).unwrap(),
                ..assignment(&fleet.worker_peer)
            },
            |_| Ok([8; 32])
        ),
        Err(FleetError::Denied)
    );
    let adoption = fleet
        .worker
        .adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment(&fleet.worker_peer),
            |_| Ok([8; 32]),
        )
        .unwrap();
    assert_eq!(
        fleet.worker.adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment(&fleet.worker_peer),
            |_| Ok([8; 32])
        ),
        Ok(adoption.clone())
    );
    assert_eq!(
        fleet.worker.accept(&scope.hub.endpoint, &delayed, true),
        Err(FleetError::Stale)
    );
    assert_eq!(
        fleet.worker.accepted(&admin("tenant"), "job-1"),
        Some(&scope)
    );
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &adoption)
        .unwrap();
    assert!(fleet.candidate.worker_adopted(&fleet.worker_peer));
    delayed.hub = receipt.current;
    assert_eq!(
        fleet.worker.accept(&fleet.candidate_peer, &delayed, false),
        Err(FleetError::Denied)
    );
    assert_eq!(
        fleet.worker.accept(&fleet.candidate_peer, &delayed, true),
        Ok(Admission::New)
    );
}

#[test]
fn a_competing_preparation_cannot_replace_the_sticky_candidate_intent() {
    let mut fleet = fleet();
    let expected = fleet.request.expected.clone();
    assert_eq!(
        fleet
            .candidate
            .prepare_local(&expected, &admin("tenant"), "competitor", [61; 32]),
        Err(FleetError::Conflict)
    );
    assert_eq!(
        fleet
            .candidate
            .prepare_local(&expected, &admin("tenant"), "prep", [61; 32]),
        Ok(fleet.request.preparation)
    );
}

#[test]
fn beginning_a_handover_requires_the_actual_initiators_hosting_role() {
    let mut fleet = fleet();
    let outsider_peer = peer("different-device-hub", 7);
    let mut grant = grant(Role::HubCandidate, &outsider_peer);
    grant.host.device = "different-device".into();
    grant.host.node = "different-device-node".into();
    grant.host.fingerprint = [8; 32];
    fleet
        .old
        .apply_membership(
            &admin("tenant"),
            3,
            "grant-other",
            [4; 32],
            MembershipChange::Grant(grant),
        )
        .unwrap();
    let expected = fleet.old.active().unwrap().clone();
    let mut outsider = HubJournal::candidate("fleet".into(), outsider_peer).unwrap();
    fleet.request.preparation = outsider
        .prepare_local(&expected, &admin("tenant"), "other", [61; 32])
        .unwrap();
    fleet.request.expected = expected;
    assert_eq!(
        fleet.old.reserve(&admin("tenant"), fleet.request),
        Err(FleetError::Denied)
    );
}

fn commit_prepared(fleet: &mut Fleet) -> CommitReceipt {
    let intent = fleet
        .old
        .reserve(&admin("tenant"), fleet.request.clone())
        .unwrap();
    let ack = fleet
        .worker
        .pre_fence(&intent.previous.endpoint, &intent)
        .unwrap();
    fleet.old.record_fence(&fleet.worker_peer, ack).unwrap();
    let checkpoint = fleet.old.checkpoint().unwrap();
    let stage = fleet
        .candidate
        .stage(&intent.previous.endpoint, checkpoint, [5; 32], [8; 32])
        .unwrap();
    let surrender = fleet
        .old
        .surrender(&fleet.candidate_peer, stage, [5; 32], [8; 32])
        .unwrap();
    let artifact = fleet
        .old
        .record_surrender_proof(&admin("tenant"), &surrender, proof())
        .unwrap();
    fleet
        .candidate
        .commit(&intent.previous.endpoint, &artifact, |_| Ok(()))
        .unwrap()
}

fn return_to_old(fleet: &mut Fleet) -> TransferRequest {
    let expected = fleet.candidate.active().unwrap().clone();
    let preparation = fleet
        .old
        .prepare_local(&expected, &admin("tenant"), "local-return", [61; 32])
        .unwrap();
    TransferRequest {
        id: "return".into(),
        digest: [77; 32],
        expected,
        preparation,
    }
}

#[test]
fn a_second_transfer_waits_for_the_first_worker_adoption() {
    let mut fleet = fleet();
    let receipt = commit_prepared(&mut fleet);
    let next = return_to_old(&mut fleet);
    assert_eq!(
        fleet.candidate.reserve(&admin("tenant"), next.clone()),
        Err(FleetError::AwaitingWorkerAdoption)
    );
    let ack = fleet
        .worker
        .adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment(&fleet.worker_peer),
            |_| Ok([8; 32]),
        )
        .unwrap();
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &ack)
        .unwrap();
    assert!(fleet.candidate.reserve(&admin("tenant"), next).is_ok());
}

#[test]
fn a_terminal_fence_discharges_only_the_revoked_worker_from_the_next_transfer() {
    let mut fleet = fleet();
    fleet
        .old
        .apply_membership(
            &admin("tenant"),
            3,
            "revoke",
            [4; 32],
            MembershipChange::Revoke(Role::Worker, fleet.worker_peer.clone()),
        )
        .unwrap();
    let expected = fleet.old.active().unwrap().clone();
    fleet.request.preparation = fleet
        .candidate
        .prepare_local(&expected, &admin("tenant"), "after-revoke", [61; 32])
        .unwrap();
    fleet.request.expected = expected;
    commit_prepared(&mut fleet);
    let next = return_to_old(&mut fleet);
    let intent = fleet.candidate.reserve(&admin("tenant"), next).unwrap();
    assert!(intent.obligations.is_empty());
    assert_eq!(fleet.worker.active_hub(), Err(FleetError::Withdrawn));
}

#[test]
fn a_new_worker_can_enroll_under_the_committed_second_generation() {
    let mut fleet = fleet();
    let receipt = commit_prepared(&mut fleet);
    let endpoint = peer("late-worker", 22);
    let late_worker = WorkerJournal::enrolled(
        "fleet".into(),
        "tenant".into(),
        endpoint.clone(),
        receipt.current.clone(),
        epoch(),
    )
    .unwrap();
    fleet
        .candidate
        .apply_membership(
            &admin("tenant"),
            3,
            "late-worker",
            [6; 32],
            MembershipChange::Grant(grant(Role::Worker, &endpoint)),
        )
        .unwrap();
    fleet
        .candidate
        .record_enrollment(&endpoint, &late_worker.enrollment().unwrap())
        .unwrap();
    assert!(fleet.candidate.worker_adopted(&endpoint));
    assert!(!fleet.candidate.worker_adopted(&fleet.worker_peer));
}

#[test]
fn a_reactivated_pin_cannot_reuse_an_old_grant_or_acknowledge_its_fence() {
    let mut fleet = fleet();
    let endpoint = fleet.worker_peer.clone();
    let old_grant = fleet.old.current_role(Role::Worker, &endpoint).unwrap();
    let next_epoch = NonZeroU64::new(12).unwrap();
    assert!(old_grant.matches_worker_epoch(Some(epoch())));
    assert!(!old_grant.matches_worker_epoch(None));
    assert!(!old_grant.matches_worker_epoch(Some(next_epoch)));
    let mut reactivated = WorkerJournal::enrolled(
        "fleet".into(),
        "tenant".into(),
        endpoint.clone(),
        fleet.request.expected.clone(),
        next_epoch,
    )
    .unwrap();
    assert_eq!(
        fleet
            .old
            .record_enrollment(&endpoint, &reactivated.enrollment().unwrap()),
        Err(FleetError::Denied)
    );
    let intent = fleet.old.reserve(&admin("tenant"), fleet.request).unwrap();
    assert_eq!(
        reactivated.pre_fence(&intent.previous.endpoint, &intent),
        Err(FleetError::Denied)
    );
    assert_eq!(fleet.old.checkpoint(), Err(FleetError::AwaitingWorkerFence));
}

#[test]
fn revoked_pending_adoption_finishes_by_durable_retirement() {
    let mut fleet = fleet();
    let receipt = commit_prepared(&mut fleet);
    let mut retired = assignment(&fleet.worker_peer);
    retired.retire = true;
    fleet
        .candidate
        .apply_membership(
            &admin("tenant"),
            3,
            "revoke-pending",
            [12; 32],
            MembershipChange::Revoke(Role::Worker, fleet.worker_peer.clone()),
        )
        .unwrap();
    assert_eq!(
        fleet
            .candidate
            .adoption_assignment(&fleet.worker_peer, &receipt),
        Ok((retired.clone(), None))
    );
    let next = return_to_old(&mut fleet);
    assert_eq!(
        fleet.candidate.reserve(&admin("tenant"), next.clone()),
        Err(FleetError::AwaitingWorkerAdoption)
    );
    let ack = fleet
        .worker
        .adopt(&fleet.candidate_peer, &receipt, &retired, |_| Ok([8; 32]))
        .unwrap();
    assert_eq!(fleet.worker.active_hub(), Err(FleetError::Withdrawn));
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &ack)
        .unwrap();
    assert!(
        fleet
            .candidate
            .reserve(&admin("tenant"), next)
            .unwrap()
            .obligations
            .is_empty()
    );
}

#[test]
fn a_pinned_service_cannot_confirm_preparation_until_its_local_device_has_prepared() {
    let mut fleet = fleet();
    let claimed = fleet.request.preparation.clone();
    let mut missing = HubJournal::candidate("fleet".into(), fleet.candidate_peer.clone()).unwrap();
    assert_eq!(
        missing.confirm_preparation(&claimed),
        Err(FleetError::Denied)
    );
    assert_eq!(
        fleet.candidate.confirm_preparation(&claimed),
        Ok(claimed.clone())
    );
    let mut forged = claimed.clone();
    forged.nonce[0] ^= 1;
    assert_eq!(
        fleet.candidate.confirm_preparation(&forged),
        Err(FleetError::Denied)
    );
    let mut other_device = claimed.actor.clone();
    other_device.device = "other-device".into();
    missing
        .prepare_local(&claimed.previous, &other_device, &claimed.id, claimed.nonce)
        .unwrap();
    assert_eq!(
        missing.confirm_preparation(&claimed),
        Err(FleetError::Denied)
    );
    fleet.request.preparation.actor = other_device;
    assert_eq!(
        fleet.old.reserve(&admin("tenant"), fleet.request),
        Err(FleetError::Denied)
    );
}

#[test]
fn a_pre_fenced_worker_can_adopt_from_the_committed_portable_receipt() {
    let mut fleet = fleet();
    let intent = fleet.old.reserve(&admin("tenant"), fleet.request).unwrap();
    let ack = fleet
        .worker
        .pre_fence(&intent.previous.endpoint, &intent)
        .unwrap();
    fleet.old.record_fence(&fleet.worker_peer, ack).unwrap();
    let checkpoint = fleet.old.checkpoint().unwrap();
    let staged = fleet
        .candidate
        .stage(&intent.previous.endpoint, checkpoint, [5; 32], [8; 32])
        .unwrap();
    assert_eq!(
        fleet.old.surrender_artifact(&admin("tenant"), "move"),
        Err(FleetError::Stale)
    );
    let decision = fleet
        .old
        .surrender(&fleet.candidate_peer, staged, [5; 32], [8; 32])
        .unwrap();
    assert_eq!(
        fleet.old.surrender_artifact(&admin("tenant"), "move"),
        Ok(None)
    );
    let artifact = fleet
        .old
        .record_surrender_proof(&admin("tenant"), &decision, proof())
        .unwrap();
    assert_eq!(
        fleet.old.surrender_artifact(&admin("tenant"), "move"),
        Ok(Some(artifact.clone()))
    );
    let receipt = fleet
        .candidate
        .commit(&intent.previous.endpoint, &artifact, |_| Ok(()))
        .unwrap();
    let worker = &fleet.worker_peer;
    drop(fleet.old);
    let (assignment, _) = fleet
        .candidate
        .adoption_assignment(worker, &receipt)
        .unwrap();
    assert_eq!(
        fleet.worker.adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment,
            |_| Ok([9; 32])
        ),
        Err(FleetError::Stale)
    );
    let ack = fleet
        .worker
        .adopt(
            &fleet.candidate_peer,
            &receipt,
            &assignment,
            |_| Ok([8; 32]),
        )
        .unwrap();
    fleet.candidate.record_adoption(worker, &ack).unwrap();
    assert_eq!(fleet.worker.active_hub(), Ok(&receipt.current));
}

#[test]
fn a_retired_pin_requires_a_new_grant_at_its_later_activation() {
    let mut fleet = fleet();
    let endpoint = fleet.worker_peer.clone();
    let actor = admin("tenant");
    fleet
        .old
        .apply_membership(
            &actor,
            3,
            "revoke-first-activation",
            [12; 32],
            MembershipChange::Revoke(Role::Worker, endpoint.clone()),
        )
        .unwrap();
    let expected = fleet.old.active().unwrap().clone();
    fleet.request.preparation = fleet
        .candidate
        .prepare_local(&expected, &actor, "retire-first", [4; 32])
        .unwrap();
    fleet.request.expected = expected;
    let receipt = commit_prepared(&mut fleet);
    assert!(fleet.candidate.valid());
    assert!(fleet.worker.valid());
    assert_eq!(fleet.candidate.current_role(Role::Worker, &endpoint), None);
    let next_epoch = NonZeroU64::new(12).unwrap();
    let worker = WorkerJournal::enrolled(
        "fleet".into(),
        "tenant".into(),
        endpoint.clone(),
        receipt.current,
        next_epoch,
    )
    .unwrap();
    let new_enrollment = worker.enrollment().unwrap();
    assert_eq!(
        fleet
            .candidate
            .record_enrollment(&endpoint, &new_enrollment),
        Err(FleetError::Denied)
    );
    let mut next = grant(Role::Worker, &endpoint);
    next.worker_epoch = Some(next_epoch);
    fleet
        .candidate
        .apply_membership(
            &actor,
            4,
            "grant-next-activation",
            [13; 32],
            MembershipChange::Grant(next),
        )
        .unwrap();
    fleet
        .candidate
        .record_enrollment(&endpoint, &new_enrollment)
        .unwrap();
    assert!(fleet.candidate.valid());
    assert!(fleet.candidate.worker_adopted(&endpoint));
}

#[test]
fn lost_commit_response_replays_during_the_next_fence_and_surrender() {
    let mut fleet = fleet();
    let first = commit_prepared(&mut fleet);
    let (assignment, _) = fleet
        .candidate
        .adoption_assignment(&fleet.worker_peer, &first)
        .unwrap();
    let adoption = fleet
        .worker
        .adopt(&fleet.candidate_peer, &first, &assignment, |_| Ok([8; 32]))
        .unwrap();
    fleet
        .candidate
        .record_adoption(&fleet.worker_peer, &adoption)
        .unwrap();
    assert!(matches!(
        fleet.old.outcome(&admin("tenant"), "move"),
        Ok(TransferOutcome::Surrendered(_))
    ));
    let next = return_to_old(&mut fleet);
    let intent = fleet.candidate.reserve(&admin("tenant"), next).unwrap();
    let predecessor = first.surrender.decision.previous.endpoint.clone();
    let previous_commit = |hub: &mut HubJournal| {
        hub.commit(&predecessor, &first.surrender, |_| {
            panic!("a historical reply must skip import policy")
        })
    };
    let fencing = fleet.candidate.clone();
    let mut changed = first.surrender.clone();
    changed.decision.stage.checkpoint_digest[0] ^= 1;
    assert!(matches!(
        fleet.candidate.commit(&predecessor, &changed, |_| panic!(
            "a conflicting replay cannot import"
        )),
        Err(FleetError::Conflict)
    ));
    assert!(matches!(
        fleet
            .candidate
            .commit(&fleet.candidate_peer, &first.surrender, |_| panic!(
                "an unrelated peer cannot import"
            )),
        Err(FleetError::Denied)
    ));
    assert!(matches!(previous_commit(&mut fleet.candidate), Ok(receipt) if receipt == first));
    assert_eq!(fleet.candidate, fencing);
    let ack = fleet
        .worker
        .pre_fence(&fleet.candidate_peer, &intent)
        .unwrap();
    fleet
        .candidate
        .record_fence(&fleet.worker_peer, ack)
        .unwrap();
    let checkpoint = fleet.candidate.checkpoint().unwrap();
    let stage = fleet
        .old
        .stage(&fleet.candidate_peer, checkpoint, [6; 32], [8; 32])
        .unwrap();
    fleet
        .candidate
        .surrender(&predecessor, stage, [6; 32], [8; 32])
        .unwrap();
    let surrendered = fleet.candidate.clone();
    assert!(matches!(previous_commit(&mut fleet.candidate), Ok(receipt) if receipt == first));
    assert_eq!(fleet.candidate, surrendered);
}

#[test]
fn a_foreign_worker_tenant_cannot_acknowledge_the_exact_current_fleet_grant() {
    let mut fleet = fleet();
    let receipt = commit_prepared(&mut fleet);
    let endpoint = peer("different-tenant-worker", 22);
    let foreign = WorkerJournal::enrolled(
        "fleet".into(),
        "another-tenant".into(),
        endpoint.clone(),
        receipt.current,
        epoch(),
    )
    .unwrap();
    fleet
        .candidate
        .apply_membership(
            &admin("tenant"),
            3,
            "foreign-worker",
            [6; 32],
            MembershipChange::Grant(grant(Role::Worker, &endpoint)),
        )
        .unwrap();
    assert_eq!(
        fleet
            .candidate
            .record_enrollment(&endpoint, &foreign.enrollment().unwrap()),
        Err(FleetError::Denied)
    );
    assert!(!fleet.candidate.worker_adopted(&endpoint));
}
