//! Durable completion and exact read-only recovery for one Personal UIA send.

use std::{num::NonZeroU64, sync::Arc};

use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::{AssistantCapability, AssistantInstanceKey, AssistantInstanceRef},
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord};
use harw_types::{ContentDigest, ItemId, MessagePhase, SessionId, ThreadRef};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantAdmission, AssistantDeliveryGuard, AssistantTurnWriter, HostConnection,
    history::{MAX_TRANSCRIPT_BYTES, reader_permit},
    valid_item,
};
use crate::{ClientIdentity, HostError, uia_catalog::PersonalUiaRecord};

const MARKER: &str = "personal_uia_submit_complete";
const VERSION: u32 = 1;

/// Reconciliation state of the exact request, based on the canonical log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssistantSubmitStatus {
    /// There is no confirmed matching user record in the inspected snapshot.
    /// This does not resolve a send that could still be in flight.
    Unknown,
    /// The user record is durable, but a completed reply was not confirmed.
    UserCommitted { user_message: ItemId },
    /// The exact pair and its completion witness are durable.
    Completed {
        user_message: ItemId,
        assistant_message: ItemId,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    marker: String,
    version: u32,
    config_revision: NonZeroU64,
    user_sequence: u64,
    user_message: ItemId,
    assistant_message: ItemId,
    text_digest: ContentDigest,
}

struct MatchedUser {
    sequence: u64,
    text_digest: ContentDigest,
    last_assistant: Option<(u64, ItemId)>,
    completion: Option<Completion>,
}

struct Inspection {
    next: u64,
    matched: Option<MatchedUser>,
    current: bool,
}

struct AuthorizedStatus {
    status: AssistantSubmitStatus,
    admission: AssistantAdmission,
    binding: PersonalUiaRecord,
}

/// Preserve the established transcript identity across carrier reconnects.
/// The caller supplies only the request ID. Identity and assistant scope
/// must be obtained from authenticated host admission.
///
/// # Errors
/// Refuses malformed request IDs and incomplete or mismatched identities.
pub fn canonical_persistent_uia_user_message_id(
    instance: &AssistantInstanceKey,
    identity: &ClientIdentity,
    client_id: &ItemId,
) -> Result<ItemId, HostError> {
    let reject = || HostError::Protocol("invalid personal UIA message identity".into());
    if !valid_id(client_id, 96) || identity.tenant.as_ref() != Some(&instance.scope.tenant) {
        return Err(reject());
    }
    let device = identity.device.as_ref().ok_or_else(reject)?;
    let node = identity.authenticated_node.as_ref().ok_or_else(reject)?;
    let key = identity
        .authenticated_key_fingerprint
        .filter(|value| *value != [0; 32])
        .ok_or_else(reject)?;
    let scope = &instance.scope;
    let mut scoped = b"harw.personal-uia.user-message.v1\0".to_vec();
    for field in [
        scope.issuer.as_str().as_bytes(),
        &scope.issuer_key_fingerprint,
        scope.tenant.as_str().as_bytes(),
        scope.user_id.as_bytes(),
        instance.instance_id.as_str().as_bytes(),
        device.as_str().as_bytes(),
        node.as_str().as_bytes(),
        &key,
        client_id.as_str().as_bytes(),
    ] {
        scoped.extend_from_slice(&(field.len() as u64).to_be_bytes());
        scoped.extend_from_slice(field);
    }
    ItemId::try_from_str(format!("personal-{}", ContentDigest::of(&scoped))).map_err(|_| reject())
}

