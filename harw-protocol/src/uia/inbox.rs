//! Explicit read acknowledgement, distinct from history delivery.
//! Wire-visible state never includes internal transcript offsets or digests.

use std::num::NonZeroU64;

use harw_types::ItemId;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError, is_safe_display_name};

pub const MAX_INBOX_AVATAR_BYTES: usize = 64 * 1024;
pub const MAX_INBOX_AVATAR_EDGE: u32 = 128;
// JSON octets are at most three digits plus one comma. The normal inbound
// 8 KiB request bound remains unchanged.
pub const MAX_ASSISTANT_INBOX_MESSAGE_BYTES: usize = 4 * MAX_INBOX_AVATAR_BYTES + 8 * 1024;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInboxRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_revision: Option<NonZeroU64>,
    /// Mark through this exact latest visible item. None is a pure read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<ItemId>,
}

fn invalid_item_id(id: &ItemId) -> bool {
    id.as_str().is_empty() || id.as_str().len() > 256 || id.as_str().chars().any(char::is_control)
}

impl AssistantInboxRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        if self.through.is_some() != self.grant_revision.is_some()
            || self.through.as_ref().is_some_and(invalid_item_id)
        {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInboxReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Coordinator time of the authenticated check. A local projection
    /// must account for transit time and remains a snapshot only.
    pub checked_at: jiff::Timestamp,
    pub expires_at: jiff::Timestamp,
    pub unread_count: u32,
    /// Exact newest unread assistant item in this snapshot. Only the
    /// authenticated reader receives it. It is never a display label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_unread: Option<ItemId>,
    pub initials: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_png: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<ItemId>,
}

impl AssistantInboxReply {
    pub fn validate_for(&self, request: &AssistantInboxRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.expires_at <= self.checked_at
            || self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.through != request.through
            || request
                .grant_revision
                .is_some_and(|revision| revision != self.grant_revision)
            || request.through.is_some() && self.unread_count != 0
            || self.latest_unread.is_some() != (self.unread_count > 0)
            || self.latest_unread.as_ref().is_some_and(invalid_item_id)
            || !is_safe_display_name(&self.initials)
            || self.initials.chars().count() > 2
            || self
                .avatar_png
                .as_deref()
                .is_some_and(|bytes| !bounded_avatar(bytes))
        {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}

/// One or two initials derived exclusively from an authorized display name.
#[must_use]
pub fn presentation_initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .collect()
}

// Only canonical, bounded, non-animated truecolor PNGs with one data chunk
// can reach a native decoder. The trusted owner path re-encodes the stream.
fn bounded_avatar(bytes: &[u8]) -> bool {
    if !(58..=MAX_INBOX_AVATAR_BYTES).contains(&bytes.len())
        || bytes.get(..16) != Some(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || bytes
            .get(24..29)
            .is_none_or(|d| !matches!(d, [8, 2 | 6, 0, 0, 0]))
        || bytes.get(37..41) != Some(b"IDAT")
        || !bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82")
    {
        return false;
    }
    let number = |start: usize| {
        bytes
            .get(start..start + 4)?
            .try_into()
            .ok()
            .map(u32::from_be_bytes)
    };
    [number(16), number(20)]
        .iter()
        .all(|edge| edge.is_some_and(|n| (1..=MAX_INBOX_AVATAR_EDGE).contains(&n)))
        && number(33).and_then(|n| usize::try_from(n).ok()) == Some(bytes.len() - 57)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn initials_are_short_and_untrusted_avatar_framing_is_rejected() {
        assert_eq!(presentation_initials("翠 青"), "翠青");
        assert_eq!(presentation_initials("a b c"), "ab");
        assert!(!bounded_avatar(b"https://example.org/track"));
        assert!(!bounded_avatar(&[0; 128]));
    }
}
