use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::super::*;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("harw-fleet-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn binding(name: &str, fingerprint: u8) -> PeerBinding {
    PeerBinding {
        node: name.into(),
        fingerprint: [fingerprint; 32],
        onion: format!("{name}.onion:443"),
    }
}

fn admin(tenant: &str) -> Member {
    Member {
        tenant: tenant.into(),
        user: "user".into(),
        device: "device".into(),
        node: "owner".into(),
        fingerprint: [42; 32],
        issued_revision: 1,
    }
}

#[test]
fn reopen_requires_pinned_local_identity_and_does_not_create_authority() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let pin = binding("hub", 4);
    assert!(matches!(
        HubStore::open(&path, "fleet", &pin),
        Err(FleetError::Unavailable)
    ));
    assert!(!path.exists());
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let journal = HubStore::provision(&path, state).unwrap();
    drop(journal);
    assert!(matches!(
        HubStore::open(&path, "fleet", &binding("hub", 5)),
        Err(FleetError::Invalid)
    ));
    let reopened = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        reopened.read(|state| state.active().cloned()),
        Err(FleetError::Unavailable)
    );
}

#[test]
fn reopened_hubs_have_one_writer_and_rejected_mutation_leaves_no_receipt() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let pin = binding("hub", 4);
    let predecessor = HubBinding {
        endpoint: binding("old", 5),
        generation: 1,
        revision: 1,
    };
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let first = HubStore::provision(&path, state).unwrap();
    let second = HubStore::open(&path, "fleet", &pin).unwrap();
    let applied = first.update::<()>(|state| {
        assert_eq!(second.read(|_| Ok(())), Err(FleetError::Unavailable));
        state.prepare_local(&predecessor, &admin("tenant"), "failed", [61; 32])?;
        Err(FleetError::Denied)
    });
    assert_eq!(applied, Err(FleetError::Denied));
    let prepared = second
        .update(|state| state.prepare_local(&predecessor, &admin("tenant"), "success", [61; 32]))
        .unwrap();
    drop(first);
    drop(second);
    let reopened = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        reopened.update(|state| state.prepare_local(
            &predecessor,
            &admin("tenant"),
            "success",
            [61; 32]
        )),
        Ok(prepared)
    );
    assert_eq!(
        reopened.update(|state| state.prepare_local(
            &predecessor,
            &admin("tenant"),
            "failed",
            [61; 32]
        )),
        Err(FleetError::Conflict)
    );
}

#[test]
fn publication_after_path_replacement_updates_only_the_locked_directory() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let moved = scratch.0.join("pinned");
    let pin = binding("hub", 4);
    let predecessor = HubBinding {
        endpoint: binding("old", 5),
        generation: 1,
        revision: 1,
    };
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let original = HubStore::provision(&path, state.clone()).unwrap();
    let prepared = original
        .update(|record| {
            fs::rename(&path, &moved).unwrap();
            HubStore::provision(&path, state).unwrap();
            record.prepare_local(&predecessor, &admin("tenant"), "durable", [61; 32])
        })
        .unwrap();
    let locked = HubStore::open(&moved, "fleet", &pin).unwrap();
    let replacement = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        locked.update(|record| record.prepare_local(
            &predecessor,
            &admin("tenant"),
            "durable",
            [61; 32]
        )),
        Ok(prepared)
    );
    assert!(
        replacement
            .update(|record| record.prepare_local(
                &predecessor,
                &admin("tenant"),
                "different",
                [61; 32]
            ))
            .is_ok()
    );
}

