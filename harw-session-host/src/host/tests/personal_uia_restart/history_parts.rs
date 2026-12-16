//! An incomplete visible message may only resume at its own byte boundary.

use std::io::Write as _;

use harw_protocol::uia::{
    AssistantHistoryPartRequest, AssistantHistoryRole as WireRole,
    MAX_ASSISTANT_HISTORY_TEXT_BYTES as LIMIT,
};
use harw_session_store::{RecordKind, TranscriptRecord};
use jiff::Timestamp;
use serde_json::json;

use super::*;

fn append(
    store: &TranscriptStore,
    record: &PersonalUiaRecord,
    sequence: u64,
    payload: serde_json::Value,
) -> TestResult {
    store.append(&TranscriptRecord {
        session_id: record.canonical_session.clone(),
        thread: harw_types::ThreadRef::try_from_str(record.canonical_session.as_str())?,
        sequence,
        recorded_at: Timestamp::UNIX_EPOCH,
        kind: RecordKind::Item,
        payload,
    })?;
    Ok(())
}

fn history(record: &PersonalUiaRecord) -> AssistantHistoryRequest {
    AssistantHistoryRequest {
        instance_id: record.instance.instance_id.clone(),
        config_revision: record.config_revision,
        before: None,
        limit: NonZeroU16::MIN,
    }
}

fn reply(text: &str) -> serde_json::Value {
    json!({
        "type": "assistant_message", "id": "reply",
        "content": [{"type": "text", "text": text}], "phase": "final_answer"
    })
}

fn check_selection(
    cursor: &crate::AssistantHistoryPartCursor,
    request: &AssistantHistoryPartRequest,
) -> TestResult {
    assert!(cursor.matches(request));
    for wrong in [
        AssistantHistoryPartRequest {
            instance_id: AssistantInstanceId::parse("uia-elsewhere")?,
            ..request.clone()
        },
        AssistantHistoryPartRequest {
            config_revision: NonZeroU64::MAX,
            ..request.clone()
        },
        AssistantHistoryPartRequest {
            item_id: ItemId::new(),
            ..request.clone()
        },
        AssistantHistoryPartRequest {
            role: WireRole::User,
            ..request.clone()
        },
        AssistantHistoryPartRequest {
            offset: request.offset + 1,
            ..request.clone()
        },
    ] {
        assert!(!cursor.matches(&wrong));
    }
    Ok(())
}