impl AssistantTurnWriter {
    /// Append the terminal witness after the trusted runtime reports completion.
    /// The exclusive writer's initial cursor, current head, actual user digest
    /// and final reply must corroborate the exact newly appended pair.
    ///
    /// # Errors
    /// Refuses a changed or unconfirmed transcript, pair, or writer authority.
    pub fn complete_foreground_receipt(
        &self,
        user: &ItemId,
        assistant: &ItemId,
        text_digest: ContentDigest,
    ) -> Result<(), HostError> {
        let session = &self.target.canonical_session;
        let mut head = self.head.lock().map_err(|_| invalid_receipt())?;
        let sequence = head.take().ok_or(HostError::Revoked)?;
        let next = sequence.checked_add(1).ok_or_else(invalid_receipt)?;
        let mut snapshot = self
            .connection
            .with_personal_send(&self.admission, &self.target, &self.mount, || {
                self.mount.horizon(session, sequence, MAX_TRANSCRIPT_BYTES)
            })?
            .ok_or_else(invalid_receipt)?;
        let inspection = inspect(session, user, snapshot.by_ref())?;
        let matched = inspection.matched.ok_or_else(invalid_receipt)?;
        if inspection.next != sequence
            || !inspection.current
            || matched.completion.is_some()
            || matched.sequence != self.target.expected_head.durable
            || matched.text_digest != text_digest
            || !matched
                .last_assistant
                .as_ref()
                .is_some_and(|(position, id)| {
                    id == assistant && position.checked_add(1) == Some(sequence)
                })
        {
            return Err(invalid_receipt());
        }
        let marker = Completion {
            marker: MARKER.to_owned(),
            version: VERSION,
            config_revision: self.target.config_revision,
            user_sequence: matched.sequence,
            user_message: user.clone(),
            assistant_message: assistant.clone(),
            text_digest,
        };
        let payload = serde_json::to_value(marker).map_err(|_| invalid_receipt())?;
        self.connection
            .with_personal_send(&self.admission, &self.target, &self.mount, || {
                self.mount.transcripts.append_after_snapshot(
                    &TranscriptRecord {
                        session_id: session.clone(),
                        thread: ThreadRef::try_from_str(session.as_str())
                            .map_err(|_| invalid_receipt())?,
                        sequence,
                        recorded_at: Timestamp::now(),
                        kind: RecordKind::Lifecycle,
                        payload,
                    },
                    Some(&snapshot),
                )?;
                Ok(())
            })?;
        *head = Some(next);
        Ok(())
    }
}

impl HostConnection {
    /// Inspect one request using current ReadConversation admission. No send
    /// proof is consumed and no turn is run. The dedicated carrier must also
    /// guard the actual response delivery.
    ///
    /// # Errors
    /// Refuses stale authorization, mismatched routing, and unconfirmed
    /// snapshots. A bounded snapshot without the exact user row is Unknown.
    pub async fn read_persistent_uia_submit_status(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        client_id: &ItemId,
    ) -> Result<AssistantSubmitStatus, HostError> {
        Ok(self
            .authorized_submit_status(expected, config_revision, client_id)
            .await?
            .status)
    }

    /// Inspect one request and bind delivery to the same reader admission and
    /// catalog record. The returned guard is required at the transport write.
    ///
    /// # Errors
    /// Refuses unconfirmed receipts, stale authority or a connection without
    /// an ordered Personal UIA delivery gate.
    pub async fn read_persistent_uia_submit_status_guarded(
        self: &Arc<Self>,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        client_id: &ItemId,
    ) -> Result<(AssistantSubmitStatus, AssistantDeliveryGuard), HostError> {
        let AuthorizedStatus {
            status,
            admission,
            binding,
        } = self
            .authorized_submit_status(expected, config_revision, client_id)
            .await?;
        let guard = self.persistent_uia_delivery_guard_for_read(admission, binding)?;
        Ok((status, guard))
    }

    async fn authorized_submit_status(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        client_id: &ItemId,
    ) -> Result<AuthorizedStatus, HostError> {
        let capability = AssistantCapability::ReadConversation;
        let admission = self
            .admit_persistent_uia(expected.key.instance_id.clone(), capability)
            .await?;
        if admission.instance() != expected {
            return Err(HostError::Revoked);
        }
        let user =
            canonical_persistent_uia_user_message_id(&expected.key, self.identity(), client_id)?;
        let reader = self
            .persistent_uia_authority(capability)?
            .writer
            .get()
            .cloned()
            .ok_or(HostError::Revoked)?;
        let instance = expected.clone();
        let permit = reader_permit()?;
        let (status, binding) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            reader.confirm_directory()?;
            let binding = reader
                .catalog
                .read_for_coordinator(&instance)?
                .ok_or(HostError::NotFound)?;
            if binding.config_revision != config_revision {
                return Err(HostError::Revoked);
            }
            let session = &binding.canonical_session;
            let status = match reader
                .transcripts
                .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
            {
                Ok(mut snapshot) => {
                    let inspection = inspect(session, &user, snapshot.by_ref())?;
                    if !reader
                        .transcripts
                        .confirm_snapshot_durable(session, &snapshot)?
                    {
                        return Err(not_current());
                    }
                    status_from_inspection(inspection, user, config_revision)?
                }
                Err(SessionStoreError::NotFound { .. }) => AssistantSubmitStatus::Unknown,
                Err(error) => return Err(error.into()),
            };
            reader.confirm_directory()?;
            if reader.catalog.read_for_coordinator(&instance)?.as_ref() != Some(&binding) {
                return Err(HostError::Revoked);
            }
            Ok::<_, HostError>((status, binding))
        })
        .await
        .map_err(|_| invalid_receipt())??;
        self.revalidate_persistent_uia(&admission).await?;
        Ok(AuthorizedStatus {
            status,
            admission,
            binding,
        })
    }
}

