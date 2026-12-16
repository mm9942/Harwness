//! Exercise the real composer, wire types and delivery grant locally.
//! Only the opt-in Client Onion fixture can open the two sealed carriers.

use super::*;
use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::{
        AssistantHistoryPart as WirePart, AssistantHistoryPartRequest,
        MAX_ASSISTANT_HISTORY_TEXT_BYTES as LIMIT,
    },
};
use harw_session_host::{AssistantGrantAuthority, HostError, membership::VerifiedUserMembership};
use harw_session_remote::{
    AssistantHistoryConnection, AssistantHistoryPageWithParts, AssistantHistoryPartCursor,
};

pub(super) fn arm(gate: &ReplyGate) -> TestResult {
    let previous = gate
        .lock()
        .map_err(|_| "fixture reply gate poisoned")?
        .replace(ModelReply::Long);
    assert!(previous.is_none());
    Ok(())
}

// Both nominal 16 KiB cuts land inside a multi-byte character. Distinct
// blocks and a final marker expose dropped, reordered and repeated bytes.
pub(super) fn reply() -> String {
    format!("{}🧭{}🌊end", "a".repeat(LIMIT - 1), "b".repeat(LIMIT - 5))
}

pub(super) fn check_wire(
    history: &[TurnItem],
    grants: &PersonalUiaGrantStore,
    instance: &AssistantInstanceRef,
    member: &VerifiedUserMembership,
    issued: &PersonalUiaGrantState,
    config_revision: NonZeroU64,
) -> TestResult {
    let [TurnItem::UserMessage(_), TurnItem::AssistantMessage(answer)] = history else {
        return Err("loopback turn did not persist one reply".into());
    };
    let [ContentPart::Text { text }] = answer.content.as_slice() else {
        return Err("missing loopback reply text".into());
    };
    assert!(text == &reply());
    assert_eq!(LIMIT, 16 * 1024);
    let spans = [LIMIT - 1, 2 * (LIMIT - 1)];
    let mut assembled = text[..spans[0]].to_owned();
    let mut revision = issued.revision;
    for end in [spans[1], text.len()] {
        let request = AssistantHistoryPartRequest {
            instance_id: instance.key.instance_id.clone(),
            config_revision,
            item_id: answer.id.clone(),
            role: AssistantHistoryRole::Assistant,
            offset: u32::try_from(assembled.len())?,
        };
        let request: AssistantHistoryPartRequest =
            serde_json::from_slice(&serde_json::to_vec(&request)?)?;
        request.validate()?;
        let mut part = WirePart {
            instance: instance.clone(),
            config_revision: request.config_revision,
            item_id: answer.id.clone(),
            role: AssistantHistoryRole::Assistant,
            offset: request.offset,
            text: text[assembled.len()..end].to_owned(),
            has_more: end < text.len(),
        };
        part.validate()?;
        assert!(part.matches(&request));
        let send = |revision, transmit: &mut dyn FnMut() -> Result<(), HostError>| {
            grants.with_current_delivery(
                instance,
                member,
                revision,
                issued.expires_at,
                AssistantCapability::ReadConversation,
                transmit,
            )
        };
        if !part.has_more {
            // Keep read permission. The old grant revision must still fail
            // before the final bytes reach the delivery callback.
            let previous = revision;
            revision = grants.grant(
                member,
                Some(previous),
                issued.expires_at,
                &[
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                ],
            )?;
            assert!(revision > previous);
            let mut released = false;
            let denied = send(previous, &mut || {
                released = true;
                Ok(())
            });
            assert!(matches!(denied, Err(HostError::Revoked)) && !released);
        }
        let bytes = serde_json::to_vec(&part)?;
        let mut delivered = Vec::new();
        send(revision, &mut || {
            delivered.extend_from_slice(&bytes);
            Ok(())
        })?;
        let received: WirePart = serde_json::from_slice(&delivered)?;
        received.validate()?;
        assert!(received.matches(&request));
        assert!(received.instance == *instance);
        assembled.push_str(&received.text);
        part.offset += 1;
        assert!(!part.matches(&request));
        part.offset = request.offset;
        part.text = "x".repeat(LIMIT + 1);
        assert!(part.validate().is_err());
    }
    assert!(assembled == *text);
    Ok(())
}

