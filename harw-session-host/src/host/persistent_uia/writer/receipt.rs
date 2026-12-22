//! Durable completion and exact read-only recovery for one Personal UIA send.

use std::{num::NonZeroU64, sync::Arc};

use harw_protocol::{
    items::{AssistantMessageItem, ContentPart, TurnItem},
    uia::{
        AssistantCapability, AssistantInstanceKey, AssistantInstanceRef, personal_author_item_id,
    },
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord};
use harw_types::{
    ContentDigest, DeviceId, ItemId, MessagePhase, NodeId, SessionId, TenantId, ThreadRef,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantAdmission, AssistantDeliveryGuard, AssistantTurnWriter, HostConnection, WriterHead,
    encoded_bytes,
    history::{MAX_TRANSCRIPT_BYTES, reader_permit},
    transcript_full, valid_item,
};
use crate::{ClientIdentity, HostError, uia_catalog::PersonalUiaRecord};

mod local;
pub use local::{
    CompletedPersonalUiaReceipt, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};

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
    canonical_device_message_id(
        instance,
        identity
            .tenant
            .as_ref()
            .ok_or_else(invalid_message_identity)?,
        identity
            .device
            .as_ref()
            .ok_or_else(invalid_message_identity)?,
        identity
            .authenticated_node
            .as_ref()
            .ok_or_else(invalid_message_identity)?,
        identity
            .authenticated_key_fingerprint
            .ok_or_else(invalid_message_identity)?,
        client_id,
    )
}

fn canonical_device_message_id(
    instance: &AssistantInstanceKey,
    tenant: &TenantId,
    device: &DeviceId,
    node: &NodeId,
    key: [u8; 32],
    client_id: &ItemId,
) -> Result<ItemId, HostError> {
    if !valid_id(client_id, 96) || tenant != &instance.scope.tenant || key == [0; 32] {
        return Err(invalid_message_identity());
    }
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
    personal_author_item_id(ContentDigest::of(&scoped)).map_err(|_| invalid_message_identity())
}

fn invalid_message_identity() -> HostError {
    HostError::Protocol("invalid personal UIA message identity".into())
}

