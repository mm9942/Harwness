//! Bounded files for one assistant message on the dedicated carrier.
//!
//! Three methods, each separately negotiated by a feature of the same name
//! with the suffix `.v1`: `assistant.attachment.put`,
//! `assistant.attachment.read` and `assistant.attachment.capability`. All IDs
//! are a selection and never a grant: the host resolves each one again for the
//! exact owner, instance and device. File content is data and authorizes
//! nothing. Submit and history version 1 are unchanged and carry no
//! attachments.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::{ContentDigest, ItemId, ThreadId};
use serde::{Deserialize, Serialize};

use super::submit_wire::valid_item;
use super::submit2::valid_thread;
use super::{AssistantInstanceId, AssistantInstanceRef, AssistantModelChoice, UiaProtocolError};
use crate::media::ImageFormat;

/// Files of one message, images included. A provider's own smaller limit is
/// reported to the client as that provider's error.
pub const MAX_ASSISTANT_ATTACHMENTS: usize = 256;
/// Largest single file.
pub const MAX_ASSISTANT_ATTACHMENT_BYTES: u64 = 8 * 1024 * 1024;
/// All files of one message together. This is the effective bound.
pub const MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Decoded bytes of one transfer chunk.
pub const MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES: usize = 64 * 1024;
/// Encoded put or read message. A full chunk takes 87,384 base64 characters.
pub const MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES: usize = 96 * 1024;
/// An upload that no message used expires after this time.
pub const ASSISTANT_ATTACHMENT_TTL_SECS: u64 = 60 * 60;
const MAX_ATTACHMENT_NAME_BYTES: usize = 255;

/// Random handle issued by the host for one upload, not a content digest.
#[derive(Clone, Copy, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantAttachmentId(ContentDigest);

impl AssistantAttachmentId {
    /// Wrap a server-issued random attachment handle.
    #[must_use]
    pub const fn from_opaque_digest(value: ContentDigest) -> Self {
        Self(value)
    }
}

/// Accepted file types. The host checks the type from the content.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAttachmentMedia {
    Png,
    Jpeg,
    Webp,
    /// Reaches a model as bounded extracted text.
    Pdf,
    /// UTF-8 text.
    Text,
}

impl AssistantAttachmentMedia {
    /// The image format, or `None` for a document.
    #[must_use]
    pub const fn image_format(self) -> Option<ImageFormat> {
        match self {
            Self::Png => Some(ImageFormat::Png),
            Self::Jpeg => Some(ImageFormat::Jpeg),
            Self::Webp => Some(ImageFormat::Webp),
            Self::Pdf | Self::Text => None,
        }
    }

    /// The IANA media type.
    #[must_use]
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Png => ImageFormat::Png.mime(),
            Self::Jpeg => ImageFormat::Jpeg.mime(),
            Self::Webp => ImageFormat::Webp.mime(),
            Self::Pdf => "application/pdf",
            Self::Text => "text/plain",
        }
    }
}

/// What a submitted message carries for each file.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentRef {
    pub id: AssistantAttachmentId,
    pub digest: ContentDigest,
    pub bytes: u64,
}

/// Facts about one stored file. The name is presentation and never a path.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentInfo {
    pub id: AssistantAttachmentId,
    pub name: String,
    pub media: AssistantAttachmentMedia,
    pub bytes: u64,
    pub digest: ContentDigest,
}

impl AssistantAttachmentInfo {
    /// The exact reference to put into a submitted message.
    #[must_use]
    pub const fn reference(&self) -> AssistantAttachmentRef {
        AssistantAttachmentRef {
            id: self.id,
            digest: self.digest,
            bytes: self.bytes,
        }
    }

    pub(super) fn valid(&self) -> bool {
        valid_name(&self.name) && valid_bytes(self.bytes)
    }
}

/// Why the bytes of a recorded file cannot be read. Its metadata stays visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAttachmentMissing {
    Removed,
    Unreadable,
}

/// A definite refusal. Nothing was accepted or sent to a provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAttachmentRefusal {
    UnsupportedMedia,
    /// The selected model cannot take this input. It is refused before
    /// sending, never dropped or rerouted.
    UnsupportedByModel,
    ContentMismatch,
    DigestMismatch,
    TooLarge,
    OffsetMismatch,
    Expired,
    /// The same answer for an unknown ID and for one of a foreign owner,
    /// instance or device.
    Unavailable,
    StorageFull,
}

