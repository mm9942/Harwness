use super::{ChatEvidence, Cursor, Request, capture::Candidate};
use crate::replay::{TranscriptSource, record_to_frame};
use harw_protocol::{ContentPart, SessionFrame, TurnEvent, TurnItem};
use harw_session_store::RecordKind;
use harw_types::MessagePhase;

// Bound the checked interval, independently of later conversation growth.
// Reject ambiguity instead of searching earlier turns or matching prose.
pub(super) fn resolve(
    source: &dyn TranscriptSource,
    request: &Request,
    end: u64,
    candidate: &Candidate,
) -> Option<ChatEvidence> {
    let session = &request.session;
    let start = request.after.durable;
    let count = usize::try_from(end.checked_sub(start)?).ok()?;
    let head = source.head(session).ok()?;
    if !(2..=512).contains(&count) || end > head || request.after.live != 0
        || source.canonical_floor(session, head).ok()? > start
    {
        return None;
    }
    let records = source.read_from(session, start, count).ok()?;
    if records.len() != count { return None; }
    let mut thread = None;
    let mut user = false;
    let mut found = None;
    for (index, record) in records.iter().enumerate() {
        if record.session_id != *session || record.sequence != start.checked_add(index as u64)?
            || thread.get_or_insert_with(|| record.thread.clone()) != &record.thread
        {
            return None;
        }
        if record.kind != RecordKind::Item {
            if record.kind == RecordKind::Lifecycle && matches!(
                record.payload.get("marker").and_then(serde_json::Value::as_str),
                Some("history_replace_started" | "history_replaced")
            ) {
                return None;
            }
            continue;
        }
        let SessionFrame::Turn(TurnEvent::ItemAdded { turn_id, item }) = record_to_frame(record)?
            else { return None; };
        if item.id() == &candidate.id {
            if !user || found.is_some() || Candidate::from_item(&item)?.digest != candidate.digest {
                return None;
            }
            found = Some((turn_id, record.sequence.checked_add(1)?));
            continue;
        }
        match item {
            TurnItem::UserMessage(message) => {
                let [ContentPart::Text { text }] = message.content.as_slice() else { return None; };
                if user || !message.files.is_empty() || !message.file_context.is_empty()
                    || text.len() > 16_384 || blake3::hash(text.as_bytes()) != request.prompt
                {
                    return None;
                }
                user = true;
            }
            TurnItem::AssistantMessage(message) => {
                if !user || (found.is_some() && matches!(message.phase, Some(MessagePhase::FinalAnswer))) {
                    return None;
                }
            }
            _ => {}
        }
    }
    let (turn, durable) = found?;
    if source.head(session).ok()? != head || source.canonical_floor(session, head).ok()? > start {
        return None;
    }
    Some(ChatEvidence {
        session: session.clone(),
        send_binding: request.binding,
        message_key: request.key.clone(),
        turn,
        after: request.after,
        before: Cursor { generation: request.after.generation, durable, live: 0 },
    })
}
