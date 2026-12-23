//! Second version of the personal transcript page.
//!
//! Separately negotiated as `assistant.history.v2` with the method
//! `assistant.history.get.v2`. It adds the thread, the capture time, the
//! effective purpose of a reply and attachment metadata. All IDs are a
//! selection and never a grant. Version 1 is unchanged and always reads the
//! canonical conversation. Long texts are continued with the unchanged
//! `assistant.history.part.v1`, which refers to the last page of this carrier
//! whichever history version returned it. The tools of a reply are sent only
//! when the request asks for them.

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU64},
};

use harw_types::{ItemId, ThreadId};
use serde::{Deserialize, Deserializer, Serialize};

use super::attachments::{
    AssistantAttachmentInfo, AssistantAttachmentMissing, MAX_ASSISTANT_ATTACHMENTS,
};
use super::submit_wire::valid_item;
use super::submit2::{AssistantEffectiveTurn, valid_thread};
use super::{
    AssistantHistoryRecordedAt, AssistantHistoryRole, AssistantHistoryToken, AssistantInstanceId,
    AssistantInstanceRef, AssistantSubmitProof, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
    MAX_ASSISTANT_HISTORY_TEXT_BYTES, UiaProtocolError,
};

/// Metadata listed with one message, so that a full page keeps the existing
/// envelope limit. Further files are read by index with
/// `assistant.attachment.read`.
pub const MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS: usize = 16;

/// Select one conversation of an authorized instance at an exact observed
/// configuration revision.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryV2Request {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    /// Absent selects the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<AssistantHistoryToken>,
    pub limit: NonZeroU16,
    /// Opt in to the tools of each reply, because an older client refuses
    /// unknown reply fields. An older host refuses this request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_tools: bool,
}

impl AssistantHistoryV2Request {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.limit.get() > MAX_ASSISTANT_HISTORY_PAGE_MESSAGES
            || !valid_thread(self.thread_id.as_ref())
        {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }
}

/// One file of a message. A removed or unreadable file keeps its metadata and
/// is labelled.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryAttachment {
    pub attachment: AssistantAttachmentInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<AssistantAttachmentMissing>,
}

/// Most tools of one reply.
pub const MAX_ASSISTANT_HISTORY_MESSAGE_TOOLS: usize = 2;

/// The source of a tool. Several tools of one source look the same here.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantUsedToolKind {
    Peer,
    Investigation,
    Status,
    Sessions,
    Web,
    Work,
    Proposals,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantUsedToolOutcome {
    Done,
    Refused,
    /// Something may have happened.
    Unknown,
}

/// The source of one tool and how its call ended. No argument or result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantUsedTool {
    pub tool: AssistantUsedToolKind,
    pub outcome: AssistantUsedToolOutcome,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryV2Message {
    pub id: ItemId,
    pub role: AssistantHistoryRole,
    pub text: String,
    pub truncated: bool,
    /// Absent when the capture time is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<AssistantHistoryRecordedAt>,
    /// Only on an assistant message. Absent when unknown, as for older turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<AssistantEffectiveTurn>,
    /// Only on an assistant message, and only if the request asked. Absent
    /// when unknown, which does not mean that no tool was used.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_tools"
    )]
    pub tools: Option<Vec<AssistantUsedTool>>,
    /// All files of the message, including those not listed here.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attachment_count: u16,
    /// The first files of a user message, in order.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_attachments"
    )]
    pub attachments: Vec<AssistantHistoryAttachment>,
}

impl AssistantHistoryV2Message {
    fn valid(&self) -> bool {
        let listed = self.attachments.len();
        let count = usize::from(self.attachment_count);
        let mut ids = HashSet::with_capacity(listed);
        valid_item(&self.id)
            && !self.text.is_empty()
            && self.text.len() <= MAX_ASSISTANT_HISTORY_TEXT_BYTES
            && count <= MAX_ASSISTANT_ATTACHMENTS
            && listed <= MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS
            // A shorter list is complete, so no file is cut silently.
            && (count == listed
                || (count > listed && listed == MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS))
            && (count == 0 || self.role == AssistantHistoryRole::User)
            && self
                .attachments
                .iter()
                .all(|file| file.attachment.valid() && ids.insert(file.attachment.id))
            && self
                .turn
                .as_ref()
                .is_none_or(|turn| self.role == AssistantHistoryRole::Assistant && turn.valid())
            // An empty list would claim that no tool was used.
            && self.tools.as_ref().is_none_or(|tools| {
                self.role == AssistantHistoryRole::Assistant
                    && (1..=MAX_ASSISTANT_HISTORY_MESSAGE_TOOLS).contains(&tools.len())
            })
    }
}

/// One bounded page in chronological display order. With no continuation the
/// first request returns the newest visible messages.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoryV2Page {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    /// Echoes the selected conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(deserialize_with = "deserialize_messages")]
    pub messages: Vec<AssistantHistoryV2Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<AssistantHistoryToken>,
    /// Only present for the newest page on a carrier that negotiated submit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_proof: Option<AssistantSubmitProof>,
}