fn status_from_inspection(
    inspection: Inspection,
    user: ItemId,
    config_revision: NonZeroU64,
) -> Result<AssistantSubmitStatus, HostError> {
    match inspection.matched {
        None => Ok(AssistantSubmitStatus::Unknown),
        Some(MatchedUser {
            completion: None, ..
        }) => Ok(AssistantSubmitStatus::UserCommitted { user_message: user }),
        Some(MatchedUser {
            completion: Some(marker),
            ..
        }) => {
            if marker.config_revision != config_revision {
                return Err(HostError::Revoked);
            }
            Ok(AssistantSubmitStatus::Completed {
                user_message: marker.user_message,
                assistant_message: marker.assistant_message,
            })
        }
    }
}

fn inspect(
    session: &SessionId,
    user: &ItemId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
) -> Result<Inspection, HostError> {
    let mut inspected = Inspection {
        next: 0,
        matched: None,
        current: false,
    };
    for record in records {
        let record = record?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != inspected.next
        {
            return Err(invalid_receipt());
        }
        inspected.next = inspected.next.checked_add(1).ok_or_else(invalid_receipt)?;
        if record.kind == RecordKind::Lifecycle {
            let marker = decode_completion(&record)?;
            if &marker.user_message == user {
                if !inspected.current {
                    return Err(invalid_receipt());
                }
                let matched = inspected.matched.as_mut().ok_or_else(invalid_receipt)?;
                if matched.sequence != marker.user_sequence
                    || matched.text_digest != marker.text_digest
                    || !matched
                        .last_assistant
                        .as_ref()
                        .is_some_and(|(position, id)| {
                            id == &marker.assistant_message
                                && position.checked_add(1) == Some(record.sequence)
                        })
                {
                    return Err(invalid_receipt());
                }
                matched.completion = Some(marker);
            } else if inspected.current {
                return Err(invalid_receipt());
            }
            inspected.current = false;
        } else if record.kind == RecordKind::Item {
            let item: TurnItem =
                serde_json::from_value(record.payload).map_err(|_| invalid_receipt())?;
            if !valid_item(&item)
                || (item.id() == user && !matches!(&item, TurnItem::UserMessage(_)))
            {
                return Err(invalid_receipt());
            }
            match item {
                TurnItem::UserMessage(message) => {
                    inspected.current = &message.id == user;
                    if inspected.current {
                        let [ContentPart::Text { text }] = message.content.as_slice() else {
                            return Err(invalid_receipt());
                        };
                        if inspected.matched.is_some() {
                            return Err(invalid_receipt());
                        }
                        inspected.matched = Some(MatchedUser {
                            sequence: record.sequence,
                            text_digest: ContentDigest::of(text.as_bytes()),
                            last_assistant: None,
                            completion: None,
                        });
                    }
                }
                TurnItem::AssistantMessage(message) if inspected.current => {
                    let matched = inspected.matched.as_mut().ok_or_else(invalid_receipt)?;
                    if message.phase == Some(MessagePhase::FinalAnswer)
                        && message.content.iter().any(|part| {
                            matches!(part, ContentPart::Text { text } if !text.trim().is_empty())
                        })
                    {
                        matched.last_assistant = Some((record.sequence, message.id));
                    }
                }
                _ => {}
            }
        } else {
            return Err(invalid_receipt());
        }
    }
    Ok(inspected)
}

/// Recognize only the closed receipt Lifecycle grammar before excluding the
/// marker from model-readable conversation history.
pub(super) fn validate_lifecycle_record(record: &TranscriptRecord) -> Result<(), HostError> {
    decode_completion(record).map(|_| ())
}

