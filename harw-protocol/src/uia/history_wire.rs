//! Read-only personal transcript projection for the dedicated Assistant carrier.

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU64},
};

use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

use super::submit_wire::valid_item;
use super::{AssistantInstanceId, AssistantInstanceRef, AssistantSubmitProof, UiaProtocolError};

pub const MAX_ASSISTANT_HISTORY_PAGE_MESSAGES: u16 = 8;
pub const MAX_ASSISTANT_HISTORY_TEXT_BYTES: usize = 16 * 1024;
/// Includes the response envelope and worst-case JSON escaping of a full page.
pub const MAX_ASSISTANT_HISTORY_MESSAGE_BYTES: usize = 1024 * 1024;

/// Opaque continuation valid only on the carrier that issued it.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantHistoryToken(ContentDigest);

impl AssistantHistoryToken {
    /// Wrap an opaque token value issued by the server.
    #[must_use]
    pub const fn from_opaque_digest(value: ContentDigest) -> Self {
        Self(value)
    }
}

/// Select one authorized instance and an exact observed configuration revision.
/// The host derives membership and storage scope independently.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<AssistantHistoryToken>,
    pub limit: NonZeroU16,
}

impl AssistantHistoryRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.limit.get() > MAX_ASSISTANT_HISTORY_PAGE_MESSAGES {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }
}

/// One bounded page in chronological display order. With no continuation
/// the first request returns the newest visible messages.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryPage {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub messages: Vec<AssistantHistoryMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<AssistantHistoryToken>,
    /// Only present for the newest page on a carrier that negotiated submit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_proof: Option<AssistantSubmitProof>,
}

/// The transcript's original capture time, with its stored precision.
pub type AssistantHistoryRecordedAt = jiff::Timestamp;

/// Returned only after negotiating assistant.history.recorded_at.v1. Keep the
/// original history record and page shapes unchanged for strict older peers.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantObservedHistoryPage {
    pub page: AssistantHistoryPage,
    pub observations: Vec<AssistantRecordedItem>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRecordedItem {
    pub id: ItemId,
    pub recorded_at: AssistantHistoryRecordedAt,
}

impl AssistantObservedHistoryPage {
    /// Transcript order is authoritative even when a host's clock moves back.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.page.validate()?;
        if self.observations.len() != self.page.messages.len()
            || self
                .observations
                .iter()
                .zip(&self.page.messages)
                .any(|(record, message)| record.id != message.id)
        {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }
}

impl AssistantHistoryPage {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if self.messages.len() > usize::from(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
            || (self.messages.is_empty() && self.next.is_some())
        {
            return Err(UiaProtocolError::Page);
        }
        let mut ids = HashSet::with_capacity(self.messages.len());
        for message in &self.messages {
            let id = message.id.as_str();
            if !valid_item(&message.id)
                || message.text.is_empty()
                || message.text.len() > MAX_ASSISTANT_HISTORY_TEXT_BYTES
                || !ids.insert(id)
            {
                return Err(UiaProtocolError::Page);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantHistoryRole {
    User,
    Assistant,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryMessage {
    pub id: ItemId,
    pub role: AssistantHistoryRole,
    pub text: String,
    pub truncated: bool,
}

// A maximal UTF-8 prefix can stop immediately before a four-byte scalar.
// The wire position counts only the bytes the user can see in *one* item.
// No selector here can be interpreted as a transcript offset or a grant.
const MIN_NONFINAL_BYTES: usize = MAX_ASSISTANT_HISTORY_TEXT_BYTES - 3;
const MAX_VISIBLE_BYTES: usize = 16 * 1024 * 1024;

fn visible_offset(offset: u32) -> Result<usize, UiaProtocolError> {
    let count = usize::try_from(offset).map_err(|_| UiaProtocolError::Page)?;
    if !(MIN_NONFINAL_BYTES..MAX_VISIBLE_BYTES).contains(&count) {
        return Err(UiaProtocolError::Page);
    }
    Ok(count)
}

/// Request the next UTF-8 fragment of an entry on this carrier's last page.
/// Only the server-side cursor identifies the record, reader and snapshot.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryPartRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub item_id: ItemId,
    pub role: AssistantHistoryRole,
    pub offset: u32,
}

impl AssistantHistoryPartRequest {
    /// Check wire bounds. The carrier separately verifies the exact cursor.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        visible_offset(self.offset)?;
        if !valid_item(&self.item_id) {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }
}

/// One more bounded fragment under the original conversation-read grant.
/// Reading a continuation never issues a turn submission proof.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryPart {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub item_id: ItemId,
    pub role: AssistantHistoryRole,
    pub offset: u32,
    pub text: String,
    pub has_more: bool,
}

impl AssistantHistoryPart {
    /// Check the visible byte range and require forward progress.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        let end = visible_offset(self.offset)?
            .checked_add(self.text.len())
            .ok_or(UiaProtocolError::Page)?;
        if !valid_item(&self.item_id)
            || self.text.is_empty()
            || self.text.len() > MAX_ASSISTANT_HISTORY_TEXT_BYTES
            || end > MAX_VISIBLE_BYTES
            || (self.has_more && (self.text.len() < MIN_NONFINAL_BYTES || end == MAX_VISIBLE_BYTES))
        {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }

    /// The client also checks the entire expected instance, including its
    /// coordinator epoch and user scope, against the authenticated selection.
    #[must_use]
    pub fn matches(&self, request: &AssistantHistoryPartRequest) -> bool {
        self.instance.key.instance_id == request.instance_id
            && self.config_revision == request.config_revision
            && self.item_id == request.item_id
            && self.role == request.role
            && self.offset == request.offset
    }
}
