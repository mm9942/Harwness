//! Short, coordinator-only publication of an assistant-initiated conversation.
//! No request ID from a client, user turn, completion marker, or tool record.
//! The caller keeps its independent contact and disclosure guards through the
//! effect. This mount enforces the same audience, journal and epoch as chat.

use std::num::NonZeroU64;

use harw_protocol::{
    items::{AssistantMessageItem, ContentPart, TurnItem},
    uia::{
        AssistantCapability, AssistantInstanceRef, is_personal_interaction_item_id,
        personal_interaction_item_id,
    },
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptReader, TranscriptRecord};
use harw_types::{ContentDigest, ItemId, MessagePhase, SessionId, ThreadRef};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    SessionHost, WriterMount, encoded_bytes, history, receipt, transcript_full, valid_item,
};
use crate::{HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord};

const MAX_OPENING_BYTES: usize = 1024;

/// Trusted inputs selected by the local coordinator, never a transport DTO.
pub struct AssistantInteractionCheck<'a> {
    pub instance: &'a AssistantInstanceRef,
    pub record: &'a PersonalUiaRecord,
    pub member: &'a VerifiedUserMembership,
    pub grant_revision: NonZeroU64,
    pub grant_expiry: Timestamp,
    /// Stable source identity across policy changes and coordinator restarts.
    pub occurrence: ContentDigest,
}

impl AssistantInteractionCheck<'_> {
    // A stable event survives restart for reconciliation. In contrast, the
    // ability to publish against an observed prefix ends at any authority change.
    fn admission(&self) -> Result<ContentDigest, HostError> {
        let binding = serde_json::to_vec(&(
            "harw.personal-uia.assistant-opening-admission/v1",
            self.instance,
            self.record,
            &self.member.device,
            &self.member.node,
            self.member.key_fingerprint,
            self.member.issued_revision,
            self.grant_revision,
            self.grant_expiry,
            self.occurrence,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(ContentDigest::of(&binding))
    }
}

/// Opaque journal prefix. Contains no conversation or provider content.
#[derive(Clone, PartialEq, Eq)]
pub struct AssistantInteractionHorizon {
    prefix: history::HistoryHorizon,
    admission: ContentDigest,
    event: ItemId,
    open_turn: bool,
    unanswered: bool,
    pub last_activity: Option<Timestamp>,
    pub receipt: Option<AssistantInteractionReceipt>,
}

impl AssistantInteractionHorizon {
    /// Silence and an unfinished foreground turn both preclude another opening.
    #[must_use]
    pub fn available(&self) -> bool {
        !self.open_turn && !self.unanswered && self.receipt.is_none()
    }
}

/// A pointer into the single canonical transcript. No duplicate message body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInteractionReceipt {
    pub id: ItemId,
    pub sequence: u64,
    pub recorded_at: Timestamp,
    pub text_digest: ContentDigest,
}

impl AssistantInteractionReceipt {
    /// Resolve the single stable event for this exact canonical destination.
    ///
    /// # Errors
    /// Rejects records that cannot be represented as a canonical event.
    pub fn event_id(
        record: &PersonalUiaRecord,
        occurrence: ContentDigest,
    ) -> Result<ItemId, HostError> {
        event_id(record, occurrence)
    }

    /// Recover a receipt from an independently authorized reader's bounded
    /// snapshot. This does not grant authority to append or reissue a request.
    /// The caller must confirm the same snapshot durable before using a result.
    ///
    /// # Errors
    /// Rejects incomplete, ambiguous or malformed personal conversation rows.
    pub fn recover(
        record: &PersonalUiaRecord,
        occurrence: ContentDigest,
        snapshot: &mut TranscriptReader,
    ) -> Result<Option<Self>, HostError> {
        let event = event_id(record, occurrence)?;
        Ok(project(&record.canonical_session, event, occurrence, snapshot)?.receipt)
    }
}

impl SessionHost {
    /// Inspect only the bounded journal position, suppression indicators and
    /// any exact durable receipt. No model or client connection is required.
    ///
    /// # Errors
    /// Rejects stale authority, an active writer or an unverifiable journal.
    pub fn inspect_persistent_uia_interaction(
        &self,
        check: &AssistantInteractionCheck<'_>,
    ) -> Result<AssistantInteractionHorizon, HostError> {
        self.with_interaction_mount(check, |mount, session, event| {
            let _claim = mount.claim(session)?;
            let (current, _) = inspect(mount, session, event, check.admission()?)?;
            Ok(current)
        })
    }

