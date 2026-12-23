use super::*;

fn peer(node: &str, fingerprint: u8, onion: &str) -> PeerBinding {
    PeerBinding {
        node: node.into(),
        fingerprint: [fingerprint; 32],
        onion: onion.into(),
    }
}

fn scope() -> Scope {
    Scope {
        fleet: "test-fleet".into(),
        hub: peer("hub", 3, "hub.onion:443"),
        actor: ActorPin {
            node: "device".into(),
            fingerprint: [4; 32],
        },
    }
}

#[test]
fn same_node_id_or_fleet_id_does_not_make_another_source_current() {
    let source = scope();
    let mut changed_key = source.clone();
    changed_key.hub.fingerprint = [5; 32];
    let mut changed_caller = source.clone();
    changed_caller.actor.fingerprint = [6; 32];
    let mut changed_fleet = source.clone();
    changed_fleet.fleet = "another-fleet".into();

    assert_eq!(source.require(&source), Ok(()));
    for other in [changed_key, changed_caller, changed_fleet] {
        assert_eq!(source.require(&other), Err(FleetError::ForeignSource));
    }
}

#[test]
fn reservation_proof_requires_exact_actor_generation_worker_and_digest() {
    let source = scope();
    let hub = HubBinding {
        endpoint: source.hub.clone(),
        generation: 4,
        revision: 6,
    };
    let worker = peer("worker", 7, "worker.onion:443");
    let epoch = std::num::NonZeroU64::new(9).unwrap();
    let control = Control {
        fleet: source.fleet.clone(),
        actor: harw_cloud_gateway::fleet::Member {
            tenant: "tenant".into(),
            user: "person".into(),
            device: "device".into(),
            node: source.actor.node.clone(),
            fingerprint: source.actor.fingerprint,
            issued_revision: 10,
        },
        worker: worker.clone(),
        worker_epoch: epoch,
        id: "original-op".into(),
        digest: [11; 32],
        hub: hub.clone(),
    };
    let matches = |proof: &Control| {
        source.verify_reservation(
            proof,
            &hub,
            &worker,
            epoch,
            "tenant",
            "original-op",
            [11; 32],
        )
    };
    assert_eq!(matches(&control), Ok(()));
    let mut other_actor = control.clone();
    other_actor.actor.fingerprint = [12; 32];
    let mut superseded = control.clone();
    superseded.hub.generation += 1;
    let mut other_worker = control.clone();
    other_worker.worker_epoch = epoch.checked_add(1).unwrap();
    let mut other_digest = control;
    other_digest.digest = [13; 32];
    for other in [other_actor, superseded, other_worker, other_digest] {
        assert_eq!(matches(&other), Err(FleetError::ForeignSource));
    }
}

struct OfflineSigner;

impl crate::NodeSigner for OfflineSigner {
    fn sign<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> crate::BoxFuture<'a, std::result::Result<Vec<u8>, crate::SigningError>> {
        Box::pin(async { panic!("fleet source validation must not sign or dial") })
    }
}

fn connect_profile(node: &str, key: &str, onion: &str) -> ConnectionProfile {
    ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1,
            "label": "test fixture",
            "server_node_id": node,
            "server_public_key_hex": key.repeat(1952),
            "onion": onion,
        })
        .to_string(),
    )
    .unwrap()
}

const HUB: &str = "bmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqatid.onion:443";
const CANDIDATE: &str = "bqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqgctzyd.onion:443";
const WORKER_CONTROL: &str = "bugq2dinbugq2dinbugq2dinbugq2dinbugq2dinbugq2dinbug2atid.onion:443";
const SESSION: &str = "byha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyhizxad.onion:443";

fn context(peers: &[ConnectionProfile]) -> NodeContext {
    let identity = crate::NodeCredentials::new("device", vec![4; 1952], OfflineSigner).unwrap();
    NodeContext::new(identity, peers).unwrap()
}

fn actor(fleet: &FleetClient) -> harw_cloud_gateway::fleet::Member {
    harw_cloud_gateway::fleet::Member {
        tenant: "tenant".into(),
        user: "person".into(),
        device: "device".into(),
        node: fleet.actor.node.clone(),
        fingerprint: fleet.actor.fingerprint,
        issued_revision: 10,
    }
}

fn status(fleet: &FleetClient, revision: u64) -> FleetSnapshot {
    let hub = HubBinding {
        endpoint: fleet.hub.clone(),
        generation: 4,
        revision,
    };
    FleetSnapshot {
        scope: Scope {
            fleet: "test-fleet".into(),
            hub: fleet.hub.clone(),
            actor: fleet.actor.clone(),
        },
        wire: FleetStatus {
            fleet: "test-fleet".into(),
            local_service: fleet.hub.clone(),
            coordinator: CoordinatorStatus::Active(hub),
            membership_revision: revision,
            candidates: vec![],
            workers: vec![],
        },
    }
}

