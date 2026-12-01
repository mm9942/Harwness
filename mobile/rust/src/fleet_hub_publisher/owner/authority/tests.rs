use super::*;

#[test]
fn fleet_authority_deadline_starts_before_the_request_and_rejects_late_answers() {
    let sent = Instant::now();
    let late = sent + Duration::from_secs(5);
    assert_eq!(
        lease_deadline(sent, sent + Duration::from_secs(3)),
        Some(late)
    );
    assert_eq!(lease_deadline(sent, late), None);
    assert_eq!(lease_deadline(sent, late + Duration::from_secs(1)), None);
}

#[test]
fn fleet_live_proof_never_authorizes_non_probe_work_before_external_grant_and_prepare() -> Result<()>
{
    use harw_cloud_gateway::fleet::{
        HubBinding, Membership, RoleGrant,
        wire::{
            CandidateAuthorityRequest, CandidateServiceProof, CandidateSurrenderPin,
            CoordinatorStatus, FleetStatus,
        },
    };
    use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
    use harw_onion::{ProtectedOnionNetworkOwner, RelaySocketProtector};
    use std::{io, num::NonZeroU32, os::fd::BorrowedFd};

    struct Offline;
    impl RelaySocketProtector for Offline {
        fn protect(&self, _: BorrowedFd<'_>) -> io::Result<()> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";
    let service = |name: &str, port: u16, marker: u8| {
        let public_key = vec![marker; ML_DSA_65_PUBLIC_KEY_LEN];
        CandidateServiceProof {
            endpoint: PeerBinding {
                node: name.into(),
                fingerprint: node_key_fingerprint(&public_key).unwrap(),
                onion: format!("{ONION}:{port}"),
            },
            role: Role::HubCandidate,
            public_key,
            worker_epoch: None,
            surrender: Some(CandidateSurrenderPin {
                version: NonZeroU32::MIN,
                public_key: vec![marker; 2592],
            }),
        }
    };
    let previous = service("predecessor", 443, 1);
    let candidate = service("candidate", 8443, 2);
    let binding = HubBinding {
        endpoint: previous.endpoint.clone(),
        generation: 1,
        revision: 1,
    };
    let source = Source {
        public: super::super::MobileFleetHubOrigin {
            fleet: "fleet".into(),
            node: previous.endpoint.node.clone(),
            pin: hex::encode(previous.endpoint.fingerprint),
            onion: previous.endpoint.onion.clone(),
            generation: 1,
            revision: 1,
            surrender_version: 1,
            surrender_pin: String::new(),
        },
        previous: binding.clone(),
        identity: NodeIdentity {
            node_id: NodeId::try_from_str(&previous.endpoint.node).unwrap(),
            public_key: previous.public_key.clone(),
            key_ref: String::new(),
        },
        surrender: SurrenderVerifier::new(NonZeroU32::MIN, vec![1; 2592]).unwrap(),
    };
    let (physical_owner, network) =
        ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, Arc::new(Offline));
    let trust = Trust::new(
        source,
        candidate.endpoint.clone(),
        SurrenderVerifier::new(NonZeroU32::MIN, vec![2; 2592]).unwrap(),
        network,
        CancellationToken::new(),
    );
    let owner = Member {
        tenant: "tenant".into(),
        user: "user".into(),
        device: "phone".into(),
        node: "owner-phone".into(),
        fingerprint: [3; 32],
        issued_revision: 10,
    };
    let mut view = CandidateAuthorityView {
        request: CandidateAuthorityRequest {
            fleet: "fleet".into(),
            predecessor: previous.endpoint.clone(),
            generation: 1,
            candidate: candidate.endpoint.clone(),
            nonce: [4; 32],
            enrollment_receipt: None,
        },
        owner: owner.clone(),
        original: binding.clone(),
        grant: CandidateGrant::AwaitingExternalGrant,
        can_request_candidate_grant: true,
        enrollment_recorded_revision: None,
        status: FleetStatus {
            fleet: "fleet".into(),
            local_service: previous.endpoint.clone(),
            coordinator: CoordinatorStatus::Active(binding),
            membership_revision: 1,
            candidates: Vec::new(),
            workers: Vec::new(),
        },
        current_members: vec![owner.clone()],
        services: vec![previous.clone(), candidate.clone()],
    };
    assert_eq!(
        trust.probe_service(&previous.endpoint.node, previous.endpoint.fingerprint),
        None
    );
    trust.install(Instant::now(), view.clone())?;
    assert_eq!(
        trust.probe_service(&previous.endpoint.node, previous.endpoint.fingerprint),
        Some(previous.endpoint.clone())
    );
    assert!(!trust.role_is_current());
    assert!(!trust.owner_is_current(&owner));

    let grant = RoleGrant {
        role: Role::HubCandidate,
        host: owner.clone(),
        endpoint: candidate.endpoint,
        worker_epoch: None,
    };
    view.grant = CandidateGrant::Current(grant.clone());
    view.status.candidates.push(Membership {
        grant,
        issued: 2,
        revoked: None,
        retirement: None,
    });
    trust.install(Instant::now(), view)?;
    assert!(!trust.role_is_current());
    trust.prepared();
    assert!(trust.role_is_current());
    assert!(trust.owner_is_current(&owner));
    physical_owner.retire();
    assert!(!trust.role_is_current());
    assert!(!trust.owner_is_current(&owner));
    assert_eq!(
        trust.probe_service(&previous.endpoint.node, previous.endpoint.fingerprint),
        None
    );
    Ok(())
}
