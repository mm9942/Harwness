//! A restart can overlap both the last append and an unacknowledged reply.

mod activity;
mod cycle;
mod history_bound;
mod history_parts;
mod interaction;
mod lifecycle;
mod persona_revision;
mod setup;

use std::{
    fs::DirBuilder,
    num::{NonZeroU16, NonZeroU64},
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
        AssistantCapability::{Discover, ReadConversation, SendMessage},
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        CoordinatorRef, DefinitionRef,
    },
};
use harw_session_store::TranscriptStore;
use harw_types::{
    ContentDigest, DeviceId, ItemId, MessagePhase, ModelId, NodeId, ProviderId, SessionId, TenantId,
};

use super::{
    TestResult, fixture, hello,
    personal_uia_discovery::{Roster, member, phone_identity},
};
use crate::{
    AssistantDeliveryScope, AssistantHistoryRequest, AssistantHistoryRole, AssistantSendGate,
    AssistantSubmitStatus, AssistantTrust, AssistantTurnTarget, AssistantTurnWriter, HostConfig,
    HostConnection, HostError, SessionHost, canonical_persistent_uia_user_message_id,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};

async fn visit(
    host: &SessionHost,
    member: &VerifiedUserMembership,
    number: u32,
    gate: AssistantSendGate,
) -> TestResult<Arc<HostConnection>> {
    let mut client = host.connect(phone_identity(member, number))?;
    client.bind_transport_admission(Arc::new(|| true));
    client.persistent_uia_client = Some(Arc::new(|| true));
    client.bind_persistent_uia_send_gate(Arc::clone(&gate))?;
    client.bind_persistent_uia_delivery_gate(gate)?;
    hello(&client).await?;
    Ok(Arc::new(client))
}

async fn mount(
    host: &SessionHost,
    root: &Path,
    record: &PersonalUiaRecord,
    gate: AssistantSendGate,
    readers: &[VerifiedUserMembership],
) -> TestResult<(
    Arc<HostConnection>,
    AssistantInstanceRef,
    Arc<PersonalUiaGrantStore>,
)> {
    let catalog = Arc::new(PersonalUiaCatalog::open(&root.join("catalog"))?);
    mount_catalog(host, root, record, gate, readers, catalog).await
}

async fn mount_catalog(
    host: &SessionHost,
    root: &Path,
    record: &PersonalUiaRecord,
    gate: AssistantSendGate,
    readers: &[VerifiedUserMembership],
    catalog: Arc<PersonalUiaCatalog>,
) -> TestResult<(
    Arc<HostConnection>,
    AssistantInstanceRef,
    Arc<PersonalUiaGrantStore>,
)> {
    let scope = &record.instance.scope;
    let instance = AssistantInstanceRef {
        key: record.instance.clone(),
        coordinator: CoordinatorRef {
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
            epoch: NonZeroU64::new(host.epoch()).ok_or("missing host epoch")?,
        },
    };
    let author = VerifiedUserMembership {
        user_id: scope.user_id.clone(),
        tenant: scope.tenant.clone(),
        device: DeviceId::try_from_str("uia-client")?,
        node: NodeId::try_from_str("uia-phone")?,
        key_fingerprint: [17; 32],
        issued_revision: 3,
    };
    let mut members = vec![author.clone()];
    members.extend_from_slice(readers);
    let roster = Arc::new(Roster(members));
    let grants = Arc::new(PersonalUiaGrantStore::open(
        &root.join("grants"),
        instance.clone(),
        roster.clone(),
    )?);
    if host.epoch() == 1 {
        catalog.compare_and_set(None, record)?;
        grants.grant(
            &author,
            None,
            jiff::Timestamp::MAX,
            &[ReadConversation, SendMessage],
        )?;
    }
    host.install_user_memberships(roster)?;
    host.install_persistent_uia_admission(
        AssistantTrust {
            issuer: scope.issuer.clone(),
            issuer_key_fingerprint: scope.issuer_key_fingerprint,
            coordinator: record.coordinator_node.clone(),
            coordinator_key_fingerprint: record.coordinator_key,
        },
        grants.clone(),
    )?;
    let transcripts = Arc::new(TranscriptStore::new(&root.join("transcript")));
    host.install_persistent_uia_writers(catalog, vec![(instance.clone(), transcripts)])?;

    // Keep the author's enrollment and device pins stable across restart.
    Ok((visit(host, &author, 834, gate).await?, instance, grants))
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

fn create_record(root: &Path) -> TestResult<PersonalUiaRecord> {
    for name in ["catalog", "grants", "transcript"] {
        DirBuilder::new()
            .mode(0o700)
            .create(root.join(name))?;
    }
    Ok(PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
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
    })
}

#[tokio::test]
async fn restart_fences_late_completion_and_recovers_the_durable_receipt() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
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
    let (old, first, _) = mount(&fx.host, root.path(), &record, gate, &[]).await?;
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
    let (fresh, second, _) =
        mount(next, root.path(), &record, Arc::new(|effect| effect()), &[]).await?;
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