    /// Commit one ordinary final assistant item. The short claim never spans
    /// model I/O. A concurrent user turn invalidates the entire original prefix.
    ///
    /// # Errors
    /// Refuses stale grants, changed history, duplicate causes and late writes.
    /// On any uncertain I/O result, reconcile the same occurrence by inspection.
    pub fn publish_persistent_uia_interaction(
        &self,
        check: &AssistantInteractionCheck<'_>,
        expected: &AssistantInteractionHorizon,
        text: &str,
        deadline: Timestamp,
    ) -> Result<AssistantInteractionReceipt, HostError> {
        if !expected.available() || !valid_text(text) {
            return Err(HostError::Revoked);
        }
        let deadline = deadline.min(check.grant_expiry);
        self.with_interaction_mount(check, |mount, session, event| {
            let _claim = mount.claim(session)?;
            let (current, snapshot) = inspect(mount, session, event, check.admission()?)?;
            if &current != expected {
                return Err(HostError::Revoked);
            }
            let receipt = AssistantInteractionReceipt {
                id: current.event,
                sequence: current.prefix.head,
                recorded_at: Timestamp::now(),
                text_digest: ContentDigest::of(text.as_bytes()),
            };
            let record = opening_record(session, &receipt, text)?;
            let remaining = history::MAX_TRANSCRIPT_BYTES
                .checked_sub(encoded_bytes(&record)?)
                .ok_or_else(transcript_full)?;
            if harw_session_store::head(&mount.transcripts, session)?.len > remaining {
                return Err(transcript_full());
            }
            mount.confirm_directory()?;
            mount.transcripts.append_after_snapshot_with_deadline(
                &record,
                snapshot.as_ref(),
                Some(deadline),
            )?;
            Ok(receipt)
        })
    }

    fn with_interaction_mount<T>(
        &self,
        check: &AssistantInteractionCheck<'_>,
        effect: impl FnOnce(&WriterMount, &SessionId, ItemId) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let authority = self.inner.persistent_uia.get().ok_or(HostError::Revoked)?;
        let instance = check.instance;
        let record = check.record;
        if !record.is_active()
            || !record.lifecycle.visible_at(instance.coordinator.epoch)
            || authority.coordinator != instance.coordinator
            || authority.scope_for(check.member) != instance.key.scope
            || record.instance != instance.key
            || record.coordinator_node != instance.coordinator.node
            || record.coordinator_key != instance.coordinator.key_fingerprint
            || authority.presentation.get().is_none()
        {
            return Err(HostError::Revoked);
        }
        let mount = authority.writer_for(instance).ok_or(HostError::Revoked)?;
        let session = &record.canonical_session;
        let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let mut operation = Some(effect);
        let mut result = None;
        // A shared delivery guard requires both read and send. It excludes
        // revocation without upgrading the caller's independent memory locks.
        authority.grants.with_current_delivery(
            instance,
            check.member,
            check.grant_revision,
            check.grant_expiry,
            AssistantCapability::SendMessage,
            &mut || {
                self.with_live_catalog_epoch(instance.coordinator.epoch, || {
                    mount.confirm_directory()?;
                    mount.catalog.with_current_turn(
                        instance,
                        record.config_revision,
                        session,
                        &record.definition,
                        route,
                        || {
                            if Timestamp::now() >= check.grant_expiry {
                                return Err(HostError::Revoked);
                            }
                            let action = operation.take().ok_or(HostError::Revoked)?;
                            let event = event_id(record, check.occurrence)?;
                            result = Some(action(mount, session, event)?);
                            Ok(())
                        },
                    )
                })
                .ok_or(HostError::Revoked)?
            },
        )?;
        result.ok_or(HostError::Revoked)
    }
}

fn event_id(record: &PersonalUiaRecord, occurrence: ContentDigest) -> Result<ItemId, HostError> {
    let source = serde_json::to_vec(&(
        "harw.personal-uia.assistant-opening/v1",
        &record.instance,
        &record.canonical_session,
        occurrence,
    ))
    .map_err(|_| HostError::Revoked)?;
    personal_interaction_item_id(ContentDigest::of(&source)).map_err(|_| HostError::Revoked)
}

