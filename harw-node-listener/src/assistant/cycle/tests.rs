mod websocket;

use std::num::{NonZeroU32, NonZeroU64};

use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantJobStatusRequest,
    AssistantScope, CoordinatorRef,
};
use harw_session_host::{ConnectionId, caps_for_tier};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, ItemId, NodeId, Principal, TenantId,
    TrustZone, WorkId,
};

use super::*;

fn offer() -> AssistantCycleOffer {
    let instance = AssistantInstanceRef {
        key: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("hub").expect("issuer"),
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("tenant").expect("tenant"),
                user_id: "member".into(),
            },
            instance_id: AssistantInstanceId::parse("uia_75").expect("instance"),
        },
        coordinator: CoordinatorRef {
            node: NodeId::try_from_str("coordinator").expect("node"),
            key_fingerprint: [2; 32],
            epoch: NonZeroU64::MIN,
        },
    };
    AssistantCycleOffer {
        source: AssistantOwnerWorkReference {
            version: AssistantOwnerWorkReference::VERSION,
            instance: instance.clone(),
            config_revision: NonZeroU64::MIN,
            client_request_id: ItemId::from_str("request-42"),
            user_message: ItemId::from_str("user-42"),
            assistant_message: ItemId::from_str("assistant-42"),
            text_digest: ContentDigest::of(b"objective"),
        },
        activity: AssistantJobStatusRequest {
            instance,
            config_revision: NonZeroU64::MIN,
            trigger_id: WorkId::from_str("weekly-review"),
            work_id: WorkId::from_str("trigger-01"),
        },
        approval_digest: ContentDigest::of(b"approved workload"),
        due_at: "2026-01-01T00:00:00Z".parse().expect("due"),
        expires_at: "2099-01-01T00:00:00Z".parse().expect("expiry"),
        token_budget: NonZeroU64::MIN,
        read_targets: NonZeroU32::MIN,
        checks: NonZeroU32::MIN,
    }
}

fn issued() -> Issued {
    let offer = offer();
    Issued::new(&offer.source.clone(), offer).expect("exact source")
}

fn delivered(slot: &ProofSlot) -> AssistantCyclePreview {
    let visit = slot.begin().expect("visit");
    let issued = issued();
    visit
        .deliver(&issued, &mut || Ok(()))
        .expect("guarded poll");
    issued.preview
}

#[test]
fn same_caps_as_owner_are_insufficient_without_owner_tier_and_enrollment_opt_in() {
    let principal = |tier| {
        Principal::trusted_ingress(
            PrincipalKind::Human,
            "device:phone",
            IngressSurface::Gateway,
            tier,
        )
    };
    let mut identity = ClientIdentity {
        principal: principal(PermissionTier::Maintainer),
        tenant: Some(TenantId::try_from_str("tenant").expect("tenant")),
        caps: caps_for_tier(PermissionTier::Maintainer),
        device: Some(DeviceId::try_from_str("phone").expect("phone")),
        authenticated_node: Some(NodeId::try_from_str("node").expect("node")),
        authenticated_key_fingerprint: Some([1; 32]),
        actor: ApprovalActor::Operator {
            id: "device:phone".into(),
        },
        label: "phone".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection: ConnectionId::next(),
        agent: None,
    };
    assert!(identity.caps.approve);
    assert!(!eligible(&identity));
    identity.principal = principal(PermissionTier::Owner);
    identity.caps.approve = false;
    assert!(!eligible(&identity));
    identity.caps.approve = true;
    assert!(eligible(&identity));
}

#[test]
fn proof_belongs_to_one_carrier_and_is_spent_before_the_start_outcome() {
    let first = ProofSlot::default();
    let other = ProofSlot::default();
    let preview = delivered(&first);
    let sibling = delivered(&other);
    assert!(preview.proof != sibling.proof);
    assert!(other.consume(&preview).is_err());
    assert!(other.consume(&sibling).is_err());
    assert!(first.consume(&preview).expect("first start") == preview.offer);
    // The local port may now fail or its receipt may be lost.
    assert!(first.consume(&preview).is_err());
}

#[test]
fn mismatched_source_is_never_issued_and_any_modified_confirmation_burns_the_proof() {
    let mut source = offer().source;
    source.text_digest = ContentDigest::of(b"other source");
    assert!(Issued::new(&source, offer()).is_err());
    let slot = ProofSlot::default();
    for change in 0..5 {
        let exact = delivered(&slot);
        let mut changed = exact.clone();
        match change {
            0 => changed.offer.source.text_digest = source.text_digest,
            1 => changed.offer.activity.work_id = WorkId::from_str("other-work"),
            2 => changed.offer.token_budget = NonZeroU64::MAX,
            3 => changed.offer.approval_digest = ContentDigest::of(b"different approval"),
            _ => changed.proof = ContentDigest::of(b"different challenge"),
        }
        assert!(changed.validate().is_ok());
        assert!(slot.consume(&changed).is_err());
        assert!(slot.consume(&exact).is_err());
    }
}

#[test]
fn failed_lookup_early_start_or_late_writer_cannot_restore_an_old_proof() {
    let slot = ProofSlot::default();
    let first = delivered(&slot);
    drop(slot.begin().expect("failed lookup"));
    assert!(slot.consume(&first).is_err());

    let early = slot.begin().expect("in flight");
    let prepared = issued();
    assert!(slot.consume(&prepared.preview).is_err());
    assert!(
        early
            .deliver(&prepared, &mut || panic!("invalidated writer"))
            .is_err()
    );
    let late = slot.begin().expect("old writer");
    let latest = delivered(&slot);
    assert!(
        late.deliver(&prepared, &mut || panic!("superseded writer"))
            .is_err()
    );
    assert!(slot.consume(&latest).is_ok());

    let denied = slot.begin().expect("denied delivery");
    assert!(
        denied
            .deliver(&prepared, &mut || Err(PortError::Revoked))
            .is_err()
    );
    assert!(slot.consume(&prepared.preview).is_err());
}

#[tokio::test(start_paused = true)]
async fn repeated_socket_polls_do_not_extend_the_120_second_challenge() {
    let slot = ProofSlot::default();
    let visit = slot.begin().expect("visit");
    let prepared = issued();
    visit
        .deliver(&prepared, &mut || Ok(()))
        .expect("first poll");
    tokio::time::advance(Duration::from_secs(119)).await;
    visit.deliver(&prepared, &mut || Ok(())).expect("next poll");
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(slot.consume(&prepared.preview).is_err());

    let waiting = slot.begin().expect("waiting for writer");
    let old = issued();
    tokio::time::advance(Duration::from_secs(120)).await;
    assert!(
        waiting
            .deliver(&old, &mut || panic!("expired writer"))
            .is_err()
    );
    assert!(slot.consume(&old.preview).is_err());
}