#[tokio::test]
async fn restart_preserves_shared_turn_and_fences_revoked_reader_delivery() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let revision = record.config_revision;
    let readers = [
        member("tablet", "owner", "tenant", 41)?,
        member("directory", "owner", "tenant", 43)?,
    ];
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (writer_device, first, grants) =
        mount(&fx.host, root.path(), &record, gate.clone(), &readers).await?;
    let reader_revision =
        grants.grant(&readers[0], None, jiff::Timestamp::MAX, &[ReadConversation])?;
    grants.grant(&readers[1], None, jiff::Timestamp::MAX, &[Discover])?;

    // A commits one turn, then loses the connection before receiving its ACK.
    let request = ItemId::new();
    let digest = ContentDigest::of(b"hello");
    let (writer, user, reply) = write_pair(&writer_device, &record, &request, 0).await?;
    writer.complete_foreground_receipt(&user, &reply, digest)?;
    drop(writer);
    drop(writer_device);
    drop(grants);
    let next = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    let (author, current, grants) =
        mount(&next, root.path(), &record, gate.clone(), &readers).await?;
    assert!(current.key == first.key && current.coordinator.epoch > first.coordinator.epoch);
    let reader = visit(&next, &readers[0], 835, gate.clone()).await?;
    let directory = visit(&next, &readers[1], 836, gate).await?;
    let limit = NonZeroU16::new(2).ok_or("missing history limit")?;
    let history = || AssistantHistoryRequest {
        instance_id: current.key.instance_id.clone(),
        config_revision: revision,
        before: None,
        limit,
    };

    let (receipt, author_reply) = author
        .read_persistent_uia_submit_status_guarded(&current, revision, &request, Some(digest))
        .await?;
    assert_eq!(
        receipt,
        AssistantSubmitStatus::Completed {
            user_message: user.clone(),
            assistant_message: reply.clone(),
        }
    );
    let a = author.read_persistent_uia_history(history()).await?;
    let b = reader.read_persistent_uia_history(history()).await?;
    for page in [&a, &b] {
        assert!(page.instance == current && page.config_revision == revision);
        let [question, answer] = page.messages.as_slice() else {
            return Err("expected exactly one committed turn".into());
        };
        assert!(question.role == AssistantHistoryRole::User && question.id == user);
        assert!(answer.role == AssistantHistoryRole::Assistant && answer.id == reply);
        assert_eq!(question.text, "hello");
        assert_eq!(answer.text, "reply");
        assert!(!question.truncated && !answer.truncated && page.next.is_none());
    }
    let pending = reader
        .persistent_uia_delivery_guard(b.submit_horizon(), AssistantDeliveryScope::History)?;
    assert!(matches!(
        reader.persistent_uia_delivery_guard(a.submit_horizon(), AssistantDeliveryScope::History),
        Err(HostError::Revoked)
    ));
    let (not_mine, other_reply) = reader
        .read_persistent_uia_submit_status_guarded(&current, revision, &request, Some(digest))
        .await?;
    assert_eq!(not_mine, AssistantSubmitStatus::Unknown);
    assert!(matches!(
        reader
            .admit_persistent_uia(current.key.instance_id.clone(), SendMessage)
            .await,
        Err(HostError::NotFound)
    ));

    // C is a verified device for this same owner and knows the exact target.
    directory
        .admit_persistent_uia(current.key.instance_id.clone(), Discover)
        .await?;
    assert!(matches!(
        directory.revalidate_persistent_uia_history(&a).await,
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        directory.read_persistent_uia_history(history()).await,
        Err(HostError::NotFound)
    ));
    assert!(matches!(
        directory
            .read_persistent_uia_submit_status(&current, revision, &request)
            .await,
        Err(HostError::NotFound)
    ));

    // Withdraw B between projection and the transport poll. Regranting the
    // same capability later cannot resurrect a response from the old revision.
    let tombstone = grants.revoke(&readers[0].device, reader_revision)?;
    assert!(matches!(
        reader.read_persistent_uia_history(history()).await,
        Err(HostError::NotFound)
    ));
    let mut transmitted = 0;
    for guard in [&pending, &other_reply] {
        assert!(matches!(
            guard.release(&mut || {
                transmitted += 1;
                Ok(())
            }),
            Err(PortError::Revoked)
        ));
    }
    assert_eq!(transmitted, 0);
    author.revalidate_persistent_uia_history(&a).await?;
    author_reply.release(&mut || {
        transmitted += 1;
        Ok(())
    })?;
    assert_eq!(transmitted, 1);
    grants.grant(
        &readers[0],
        Some(tombstone),
        jiff::Timestamp::MAX,
        &[ReadConversation],
    )?;
    assert!(matches!(
        reader.revalidate_persistent_uia_history(&b).await,
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        pending.release(&mut || {
            transmitted += 1;
            Ok(())
        }),
        Err(PortError::Revoked)
    ));
    assert_eq!(transmitted, 1);
    let fresh = reader.read_persistent_uia_history(history()).await?;
    reader
        .persistent_uia_delivery_guard(fresh.submit_horizon(), AssistantDeliveryScope::History)?
        .release(&mut || Ok(()))?;
    let transcripts = TranscriptStore::new(&root.path().join("transcript"));
    assert_eq!(
        harw_session_store::head(&transcripts, &record.canonical_session)?.next_sequence,
        3
    );
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}
