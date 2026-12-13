//! A restart can overlap both the last append and an unacknowledged reply.

use std::{
    fs::DirBuilder,
    num::NonZeroU64,
    os::unix::fs::DirBuilderExt as _,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use harw_protocol::{
    Cursor, PortError,
    items::{AssistantMessageItem, ContentPart, TurnItem, UserMessageItem},
    uia::{
        AssistantCapability::{ReadConversation, SendMessage},
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        CoordinatorRef, DefinitionRef,
    },
};
use harw_session_store::TranscriptStore;
use harw_types::{
    AuthStrength, ContentDigest, DeviceId, IngressSurface, ItemId, MessagePhase, ModelId, NodeId,
    PermissionTier, Principal, PrincipalKind, ProviderId, SessionId, TenantId, TrustZone,
};

use super::{TestResult, connect, fixture, scoped};
use crate::{
    AssistantSendGate, AssistantSubmitStatus, AssistantTrust, AssistantTurnTarget,
    AssistantTurnWriter, ClientIdentity, HostConfig, HostConnection, HostError, SessionHost,
    canonical_persistent_uia_user_message_id,
    membership::{UserMembershipResolver, VerifiedUserMembership},
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    uia_grants::{AssistantMembershipGate, PersonalUiaGrantStore},
};

struct Phone(VerifiedUserMembership);

impl UserMembershipResolver for Phone {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        Ok(self.0.matches(identity).then(|| self.0.clone()))
    }
}

impl AssistantMembershipGate for Phone {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if member != &self.0 {
            return Err(HostError::Revoked);
        }
        operation()
    }
}

async fn mount(
    host: &SessionHost,
    root: &Path,
    record: &PersonalUiaRecord,
    gate: AssistantSendGate,
) -> TestResult<(Arc<HostConnection>, AssistantInstanceRef)> {
    let scope = &record.instance.scope;
    let instance = AssistantInstanceRef {
        key: record.instance.clone(),
        coordinator: CoordinatorRef {
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
            epoch: NonZeroU64::new(host.epoch()).ok_or("missing host epoch")?,
        },
    };
    let phone = Arc::new(Phone(VerifiedUserMembership {
        user_id: scope.user_id.clone(),
        tenant: scope.tenant.clone(),
        device: DeviceId::try_from_str("uia-client")?,
        node: NodeId::try_from_str("uia-phone")?,
        key_fingerprint: [17; 32],
        issued_revision: 3,
    }));
    let catalog = Arc::new(PersonalUiaCatalog::open(&root.join("catalog"))?);
    let grants =
        PersonalUiaGrantStore::open(&root.join("grants"), instance.clone(), phone.clone())?;
    if host.epoch() == 1 {
        catalog.compare_and_set(None, record)?;
        grants.grant(
            &phone.0,
            None,
            jiff::Timestamp::MAX,
            &[ReadConversation, SendMessage],
        )?;
    }
    host.install_user_memberships(phone.clone())?;
    host.install_persistent_uia_admission(
        AssistantTrust {
            issuer: scope.issuer.clone(),
            issuer_key_fingerprint: scope.issuer_key_fingerprint,
            coordinator: record.coordinator_node.clone(),
            coordinator_key_fingerprint: record.coordinator_key,
        },
        Arc::new(grants),
    )?;
    let transcripts = Arc::new(TranscriptStore::new(&root.join("transcript")));
    host.install_persistent_uia_writers(catalog, vec![(instance.clone(), transcripts)])?;

    // Keep the connection number and every identity pin fixed across restart.
    let mut identity = scoped(834, PermissionTier::Owner, &scope.tenant);
    identity.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:uia-client",
        IngressSurface::Gateway,
        PermissionTier::Owner,
    );
    identity.zone = TrustZone::Remote;
    identity.strength = AuthStrength::MutualTls;
    identity.device = Some(phone.0.device.clone());
    identity.authenticated_node = Some(phone.0.node.clone());
    identity.authenticated_key_fingerprint = Some(phone.0.key_fingerprint);
    let mut client = connect(host, identity).await?;
    client.bind_transport_admission(Arc::new(|| true));
    client.persistent_uia_client = Some(Arc::new(|| true));
    client.persistent_uia_send = Some(Arc::clone(&gate));
    client.persistent_uia_delivery = Some(gate);
    Ok((Arc::new(client), instance))
}

