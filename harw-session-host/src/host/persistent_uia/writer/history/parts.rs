//! Continue one visible message under the page's original read authority.

use std::sync::Arc;

use harw_protocol::uia::{
    AssistantCapability, AssistantHistoryPart, AssistantHistoryPartRequest,
    AssistantHistoryRole as WireRole,
};
use harw_session_store::RecordKind;
use harw_types::ItemId;

use super::{
    AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRole, AssistantSubmitHorizon,
    HostConnection, HostError, WriterMount, MAX_TRANSCRIPT_BYTES, history_unavailable,
    reader_permit, scan_horizon, unavailable, visible_slice,
};

fn wire_role(role: AssistantHistoryRole) -> WireRole {
    match role {
        AssistantHistoryRole::User => WireRole::User,
        AssistantHistoryRole::Assistant => WireRole::Assistant,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PartPosition {
    // Only the host knows the record sequence. The wire offset counts bytes
    // of visible text, including separators between nonempty text parts.
    sequence: u64,
    item_id: ItemId,
    role: WireRole,
    offset: u32,
}

impl PartPosition {
    pub(super) fn after_first(
        sequence: u64,
        message: &AssistantHistoryMessage,
    ) -> Result<Self, HostError> {
        Ok(Self {
            sequence,
            item_id: message.id.clone(),
            role: wire_role(message.role),
            offset: u32::try_from(message.text.len()).map_err(|_| history_unavailable())?,
        })
    }
}

/// Host-only continuation. Keep it on the connection that received the page.
#[derive(Clone)]
pub struct AssistantHistoryPartCursor {
    proof: Arc<AssistantSubmitHorizon>,
    position: PartPosition,
}

impl AssistantHistoryPage {
    /// One continuation per truncated message, in visible page order.
    #[must_use]
    pub fn part_cursors(&self) -> Vec<AssistantHistoryPartCursor> {
        if self.parts.is_empty() {
            return Vec::new();
        }
        let proof = Arc::new(AssistantSubmitHorizon {
            history_only: true,
            ..self.delivery.clone()
        });
        self.parts
            .iter()
            .cloned()
            .map(|position| AssistantHistoryPartCursor {
                proof: Arc::clone(&proof),
                position,
            })
            .collect()
    }
}

impl AssistantHistoryPartCursor {
    /// Select only the exact next slice. Authorization is checked at read time.
    #[must_use]
    pub fn matches(&self, request: &AssistantHistoryPartRequest) -> bool {
        self.proof.instance().key.instance_id == request.instance_id
            && self.proof.binding.config_revision == request.config_revision
            && self.position.item_id == request.item_id
            && self.position.role == request.role
            && self.position.offset == request.offset
    }

    fn project(&self, mount: &WriterMount) -> Result<AssistantHistoryPartPage, HostError> {
        mount.confirm_directory()?;
        let instance = self.proof.instance();
        let binding = &self.proof.binding;
        if mount.catalog.read_for_coordinator(instance)?.as_ref() != Some(binding) {
            return Err(HostError::Revoked);
        }
        let session = &binding.canonical_session;
        let snapshot = mount
            .transcripts
            .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
            .map_err(|_| history_unavailable())?;
        let mut selected = None;
        let position = &self.position;
        scan_horizon(session, snapshot, Some(self.proof.horizon), |record| {
            if record.kind != RecordKind::Item {
                return Ok(());
            }
            if record.sequence != position.sequence {
                // Refuse ambiguous visible IDs within the original horizon.
                if matches!(
                    record
                        .payload
                        .get("type")
                        .and_then(serde_json::Value::as_str),
                    Some("user_message" | "assistant_message")
                ) && record.payload.get("id").and_then(serde_json::Value::as_str)
                    == Some(position.item_id.as_str())
                {
                    return Err(HostError::Revoked);
                }
                return Ok(());
            }
            let offset = usize::try_from(position.offset).map_err(|_| HostError::Revoked)?;
            selected = visible_slice(record.payload, offset)?.filter(|message| {
                message.id == position.item_id && wire_role(message.role) == position.role
            });
            Ok(())
        })?;
        let message = selected.ok_or(HostError::Revoked)?;
        let next = if message.truncated {
            let bytes = u32::try_from(message.text.len()).map_err(|_| history_unavailable())?;
            let offset = position
                .offset
                .checked_add(bytes)
                .ok_or_else(history_unavailable)?;
            Some(Self {
                proof: Arc::clone(&self.proof),
                position: PartPosition {
                    offset,
                    ..position.clone()
                },
            })
        } else {
            None
        };
        let part = AssistantHistoryPart {
            instance: instance.clone(),
            config_revision: binding.config_revision,
            item_id: message.id,
            role: position.role,
            offset: position.offset,
            text: message.text,
            has_more: next.is_some(),
        };
        part.validate().map_err(|_| history_unavailable())?;
        mount.confirm_directory()?;
        mount.catalog.with_current_delivery(instance, binding, || {
            Ok(AssistantHistoryPartPage {
                part,
                next,
                cursor: self.clone(),
            })
        })
    }
}

/// One bounded text slice and, if necessary, its host-only continuation.
pub struct AssistantHistoryPartPage {
    pub part: AssistantHistoryPart,
    pub next: Option<AssistantHistoryPartCursor>,
    cursor: AssistantHistoryPartCursor,
}

impl AssistantHistoryPartPage {
    /// For an AssistantDeliveryScope::History delivery guard only.
    #[must_use]
    pub fn submit_horizon(&self) -> AssistantSubmitHorizon {
        self.cursor.proof.as_ref().clone()
    }
}

impl HostConnection {
    /// Resume a visible message without acquiring a writer or advancing history.
    pub async fn read_persistent_uia_history_part(
        &self,
        cursor: &AssistantHistoryPartCursor,
    ) -> Result<AssistantHistoryPartPage, HostError> {
        self.revalidate_persistent_uia(&cursor.proof.admission)
            .await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(cursor.proof.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let permit = reader_permit()?;
        let issued = cursor.clone();
        let page = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            issued.project(&mount)
        })
        .await
        .map_err(|_| history_unavailable())??;
        self.revalidate_persistent_uia(&cursor.proof.admission)
            .await?;
        Ok(page)
    }

    /// Check the exact projection and its authority again before delivery.
    pub async fn revalidate_persistent_uia_history_part(
        &self,
        page: &AssistantHistoryPartPage,
    ) -> Result<(), HostError> {
        let checked = self.read_persistent_uia_history_part(&page.cursor).await?;
        let same_next = match (&page.next, &checked.next) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(&a.proof, &b.proof) && a.position == b.position,
            _ => false,
        };
        if !same_next || page.part != checked.part {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}