fn valid_text(text: &str) -> bool {
    !text.is_empty() && text.trim() == text && text.len() <= MAX_OPENING_BYTES
        && !text.chars().any(|ch| ch.is_control() || matches!(ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'))
}

fn opening_record(
    session: &SessionId,
    receipt: &AssistantInteractionReceipt,
    text: &str,
) -> Result<TranscriptRecord, HostError> {
    let item = TurnItem::AssistantMessage(AssistantMessageItem {
        id: receipt.id.clone(),
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
    });
    Ok(TranscriptRecord {
        session_id: session.clone(),
        thread: ThreadRef::try_from_str(session.as_str()).map_err(|_| HostError::Revoked)?,
        sequence: receipt.sequence,
        recorded_at: receipt.recorded_at,
        kind: RecordKind::Item,
        payload: serde_json::to_value(item).map_err(|_| HostError::Revoked)?,
    })
}

fn inspect(
    mount: &WriterMount,
    session: &SessionId,
    event: ItemId,
    admission: ContentDigest,
) -> Result<(AssistantInteractionHorizon, Option<TranscriptReader>), HostError> {
    let head = harw_session_store::head(&mount.transcripts, session)?;
    let mut snapshot = mount.horizon(session, head.next_sequence, history::MAX_TRANSCRIPT_BYTES)?;
    let current = project(
        session,
        event,
        admission,
        snapshot.as_mut().into_iter().flatten(),
    )?;
    if head.next_sequence != current.prefix.head {
        return Err(HostError::Revoked);
    }
    if let Some(reader) = &snapshot {
        let exact = if current.receipt.is_some() {
            mount
                .transcripts
                .confirm_snapshot_durable(session, reader)?
        } else {
            mount.transcripts.snapshot_is_current(session, reader)?
        };
        if !exact {
            return Err(HostError::Revoked);
        }
    }
    Ok((current, snapshot))
}

// Only an actual later user item can clear an unanswered opening. A system
// event, read receipt, model change or opt-in revision never counts as a reply.
fn project(
    session: &SessionId,
    event: ItemId,
    admission: ContentDigest,
    rows: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
) -> Result<AssistantInteractionHorizon, HostError> {
    let mut open_turn = false;
    let mut unanswered = false;
    let mut receipt = None;
    let mut last_activity = None;
    let prefix = history::scan_horizon(session, rows, None, |row| {
        last_activity = Some(row.recorded_at);
        if row.kind == RecordKind::Lifecycle {
            receipt::validate_lifecycle_record(&row)?;
            open_turn = false;
            return Ok(());
        }
        if row.kind != RecordKind::Item {
            return Err(HostError::Revoked);
        }
        let item: TurnItem = serde_json::from_value(row.payload).map_err(|_| HostError::Revoked)?;
        if !valid_item(&item) {
            return Err(HostError::Revoked);
        }
        if is_personal_interaction_item_id(item.id()) {
            if open_turn || unanswered {
                return Err(HostError::Revoked);
            }
            let TurnItem::AssistantMessage(assistant) = item else {
                return Err(HostError::Revoked);
            };
            let [ContentPart::Text { text }] = assistant.content.as_slice() else {
                return Err(HostError::Revoked);
            };
            if assistant.phase != Some(MessagePhase::FinalAnswer) || !valid_text(text) {
                return Err(HostError::Revoked);
            }
            if assistant.id == event {
                if receipt.is_some() {
                    return Err(HostError::Revoked);
                }
                receipt = Some(AssistantInteractionReceipt {
                    id: assistant.id,
                    sequence: row.sequence,
                    recorded_at: row.recorded_at,
                    text_digest: ContentDigest::of(text.as_bytes()),
                });
            }
            unanswered = true;
        } else {
            if matches!(item, TurnItem::UserMessage(_)) {
                unanswered = false;
            }
            open_turn = true;
        }
        Ok(())
    })?;
    Ok(AssistantInteractionHorizon {
        prefix,
        admission,
        event,
        open_turn,
        unanswered,
        last_activity,
        receipt,
    })
}
