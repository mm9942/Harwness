//! Second version of the personal turn submission.
//!
//! Separately negotiated as `assistant.submit.v2` with the method
//! `assistant.turn.submit.v2`. It adds purposes, a restriction, the queue
//! choice, a thread and attachments. All IDs are a selection and never a
//! grant: the carrier and its current grant decide as in version 1, which is
//! unchanged and always means the canonical conversation.

use std::num::NonZeroU64;

use harw_types::{ItemId, ThreadId};
use serde::{Deserialize, Deserializer, Serialize};

use super::attachments::{
    AssistantAttachmentId, AssistantAttachmentRef, AssistantAttachmentRefusal,
    MAX_ASSISTANT_ATTACHMENTS, valid_refs,
};
use super::submit_wire::{valid_item, valid_request_id};
use super::{
    AssistantInstanceId, AssistantSubmitProof, MAX_ASSISTANT_SUBMIT_TEXT_BYTES, UiaProtocolError,
};

/// Encoded submit request, including JSON escaping and all file references.
pub const MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES: usize = 64 * 1024;
/// Purposes of one turn.
pub const MAX_ASSISTANT_TURN_PURPOSES: usize = 4;
/// Provider diagnostic shown to the client, as bounded by the provider layer.
pub const MAX_ASSISTANT_PROVIDER_ERROR_CHARS: usize = 512;
const MAX_THREAD_ID_BYTES: usize = 96;
const MAX_PROVIDER_ID_BYTES: usize = 256;

/// What a turn is for. A purpose selects presentation and local rules. It
/// authorizes no tool, retrieval or effect.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantTurnPurpose {
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
    Research,
    Recall,
    Execute,
    FollowUp,
    Reflect,
    Report,
    /// A question about the setup, opened with `/setup` in the text. It is
    /// younger than the others, so a reply names it only to a peer that asked
    /// for it.
    Setup,
}

/// A limit on one turn. It only narrows what the configuration allows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantTurnRestriction {
    ReadOnly,
    NoTools,
    DiscussOnly,
}

impl AssistantTurnRestriction {
    /// Whether this restriction is at least as strict as the requested one.
    #[must_use]
    pub const fn covers(self, requested: Self) -> bool {
        self.rank() >= requested.rank()
    }

    const fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::NoTools => 1,
            Self::DiscussOnly => 2,
        }
    }
}

/// `CurrentHead` keeps the stale-head rule of version 1. Only an explicit
/// `Queue` may wait behind a running reply and bind to the new conversation
/// head when its turn starts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantQueueChoice {
    #[default]
    CurrentHead,
    Queue,
}

impl AssistantQueueChoice {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A human request for one exact authorized assistant conversation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitV2Request {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub proof: AssistantSubmitProof,
    pub request_id: String,
    /// Required also with attachments, since version 1 of the history refuses
    /// an empty message.
    pub text: String,
    /// Empty lets the host resolve the purpose by local rules.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_purposes"
    )]
    pub purposes: Vec<AssistantTurnPurpose>,
    /// Absent adds no restriction. It never lifts a configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<AssistantTurnRestriction>,
    #[serde(default, skip_serializing_if = "AssistantQueueChoice::is_default")]
    pub queue: AssistantQueueChoice,
    /// Absent selects the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_refs"
    )]
    pub attachments: Vec<AssistantAttachmentRef>,
}

impl AssistantSubmitV2Request {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if !valid_request_id(&self.request_id)
            || self.text.len() > MAX_ASSISTANT_SUBMIT_TEXT_BYTES
            || self.text.trim().is_empty()
            || self
                .text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
            || !distinct_purposes(&self.purposes)
            || !valid_thread(self.thread_id.as_ref())
            || !valid_refs(&self.attachments)
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// The purposes and restriction the host applied to a reply.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantEffectiveTurn {
    #[serde(deserialize_with = "deserialize_purposes")]
    pub purposes: Vec<AssistantTurnPurpose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<AssistantTurnRestriction>,
}

impl AssistantEffectiveTurn {
    pub(super) fn valid(&self) -> bool {
        !self.purposes.is_empty() && distinct_purposes(&self.purposes)
    }
}

