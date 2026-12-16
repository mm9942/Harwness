//! Bounded, read-only projection of an authorized personal transcript.

mod parts;
pub use parts::{AssistantHistoryPartCursor, AssistantHistoryPartPage};

use std::{
    collections::VecDeque,
    num::{NonZeroU16, NonZeroU64},
    sync::Arc,
};

use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::{AssistantCapability, AssistantInstanceId, AssistantInstanceRef},
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptReader, TranscriptRecord};
use harw_types::{ItemId, SessionId};
use jiff::Timestamp;

use super::super::{AssistantAdmission, HostConnection, unavailable};
use super::{AssistantSubmitHorizon, WriterMount};
use crate::{HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord};

pub const MAX_ASSISTANT_HISTORY_MESSAGES: u16 = 32;
pub(super) const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES;

static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Read history for a selected UIA. The host resolves the canonical storage
/// key and owner independently of this request.
pub struct AssistantHistoryRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub before: Option<AssistantHistoryCursor>,
    pub limit: NonZeroU16,
}

/// An in-process pagination token. Raw transcript offsets and boundaries can
/// reveal invisible records, so this value has no serialization or debug API.
#[derive(Clone)]
pub struct AssistantHistoryCursor {
    instance: AssistantInstanceRef,
    member: VerifiedUserMembership,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
    config_revision: NonZeroU64,
    horizon: HistoryHorizon,
    before: u64,
}

impl AssistantHistoryCursor {
    fn admits(&self, admission: &AssistantAdmission, config_revision: NonZeroU64) -> bool {
        self.instance == admission.instance
            && self.member == admission.member
            && self.grant_revision == admission.grant_revision
            && self.expires_at == admission.expires_at
            && self.config_revision == config_revision
            && self.before != 0
            && self.before <= self.horizon.head
    }
}

pub struct AssistantHistoryPage {
    /// Authoritative instance and coordinator used for this page.
    pub instance: AssistantInstanceRef,
    /// Catalog revision verified on this exact instance.
    pub config_revision: NonZeroU64,
    /// Chronological visible messages. The first page contains the newest.
    pub messages: Vec<AssistantHistoryMessage>,
    /// Continue backwards under the same authorization and history horizon.
    pub next: Option<AssistantHistoryCursor>,
    delivery: AssistantSubmitHorizon,
    // Preserve the original selections independently of the public messages.
    parts: Vec<parts::PartPosition>,
}