#[test]
fn worker_selection_requires_live_role_adoption_and_current_pin() {
    use harw_cloud_gateway::fleet::{Membership, RoleGrant, wire::WorkerStatus};
    use std::sync::atomic::{AtomicBool, Ordering};
    let hub = connect_profile("hub", "01", HUB);
    let worker_profile = connect_profile("worker", "02", SESSION);
    let accepted = Arc::new(AtomicBool::new(true));
    let live = accepted.clone();
    let fleet = context(&[hub.clone(), worker_profile.clone()])
        .fleet(&hub, Some("test-fleet"))
        .unwrap()
        .with_current_trust(move |profile| {
            profile.node_id() != "worker" || live.load(Ordering::Acquire)
        });
    let worker = FleetWorkerProfile::new(worker_profile, WORKER_CONTROL).unwrap();
    let mut snapshot = status(&fleet, 6);
    snapshot.wire.workers.push(WorkerStatus {
        membership: Membership {
            grant: RoleGrant {
                role: Role::Worker,
                host: actor(&fleet),
                endpoint: worker.control.clone(),
                worker_epoch: Some(NonZeroU64::MIN),
            },
            issued: 4,
            revoked: None,
            retirement: None,
        },
        adopted_generation: Some(3),
        contact_age_seconds: None,
    });
    assert!(matches!(
        fleet.select_worker(&snapshot, &worker),
        Err(FleetError::AwaitingWorker)
    ));
    snapshot.wire.workers[0].adopted_generation = Some(4);
    let selected = fleet.select_worker(&snapshot, &worker).unwrap();
    assert_eq!(selected.node_id(), "worker");
    accepted.store(false, Ordering::Release);
    assert_eq!(fleet.require_worker(&selected), Err(FleetError::Denied));
    accepted.store(true, Ordering::Release);
    snapshot.wire.workers[0].membership.revoked = Some(6);
    assert!(matches!(
        fleet.select_worker(&snapshot, &worker),
        Err(FleetError::Denied)
    ));
}

#[test]
fn handover_requires_real_local_preparation_for_this_actor_and_predecessor() {
    use harw_cloud_gateway::fleet::{HubJournal, HubStore, Membership, RoleGrant};
    let hub = connect_profile("hub", "01", HUB);
    let candidate = connect_profile("candidate", "02", CANDIDATE);
    let fleet = context(&[hub.clone(), candidate.clone()])
        .fleet(&hub, Some("test-fleet"))
        .unwrap();
    let candidate_endpoint = bind(&candidate, candidate.0.onion().unwrap()).unwrap();
    let owner = actor(&fleet);
    let mut snapshot = status(&fleet, 6);
    snapshot.wire.candidates.push(Membership {
        grant: RoleGrant {
            role: Role::HubCandidate,
            host: owner.clone(),
            endpoint: candidate_endpoint.clone(),
            worker_epoch: None,
        },
        issued: 4,
        revoked: None,
        retirement: None,
    });
    let parent = tempfile::tempdir().unwrap();
    let journal = parent.path().join("candidate");
    let store = HubStore::provision(
        &journal,
        HubJournal::candidate("test-fleet".into(), candidate_endpoint).unwrap(),
    )
    .unwrap();
    let id = FleetOperationId::new("candidate-preparation").unwrap();
    assert!(matches!(
        fleet.load_local_candidate(&snapshot, &candidate, &journal, &id),
        Err(FleetError::Denied)
    ));

    let mut another_owner = owner.clone();
    another_owner.fingerprint = [42; 32];
    store
        .update(|journal| {
            journal.prepare_local(
                snapshot.active().unwrap(),
                &another_owner,
                id.as_str(),
                [5; 32],
            )
        })
        .unwrap();
    assert!(matches!(
        fleet.load_local_candidate(&snapshot, &candidate, &journal, &id),
        Err(FleetError::Denied)
    ));

    let mut next = snapshot.active().unwrap().clone();
    next.revision += 1;
    let id = FleetOperationId::new("current-preparation").unwrap();
    store
        .update(|journal| journal.prepare_local(&next, &owner, id.as_str(), [6; 32]))
        .unwrap();
    assert!(matches!(
        fleet.load_local_candidate(&snapshot, &candidate, &journal, &id),
        Err(FleetError::Denied)
    ));
    snapshot.wire.membership_revision = next.revision;
    snapshot.wire.coordinator = CoordinatorStatus::Active(next);
    let local = fleet
        .load_local_candidate(&snapshot, &candidate, &journal, &id)
        .unwrap();
    let operation = fleet
        .prepare_handover(local, FleetOperationId::new("durable-op").unwrap())
        .unwrap();
    let saved = FleetHandoverReceipt::parse(&operation.receipt().token().unwrap()).unwrap();
    assert_eq!(saved.operation_id(), "durable-op");
    assert_eq!(saved.predecessor().node_id(), "hub");
    assert_eq!(saved.candidate().node_id(), "candidate");
    assert_eq!(saved.predecessor_generation(), 4);
    assert_eq!(saved.predecessor_revision(), 7);
}