/// One step of an upload for a selected instance.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentPutRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub action: AssistantAttachmentPutAction,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAttachmentPutAction {
    Begin {
        name: String,
        media: AssistantAttachmentMedia,
        bytes: u64,
        digest: ContentDigest,
    },
    Chunk {
        upload: AssistantAttachmentId,
        offset: u64,
        /// Standard base64 with padding.
        data_b64: String,
    },
    Finish {
        upload: AssistantAttachmentId,
    },
    /// A client that lost a reply learns the accepted offset instead of
    /// guessing it.
    Status {
        upload: AssistantAttachmentId,
    },
    /// Cancel an upload or remove a finished file that was not sent.
    Discard {
        upload: AssistantAttachmentId,
    },
}

impl AssistantAttachmentPutRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        let valid = match &self.action {
            AssistantAttachmentPutAction::Begin { name, bytes, .. } => {
                valid_name(name) && valid_bytes(*bytes)
            }
            AssistantAttachmentPutAction::Chunk {
                offset, data_b64, ..
            } => chunk_end(*offset, data_b64).is_some(),
            AssistantAttachmentPutAction::Finish { .. }
            | AssistantAttachmentPutAction::Status { .. }
            | AssistantAttachmentPutAction::Discard { .. } => true,
        };
        if !valid {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// The upload state after one step.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentPutReply {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub state: AssistantAttachmentPutState,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAttachmentPutState {
    Receiving {
        upload: AssistantAttachmentId,
        /// The next byte the host expects.
        offset: u64,
        expires_at: jiff::Timestamp,
    },
    /// The host may have stored a cleaned image, so size and digest can differ
    /// from the announced ones. A message must use `attachment.reference()`.
    Ready {
        attachment: AssistantAttachmentInfo,
        expires_at: jiff::Timestamp,
    },
    Discarded {
        upload: AssistantAttachmentId,
    },
    Refused {
        reason: AssistantAttachmentRefusal,
    },
}

impl AssistantAttachmentPutReply {
    pub fn validate_for(
        &self,
        request: &AssistantAttachmentPutRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantAttachmentPutAction as Action;
        use AssistantAttachmentPutState as State;

        request.validate()?;
        let matches = match (&request.action, &self.state) {
            (_, State::Refused { .. }) => true,
            (Action::Begin { .. }, State::Receiving { offset, .. }) => *offset == 0,
            (
                Action::Chunk {
                    upload,
                    offset,
                    data_b64,
                },
                State::Receiving {
                    upload: received,
                    offset: next,
                    ..
                },
            ) => received == upload && chunk_end(*offset, data_b64) == Some(*next),
            (
                Action::Status { upload },
                State::Receiving {
                    upload: received,
                    offset,
                    ..
                },
            ) => received == upload && *offset <= MAX_ASSISTANT_ATTACHMENT_BYTES,
            (
                Action::Finish { upload } | Action::Status { upload },
                State::Ready { attachment, .. },
            ) => attachment.id == *upload && attachment.valid(),
            (Action::Discard { upload }, State::Discarded { upload: discarded }) => {
                discarded == upload
            }
            _ => false,
        };
        if !matches
            || self.instance_id != request.instance_id
            || self.config_revision != request.config_revision
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// Read part of a file of one recorded message. The index also reaches files
/// beyond the inline list of a history page.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentReadRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    /// Absent selects the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub item_id: ItemId,
    pub index: u16,
    pub offset: u64,
    /// Absent only for the first chunk, then the digest of that chunk's
    /// metadata, echoed exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<ContentDigest>,
}

impl AssistantAttachmentReadRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if !valid_thread(self.thread_id.as_ref())
            || !valid_item(&self.item_id)
            || usize::from(self.index) >= MAX_ASSISTANT_ATTACHMENTS
            || self.offset >= MAX_ASSISTANT_ATTACHMENT_BYTES
            || (self.offset != 0 && self.expected.is_none())
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// One bounded part of a file, or the reason why it is gone.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentReadReply {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub item_id: ItemId,
    pub index: u16,
    pub content: AssistantAttachmentContent,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAttachmentContent {
    /// The file is complete when `offset` plus the decoded length reaches
    /// `attachment.bytes`.
    Chunk {
        attachment: AssistantAttachmentInfo,
        offset: u64,
        /// Standard base64 with padding.
        data_b64: String,
    },
    Unavailable {
        reason: AssistantAttachmentMissing,
    },
}

impl AssistantAttachmentReadReply {
    pub fn validate_for(
        &self,
        request: &AssistantAttachmentReadRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        let matches = match &self.content {
            AssistantAttachmentContent::Chunk {
                attachment,
                offset,
                data_b64,
            } => {
                attachment.valid()
                    && *offset == request.offset
                    && chunk_end(*offset, data_b64).is_some_and(|end| end <= attachment.bytes)
                    && request
                        .expected
                        .is_none_or(|digest| digest == attachment.digest)
            }
            AssistantAttachmentContent::Unavailable { .. } => true,
        };
        if !matches
            || self.instance_id != request.instance_id
            || self.config_revision != request.config_revision
            || self.thread_id != request.thread_id
            || self.item_id != request.item_id
            || self.index != request.index
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// Ask which file types the current model of an instance accepts.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentCapabilityRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
}

impl AssistantAttachmentCapabilityRequest {
    /// Decoding already checks every field. Kept for uniform dispatch.
    pub const fn validate(&self) -> Result<(), UiaProtocolError> {
        Ok(())
    }
}

/// `Unknown` is not `Unsupported` and is shown as unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAttachmentSupport {
    Supported,
    Unsupported,
    Unknown,
}

/// `route` names the provider and model that would receive the files. Reading
/// it grants nothing.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttachmentCapabilityReply {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<AssistantModelChoice>,
    pub images: AssistantAttachmentSupport,
    pub documents: AssistantAttachmentSupport,
}