#[tokio::test]
async fn history_parts_pin_visible_bytes_and_reject_transferred_or_replaced_grants() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let readers = [member("tablet", "owner", "tenant", 41)?];
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (author, instance, grants) =
        mount(&fx.host, root.path(), &record, gate.clone(), &readers).await?;
    let revision = grants.grant(&readers[0], None, Timestamp::MAX, &[ReadConversation])?;
    let reader = visit(&fx.host, &readers[0], 835, gate.clone()).await?;
    let reconnect = visit(&fx.host, &readers[0], 836, gate).await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    let text = format!("{}⚓{}終", "x".repeat(LIMIT - 1), "🦊".repeat(LIMIT / 4));
    append(&store, &record, 0, reply(&text))?;
    append(
        &store,
        &record,
        1,
        json!({"type": "reasoning", "text": "hidden"}),
    )?;

    let mut page = reader.read_persistent_uia_history(history(&record)).await?;
    let [first] = page.messages.as_slice() else {
        return Err("missing visible reply".into());
    };
    assert!(first.truncated && first.text.len() == LIMIT - 1);
    let mut joined = first.text.clone();
    let mut request = AssistantHistoryPartRequest {
        instance_id: instance.key.instance_id.clone(),
        config_revision: record.config_revision,
        item_id: first.id.clone(),
        role: WireRole::Assistant,
        offset: u32::try_from(joined.len())?,
    };
    // Public view mutation cannot mint a different continuation.
    page.messages.clear();
    let cursors = page.part_cursors();
    let [cursor] = cursors.as_slice() else {
        return Err("expected one continuation".into());
    };
    check_selection(cursor, &request)?;
    for other in [&author, &reconnect] {
        assert!(matches!(
            other.read_persistent_uia_history_part(cursor).await,
            Err(HostError::Revoked)
        ));
    }
    let mut middle = reader.read_persistent_uia_history_part(cursor).await?;
    assert!(middle.part.matches(&request) && middle.part.instance == instance);
    assert!(middle.part.has_more && middle.part.text.len() <= LIMIT);
    joined.push_str(&middle.part.text);
    middle.part.text.push('!');
    assert!(matches!(
        reader.revalidate_persistent_uia_history_part(&middle).await,
        Err(HostError::Revoked)
    ));
    assert_eq!(middle.part.text.pop(), Some('!'));
    let issued = middle.next.take().ok_or("missing continuation")?;
    assert!(matches!(
        reader.revalidate_persistent_uia_history_part(&middle).await,
        Err(HostError::Revoked)
    ));
    middle.next = Some(issued);
    // Even reuse of the ID after the pinned prefix cannot redirect a read.
    append(&store, &record, 2, reply("later"))?;
    reader
        .revalidate_persistent_uia_history_part(&middle)
        .await?;
    let next = middle.next.as_ref().ok_or("missing continuation")?;
    assert!(!next.matches(&request));
    request.offset = u32::try_from(joined.len())?;
    assert!(next.matches(&request) && !cursor.matches(&request));
    let last = reader.read_persistent_uia_history_part(next).await?;
    assert!(last.part.matches(&request) && !last.part.has_more && last.next.is_none());
    joined.push_str(&last.part.text);
    assert_eq!(joined, text);
    let pending = reader
        .persistent_uia_delivery_guard(last.submit_horizon(), AssistantDeliveryScope::History)?;
    pending.release(&mut || Ok(()))?;

    let revoked = grants.revoke(&readers[0].device, revision)?;
    assert!(matches!(
        pending.release(&mut || Ok(())),
        Err(PortError::Revoked)
    ));
    assert!(matches!(
        reader.revalidate_persistent_uia_history_part(&last).await,
        Err(HostError::Revoked)
    ));
    grants.grant(
        &readers[0],
        Some(revoked),
        Timestamp::MAX,
        &[ReadConversation],
    )?;
    assert!(matches!(
        reader.read_persistent_uia_history_part(next).await,
        Err(HostError::Revoked)
    ));
    let fresh = reader.read_persistent_uia_history(history(&record)).await?;
    assert!(fresh.part_cursors().is_empty() && fresh.next.is_some());
    // An ID repeated inside the new horizon is ambiguous, even across pages.
    let earlier = reader
        .read_persistent_uia_history(AssistantHistoryRequest {
            before: fresh.next,
            ..history(&record)
        })
        .await?;
    let cursors = earlier.part_cursors();
    let earlier = cursors.first().ok_or("missing earlier continuation")?;
    assert!(matches!(
        reader.read_persistent_uia_history_part(earlier).await,
        Err(HostError::Revoked)
    ));
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn history_parts_fence_send_rewrites_oversize_and_catalog_changes() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (author, _, _) = mount(&fx.host, root.path(), &record, gate, &[]).await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    append(
        &store,
        &record,
        0,
        json!({
            "type": "user_message", "id": "question",
            "content": [
                {"type": "text", "text": "a".repeat(LIMIT)},
                {"type": "image_url", "url": "private", "detail": null},
                {"type": "text", "text": ""},
                {"type": "text", "text": "終"}
            ],
            "file_context": "private"
        }),
    )?;
    append(&store, &record, 1, reply("short"))?;
    append(
        &store,
        &record,
        2,
        json!({"type": "reasoning", "text": "hidden-a"}),
    )?;
    let latest = author.read_persistent_uia_history(history(&record)).await?;
    assert!(latest.part_cursors().is_empty() && latest.next.is_some());
    let older = author
        .read_persistent_uia_history(AssistantHistoryRequest {
            before: latest.next,
            ..history(&record)
        })
        .await?;
    let cursors = older.part_cursors();
    let [cursor] = cursors.as_slice() else {
        return Err("missing earlier continuation".into());
    };
    let part = author.read_persistent_uia_history_part(cursor).await?;
    assert_eq!(part.part.text, "\n終");
    assert_eq!(part.part.role, WireRole::User);
    assert!(!part.part.has_more && part.next.is_none());
    // The author has a real SendMessage grant and a current transcript head.
    let head = author
        .resolve_persistent_uia_submit_horizon(&older.submit_horizon())
        .await?;
    assert_eq!(head.durable, 3);
    assert!(matches!(
        author
            .resolve_persistent_uia_submit_horizon(&part.submit_horizon())
            .await,
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        author.persistent_uia_delivery_guard(
            part.submit_horizon(),
            AssistantDeliveryScope::TurnConfirmation,
        ),
        Err(HostError::Revoked)
    ));

    let path = store.transcript_path(&record.canonical_session)?;
    let bytes = std::fs::read_to_string(&path)?;
    std::fs::write(&path, bytes.replace("hidden-a", "hidden-b"))?;
    assert!(matches!(
        author.revalidate_persistent_uia_history_part(&part).await,
        Err(HostError::Revoked)
    ));
    std::fs::write(&path, &bytes)?;
    // Keep an intact, newline-terminated prefix. Only the length check should
    // prevent reading it when the whole file exceeds the snapshot bound.
    let mut oversized = std::fs::OpenOptions::new().append(true).open(&path)?;
    oversized.set_len(16 * 1024 * 1024)?;
    oversized.write_all(b"\n")?;
    drop(oversized);
    assert!(matches!(
        author.read_persistent_uia_history_part(cursor).await,
        Err(HostError::Storage(_))
    ));
    std::fs::write(&path, bytes)?;
    author.revalidate_persistent_uia_history_part(&part).await?;

    let mut changed = record.clone();
    changed.config_revision = NonZeroU64::new(2).ok_or("missing revision")?;
    PersonalUiaCatalog::open(&root.path().join("catalog"))?
        .compare_and_set(Some(record.config_revision), &changed)?;
    assert!(matches!(
        author.read_persistent_uia_history_part(cursor).await,
        Err(HostError::Revoked)
    ));
    Ok(())
}