fn cursor(page: &AssistantHistoryPageWithParts) -> TestResult<&AssistantHistoryPartCursor> {
    let [None, Some(cursor)] = page.continuations.as_slice() else {
        return Err("expected only the assistant reply to continue".into());
    };
    Ok(cursor)
}

pub(super) async fn read_reply(
    reader: &AssistantHistoryConnection,
    page: &AssistantHistoryPageWithParts,
    chat: &mut AssistantConversationConnection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    cancel: &ConnectCancellation,
) -> TestResult {
    let [_, first] = page.messages.as_slice() else {
        return Err("missing reply preview".into());
    };
    assert!(first.truncated && !first.text.is_empty() && first.text.len() <= LIMIT);
    let start = cursor(page)?;
    let wrong = revision.checked_add(1).ok_or("fixture revision overflow")?;
    assert!(matches!(
        reader.history_part(instance, wrong, start, cancel).await,
        Err(PortError::Denied(_))
    ));
    // Same device and selection, different authenticated visit.
    assert!(matches!(
        chat.history_part(instance, revision, start, cancel).await,
        Err(PortError::Denied(_))
    ));

    let expected = reply();
    let mut assembled = first.text.clone();
    let mut part = reader
        .history_part(instance, revision, start, cancel)
        .await?;
    let limit = NonZeroU16::new(2).ok_or("invalid page size")?;
    let selected = chat
        .history_with_parts(instance, revision, None, limit, cancel)
        .await?;
    assert!(selected.history.messages == page.messages);
    let own = chat
        .history_part(instance, revision, cursor(&selected.history)?, cancel)
        .await?;
    assert!(own.message == part.message);
    loop {
        let message = part.message;
        assert_eq!(message.id, first.id);
        assert_eq!(message.role, AssistantHistoryRole::Assistant);
        assert!(!message.text.is_empty() && message.text.len() <= LIMIT);
        assert_eq!(message.truncated, part.next.is_some());
        assembled.push_str(&message.text);
        assert!(expected.starts_with(assembled.as_str()));
        let Some(next) = part.next else { break };
        part = reader
            .history_part(instance, revision, &next, cancel)
            .await?;
    }
    assert!(assembled == expected);
    Ok(())
}

pub(super) async fn replace_grant(
    reader: &AssistantHistoryConnection,
    page: &AssistantHistoryPageWithParts,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    cancel: &ConnectCancellation,
    change: impl FnOnce() -> TestResult,
) -> TestResult {
    let middle = reader
        .history_part(instance, revision, cursor(page)?, cancel)
        .await?;
    let stale = middle.next.ok_or("missing final continuation")?;
    change()?;
    // This device still has ReadConversation. A fresh page under the new
    // grant must work on this same carrier, while the old cursor must fail.
    assert!(matches!(
        reader
            .history_part(instance, revision, &stale, cancel)
            .await,
        Err(PortError::Revoked | PortError::NotFound)
    ));
    let limit = NonZeroU16::new(2).ok_or("invalid page size")?;
    let fresh = reader
        .history_with_parts(instance, revision, None, limit, cancel)
        .await?;
    assert!(fresh.messages == page.messages);
    let renewed = reader
        .history_part(instance, revision, cursor(&fresh)?, cancel)
        .await?;
    assert!(renewed.message == middle.message);
    let next = renewed.next.ok_or("missing renewed continuation")?;
    let last = reader
        .history_part(instance, revision, &next, cancel)
        .await?;
    assert_eq!(last.message.id, middle.message.id);
    assert_eq!(last.message.role, AssistantHistoryRole::Assistant);
    assert!(!last.message.truncated && last.next.is_none());
    assert!(!last.message.text.is_empty() && last.message.text.len() <= LIMIT);
    assert!(reply().ends_with(last.message.text.as_str()));
    Ok(())
}
