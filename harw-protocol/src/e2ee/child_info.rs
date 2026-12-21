//! The plaintext of one admitted child-to-parent information message.

use harw_types::{ContentDigest, ItemId, SessionId};

pub const SEALED_CHILD_INFO_OPERATION: &str = "parent.message.info";
pub const SEALED_CHILD_INFO_CHANNEL: &str = "agent-messages";
pub const CHILD_INFO_MAX_TEXT_BYTES: usize = 4 * 1024;
/// Maximum signed lifetime from issuance to expiry, independent of receipt retention.
pub const CHILD_INFO_MAX_LIFETIME_MS: u64 = 10 * 60 * 1000;
const MAGIC: &[u8; 4] = b"HCI1";
const ID_DOMAIN: &[u8] = b"harw:sealed-child-info:operation:v1\0";

const DELIVERY_ID_PREFIX: &str = "sealed-child-info-";

/// Match the canonical item-ID namespace reserved for sealed information.
pub fn is_sealed_child_info_id(id: &ItemId) -> bool {
    id.as_str()
        .strip_prefix(DELIVERY_ID_PREFIX)
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedChildInfoError {
    Format,
    Identity,
    Text,
}

/// A producer operation identity and its UTF-8 body. Session identity and
/// authority are supplied by the recipient's admitted context.
pub struct SealedChildInfo<'a> {
    operation_id: [u8; 16],
    text: &'a str,
}

impl<'a> SealedChildInfo<'a> {
    pub fn new(operation_id: [u8; 16], text: &'a str) -> Result<Self, SealedChildInfoError> {
        if operation_id == [0; 16] {
            return Err(SealedChildInfoError::Identity);
        }
        if text.is_empty()
            || text.len() > CHILD_INFO_MAX_TEXT_BYTES
            || text.trim() != text
            || text.contains('\0')
        {
            return Err(SealedChildInfoError::Text);
        }
        Ok(Self { operation_id, text })
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, SealedChildInfoError> {
        let body = bytes
            .strip_prefix(MAGIC)
            .ok_or(SealedChildInfoError::Format)?;
        let (id, text) = body
            .split_first_chunk::<16>()
            .ok_or(SealedChildInfoError::Format)?;
        if text.len() > CHILD_INFO_MAX_TEXT_BYTES {
            return Err(SealedChildInfoError::Text);
        }
        Self::new(
            *id,
            core::str::from_utf8(text).map_err(|_| SealedChildInfoError::Text)?,
        )
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MAGIC.len() + self.operation_id.len() + self.text.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.operation_id);
        bytes.extend_from_slice(self.text.as_bytes());
        bytes
    }

    #[must_use]
    pub const fn text(&self) -> &str {
        self.text
    }

    /// Stable domain identity across resealing and transport reconnects.
    pub fn delivery_id(
        &self,
        child: &SessionId,
        parent: &SessionId,
    ) -> Result<ItemId, SealedChildInfoError> {
        Self::delivery_id_for(child, parent, self.operation_id)
    }

    /// Recover the domain identity without reconstructing the plaintext.
    /// Both sessions remain part of the idempotency boundary.
    pub fn delivery_id_for(
        child: &SessionId,
        parent: &SessionId,
        operation_id: [u8; 16],
    ) -> Result<ItemId, SealedChildInfoError> {
        if operation_id == [0; 16] {
            return Err(SealedChildInfoError::Identity);
        }
        let mut bytes = Vec::from(ID_DOMAIN);
        for id in [child.as_str(), parent.as_str()] {
            let len = u16::try_from(id.len()).map_err(|_| SealedChildInfoError::Identity)?;
            bytes.extend_from_slice(&len.to_be_bytes());
            bytes.extend_from_slice(id.as_bytes());
        }
        bytes.extend_from_slice(&operation_id);
        Ok(ItemId::from_str(format!(
            "{DELIVERY_ID_PREFIX}{}",
            ContentDigest::of(&bytes)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_plaintext_preserves_scoped_operation_identity() -> Result<(), SealedChildInfoError> {
        let payload = SealedChildInfo::new([7; 16], "A short observation")?;
        let child = SessionId::new();
        let parent = SessionId::new();
        let bytes = payload.encode();
        let decoded = SealedChildInfo::decode(&bytes)?;
        assert_eq!(decoded.text(), payload.text());
        assert_eq!(
            decoded.delivery_id(&child, &parent)?,
            payload.delivery_id(&child, &parent)?
        );
        assert_ne!(
            decoded.delivery_id(&parent, &child)?,
            payload.delivery_id(&child, &parent)?
        );
        assert!(SealedChildInfo::decode(&bytes[..MAGIC.len() + 16]).is_err());
        assert!(SealedChildInfo::new([0; 16], "text").is_err());
        assert!(SealedChildInfo::new([7; 16], &"x".repeat(CHILD_INFO_MAX_TEXT_BYTES + 1)).is_err());
        Ok(())
    }
}