/// A provider's own answer to a failed call, such as its limit on images.
/// Bounded diagnostic for the client only: never a raw body and never logged.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProviderError {
    pub provider: String,
    /// HTTP status, absent when the provider gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Zero means due now. Absent means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Absent when the provider gave no text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl AssistantProviderError {
    /// Clean and bound the provider's own text, keeping its words.
    pub fn new(
        provider: String,
        status: Option<u16>,
        retry_after_secs: Option<u64>,
        message: Option<&str>,
    ) -> Result<Self, UiaProtocolError> {
        let message = message.and_then(|text| {
            let line: String = text
                .chars()
                .filter_map(display_char)
                .take(MAX_ASSISTANT_PROVIDER_ERROR_CHARS)
                .collect();
            let line = line.trim();
            (!line.is_empty()).then(|| line.to_owned())
        });
        let error = Self {
            provider,
            status,
            retry_after_secs,
            message,
        };
        error.validate()?;
        Ok(error)
    }

    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.provider.len() > MAX_PROVIDER_ID_BYTES
            || !super::safe_text(&self.provider, MAX_PROVIDER_ID_BYTES)
            || self
                .status
                .is_some_and(|status| !(100..=599).contains(&status))
            || self
                .message
                .as_deref()
                .is_some_and(|text| !super::safe_text(text, MAX_ASSISTANT_PROVIDER_ERROR_CHARS))
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// Only a confirmed durable pair of messages yields `Completed`. All outcomes
/// except `RefreshRequired` are certain.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSubmitV2Outcome {
    Completed {
        user_message: ItemId,
        assistant_message: ItemId,
        turn: AssistantEffectiveTurn,
    },
    /// As in version 1: stale or inconclusive. Refresh the exact history and
    /// never resend blindly.
    RefreshRequired,
    /// Stopped before the reply was committed.
    Stopped {
        /// Absent when no stored user message is confirmed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_message: Option<ItemId>,
    },
    /// Left the queue before its turn started. Nothing was stored.
    Withdrawn,
    /// Not accepted. Nothing was stored.
    QueueFull,
    /// Nothing was sent to a provider.
    AttachmentRefused {
        /// The refused file, absent when the reason concerns all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<AssistantAttachmentId>,
        reason: AssistantAttachmentRefusal,
    },
    /// It is certain that no reply was committed. An uncertain failure is
    /// reported as `RefreshRequired`.
    Failed {
        /// Absent when no stored user message is confirmed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_message: Option<ItemId>,
        error: AssistantProviderError,
    },
}

/// Correlated outcome with no plaintext message data. The call stays open
/// while a message waits. Its queue position is read on the live carrier.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitV2Reply {
    pub request_id: String,
    /// Echoes the selected conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub outcome: AssistantSubmitV2Outcome,
}