fn decode_completion(record: &TranscriptRecord) -> Result<Completion, HostError> {
    let marker: Completion =
        serde_json::from_value(record.payload.clone()).map_err(|_| invalid_receipt())?;
    if record.kind != RecordKind::Lifecycle
        || marker.marker != MARKER
        || marker.version != VERSION
        || marker.user_message == marker.assistant_message
        || marker
            .user_sequence
            .checked_add(1)
            .is_none_or(|position| position >= record.sequence)
        || !valid_id(&marker.user_message, 128)
        || !valid_id(&marker.assistant_message, 128)
    {
        return Err(invalid_receipt());
    }
    Ok(marker)
}

fn valid_id(id: &ItemId, max_bytes: usize) -> bool {
    (1..=max_bytes).contains(&id.as_str().len())
        && id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn invalid_receipt() -> HostError {
    HostError::Storage("personal UIA submit status could not be verified".into())
}

fn not_current() -> HostError {
    HostError::Busy("personal UIA transcript changed during receipt lookup".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item_id(value: &str) -> Result<ItemId, HostError> {
        ItemId::try_from_str(value).map_err(|_| invalid_receipt())
    }

    fn record(
        session: &SessionId,
        sequence: u64,
        kind: RecordKind,
        payload: serde_json::Value,
    ) -> Result<TranscriptRecord, HostError> {
        Ok(TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str()).map_err(|_| invalid_receipt())?,
            sequence,
            recorded_at: Timestamp::UNIX_EPOCH,
            kind,
            payload,
        })
    }

    fn user_item(id: &ItemId) -> serde_json::Value {
        json!({"type": "user_message", "id": id, "content": [{"type": "text", "text": "hello"}]})
    }

    fn assistant_item(id: &ItemId) -> serde_json::Value {
        json!({
            "type": "assistant_message", "id": id, "phase": "final_answer",
            "content": [{"type": "text", "text": "welcome"}],
        })
    }

    fn scan(
        session: &SessionId,
        user: &ItemId,
        rows: &[TranscriptRecord],
    ) -> Result<AssistantSubmitStatus, HostError> {
        let inspection = inspect(session, user, rows.iter().cloned().map(Ok))?;
        status_from_inspection(inspection, user.clone(), NonZeroU64::MIN)
    }

    #[test]
    fn only_a_terminal_receipt_completes_the_exact_pair() -> Result<(), HostError> {
        let session = SessionId::new();
        let user = item_id("user-1")?;
        let reply = item_id("assistant-1")?;
        let text_digest = ContentDigest::of(b"hello");
        let user_row = record(&session, 0, RecordKind::Item, user_item(&user))?;
        let reply_row = record(&session, 1, RecordKind::Item, assistant_item(&reply))?;
        let completion = json!({
            "marker": MARKER, "version": VERSION, "config_revision": 1,
            "user_sequence": 0, "user_message": user, "assistant_message": reply, "text_digest": text_digest,
        });
        let completion_row = record(&session, 2, RecordKind::Lifecycle, completion.clone())?;

        assert_eq!(scan(&session, &user, &[])?, AssistantSubmitStatus::Unknown);
        for rows in [
            vec![user_row.clone()],
            vec![user_row.clone(), reply_row.clone()],
        ] {
            assert_eq!(
                scan(&session, &user, &rows)?,
                AssistantSubmitStatus::UserCommitted {
                    user_message: user.clone()
                }
            );
        }
        let rows = [user_row.clone(), reply_row.clone(), completion_row];
        assert_eq!(
            scan(&session, &user, &rows)?,
            AssistantSubmitStatus::Completed {
                user_message: user.clone(),
                assistant_message: reply.clone(),
            }
        );
        let unrelated = item_id("user-2")?;
        assert_eq!(
            scan(&session, &unrelated, &rows)?,
            AssistantSubmitStatus::Unknown
        );

        let mut wrong = completion;
        wrong["assistant_message"] = json!("assistant-2");
        let wrong_marker = record(&session, 2, RecordKind::Lifecycle, wrong)?;
        assert!(
            scan(
                &session,
                &user,
                &[user_row.clone(), reply_row.clone(), wrong_marker]
            )
            .is_err()
        );
        let replay = record(&session, 2, RecordKind::Item, user_item(&user))?;
        assert!(scan(&session, &user, &[user_row, reply_row, replay]).is_err());
        Ok(())
    }
}