async fn write_pair(
    client: &Arc<HostConnection>,
    record: &PersonalUiaRecord,
    request: &ItemId,
    durable: u64,
) -> TestResult<(AssistantTurnWriter, ItemId, ItemId)> {
    let admission = client
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    let target = AssistantTurnTarget {
        instance: admission.instance().clone(),
        canonical_session: record.canonical_session.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        model_route: record.model_route.clone().ok_or("missing route")?,
        expected_head: Cursor {
            durable,
            ..Cursor::default()
        },
    };
    let writer = client.acquire_persistent_uia_writer(admission, target)?;
    let user =
        canonical_persistent_uia_user_message_id(&record.instance, client.identity(), request)?;
    let assistant = ItemId::new();
    writer.append_turn(&TurnItem::UserMessage(UserMessageItem {
        id: user.clone(),
        content: vec![ContentPart::Text {
            text: "hello".into(),
        }],
        files: Vec::new(),
        file_context: String::new(),
    }))?;
    writer.append_turn(&TurnItem::AssistantMessage(AssistantMessageItem {
        id: assistant.clone(),
        content: vec![ContentPart::Text {
            text: "reply".into(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
    }))?;
    Ok((writer, user, assistant))
}

#[tokio::test]
async fn restart_fences_late_completion_and_recovers_the_durable_receipt() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    for name in ["catalog", "grants", "transcript"] {
        DirBuilder::new()
            .mode(0o700)
            .create(root.path().join(name))?;
    }
    let record = PersonalUiaRecord {
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("issuer")?,
                issuer_key_fingerprint: [23; 32],
                tenant: TenantId::try_from_str("tenant")?,
                user_id: "owner".into(),
            },
            instance_id: AssistantInstanceId::parse("uia-restart")?,
        },
        coordinator_node: NodeId::try_from_str("coordinator")?,
        coordinator_key: [29; 32],
        canonical_session: SessionId::new(),
        definition: DefinitionRef {
            id: "uia-restart".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"uia-restart"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("approved-provider")?,
            model: ModelId::try_from_str("approved-model")?,
        }),
    };
    let countdown = Arc::new(AtomicUsize::new(0));
    let restarted = Arc::new(OnceLock::<SessionHost>::new());
    let gate: AssistantSendGate = {
        let countdown = Arc::clone(&countdown);
        let restarted = Arc::clone(&restarted);
        let driver = Arc::clone(&fx.driver);
        let state = fx._dir.path().to_owned();
        Arc::new(move |effect| {
            let prior =
                countdown.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            if prior == Ok(1) {
                let current = SessionHost::open(
                    HostConfig::new(state.clone()),
                    driver.clone(),
                    driver.transcripts.clone(),
                    driver.approvals.clone(),
                )?;
                restarted.set(current).map_err(|_| HostError::Revoked)?;
            }
            effect()
        })
    };
    let (old, first) = mount(&fx.host, root.path(), &record, gate).await?;
    let revision = record.config_revision;
    let digest = ContentDigest::of(b"hello");
    let completed = ItemId::new();
    let (writer, user, reply) = write_pair(&old, &record, &completed, 0).await?;
    writer.complete_foreground_receipt(&user, &reply, digest)?;
    drop(writer);
    let (receipt, delayed) = old
        .read_persistent_uia_submit_status_guarded(&first, revision, &completed, Some(digest))
        .await?;
    assert_eq!(
        receipt,
        AssistantSubmitStatus::Completed {
            user_message: user,
            assistant_message: reply,
        }
    );

    let old_send = old
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    let interrupted = ItemId::new();
    let (writer, user, reply) = write_pair(&old, &record, &interrupted, 3).await?;
    let transcripts = TranscriptStore::new(&root.path().join("transcript"));
    let session = &record.canonical_session;
    let mut before = transcripts.snapshot_reader(session, 64 * 1024)?;
    assert_eq!(before.by_ref().collect::<Result<Vec<_>, _>>()?.len(), 5);

    // The first gate reads the pair. Advance the real host epoch inside
    // the second gate, after preflight but before the marker's append.
    countdown.store(2, Ordering::Release);
    assert!(matches!(
        writer.complete_foreground_receipt(&user, &reply, digest),
        Err(HostError::Revoked)
    ));
    let next = restarted
        .get()
        .ok_or("restart did not overlap the append")?;
    assert_eq!(next.epoch(), fx.host.epoch() + 1);
    let (fresh, second) = mount(next, root.path(), &record, Arc::new(|effect| effect())).await?;
    let mut delivered = 0;
    assert!(matches!(
        delayed.release(&mut || {
            delivered += 1;
            Ok(())
        }),
        Err(PortError::Revoked)
    ));
    assert_eq!(delivered, 0);
    assert!(matches!(
        fresh.revalidate_persistent_uia(&old_send).await,
        Err(HostError::Revoked)
    ));
    let mut other_key = second.clone();
    other_key.coordinator.key_fingerprint = [37; 32];
    for stale in [&first, &other_key] {
        assert!(matches!(
            fresh
                .read_persistent_uia_submit_status(stale, revision, &completed)
                .await,
            Err(HostError::Revoked)
        ));
    }
    drop(writer);

    let (recovered, delivery) = fresh
        .read_persistent_uia_submit_status_guarded(&second, revision, &completed, Some(digest))
        .await?;
    assert_eq!(recovered, receipt);
    delivery.release(&mut || {
        delivered += 1;
        Ok(())
    })?;
    assert_eq!(delivered, 1);
    assert_eq!(
        fresh
            .read_persistent_uia_submit_status(&second, revision, &interrupted)
            .await?,
        AssistantSubmitStatus::UserCommitted { user_message: user }
    );
    // A user row alone cannot prove which configuration produced the reply.
    let (historical, _) = fresh
        .read_persistent_uia_submit_status_guarded(&second, revision, &interrupted, Some(digest))
        .await?;
    assert_eq!(historical, AssistantSubmitStatus::Unknown);
    assert!(transcripts.confirm_snapshot_durable(session, &before)?);

    let (writer, user, reply) = write_pair(&fresh, &record, &ItemId::new(), 5).await?;
    writer.complete_foreground_receipt(&user, &reply, digest)?;
    assert_eq!(
        harw_session_store::head(&transcripts, session)?.next_sequence,
        8
    );
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}