impl AssistantSubmitV2Reply {
    pub fn validate_for(&self, request: &AssistantSubmitV2Request) -> Result<(), UiaProtocolError> {
        request.validate()?;
        let valid = match &self.outcome {
            AssistantSubmitV2Outcome::Completed {
                user_message,
                assistant_message,
                turn,
            } => {
                valid_pair(user_message, assistant_message)
                    && turn.valid()
                    // A peer that did not name this value may not know it, and
                    // an unknown one would make its whole reply unreadable.
                    && (!turn.purposes.contains(&AssistantTurnPurpose::Setup)
                        || request.purposes.contains(&AssistantTurnPurpose::Setup))
                    && request.restriction.is_none_or(|requested| {
                        turn.restriction
                            .is_some_and(|effective| effective.covers(requested))
                    })
            }
            AssistantSubmitV2Outcome::RefreshRequired => true,
            AssistantSubmitV2Outcome::Stopped { user_message } => {
                user_message.as_ref().is_none_or(valid_item)
            }
            AssistantSubmitV2Outcome::Withdrawn | AssistantSubmitV2Outcome::QueueFull => {
                request.queue == AssistantQueueChoice::Queue
            }
            AssistantSubmitV2Outcome::AttachmentRefused { attachment, .. } => {
                !request.attachments.is_empty()
                    && attachment
                        .is_none_or(|id| request.attachments.iter().any(|file| file.id == id))
            }
            AssistantSubmitV2Outcome::Failed {
                user_message,
                error,
            } => user_message.as_ref().is_none_or(valid_item) && error.validate().is_ok(),
        };
        if !valid || self.request_id != request.request_id || self.thread_id != request.thread_id {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// An absent thread is valid and means the canonical conversation.
pub(super) fn valid_thread(thread: Option<&ThreadId>) -> bool {
    thread.is_none_or(|thread| {
        thread.as_str().len() <= MAX_THREAD_ID_BYTES && super::opaque_token(thread.as_str())
    })
}

/// The two different items of one committed turn.
pub(super) fn valid_pair(user: &ItemId, assistant: &ItemId) -> bool {
    user != assistant && valid_item(user) && valid_item(assistant)
}

fn distinct_purposes(purposes: &[AssistantTurnPurpose]) -> bool {
    purposes.len() <= MAX_ASSISTANT_TURN_PURPOSES
        && purposes
            .iter()
            .enumerate()
            .all(|(index, purpose)| !purposes[..index].contains(purpose))
}

fn display_char(ch: char) -> Option<char> {
    match ch {
        '\u{061c}'
        | '\u{200e}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{206f}' => None,
        ch if ch.is_control() || ch.is_whitespace() => Some(' '),
        ch => Some(ch),
    }
}

fn deserialize_purposes<'de, D>(deserializer: D) -> Result<Vec<AssistantTurnPurpose>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_TURN_PURPOSES>(deserializer)
}

fn deserialize_refs<'de, D>(deserializer: D) -> Result<Vec<AssistantAttachmentRef>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_ATTACHMENTS>(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, missing};
    use crate::uia::AssistantSubmitRequest;
    use harw_types::ContentDigest;
    use serde_json::{Value, json};

    fn body() -> Value {
        json!({"instance_id": "assistant-1", "config_revision": 4, "proof": "c3".repeat(32),
               "request_id": "request-1", "text": "hello"})
    }

    fn attachment(id: &str) -> Value {
        json!({"id": id.repeat(32), "digest": "d4".repeat(32), "bytes": 5})
    }

    /// The minimal body with one more or replaced field.
    fn with(name: &str, value: Value) -> Value {
        let mut request = body();
        request[name] = value;
        request
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantSubmitV2Request =
            serde_json::from_value(request).map_err(ctx("submit request"))?;
        Ok(request.validate().is_ok())
    }

    fn completed(turn: Value) -> Value {
        json!({"status": "completed", "user_message": "user-1",
               "assistant_message": "assistant-1", "turn": turn})
    }

    fn accepts(request: Value, outcome: Value) -> TestResult<bool> {
        let request: AssistantSubmitV2Request =
            serde_json::from_value(request).map_err(ctx("submit request"))?;
        let mut reply = json!({"request_id": "request-1", "outcome": outcome});
        if let Some(thread) = &request.thread_id {
            reply["thread_id"] = json!(thread.as_str());
        }
        let reply: AssistantSubmitV2Reply =
            serde_json::from_value(reply).map_err(ctx("submit reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    #[test]
    fn a_minimal_request_has_only_the_version_1_keys() -> TestResult {
        let request: AssistantSubmitV2Request =
            serde_json::from_value(body()).map_err(ctx("minimal"))?;
        request.validate().map_err(ctx("valid minimal"))?;
        assert_eq!(request.queue, AssistantQueueChoice::CurrentHead);
        assert!(request.restriction.is_none() && request.thread_id.is_none());
        assert_eq!(
            serde_json::to_value(&request).map_err(ctx("encode minimal"))?,
            body()
        );
        let first: AssistantSubmitRequest =
            serde_json::from_value(body()).map_err(ctx("version 1"))?;
        assert_eq!(
            serde_json::to_string(&first).map_err(ctx("encode version 1"))?,
            format!(
                "{{\"instance_id\":\"assistant-1\",\"config_revision\":4,\"proof\":\"{}\",\
                 \"request_id\":\"request-1\",\"text\":\"hello\"}}",
                "c3".repeat(32)
            )
        );
        let files = with("attachments", json!([attachment("a1")]));
        assert!(serde_json::from_value::<AssistantSubmitRequest>(files.clone()).is_err());
        assert!(valid(files)?);
        let unknown = with("path", json!(1));
        assert!(serde_json::from_value::<AssistantSubmitV2Request>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn every_optional_field_uses_its_wire_name() -> TestResult {
        let mut value = body();
        value["purposes"] = json!(["explore_idea", "follow_up"]);
        value["restriction"] = json!("discuss_only");
        value["queue"] = json!("queue");
        value["thread_id"] = json!("thread-2");
        value["attachments"] = json!([attachment("a1")]);
        let request: AssistantSubmitV2Request =
            serde_json::from_value(value.clone()).map_err(ctx("full request"))?;
        request.validate().map_err(ctx("valid full request"))?;
        assert_eq!(
            request.purposes,
            [
                AssistantTurnPurpose::ExploreIdea,
                AssistantTurnPurpose::FollowUp
            ]
        );
        assert_eq!(
            serde_json::to_value(&request).map_err(ctx("encode full request"))?,
            value
        );
        Ok(())
    }

    #[test]
    fn text_purposes_thread_and_files_are_bounded() -> TestResult {
        let mut silent = with("attachments", json!([attachment("a1")]));
        silent["text"] = json!(" \n");
        assert!(!valid(silent)?);
        assert!(!valid(with("text", json!("a\u{1}")))?);
        assert!(!valid(with(
            "text",
            json!("a".repeat(MAX_ASSISTANT_SUBMIT_TEXT_BYTES + 1))
        ))?);
        assert!(!valid(with("purposes", json!(["plan", "plan"])))?);
        let five = with(
            "purposes",
            json!(["plan", "draft", "recall", "report", "explain"]),
        );
        assert!(serde_json::from_value::<AssistantSubmitV2Request>(five).is_err());
        assert!(valid(with("thread_id", json!("t".repeat(96))))?);
        assert!(!valid(with("thread_id", json!("t".repeat(97))))?);
        assert!(!valid(with("thread_id", json!("../other")))?);
        let twice = with("attachments", json!([attachment("a1"), attachment("a1")]));
        assert!(!valid(twice)?);
        let many = with(
            "attachments",
            Value::Array(vec![attachment("a1"); MAX_ASSISTANT_ATTACHMENTS + 1]),
        );
        assert!(serde_json::from_value::<AssistantSubmitV2Request>(many).is_err());
        Ok(())
    }

    #[test]
    fn an_effective_restriction_never_becomes_weaker() -> TestResult {
        let plain = json!({"purposes": ["converse"]});
        assert!(accepts(body(), completed(plain.clone()))?);
        let limited = with("restriction", json!("no_tools"));
        assert!(!accepts(limited.clone(), completed(plain))?);
        for (effective, expected) in [
            ("read_only", false),
            ("no_tools", true),
            ("discuss_only", true),
        ] {
            let turn = json!({"purposes": ["converse"], "restriction": effective});
            assert_eq!(accepts(limited.clone(), completed(turn))?, expected);
        }
        assert!(!accepts(body(), completed(json!({"purposes": []})))?);
        assert!(serde_json::from_value::<AssistantEffectiveTurn>(json!({})).is_err());
        let mut same = completed(json!({"purposes": ["converse"]}));
        same["assistant_message"] = json!("user-1");
        assert!(!accepts(body(), same)?);
        Ok(())
    }

    #[test]
    fn a_setup_turn_is_named_only_to_a_peer_that_asked_for_it() -> TestResult {
        assert_eq!(
            serde_json::to_value(AssistantTurnPurpose::Setup).map_err(ctx("purpose"))?,
            json!("setup")
        );
        let setup = completed(json!({"purposes": ["setup"], "restriction": "no_tools"}));
        assert!(!accepts(body(), setup.clone())?);
        let explain = with("purposes", json!(["explain"]));
        assert!(!accepts(explain, setup.clone())?);
        let asked = with("purposes", json!(["setup"]));
        assert!(accepts(asked.clone(), setup)?);
        let explained = completed(json!({"purposes": ["explain"], "restriction": "no_tools"}));
        assert!(accepts(body(), explained.clone())?);
        assert!(accepts(asked, explained)?);
        Ok(())
    }

    #[test]
    fn a_reply_stays_in_its_thread_and_request() -> TestResult {
        let request: AssistantSubmitV2Request =
            serde_json::from_value(with("thread_id", json!("thread-2"))).map_err(ctx("request"))?;
        let mut reply = AssistantSubmitV2Reply {
            request_id: request.request_id.clone(),
            thread_id: request.thread_id.clone(),
            outcome: AssistantSubmitV2Outcome::RefreshRequired,
        };
        reply.validate_for(&request).map_err(ctx("exact reply"))?;
        reply.thread_id = None;
        assert!(reply.validate_for(&request).is_err());
        reply.thread_id = Some(ThreadId::try_from_str("thread-3").map_err(ctx("thread"))?);
        assert!(reply.validate_for(&request).is_err());
        reply.thread_id.clone_from(&request.thread_id);
        reply.request_id = "request-2".into();
        assert!(reply.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn queue_and_attachment_outcomes_need_a_matching_request() -> TestResult {
        for status in ["withdrawn", "queue_full"] {
            assert!(!accepts(body(), json!({"status": status}))?);
            let queued = with("queue", json!("queue"));
            assert!(accepts(queued, json!({"status": status}))?);
        }
        let refused = |id: &str| {
            json!({"status": "attachment_refused", "attachment": id.repeat(32),
                   "reason": "unsupported_by_model"})
        };
        let files = with("attachments", json!([attachment("a1")]));
        assert!(accepts(files.clone(), refused("a1"))?);
        assert!(!accepts(files.clone(), refused("b2"))?);
        assert!(!accepts(body(), refused("a1"))?);
        let all = json!({"status": "attachment_refused", "reason": "too_large"});
        assert!(accepts(files, all)?);
        assert!(accepts(body(), json!({"status": "stopped"}))?);
        let malformed = json!({"status": "stopped", "user_message": "a b"});
        assert!(!accepts(body(), malformed)?);
        let failed = |status: u16| {
            json!({"status": "failed",
                   "error": {"provider": "provider", "status": status}})
        };
        assert!(accepts(body(), failed(413))?);
        assert!(!accepts(body(), failed(42))?);
        Ok(())
    }

    #[test]
    fn a_provider_keeps_its_own_words_in_bounded_form() -> TestResult {
        let error = |message: Option<&str>| {
            AssistantProviderError::new("provider".into(), Some(400), None, message)
                .map_err(ctx("provider error"))
        };
        assert_eq!(
            error(Some("Too many images:\nmaximum is 100\u{202e}.\t"))?
                .message
                .as_deref(),
            Some("Too many images: maximum is 100.")
        );
        assert_eq!(error(Some("a\u{2028}b"))?.message.as_deref(), Some("a b"));
        let long = error(Some(&"ä".repeat(MAX_ASSISTANT_PROVIDER_ERROR_CHARS + 1)))?
            .message
            .ok_or_else(missing("long message"))?;
        assert_eq!(long.chars().count(), MAX_ASSISTANT_PROVIDER_ERROR_CHARS);
        assert!(error(Some(" \n\u{200f}"))?.message.is_none());
        assert!(error(None)?.message.is_none());
        let due = AssistantProviderError::new("provider".into(), Some(429), Some(0), None)
            .map_err(ctx("due now"))?;
        let unknown = AssistantProviderError::new("provider".into(), Some(429), None, None)
            .map_err(ctx("unknown delay"))?;
        assert!(due != unknown);
        assert_eq!(
            serde_json::to_value(&unknown).map_err(ctx("encode"))?,
            json!({"provider": "provider", "status": 429})
        );
        assert!(AssistantProviderError::new("a\nb".into(), None, None, None).is_err());
        assert!(AssistantProviderError::new("p".repeat(257), None, None, None).is_err());
        Ok(())
    }

    #[test]
    fn a_maximal_request_fits_its_message_limit() -> TestResult {
        let mut request: AssistantSubmitV2Request =
            serde_json::from_value(body()).map_err(ctx("request"))?;
        request.instance_id =
            AssistantInstanceId::parse(&"i".repeat(96)).map_err(ctx("instance"))?;
        request.config_revision = NonZeroU64::MAX;
        request.request_id = "r".repeat(96);
        request.text = "\"".repeat(MAX_ASSISTANT_SUBMIT_TEXT_BYTES);
        request.purposes = vec![
            AssistantTurnPurpose::ExploreIdea,
            AssistantTurnPurpose::Research,
            AssistantTurnPurpose::Converse,
            AssistantTurnPurpose::FollowUp,
        ];
        request.restriction = Some(AssistantTurnRestriction::DiscussOnly);
        request.queue = AssistantQueueChoice::Queue;
        request.thread_id = Some(ThreadId::try_from_str("t".repeat(96)).map_err(ctx("thread"))?);
        request.attachments = (0..MAX_ASSISTANT_ATTACHMENTS)
            .map(|seed| AssistantAttachmentRef {
                id: AssistantAttachmentId::from_opaque_digest(ContentDigest::of(
                    &seed.to_le_bytes(),
                )),
                digest: ContentDigest::of(b"content"),
                bytes: 262_144,
            })
            .collect();
        request.validate().map_err(ctx("maximal request"))?;
        let bytes = serde_json::to_vec(&request).map_err(ctx("encode maximal"))?;
        assert!(bytes.len() < MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES);
        Ok(())
    }
}
