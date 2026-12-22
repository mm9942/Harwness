//! Explicit personal UIA turn submission vocabulary for the dedicated carrier.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, InvalidId, ItemId};
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceId, UiaProtocolError};

pub const MAX_ASSISTANT_SUBMIT_TEXT_BYTES: usize = 4 * 1024;
/// Upper bound for an encoded submit request, including JSON escaping.
pub const MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES: usize = 16 * 1024;
const MAX_REQUEST_ID_BYTES: usize = 96;
const PERSONAL_AUTHOR_ITEM_PREFIX: &str = "personal-";
const PERSONAL_INTERACTION_PREFIX: &str = "uia-opening-v1-";

/// Encode the coordinator-derived source digest for an assistant opening.
/// It does not identify a user request, approval or completed work origin.
///
/// # Errors
/// Returns the item identifier validation error if the encoding is invalid.
pub fn personal_interaction_item_id(digest: ContentDigest) -> Result<ItemId, InvalidId> {
    ItemId::try_from_str(format!("{PERSONAL_INTERACTION_PREFIX}{digest}"))
}

/// An origin indicator for private transcript exclusion and presentation.
/// Matching an identifier supplies no authority.
#[must_use]
pub fn is_personal_interaction_item_id(id: &ItemId) -> bool {
    id.as_str()
        .strip_prefix(PERSONAL_INTERACTION_PREFIX)
        .is_some_and(|suffix| {
            suffix.len() == 64
                && suffix
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Encode the coordinator-derived source digest for a canonical user item.
/// The digest must come from the trusted coordinator's provenance check.
///
/// # Errors
/// Returns the item identifier validation error if the encoding is invalid.
pub fn personal_author_item_id(digest: ContentDigest) -> Result<ItemId, InvalidId> {
    ItemId::try_from_str(format!("{PERSONAL_AUTHOR_ITEM_PREFIX}{digest}"))
}

/// Detect the reserved Personal UIA author identifier format for exclusion
/// from generic transcript projections. Matching supplies no authority.
#[must_use]
pub fn is_personal_author_item_id(id: &ItemId) -> bool {
    id.as_str()
        .strip_prefix(PERSONAL_AUTHOR_ITEM_PREFIX)
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Single-use handle to the exact newest history horizon viewed on this carrier.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantSubmitProof(ContentDigest);

impl AssistantSubmitProof {
    /// Wrap a server-issued random proof handle.
    #[must_use]
    pub const fn from_opaque_digest(value: ContentDigest) -> Self {
        Self(value)
    }
}

/// A human request for one exact authorized assistant. The carrier and current
/// grant determine the user, tenant, definition, route and transcript authority.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub proof: AssistantSubmitProof,
    pub request_id: String,
    pub text: String,
}

impl AssistantSubmitRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if !valid_request_id(&self.request_id)
            || self.text.len() > MAX_ASSISTANT_SUBMIT_TEXT_BYTES
            || self.text.trim().is_empty()
            || self
                .text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// Only a confirmed durable pair of messages yields `Completed`. After an
/// inconclusive result, refresh the exact history before seeking a new turn.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSubmitOutcome {
    Completed {
        user_message: ItemId,
        assistant_message: ItemId,
    },
    RefreshRequired,
}

/// Correlated outcome with no plaintext message data.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitReply {
    pub request_id: String,
    pub outcome: AssistantSubmitOutcome,
}

impl AssistantSubmitReply {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if !valid_request_id(&self.request_id) {
            return Err(UiaProtocolError::Submit);
        }
        if let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = &self.outcome
            && (user_message == assistant_message
                || !valid_item(user_message)
                || !valid_item(assistant_message))
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

pub(super) fn valid_request_id(value: &str) -> bool {
    value.len() <= MAX_REQUEST_ID_BYTES && super::opaque_token(value)
}

pub(super) fn valid_item(value: &ItemId) -> bool {
    let value = value.as_str();
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}