#[cfg(feature = "hub-fleet-onion")]
#[test]
fn worker_probe_and_membership_transaction_require_the_same_tenant_at_generation_two() {
    use std::num::{NonZeroU32, NonZeroU64};

    use crate::fleet::runtime::worker_probe_reply;
    use crate::fleet::wire::{Probe, ProbeReply};

    let scratch = Scratch::new();
    let manager = admin("tenant");
    let first = binding("old", 5);
    let next = binding("hub", 4);
    let worker = binding("worker", 6);
    let epoch = NonZeroU64::new(11).unwrap();
    let mut old = HubJournal::genesis("fleet".into(), first.clone(), manager.clone()).unwrap();
    old.apply_membership(
        &manager,
        1,
        "grant-candidate",
        [1; 32],
        MembershipChange::Grant(RoleGrant {
            role: Role::HubCandidate,
            host: manager.clone(),
            endpoint: next.clone(),
            worker_epoch: None,
        }),
    )
    .unwrap();
    let mut successor = HubJournal::candidate("fleet".into(), next.clone()).unwrap();
    let expected = old.active().unwrap().clone();
    let preparation = successor
        .prepare_local(&expected, &manager, "prepared", [2; 32])
        .unwrap();
    old.reserve(
        &manager,
        TransferRequest {
            id: "move".into(),
            digest: [3; 32],
            expected,
            preparation,
        },
    )
    .unwrap();
    let stage = successor
        .stage(&first, old.checkpoint().unwrap(), [4; 32], [5; 32])
        .unwrap();
    let decision = old.surrender(&next, stage, [4; 32], [5; 32]).unwrap();
    let artifact = old
        .record_surrender_proof(
            &manager,
            &decision,
            SurrenderProof {
                key_version: NonZeroU32::new(1).unwrap(),
                signature: vec![6; 4627],
            },
        )
        .unwrap();
    let receipt = successor.commit(&first, &artifact, |_| Ok(())).unwrap();
    assert_eq!(receipt.current.generation, 2);
    let hub = HubStore::provision(&scratch.0.join("coordinator"), successor).unwrap();
    let worker_store = |tenant: &str| {
        WorkerStore::provision(
            &scratch.0.join(tenant),
            WorkerJournal::enrolled(
                "fleet".into(),
                tenant.into(),
                worker.clone(),
                receipt.current.clone(),
                epoch,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let probe = Probe {
        fleet: "fleet".into(),
        tenant: manager.tenant.clone(),
        nonce: [8; 32],
    };
    let probe = serde_json::from_slice::<Probe>(&serde_json::to_vec(&probe).unwrap()).unwrap();
    let foreign = worker_store("foreign");
    assert_eq!(
        foreign.read(|state| worker_probe_reply(state, &next, probe.clone(), Some(epoch))),
        Err(FleetError::Denied)
    );

    let apply = |reply: ProbeReply| {
        hub.update(|state| {
            let revision = state.apply_membership(
                &manager,
                2,
                "grant-worker",
                [9; 32],
                MembershipChange::Grant(RoleGrant {
                    role: Role::Worker,
                    host: manager.clone(),
                    endpoint: worker.clone(),
                    worker_epoch: Some(epoch),
                }),
            )?;
            let enrolled = reply.enrolled_hub.ok_or(FleetError::Denied)?;
            state.record_enrollment(&reply.endpoint, &enrolled)?;
            Ok(revision)
        })
    };
    let foreign_probe = Probe {
        tenant: "foreign".into(),
        ..probe.clone()
    };
    let foreign_reply = foreign
        .read(|state| worker_probe_reply(state, &next, foreign_probe, Some(epoch)))
        .unwrap();
    assert_eq!(apply(foreign_reply), Err(FleetError::Denied));
    assert_eq!(
        hub.read(|state| Ok(state.snapshot(&manager)?.revision)),
        Ok(2)
    );
    assert_eq!(
        hub.read(|state| state.membership_retry(&manager, "grant-worker", [9; 32])),
        Ok(None)
    );
    let correct = worker_store("tenant");
    let reply = correct
        .read(|state| worker_probe_reply(state, &next, probe, Some(epoch)))
        .unwrap();
    let reply = serde_json::from_slice::<ProbeReply>(&serde_json::to_vec(&reply).unwrap()).unwrap();
    assert_eq!(apply(reply), Ok(3));
    assert_eq!(
        hub.read(|state| Ok(state.worker_adopted(&worker))),
        Ok(true)
    );
}

#[cfg(feature = "hub-fleet-onion")]
#[test]
fn a_pinned_candidate_without_a_surrender_issuer_cannot_persist_a_grant() {
    use std::num::NonZeroU64;

    use harw_node_transport::{NodeIdentity, OwnerProcessChannelBinding, node_key_fingerprint};

    use crate::fleet::runtime::validate_grant;

    struct CandidateTrust {
        owner: Member,
        endpoint: PeerBinding,
        identity: NodeIdentity,
    }

    impl FleetTrust for CandidateTrust {
        fn current_owner(&self, _: &OwnerProcessChannelBinding) -> Option<Member> {
            None
        }

        fn owner_is_current(&self, member: &Member) -> bool {
            member == &self.owner
        }

        fn member_is_current(&self, member: &Member) -> bool {
            self.owner_is_current(member)
        }

        fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
            (role == Role::HubCandidate
                && node == self.endpoint.node
                && fingerprint == self.endpoint.fingerprint)
                .then(|| self.endpoint.clone())
        }

        fn service_identity(&self, endpoint: &PeerBinding, role: Role) -> Option<NodeIdentity> {
            (role == Role::HubCandidate && endpoint == &self.endpoint)
                .then(|| self.identity.clone())
        }

        fn worker_epoch(&self, _: &PeerBinding) -> Option<NonZeroU64> {
            None
        }

        fn surrender_verifier(&self, _: &PeerBinding) -> Option<SurrenderVerifier> {
            None
        }
    }

    let scratch = Scratch::new();
    let owner = admin("tenant");
    let identity = NodeIdentity {
        node_id: "candidate".parse().unwrap(),
        public_key: vec![7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN],
        key_ref: String::new(),
    };
    let endpoint = PeerBinding {
        node: identity.node_id.as_str().into(),
        fingerprint: node_key_fingerprint(&identity.public_key).unwrap(),
        onion: "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
    };
    let trust = CandidateTrust {
        owner: owner.clone(),
        endpoint: endpoint.clone(),
        identity,
    };
    let store = HubStore::provision(
        &scratch.0.join("coordinator"),
        HubJournal::genesis("fleet".into(), binding("old", 5), owner.clone()).unwrap(),
    )
    .unwrap();
    let grant = RoleGrant {
        role: Role::HubCandidate,
        host: owner.clone(),
        endpoint: endpoint.clone(),
        worker_epoch: None,
    };
    let result = store.update(|journal| {
        validate_grant(&trust, &grant)?;
        journal.apply_membership(
            &owner,
            1,
            "approve",
            [1; 32],
            MembershipChange::Grant(grant),
        )
    });
    assert_eq!(result, Err(FleetError::Denied));
    assert_eq!(
        store.read(|journal| Ok(journal.snapshot(&owner)?.revision)),
        Ok(1)
    );
    assert_eq!(
        store.read(|journal| journal.membership_retry(&owner, "approve", [1; 32])),
        Ok(None)
    );
}