impl AssistantAttachmentCapabilityReply {
    pub fn validate_for(
        &self,
        request: &AssistantAttachmentCapabilityRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        self.instance.validate()?;
        if let Some(route) = &self.route {
            route.validate()?;
        }
        if self.instance.key.instance_id != request.instance_id
            || self.config_revision != request.config_revision
            || (self.route.is_none()
                && [self.images, self.documents].contains(&AssistantAttachmentSupport::Supported))
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

fn valid_bytes(bytes: u64) -> bool {
    (1..=MAX_ASSISTANT_ATTACHMENT_BYTES).contains(&bytes)
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_ATTACHMENT_NAME_BYTES
        && super::safe_text(name, MAX_ATTACHMENT_NAME_BYTES)
        && !name.contains(['/', '\\'])
        && !matches!(name, "." | "..")
}

/// Two uploads may hold the same content, but one upload is named only once.
pub(super) fn valid_refs(refs: &[AssistantAttachmentRef]) -> bool {
    if refs.len() > MAX_ASSISTANT_ATTACHMENTS {
        return false;
    }
    let mut ids = HashSet::with_capacity(refs.len());
    refs.iter()
        .all(|file| valid_bytes(file.bytes) && ids.insert(file.id))
        && refs
            .iter()
            .try_fold(0u64, |sum, file| sum.checked_add(file.bytes))
            .is_some_and(|total| total <= MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES)
}

/// The decoded length of one canonical base64 chunk, checked without decoding.
/// The receiver still decodes strictly.
fn decoded_len(data: &str) -> Option<usize> {
    let body = data.trim_end_matches('=');
    let padding = data.len() - body.len();
    if data.is_empty()
        || !data.len().is_multiple_of(4)
        || padding > 2
        || !body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    {
        return None;
    }
    let len = data.len() / 4 * 3 - padding;
    (len <= MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES).then_some(len)
}

/// The offset after a valid chunk, within the limit of one file.
fn chunk_end(offset: u64, data: &str) -> Option<u64> {
    let len = u64::try_from(decoded_len(data)?).ok()?;
    offset
        .checked_add(len)
        .filter(|end| *end <= MAX_ASSISTANT_ATTACHMENT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, missing};
    use serde_json::{Value, json};

    const EXPIRES: &str = "2026-11-05T10:00:00Z";

    fn put(action: Value) -> Value {
        json!({"instance_id": "assistant-1", "config_revision": 4, "action": action})
    }

    fn state(state: Value) -> Value {
        json!({"instance_id": "assistant-1", "config_revision": 4, "state": state})
    }

    fn info(id: &str, bytes: u64) -> Value {
        json!({"id": id.repeat(32), "name": "scan.png", "media": "png",
               "bytes": bytes, "digest": "d4".repeat(32)})
    }

    fn receiving(upload: &str, offset: u64) -> Value {
        state(json!({"state": "receiving", "upload": upload.repeat(32),
                     "offset": offset, "expires_at": EXPIRES}))
    }

    fn put_accepts(request: &Value, reply: Value) -> TestResult<bool> {
        let request: AssistantAttachmentPutRequest =
            serde_json::from_value(request.clone()).map_err(ctx("put request"))?;
        let reply: AssistantAttachmentPutReply =
            serde_json::from_value(reply).map_err(ctx("put reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    /// Base64 text of the given valid shape that decodes to `bytes` bytes.
    fn encoded(bytes: usize) -> String {
        let padding = (3 - bytes % 3) % 3;
        let chars = bytes.div_ceil(3) * 4;
        format!("{}{}", "A".repeat(chars - padding), "=".repeat(padding))
    }

    fn file(seed: usize, bytes: u64) -> AssistantAttachmentRef {
        AssistantAttachmentRef {
            id: AssistantAttachmentId::from_opaque_digest(ContentDigest::of(&seed.to_le_bytes())),
            digest: ContentDigest::of(b"same content"),
            bytes,
        }
    }

    #[test]
    fn an_upload_round_trips_through_every_step() -> TestResult {
        let begin = put(json!({"kind": "begin", "name": "scan.png", "media": "png",
                               "bytes": 5, "digest": "d4".repeat(32)}));
        let chunk = put(json!({"kind": "chunk", "upload": "a1".repeat(32),
                               "offset": 3, "data_b64": "AAA="}));
        let finish = put(json!({"kind": "finish", "upload": "a1".repeat(32)}));
        let status = put(json!({"kind": "status", "upload": "a1".repeat(32)}));
        let discard = put(json!({"kind": "discard", "upload": "a1".repeat(32)}));
        let ready =
            state(json!({"state": "ready", "attachment": info("a1", 5), "expires_at": EXPIRES}));
        let discarded = state(json!({"state": "discarded", "upload": "a1".repeat(32)}));
        for (request, reply) in [
            (&begin, receiving("a1", 0)),
            (&chunk, receiving("a1", 5)),
            (&finish, ready.clone()),
            (&status, receiving("a1", 3)),
            (&status, ready.clone()),
            (&discard, discarded.clone()),
        ] {
            let decoded: AssistantAttachmentPutRequest =
                serde_json::from_value(request.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&decoded).map_err(ctx("encode request"))?,
                *request
            );
            let answer: AssistantAttachmentPutReply =
                serde_json::from_value(reply.clone()).map_err(ctx("reply"))?;
            assert_eq!(
                serde_json::to_value(&answer).map_err(ctx("encode reply"))?,
                reply
            );
            answer.validate_for(&decoded).map_err(ctx("valid reply"))?;
            let refused = state(json!({"state": "refused", "reason": "storage_full"}));
            assert!(put_accepts(request, refused)?);
        }
        assert!(!put_accepts(&begin, ready.clone())?);
        assert!(!put_accepts(&chunk, ready)?);
        assert!(!put_accepts(&finish, discarded)?);
        assert!(!put_accepts(&finish, receiving("a1", 5))?);
        Ok(())
    }

    #[test]
    fn a_reply_for_another_upload_offset_or_instance_is_refused() -> TestResult {
        let chunk = put(json!({"kind": "chunk", "upload": "a1".repeat(32),
                               "offset": 3, "data_b64": "AAA="}));
        assert!(put_accepts(&chunk, receiving("a1", 5))?);
        assert!(!put_accepts(&chunk, receiving("b2", 5))?);
        assert!(!put_accepts(&chunk, receiving("a1", 6))?);
        let mut foreign = receiving("a1", 5);
        foreign["instance_id"] = json!("assistant-2");
        assert!(!put_accepts(&chunk, foreign)?);
        let mut revision = receiving("a1", 5);
        revision["config_revision"] = json!(5);
        assert!(!put_accepts(&chunk, revision)?);
        let finish = put(json!({"kind": "finish", "upload": "a1".repeat(32)}));
        let other =
            state(json!({"state": "ready", "attachment": info("b2", 5), "expires_at": EXPIRES}));
        assert!(!put_accepts(&finish, other)?);
        let empty =
            state(json!({"state": "ready", "attachment": info("a1", 0), "expires_at": EXPIRES}));
        assert!(!put_accepts(&finish, empty)?);
        Ok(())
    }

    #[test]
    fn a_ready_file_may_differ_from_its_announcement() -> TestResult {
        let ready: AssistantAttachmentInfo =
            serde_json::from_value(info("a1", 4)).map_err(ctx("info"))?;
        let reference = ready.reference();
        assert!(reference.id == ready.id && reference.digest == ready.digest);
        assert_eq!(reference.bytes, 4);
        assert_eq!(ready.media.mime(), "image/png");
        assert_eq!(ready.media.image_format(), Some(ImageFormat::Png));
        assert_eq!(AssistantAttachmentMedia::Pdf.image_format(), None);
        assert_eq!(AssistantAttachmentMedia::Text.mime(), "text/plain");
        Ok(())
    }

    #[test]
    fn base64_chunks_are_bounded_and_canonical() {
        assert_eq!(decoded_len("AA=="), Some(1));
        assert_eq!(decoded_len("+/8="), Some(2));
        assert_eq!(decoded_len("AAAA"), Some(3));
        for bad in ["", "AA=A", "A===", "====", "AAA", "AAAAA", "AA-_", "AA\nA"] {
            assert_eq!(decoded_len(bad), None);
        }
        let full = encoded(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES);
        assert_eq!(full.len(), 87_384);
        assert_eq!(
            decoded_len(&full),
            Some(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES)
        );
        assert_eq!(
            decoded_len(&encoded(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES + 1)),
            None
        );
        assert_eq!(
            chunk_end(MAX_ASSISTANT_ATTACHMENT_BYTES - 1, "AA=="),
            Some(MAX_ASSISTANT_ATTACHMENT_BYTES)
        );
        assert_eq!(chunk_end(MAX_ASSISTANT_ATTACHMENT_BYTES, "AA=="), None);
        assert_eq!(chunk_end(u64::MAX, "AA=="), None);
    }

    #[test]
    fn names_are_plain_labels_and_sizes_are_bounded() {
        assert!(valid_name("Jahresbericht 2026.pdf"));
        assert!(valid_name(&"n".repeat(255)));
        for bad in [
            "",
            "a/b",
            "a\\b",
            ".",
            "..",
            "a\nb",
            " a",
            "a\u{202e}gnp.exe",
            &"n".repeat(256),
            &"ä".repeat(128),
        ] {
            assert!(!valid_name(bad));
        }
        assert!(!valid_bytes(0));
        assert!(valid_bytes(MAX_ASSISTANT_ATTACHMENT_BYTES));
        assert!(!valid_bytes(MAX_ASSISTANT_ATTACHMENT_BYTES + 1));
    }

    #[test]
    fn a_message_is_bounded_by_total_bytes_not_by_four_images() {
        let five: Vec<_> = (0..5).map(|seed| file(seed, 1024)).collect();
        assert!(valid_refs(&five));
        let mut all: Vec<_> = (0..MAX_ASSISTANT_ATTACHMENTS)
            .map(|seed| file(seed, 1))
            .collect();
        assert!(valid_refs(&all));
        all.push(file(MAX_ASSISTANT_ATTACHMENTS, 1));
        assert!(!valid_refs(&all));
        assert!(!valid_refs(&[file(1, 1), file(1, 1)]));
        assert!(!valid_refs(&[file(1, 0)]));
        let mut full: Vec<_> = (0..8)
            .map(|seed| file(seed, MAX_ASSISTANT_ATTACHMENT_BYTES))
            .collect();
        assert!(valid_refs(&full));
        full.push(file(8, 1));
        assert!(!valid_refs(&full));
    }

    #[test]
    fn a_read_continues_only_the_same_content() -> TestResult {
        let selection = |offset: u64, expected: Option<&str>| {
            let mut value = json!({"instance_id": "assistant-1", "config_revision": 4,
                                   "thread_id": "thread-2", "item_id": "item-1",
                                   "index": 17, "offset": offset});
            if let Some(expected) = expected {
                value["expected"] = json!(expected.repeat(32));
            }
            value
        };
        let part = |offset: u64| {
            json!({"instance_id": "assistant-1", "config_revision": 4,
                   "thread_id": "thread-2", "item_id": "item-1", "index": 17,
                   "content": {"state": "chunk", "attachment": info("a1", 5),
                               "offset": offset, "data_b64": "AAA="}})
        };
        let accepts = |request: Value, reply: Value| -> TestResult<bool> {
            let request: AssistantAttachmentReadRequest =
                serde_json::from_value(request).map_err(ctx("read request"))?;
            let reply: AssistantAttachmentReadReply =
                serde_json::from_value(reply).map_err(ctx("read reply"))?;
            Ok(reply.validate_for(&request).is_ok())
        };
        assert!(accepts(selection(0, None), part(0))?);
        assert!(accepts(selection(3, Some("d4")), part(3))?);
        assert!(!accepts(selection(3, None), part(3))?);
        assert!(!accepts(selection(3, Some("e5")), part(3))?);
        assert!(!accepts(selection(4, Some("d4")), part(4))?);
        assert!(!accepts(selection(3, Some("d4")), part(0))?);
        let mut thread = part(0);
        thread["thread_id"] = json!("thread-3");
        assert!(!accepts(selection(0, None), thread)?);
        let mut index = part(0);
        index["index"] = json!(16);
        assert!(!accepts(selection(0, None), index)?);
        let mut gone = part(0);
        gone["content"] = json!({"state": "unavailable", "reason": "removed"});
        assert!(accepts(selection(0, None), gone)?);
        let mut beyond = selection(0, None);
        beyond["index"] = json!(256);
        assert!(!accepts(beyond, part(0))?);
        Ok(())
    }

    #[test]
    fn unknown_support_stays_distinct_and_needs_a_route_to_be_supported() -> TestResult {
        let request: AssistantAttachmentCapabilityRequest =
            serde_json::from_value(json!({"instance_id": "assistant-1", "config_revision": 4}))
                .map_err(ctx("request"))?;
        let mut value = json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "config_revision": 4, "images": "unknown", "documents": "unsupported"
        });
        let reply: AssistantAttachmentCapabilityReply =
            serde_json::from_value(value.clone()).map_err(ctx("reply"))?;
        reply.validate_for(&request).map_err(ctx("unknown route"))?;
        assert_eq!(reply.images, AssistantAttachmentSupport::Unknown);
        assert_ne!(reply.images, reply.documents);
        value["images"] = json!("supported");
        let unrouted: AssistantAttachmentCapabilityReply =
            serde_json::from_value(value.clone()).map_err(ctx("unrouted"))?;
        assert!(unrouted.validate_for(&request).is_err());
        value["route"] = json!({"provider": "provider", "model": "model"});
        let routed: AssistantAttachmentCapabilityReply =
            serde_json::from_value(value.clone()).map_err(ctx("routed"))?;
        routed.validate_for(&request).map_err(ctx("valid route"))?;
        value["instance"]["key"]["instance_id"] = json!("assistant-2");
        let foreign: AssistantAttachmentCapabilityReply =
            serde_json::from_value(value).map_err(ctx("foreign"))?;
        assert!(foreign.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_full_chunk_fits_the_message_and_unknown_fields_are_refused() -> TestResult {
        let mut request = put(
            json!({"kind": "chunk", "upload": "a1".repeat(32), "offset": 0,
                                     "data_b64": encoded(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES)}),
        );
        request["instance_id"] = json!("i".repeat(96));
        let decoded: AssistantAttachmentPutRequest =
            serde_json::from_value(request.clone()).map_err(ctx("full chunk"))?;
        decoded.validate().map_err(ctx("valid full chunk"))?;
        let bytes = serde_json::to_vec(&decoded).map_err(ctx("encode"))?;
        assert!(bytes.len() < MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES);
        request["action"]
            .as_object_mut()
            .ok_or_else(missing("action"))?
            .insert("path".into(), json!("x"));
        assert!(serde_json::from_value::<AssistantAttachmentPutRequest>(request).is_err());
        Ok(())
    }
}
