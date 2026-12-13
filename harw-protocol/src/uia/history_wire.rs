//! Read-only personal transcript projection for the dedicated Assistant carrier.

use std::{collections::HashSet, num::{NonZeroU16, NonZeroU64}};

use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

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
            if id.is_empty()
                || id.len() > 128
                || !id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
                })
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