impl AssistantHistoryV2Page {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        let mut ids = HashSet::with_capacity(self.messages.len());
        if self.messages.len() > usize::from(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
            || (self.messages.is_empty() && self.next.is_some())
            || !valid_thread(self.thread_id.as_ref())
            || !self
                .messages
                .iter()
                .all(|message| message.valid() && ids.insert(message.id.as_str()))
        {
            return Err(UiaProtocolError::Page);
        }
        Ok(())
    }

    pub fn validate_for(
        &self,
        request: &AssistantHistoryV2Request,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        let limit = usize::from(request.limit.get());
        if self.instance.key.instance_id != request.instance_id
            || self.config_revision != request.config_revision
            || self.thread_id != request.thread_id
            || self.messages.len() > limit
            || (self.next.is_some() && self.messages.len() != limit)
            || (self.submit_proof.is_some() && request.before.is_some())
            || (!request.include_tools
                && self.messages.iter().any(|message| message.tools.is_some()))
        {
            return Err(UiaProtocolError::Page);
        }
        self.validate()
    }
}

fn is_zero(count: &u16) -> bool {
    *count == 0
}

fn deserialize_attachments<'de, D>(
    deserializer: D,
) -> Result<Vec<AssistantHistoryAttachment>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS>(deserializer)
}

fn deserialize_tools<'de, D>(deserializer: D) -> Result<Option<Vec<AssistantUsedTool>>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_HISTORY_MESSAGE_TOOLS>(deserializer).map(Some)
}