#[tokio::test]
async fn history_part_poll_retries_both_host_locks_and_rechecks_revocation() -> TestResult {
    use std::{cell::Cell, sync::TryLockError, task::Poll};

    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let readers = [member("tablet", "owner", "tenant", 41)?];
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (_, _, grants) = mount(&fx.host, root.path(), &record, gate.clone(), &readers).await?;
    let mut revision = grants.grant(&readers[0], None, Timestamp::MAX, &[ReadConversation])?;
    let reader = visit(&fx.host, &readers[0], 835, gate).await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    append(&store, &record, 0, reply(&"x".repeat(LIMIT + 1)))?;

    let host = &fx.host.inner;
    for lock in [&host.human_decision, &host.owner_epoch_effect] {
        let page = reader.read_persistent_uia_history(history(&record)).await?;
        let cursors = page.part_cursors();
        let [cursor] = cursors.as_slice() else {
            return Err("missing continuation".into());
        };
        let part = reader.read_persistent_uia_history_part(cursor).await?;
        reader.revalidate_persistent_uia_history_part(&part).await?;
        let guard = reader.persistent_uia_delivery_guard(
            part.submit_horizon(),
            AssistantDeliveryScope::History,
        )?;
        let polls = Cell::new(0);
        let mut transmit = || {
            polls.set(polls.get() + 1);
            for held in [&host.human_decision, &host.owner_epoch_effect] {
                assert!(matches!(held.try_lock(), Err(TryLockError::WouldBlock)));
            }
            Ok(())
        };

        // Hold one real lock at a time, without sleeps or scheduler races.
        {
            let _busy = lock.try_lock().map_err(|_| "unexpected lock contention")?;
            assert_eq!(guard.try_release(&mut transmit)?, Poll::Pending);
            assert!(matches!(
                guard.release(&mut transmit),
                Err(PortError::Revoked)
            ));
            assert_eq!(polls.get(), 0);
        }
        assert_eq!(guard.try_release(&mut transmit)?, Poll::Ready(()));
        assert_eq!(polls.get(), 1);

        // A later poll of this same write must acquire fresh authority.
        {
            let _busy = lock.try_lock().map_err(|_| "unexpected lock contention")?;
            assert_eq!(guard.try_release(&mut transmit)?, Poll::Pending);
        }
        let revoked = grants.revoke(&readers[0].device, revision)?;
        assert!(matches!(
            guard.try_release(&mut transmit),
            Err(PortError::Revoked)
        ));
        revision = grants.grant(
            &readers[0],
            Some(revoked),
            Timestamp::MAX,
            &[ReadConversation],
        )?;
        assert!(matches!(
            guard.try_release(&mut transmit),
            Err(PortError::Revoked)
        ));
        assert_eq!(polls.get(), 1);
    }
    Ok(())
}