impl AssistantHistoryPage {
    /// Sealed read horizon for trusted submit composition. A transport
    /// should expose only its own bounded opaque token for this value.
    #[must_use]
    pub fn submit_horizon(&self) -> AssistantSubmitHorizon {
        self.delivery.clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AssistantHistoryRole {
    User,
    Assistant,
}

pub struct AssistantHistoryMessage {
    pub id: ItemId,
    pub role: AssistantHistoryRole,
    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct HistoryHorizon {
    pub(super) head: u64,
    digest: [u8; 32],
}

struct PageProjection {
    messages: Vec<AssistantHistoryMessage>,
    horizon: HistoryHorizon,
    older_before: Option<u64>,
    parts: Vec<parts::PartPosition>,
}

impl HostConnection {
    /// Read one page under the current exact ReadConversation grant. This
    /// opens a pinned read horizon without taking the session writer lease.
    pub async fn read_persistent_uia_history(
        &self,
        request: AssistantHistoryRequest,
    ) -> Result<AssistantHistoryPage, HostError> {
        let AssistantHistoryRequest {
            instance_id,
            config_revision,
            before,
            limit,
        } = request;
        if limit.get() > MAX_ASSISTANT_HISTORY_MESSAGES {
            return Err(HostError::Protocol(
                "invalid personal UIA history limit".into(),
            ));
        }
        let capability = AssistantCapability::ReadConversation;
        let admission = self.admit_persistent_uia(instance_id, capability).await?;
        if before
            .as_ref()
            .is_some_and(|cursor| !cursor.admits(&admission, config_revision))
        {
            return Err(HostError::Revoked);
        }
        let mount = self
            .persistent_uia_authority(capability)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let instance = admission.instance.clone();
        let requested = before.map(|cursor| (cursor.horizon, cursor.before));
        let (binding, projection) = scan_page(
            mount,
            instance,
            config_revision,
            requested,
            usize::from(limit.get()),
        )
        .await?;

        let next = projection
            .older_before
            .map(|before| AssistantHistoryCursor {
                instance: admission.instance.clone(),
                member: admission.member.clone(),
                grant_revision: admission.grant_revision,
                expires_at: admission.expires_at,
                config_revision: binding.config_revision,
                horizon: projection.horizon,
                before,
            });
        let page = AssistantHistoryPage {
            instance: admission.instance.clone(),
            config_revision: binding.config_revision,
            messages: projection.messages,
            parts: projection.parts,
            next,
            delivery: AssistantSubmitHorizon {
                admission,
                binding,
                horizon: projection.horizon,
                restriction: None,
                history_only: false,
            },
        };
        self.revalidate_persistent_uia_history(&page).await?;
        Ok(page)
    }

    /// Recheck the page immediately before delivery on the same connection.
    /// The caller must independently verify outbound carrier liveness.
    pub async fn revalidate_persistent_uia_history(
        &self,
        page: &AssistantHistoryPage,
    ) -> Result<(), HostError> {
        let AssistantSubmitHorizon { admission, binding, .. } = &page.delivery;
        if page.instance != admission.instance || page.config_revision != binding.config_revision {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(admission).await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let instance = admission.instance.clone();
        let binding = binding.clone();
        let permit = reader_permit()?;
        let same_binding = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            mount.confirm_directory()?;
            Ok::<_, HostError>(
                mount.catalog.read_for_coordinator(&instance)?.as_ref() == Some(&binding),
            )
        })
        .await
        .map_err(|_| history_unavailable())??;
        if !same_binding {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(admission).await
    }
}

async fn scan_page(
    mount: Arc<WriterMount>,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    requested: Option<(HistoryHorizon, u64)>,
    limit: usize,
) -> Result<(PersonalUiaRecord, PageProjection), HostError> {
    let permit = reader_permit()?;
    tokio::task::spawn_blocking(move || {
        // Keep the bound even if the request future is cancelled.
        let _permit = permit;
        mount.confirm_directory()?;
        let binding = mount
            .catalog
            .read_for_coordinator(&instance)?
            .ok_or(HostError::NotFound)?;
        if binding.config_revision != config_revision {
            return Err(HostError::Revoked);
        }
        let session = &binding.canonical_session;
        let snapshot = match mount
            .transcripts
            .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
        {
            Ok(snapshot) => Some(snapshot),
            Err(SessionStoreError::NotFound { .. }) => None,
            Err(_) => return Err(history_unavailable()),
        };
        let page = project(session, snapshot.into_iter().flatten(), requested, limit)?;
        Ok((binding, page))
    })
    .await
    .map_err(|_| history_unavailable())?
}

pub(super) fn reader_permit() -> Result<tokio::sync::SemaphorePermit<'static>, HostError> {
    READERS
        .try_acquire()
        .map_err(|_| HostError::Busy("personal UIA history busy".into()))
}

pub(super) fn verify_horizon(
    session: &SessionId,
    snapshot: &mut Option<TranscriptReader>,
    horizon: HistoryHorizon,
) -> Result<(), HostError> {
    scan_horizon(
        session,
        snapshot.as_mut().into_iter().flatten(),
        Some(horizon),
        |_| Ok(()),
    )
    .map(|_| ())
}

// Every projection authenticates the same prefix, including invisible rows.
// A later append cannot change the horizon of an existing continuation.
fn scan_horizon(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    expected: Option<HistoryHorizon>,
    mut visit: impl FnMut(TranscriptRecord) -> Result<(), HostError>,
) -> Result<HistoryHorizon, HostError> {
    let mut records = records.into_iter();
    let mut next_record = 0u64;
    let mut digest = blake3::Hasher::new_derive_key("harw/personal-uia/history-horizon/v1");
    while expected.is_none_or(|horizon| next_record < horizon.head) {
        let Some(record) = records.next() else { break };
        let record = record.map_err(|_| history_unavailable())?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != next_record
        {
            return Err(history_unavailable());
        }
        let line = record.to_jsonl_line().map_err(|_| history_unavailable())?;
        digest.update(line.as_bytes());
        next_record = next_record.checked_add(1).ok_or_else(history_unavailable)?;
        visit(record)?;
    }
    let horizon = HistoryHorizon {
        head: next_record,
        digest: *digest.finalize().as_bytes(),
    };
    if expected.is_some_and(|previous| previous != horizon) {
        return Err(HostError::Revoked);
    }
    Ok(horizon)
}

fn project(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    requested: Option<(HistoryHorizon, u64)>,
    limit: usize,
) -> Result<PageProjection, HostError> {
    let mut messages = VecDeque::with_capacity(limit);
    let mut older_visible = false;
    let expected = requested.map(|(horizon, _)| horizon);
    let horizon = scan_horizon(session, records, expected, |record| {
        if requested.is_some_and(|(_, before)| record.sequence >= before)
            || record.kind != RecordKind::Item
        {
            return Ok(());
        }
        let sequence = record.sequence;
        if let Some(message) = visible_message(record.payload)? {
            if messages.len() == limit {
                messages.pop_front();
                older_visible = true;
            }
            messages.push_back((sequence, message));
        }
        Ok(())
    })?;
    let older_before = messages
        .front()
        .map(|(sequence, _)| *sequence)
        .filter(|_| older_visible);
    let parts = messages
        .iter()
        .filter(|(_, message)| message.truncated)
        .map(|(sequence, message)| parts::PartPosition::after_first(*sequence, message))
        .collect::<Result<_, _>>()?;
    Ok(PageProjection {
        messages: messages.into_iter().map(|(_, message)| message).collect(),
        horizon,
        older_before,
        parts,
    })
}

fn visible_message(
    payload: serde_json::Value,
) -> Result<Option<AssistantHistoryMessage>, HostError> {
    visible_slice(payload, 0)
}

fn visible_slice(
    payload: serde_json::Value,
    mut offset: usize,
) -> Result<Option<AssistantHistoryMessage>, HostError> {
    match payload.get("type").and_then(serde_json::Value::as_str) {
        Some("user_message" | "assistant_message") => {}
        Some(_) => return Ok(None),
        None => return Err(history_unavailable()),
    }
    let item: TurnItem = serde_json::from_value(payload).map_err(|_| history_unavailable())?;
    let (id, role, content) = match item {
        TurnItem::UserMessage(message) => (message.id, AssistantHistoryRole::User, message.content),
        TurnItem::AssistantMessage(message) => {
            (message.id, AssistantHistoryRole::Assistant, message.content)
        }
        _ => return Err(history_unavailable()),
    };
    if id.as_str().len() > 128
        || !id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(history_unavailable());
    }
    let mut text = String::new();
    let mut truncated = false;
    let mut first = true;
    for part in content {
        let ContentPart::Text { text: part } = part else {
            continue;
        };
        if part.is_empty() {
            continue;
        }
        // A separator belongs to the projected text even when the previous
        // part was entirely skipped or the separator alone fills this slice.
        if (!first && !append_visible(&mut text, &mut offset, "\n")?)
            || !append_visible(&mut text, &mut offset, &part)?
        {
            truncated = true;
            break;
        }
        first = false;
    }
    Ok((!text.is_empty()).then_some(AssistantHistoryMessage {
        id,
        role,
        text,
        truncated,
    }))
}

// Skip and copy only complete UTF-8 characters. The return value indicates
// whether all of this piece fit in the requested slice.
fn append_visible(out: &mut String, skip: &mut usize, piece: &str) -> Result<bool, HostError> {
    if *skip >= piece.len() {
        *skip -= piece.len();
        return Ok(true);
    }
    let rest = piece.get(*skip..).ok_or(HostError::Revoked)?;
    *skip = 0;
    let mut end = rest.len().min(MAX_MESSAGE_BYTES - out.len());
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&rest[..end]);
    Ok(end == rest.len())
}

