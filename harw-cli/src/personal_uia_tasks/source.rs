//! Proof that the named message stands in the conversation it names.

use std::fs::File;

use harw_protocol::items::{ContentPart, TurnItem};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaRecord, ThreadKey},
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord, TranscriptStore};
use harw_types::{ContentDigest, SessionId, ThreadId};

use super::{MessageSource, named};
use crate::{
    personal_uia_grant::Target, personal_uia_provision::open_private, personal_uia_threads,
};

/// The limit of the transcript writer, which stops growth beyond it.
const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;

/// The session of a conversation that may start work, None for the main one. A
/// named one must be listed and open, and one of a project is never found.
pub(crate) fn starting_session(
    directory: &File,
    record: &PersonalUiaRecord,
    thread: Option<&str>,
) -> Result<SessionId, HostError> {
    let Some(id) = thread else {
        return Ok(record.canonical_session.clone());
    };
    let thread = ThreadId::from_str(named(id).ok_or(HostError::NotFound)?.as_str());
    personal_uia_threads::find(directory, &record.instance, &thread)?
        .filter(|found| !found.archived)
        .ok_or(HostError::NotFound)?;
    Ok(ThreadKey::of(record, &thread)?.session())
}

/// Require exactly one durable owner message with this ID and text in its own
/// conversation.
pub(super) fn verify(
    target: &Target,
    directory: &File,
    record: &PersonalUiaRecord,
    source: &MessageSource,
) -> Result<(), HostError> {
    let session = &starting_session(directory, record, source.thread.as_deref())?;
    let root = target.instance_dir().join("transcripts");
    let _private = open_private(&root)?;
    let store = TranscriptStore::new(&root);
    let mut snapshot = match store.snapshot_reader(session, MAX_TRANSCRIPT_BYTES) {
        Ok(snapshot) => snapshot,
        Err(SessionStoreError::NotFound { .. }) => return Err(HostError::NotFound),
        Err(error) => return Err(error.into()),
    };
    find(session, source, snapshot.by_ref())?;
    if !store.confirm_snapshot_durable(session, &snapshot)? {
        return Err(HostError::Busy(
            "The conversation changed. Try again.".into(),
        ));
    }
    Ok(())
}

/// The record rules of the host's own submit receipt. A foreign, reordered or
/// incomplete transcript proves no message at all.
fn find(
    session: &SessionId,
    source: &MessageSource,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
) -> Result<(), HostError> {
    let mut next = 0_u64;
    let mut found = false;
    for record in records {
        let record = record?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != next
        {
            return Err(invalid());
        }
        next = next.checked_add(1).ok_or_else(invalid)?;
        match record.kind {
            RecordKind::Lifecycle => continue,
            RecordKind::Item => {}
            RecordKind::Turn | RecordKind::ToolCall => return Err(invalid()),
        }
        let item: TurnItem = serde_json::from_value(record.payload).map_err(|_| invalid())?;
        if item.id() != &source.message {
            continue;
        }
        let TurnItem::UserMessage(message) = item else {
            return Err(invalid());
        };
        let [ContentPart::Text { text }] = message.content.as_slice() else {
            return Err(invalid());
        };
        if found {
            return Err(invalid());
        }
        if ContentDigest::of(text.as_bytes()) != source.digest {
            return Err(HostError::NotFound);
        }
        found = true;
    }
    found.then_some(()).ok_or(HostError::NotFound)
}

fn invalid() -> HostError {
    HostError::Storage("the conversation could not be verified".into())
}

#[cfg(test)]
mod tests {
    use harw_protocol::{
        items::{AssistantMessageItem, UserMessageItem},
        uia::personal_author_item_id,
    };
    use harw_types::{ItemId, ThreadRef};
    use jiff::Timestamp;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn text(value: &str) -> Vec<ContentPart> {
        vec![ContentPart::Text { text: value.into() }]
    }

    fn user(id: &ItemId, content: Vec<ContentPart>) -> TurnItem {
        TurnItem::UserMessage(UserMessageItem {
            files: Vec::new(),
            file_context: String::new(),
            id: id.clone(),
            content,
        })
    }

    fn row(session: &SessionId, sequence: u64, item: &TurnItem) -> TestResult<TranscriptRecord> {
        Ok(TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str())?,
            sequence,
            recorded_at: Timestamp::UNIX_EPOCH,
            kind: RecordKind::Item,
            payload: serde_json::to_value(item)?,
        })
    }

    #[test]
    fn only_the_exact_owner_message_of_an_intact_conversation_is_found() -> TestResult {
        let session = SessionId::new();
        let id = personal_author_item_id(ContentDigest::of(b"message"))?;
        let source = MessageSource {
            message: id.clone(),
            digest: ContentDigest::of(b"Compare the offers"),
            thread: None,
        };
        let check = |rows: Vec<TranscriptRecord>| {
            find(
                &session,
                &source,
                rows.into_iter().map(Ok::<_, SessionStoreError>),
            )
        };
        let other = personal_author_item_id(ContentDigest::of(b"other"))?;
        let exact = user(&id, text("Compare the offers"));
        let before = row(&session, 0, &user(&other, text("Hello")))?;
        check(vec![before.clone(), row(&session, 1, &exact)?])?;

        assert!(matches!(check(Vec::new()), Err(HostError::NotFound)));
        assert!(matches!(
            check(vec![before.clone()]),
            Err(HostError::NotFound)
        ));
        let changed = user(&id, text("Compare the prices"));
        assert!(matches!(
            check(vec![row(&session, 0, &changed)?]),
            Err(HostError::NotFound)
        ));
        let reply = TurnItem::AssistantMessage(AssistantMessageItem {
            id: id.clone(),
            content: text("Compare the offers"),
            phase: None,
        });
        assert!(check(vec![row(&session, 0, &reply)?]).is_err());
        let mut parts = text("Compare the offers");
        parts.extend(text("and more"));
        assert!(check(vec![row(&session, 0, &user(&id, parts))?]).is_err());
        // A gap, a repeated message and a foreign session prove nothing.
        assert!(check(vec![before.clone(), row(&session, 2, &exact)?]).is_err());
        assert!(check(vec![row(&session, 0, &exact)?, row(&session, 1, &exact)?]).is_err());
        assert!(check(vec![row(&SessionId::new(), 0, &exact)?]).is_err());
        let mut turn = row(&session, 1, &exact)?;
        turn.kind = RecordKind::Turn;
        assert!(check(vec![before, turn]).is_err());
        Ok(())
    }
}
