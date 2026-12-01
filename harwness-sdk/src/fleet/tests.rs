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
            proof, &hub, &worker, epoch, "tenant", "original-op", [11; 32],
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