fn deserialize_messages<'de, D>(deserializer: D) -> Result<Vec<AssistantHistoryV2Message>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, { MAX_ASSISTANT_HISTORY_PAGE_MESSAGES as usize }>(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use crate::uia::MAX_ASSISTANT_HISTORY_MESSAGE_BYTES;
    use harw_types::ContentDigest;
    use serde_json::{Value, json};

    fn file(seed: usize, name: &str) -> Value {
        json!({"attachment": {
            "id": ContentDigest::of(&seed.to_le_bytes()).to_string(),
            "name": name, "media": "jpeg", "bytes": 8_388_608, "digest": "d4".repeat(32)
        }})
    }

    fn files(count: usize) -> Value {
        (0..count).map(|seed| file(seed, "photo.jpg")).collect()
    }

    fn user() -> Value {
        json!({"id": "user-1", "role": "user", "text": "Look at this", "truncated": false,
               "recorded_at": "2026-11-05T10:00:00Z",
               "attachment_count": 1, "attachments": files(1)})
    }

    fn assistant() -> Value {
        json!({"id": "assistant-1", "role": "assistant", "text": "A photo", "truncated": false,
               "turn": {"purposes": ["explain"], "restriction": "read_only"}})
    }

    fn request() -> Value {
        json!({"instance_id": "assistant-1", "config_revision": 4,
               "thread_id": "thread-2", "limit": 2})
    }

    fn page() -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "config_revision": 4, "thread_id": "thread-2",
            "messages": [user(), assistant()],
            "next": "a1".repeat(32), "submit_proof": "b2".repeat(32)
        })
    }

    fn accepts(request: Value, page: Value) -> TestResult<bool> {
        let request: AssistantHistoryV2Request =
            serde_json::from_value(request).map_err(ctx("history request"))?;
        let page: AssistantHistoryV2Page =
            serde_json::from_value(page).map_err(ctx("history page"))?;
        Ok(page.validate_for(&request).is_ok())
    }

    #[test]
    fn a_page_round_trips_with_its_thread_and_files() -> TestResult {
        assert!(accepts(request(), page())?);
        let decoded: AssistantHistoryV2Page =
            serde_json::from_value(page()).map_err(ctx("page"))?;
        assert_eq!(
            serde_json::to_value(&decoded).map_err(ctx("encode page"))?,
            page()
        );
        let selected: AssistantHistoryV2Request =
            serde_json::from_value(request()).map_err(ctx("request"))?;
        assert_eq!(
            serde_json::to_value(&selected).map_err(ctx("encode request"))?,
            request()
        );
        assert!(decoded.messages[1].recorded_at.is_none());
        let mut path = page();
        path["messages"][0]["path"] = json!("x");
        assert!(serde_json::from_value::<AssistantHistoryV2Page>(path).is_err());
        Ok(())
    }

    #[test]
    fn another_thread_instance_or_revision_is_refused() -> TestResult {
        let mut thread = page();
        thread["thread_id"] = json!("thread-3");
        assert!(!accepts(request(), thread)?);
        let mut canonical = page();
        canonical["thread_id"] = Value::Null;
        assert!(!accepts(request(), canonical)?);
        let mut foreign = page();
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(request(), foreign)?);
        let mut revision = page();
        revision["config_revision"] = json!(5);
        assert!(!accepts(request(), revision)?);
        let mut limit = request();
        limit["limit"] = json!(9);
        assert!(!accepts(limit, page())?);
        Ok(())
    }

    #[test]
    fn files_beyond_the_inline_list_stay_visible_as_a_count() -> TestResult {
        for (count, listed, expected) in [
            (17, 16, true),
            (256, 16, true),
            (257, 16, false),
            (17, 15, false),
            (1, 2, false),
            (0, 1, false),
        ] {
            let mut value = page();
            value["messages"][0]["attachment_count"] = json!(count);
            value["messages"][0]["attachments"] = files(listed);
            assert_eq!(accepts(request(), value)?, expected);
        }
        let mut twice = page();
        twice["messages"][0]["attachment_count"] = json!(2);
        twice["messages"][0]["attachments"] = json!([file(1, "a"), file(1, "b")]);
        assert!(!accepts(request(), twice)?);
        let mut many = page();
        many["messages"][0]["attachments"] = files(17);
        assert!(serde_json::from_value::<AssistantHistoryV2Page>(many).is_err());
        Ok(())
    }

    #[test]
    fn files_and_turns_belong_to_their_own_role() -> TestResult {
        let mut reply = page();
        reply["messages"][1]["attachment_count"] = json!(1);
        reply["messages"][1]["attachments"] = files(1);
        assert!(!accepts(request(), reply)?);
        let mut turn = page();
        turn["messages"][0]["turn"] = json!({"purposes": ["explain"]});
        assert!(!accepts(request(), turn)?);
        let mut empty = page();
        empty["messages"][1]["turn"] = json!({"purposes": []});
        assert!(!accepts(request(), empty)?);
        let mut removed = page();
        removed["messages"][0]["attachments"][0]["missing"] = json!("removed");
        assert!(accepts(request(), removed)?);
        let mut silent = page();
        silent["messages"][0]["text"] = json!("");
        assert!(!accepts(request(), silent)?);
        Ok(())
    }

    #[test]
    fn tools_come_only_on_request_and_never_as_an_empty_list() -> TestResult {
        let web = json!({"tool": "web", "outcome": "done"});
        let mut asked = request();
        asked["include_tools"] = json!(true);
        let decoded: AssistantHistoryV2Request =
            serde_json::from_value(asked.clone()).map_err(ctx("request"))?;
        assert_eq!(
            serde_json::to_value(&decoded).map_err(ctx("encode request"))?,
            asked
        );
        let mut used = page();
        used["messages"][1]["tools"] = json!([web.clone()]);
        assert!(!accepts(request(), used.clone())?);
        assert!(accepts(asked.clone(), used)?);
        // Unknown stays allowed for a client that asked.
        assert!(accepts(asked.clone(), page())?);
        let mut none = page();
        none["messages"][1]["tools"] = json!([]);
        assert!(!accepts(asked.clone(), none)?);
        let mut user = page();
        user["messages"][0]["tools"] = json!([web.clone()]);
        assert!(!accepts(asked, user)?);
        let mut many = page();
        many["messages"][1]["tools"] = json!([web.clone(), web.clone(), web]);
        assert!(serde_json::from_value::<AssistantHistoryV2Page>(many).is_err());
        Ok(())
    }

    #[test]
    fn a_continuation_needs_a_full_page_and_a_proof_the_newest_one() -> TestResult {
        let mut short = page();
        short["messages"] = json!([user()]);
        assert!(!accepts(request(), short.clone())?);
        short["next"] = Value::Null;
        assert!(accepts(request(), short)?);
        let mut older = request();
        older["before"] = json!("e5".repeat(32));
        assert!(!accepts(older.clone(), page())?);
        let mut without_proof = page();
        without_proof["submit_proof"] = Value::Null;
        assert!(accepts(older, without_proof)?);
        Ok(())
    }

    #[test]
    fn a_worst_case_page_fits_the_existing_envelope() -> TestResult {
        let name = "\"".repeat(255);
        let text = "\u{1}".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES);
        let attachments: Value = (0..MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS)
            .map(|seed| {
                let mut value = file(seed, &name);
                value["missing"] = json!("unreadable");
                value
            })
            .collect();
        let messages: Value = (0..MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
            .map(|index| {
                json!({"id": format!("{index}{}", "i".repeat(127)), "role": "user",
                       "text": text.as_str(), "truncated": false,
                       "recorded_at": "2026-11-05T10:00:00.123456789Z",
                       "attachment_count": 256, "attachments": attachments.clone()})
            })
            .collect();
        let mut value = page();
        value["messages"] = messages;
        let page: AssistantHistoryV2Page =
            serde_json::from_value(value).map_err(ctx("maximal page"))?;
        page.validate().map_err(ctx("valid maximal page"))?;
        let bytes = serde_json::to_vec(&page).map_err(ctx("encode maximal page"))?;
        assert!(bytes.len() < MAX_ASSISTANT_HISTORY_MESSAGE_BYTES);
        Ok(())
    }
}
