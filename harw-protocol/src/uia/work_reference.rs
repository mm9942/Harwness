//! Portable provenance for one explicitly exported completed Assistant send.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, UiaProtocolError,
    submit_wire::{valid_item, valid_request_id},
};

pub const MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES: usize = 4096;

/// Versioned local document for an Owner to present to the canonical host.
/// The metadata can be edited. The host must verify its durable receipt and
/// require an independent local Owner decision for any later action.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOwnerWorkReference {
    pub version: u8,
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub client_request_id: ItemId,
    pub user_message: ItemId,
    pub assistant_message: ItemId,
    pub text_digest: ContentDigest,
}

impl AssistantOwnerWorkReference {
    pub const VERSION: u8 = 1;

    /// Validate the closed document version and bounded receipt metadata.
    /// # Errors
    /// Returns an error for an invalid instance, version, or receipt identity.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if self.version != Self::VERSION
            || !valid_request_id(self.client_request_id.as_str())
            || !valid_item(&self.user_message)
            || !valid_item(&self.assistant_message)
            || self.user_message == self.assistant_message
        {
            return Err(UiaProtocolError::OwnerWorkReference);
        }
        Ok(())
    }

    /// Encode exact immutable metadata as bounded JSON for explicit export.
    /// # Errors
    /// Returns an error for invalid metadata or an oversized document.
    pub fn encode_document(&self) -> Result<Vec<u8>, UiaProtocolError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| UiaProtocolError::OwnerWorkReference)?;
        if bytes.len() > MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES {
            return Err(UiaProtocolError::OwnerWorkReference);
        }
        Ok(bytes)
    }

    /// Decode an untrusted export before the Owner verifies the durable
    /// source. Unknown fields, trailing data and oversized input are refused.
    /// # Errors
    /// Returns an error for an invalid document or receipt identity.
    pub fn decode_document(bytes: &[u8]) -> Result<Self, UiaProtocolError> {
        if bytes.len() > MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES {
            return Err(UiaProtocolError::OwnerWorkReference);
        }
        let reference: Self =
            serde_json::from_slice(bytes).map_err(|_| UiaProtocolError::OwnerWorkReference)?;
        reference.validate()?;
        Ok(reference)
    }
}