impl AssistantTurnWriter {
    fn completion_record(
        &self,
        user: &ItemId,
        assistant: &ItemId,
        text_digest: ContentDigest,
        sequence: u64,
        recorded_at: Timestamp,
    ) -> Result<TranscriptRecord, HostError> {
        let session = &self.target.canonical_session;
        let marker = Completion {
            marker: MARKER.to_owned(),
            version: VERSION,
            config_revision: self.target.config_revision,
            user_sequence: self.target.expected_head.durable,
            user_message: user.clone(),
            assistant_message: assistant.clone(),
            text_digest,
        };
        Ok(TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str()).map_err(|_| invalid_receipt())?,
            sequence,
            recorded_at,
            kind: RecordKind::Lifecycle,
            payload: serde_json::to_value(marker).map_err(|_| invalid_receipt())?,
        })
    }

    // Before admitting a question leave room for a one-byte final reply and
    // its witness. Once the actual reply is available, budget that exact pair.
    // These synthetic records are used only for sizing. Digests have fixed
    // width and the timestamp includes all nine fractional digits.
    pub(super) fn completion_reserve(
        &self,
        item: &TurnItem,
        next: &WriterHead,
    ) -> Result<u64, HostError> {
        let Some(user) = &next.user else {
            return Ok(0);
        };
        let (assistant, bytes, sequence) = match item {
            TurnItem::UserMessage(_) => {
                let session = &self.target.canonical_session;
                // Match the width of the UUID generated by push_assistant_text.
                let id = ItemId::try_from_str("00000000-0000-4000-8000-000000000000")
                    .map_err(|_| invalid_receipt())?;
                let reply = TurnItem::AssistantMessage(AssistantMessageItem {
                    id: id.clone(),
                    content: vec![ContentPart::Text { text: ".".into() }],
                    phase: Some(MessagePhase::FinalAnswer),
                });
                let minimum = TranscriptRecord {
                    session_id: session.clone(),
                    thread: ThreadRef::try_from_str(session.as_str())
                        .map_err(|_| invalid_receipt())?,
                    sequence: next.sequence,
                    recorded_at: Timestamp::MAX,
                    kind: RecordKind::Item,
                    payload: serde_json::to_value(reply).map_err(|_| invalid_receipt())?,
                };
                let sequence = next.sequence.checked_add(1).ok_or_else(transcript_full)?;
                (id, encoded_bytes(&minimum)?, sequence)
            }
            TurnItem::AssistantMessage(reply) if reply.phase == Some(MessagePhase::FinalAnswer) => {
                (reply.id.clone(), 0, next.sequence)
            }
            _ => return Ok(0),
        };
        let marker = self.completion_record(
            user,
            &assistant,
            ContentDigest::of(b""),
            sequence,
            Timestamp::MAX,
        )?;
        bytes
            .checked_add(encoded_bytes(&marker)?)
            .ok_or_else(transcript_full)
    }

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
        let mut current = head.take().ok_or(HostError::Revoked)?;
        let sequence = current.sequence;
        current.sequence = sequence.checked_add(1).ok_or_else(invalid_receipt)?;
        let record =
            self.completion_record(user, assistant, text_digest, sequence, Timestamp::now())?;
        let mut snapshot = self
            .with_current_send(|| self.mount.append_horizon(&record, 0))?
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
        self.with_current_send(|| {
            self.mount
                .transcripts
                .append_after_snapshot(&record, Some(&snapshot))?;
            Ok(())
        })?;
        current.user = None;
        *head = Some(current);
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
            .authorized_submit_status(expected, config_revision, client_id, None)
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
        historical_digest: Option<ContentDigest>,
    ) -> Result<(AssistantSubmitStatus, AssistantDeliveryGuard), HostError> {
        let AuthorizedStatus {
            status,
            admission,
            binding,
        } = self
            .authorized_submit_status(expected, config_revision, client_id, historical_digest)
            .await?;
        let guard = self.persistent_uia_delivery_guard_for_read(admission, binding)?;
        Ok((status, guard))
    }

    async fn authorized_submit_status(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        client_id: &ItemId,
        historical_digest: Option<ContentDigest>,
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
            .writer_for(expected)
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
                    match historical_digest {
                        Some(digest) => {
                            historical_status(inspection, user, config_revision, digest)?
                        }
                        None => status_from_inspection(inspection, user, config_revision)?,
                    }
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

fn historical_status(
    inspection: Inspection,
    user: ItemId,
    config_revision: NonZeroU64,
    digest: ContentDigest,
) -> Result<AssistantSubmitStatus, HostError> {
    let Some(matched) = inspection.matched.as_ref() else {
        return Ok(AssistantSubmitStatus::Unknown);
    };
    if matched.text_digest != digest {
        return Err(HostError::NotFound);
    }
    // A standalone UserMessage does not attest the original configuration.
    if matched.completion.is_none() {
        return Ok(AssistantSubmitStatus::Unknown);
    }
    status_from_inspection(inspection, user, config_revision)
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
        let historical = |rows: &[TranscriptRecord], digest, revision| {
            let inspection = inspect(&session, &user, rows.iter().cloned().map(Ok))?;
            historical_status(inspection, user.clone(), revision, digest)
        };
        let revision = NonZeroU64::MIN;
        assert_eq!(
            historical(&rows, text_digest, revision)?,
            AssistantSubmitStatus::Completed {
                user_message: user.clone(),
                assistant_message: reply.clone(),
            }
        );
        assert_eq!(
            historical(&rows[..2], text_digest, revision)?,
            AssistantSubmitStatus::Unknown,
        );
        assert!(historical(&rows, ContentDigest::of(b"wrong submitted bytes"), revision).is_err());
        assert!(historical(&rows, text_digest, revision.saturating_add(1)).is_err());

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

    #[test]
    fn local_receipt_fences_exact_owner_request_text_and_current_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

        use harw_protocol::uia::{AssistantInstanceId, AssistantScope, DefinitionRef};
        use harw_session_store::TranscriptStore;

        use crate::{membership::VerifiedUserMembership, uia_catalog::PersonalUiaCatalog};

        let private_temp = || {
            tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir()
        };
        let catalog_root = private_temp()?;
        let transcript_root = private_temp()?;
        let catalog = PersonalUiaCatalog::open(catalog_root.path())?;
        let transcripts = TranscriptStore::new(transcript_root.path());
        let owner = VerifiedUserMembership {
            user_id: "owner-user".into(),
            tenant: TenantId::try_from_str("example-tenant")?,
            device: DeviceId::try_from_str("owner-device")?,
            node: NodeId::try_from_str("owner-client")?,
            key_fingerprint: [5; 32],
            issued_revision: 3,
        };
        let coordinator = NodeId::try_from_str("private-coordinator")?;
        let instance = AssistantInstanceKey {
            scope: AssistantScope {
                issuer: coordinator.clone(),
                issuer_key_fingerprint: [8; 32],
                tenant: owner.tenant.clone(),
                user_id: owner.user_id.clone(),
            },
            instance_id: AssistantInstanceId::parse("fixture-assistant")?,
        };
        let first = NonZeroU64::MIN;
        let session = SessionId::new();
        let binding = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance,
            coordinator_node: coordinator,
            coordinator_key: [8; 32],
            canonical_session: session.clone(),
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: first,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: first,
            model_route: None,
        };
        catalog.compare_and_set(None, &binding)?;

        let client_id = item_id("request-42")?;
        let user = canonical_device_message_id(
            &binding.instance,
            &owner.tenant,
            &owner.device,
            &owner.node,
            owner.key_fingerprint,
            &client_id,
        )?;
        let reply = item_id("assistant-42")?;
        let text_digest = ContentDigest::of(b"hello");
        let request = PersonalUiaReceiptRequest {
            client_request_id: &client_id,
            user_message: &user,
            assistant_message: &reply,
            text_digest,
        };
        let read = |binding, owner, request| {
            read_persistent_uia_completed_receipt(&catalog, binding, &transcripts, owner, request)
        };
        transcripts.append(&record(&session, 0, RecordKind::Item, user_item(&user))?)?;
        transcripts.append(&record(
            &session,
            1,
            RecordKind::Item,
            assistant_item(&reply),
        )?)?;
        assert!(matches!(
            read(&binding, &owner, request),
            Err(HostError::NotFound)
        ));
        transcripts.append(&record(&session, 2, RecordKind::Lifecycle, json!({
            "marker": MARKER, "version": VERSION, "config_revision": first,
            "user_sequence": 0, "user_message": user, "assistant_message": reply, "text_digest": text_digest,
        }))?)?;

        let witness = read(&binding, &owner, request)?.witness_digest();
        assert_eq!(read(&binding, &owner, request)?.witness_digest(), witness);
        let foreign_device = VerifiedUserMembership {
            key_fingerprint: [6; 32],
            ..owner.clone()
        };
        let wrong_id = item_id("request-foreign")?;
        let wrong_assistant = item_id("assistant-foreign")?;
        for (member, received) in [
            (&foreign_device, request),
            (
                &owner,
                PersonalUiaReceiptRequest {
                    client_request_id: &wrong_id,
                    ..request
                },
            ),
            (
                &owner,
                PersonalUiaReceiptRequest {
                    assistant_message: &wrong_assistant,
                    ..request
                },
            ),
            (
                &owner,
                PersonalUiaReceiptRequest {
                    text_digest: ContentDigest::of(b"changed"),
                    ..request
                },
            ),
        ] {
            assert!(matches!(
                read(&binding, member, received),
                Err(HostError::Revoked)
            ));
        }

        let revised = PersonalUiaRecord {
            config_revision: first.checked_add(1).ok_or("revision overflow")?,
            ..binding.clone()
        };
        catalog.compare_and_set(Some(first), &revised)?;
        assert!(matches!(
            read(&binding, &owner, request),
            Err(HostError::Revoked)
        ));
        assert!(matches!(
            read(&revised, &owner, request),
            Err(HostError::Revoked)
        ));
        Ok(())
    }
}