fn history_unavailable() -> HostError {
    HostError::Storage("personal UIA history unavailable".into())
}

#[cfg(test)]
mod tests {
    use harw_types::ThreadRef;
    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn item(
        session: &SessionId,
        sequence: u64,
        payload: serde_json::Value,
    ) -> Result<TranscriptRecord, harw_types::InvalidId> {
        Ok(TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str())?,
            sequence,
            recorded_at: Timestamp::UNIX_EPOCH,
            kind: RecordKind::Item,
            payload,
        })
    }

    fn user(id: &str, text: &str) -> serde_json::Value {
        json!({
            "type": "user_message",
            "id": id,
            "content": [{"type": "text", "text": text}],
            "file_context": "private attachment text"
        })
    }

    #[test]
    fn history_continues_its_visible_prefix_after_a_concurrent_append() -> TestResult {
        let session = SessionId::new();
        let initial = vec![
            item(&session, 0, user("first", "hello"))?,
            item(
                &session,
                1,
                json!({"type": "error", "detail": "internal trace"}),
            )?,
            item(
                &session,
                2,
                json!({
                    "type": "assistant_message",
                    "id": "reply",
                    "content": [{"type": "text", "text": "hello back"}],
                    "phase": "final_answer"
                }),
            )?,
            item(
                &session,
                3,
                json!({"type": "reasoning", "text": "hidden reasoning"}),
            )?,
        ];
        let latest = project(&session, initial.iter().cloned().map(Ok), None, 1)?;
        assert_eq!(latest.messages.len(), 1);
        assert!(latest.messages[0].role == AssistantHistoryRole::Assistant);
        assert_eq!(latest.messages[0].text, "hello back");
        let before = latest.older_before.ok_or("missing continuation")?;
        let cursor = Some((latest.horizon, before));

        let mut appended = initial;
        appended.push(item(&session, 4, user("late", "later"))?);
        let earlier = project(&session, appended.iter().cloned().map(Ok), cursor, 1)?;
        assert_eq!(earlier.messages.len(), 1);
        assert!(earlier.messages[0].role == AssistantHistoryRole::User);
        assert_eq!(earlier.messages[0].text, "hello");
        assert!(earlier.older_before.is_none());

        // Even a same-length hidden rewrite invalidates an older horizon.
        appended[1].payload = json!({"type": "error", "detail": "modified trace"});
        assert!(matches!(
            project(&session, appended.into_iter().map(Ok), cursor, 1),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn history_slices_preserve_exact_separators_and_utf8_boundaries() -> TestResult {
        for width in [
            MAX_MESSAGE_BYTES - 2,
            MAX_MESSAGE_BYTES - 1,
            MAX_MESSAGE_BYTES,
        ] {
            let first = "x".repeat(width);
            let second = "⚓".repeat(MAX_MESSAGE_BYTES / 3 + 1);
            let payload = json!({
                "type": "user_message", "id": "long",
                "content": [
                    {"type": "text", "text": first},
                    {"type": "image_url", "url": "private", "detail": null},
                    {"type": "text", "text": ""},
                    {"type": "text", "text": second}
                ],
                "file_context": "private"
            });
            let expected = format!("{first}\n{second}");
            let mut joined = String::new();
            while joined.len() < expected.len() {
                let piece = visible_slice(payload.clone(), joined.len())?.ok_or("missing text")?;
                assert!(!piece.text.is_empty() && piece.text.len() <= MAX_MESSAGE_BYTES);
                joined.push_str(&piece.text);
                assert_eq!(piece.truncated, joined.len() < expected.len());
            }
            assert_eq!(joined, expected);
            assert!(visible_slice(payload, joined.len())?.is_none());
        }
        assert!(matches!(
            visible_slice(user("boundary", "⚓"), 1),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn history_bounds_text_and_refuses_malformed_or_foreign_sources() -> TestResult {
        let large = format!("{}⚓", "x".repeat(MAX_MESSAGE_BYTES - 1));
        let message = visible_message(user("bounded", &large))?.ok_or("lost text")?;
        assert_eq!(message.text.len(), MAX_MESSAGE_BYTES - 1);
        assert!(message.truncated);

        let bad = user("with untrusted whitespace", "hello");
        assert!(visible_message(bad).is_err());
        assert!(visible_message(json!({"type": "user_message", "id": "missing-content"})).is_err());

        let session = SessionId::new();
        let foreign = SessionId::new();
        let rows = [Ok(item(&foreign, 0, user("foreign", "private"))?)];
        assert!(project(&session, rows, None, 1).is_err());
        Ok(())
    }
}
