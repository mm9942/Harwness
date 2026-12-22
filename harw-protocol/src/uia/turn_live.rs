//! Live view of one personal conversation on its own exclusive carrier.
//!
//! Separately negotiated as `assistant.turn-live.v1` with the single method
//! `assistant.turn.live`. Every call has one request and one reply: `next` is
//! a bounded long poll, because each private reply needs its own delivery
//! check. All IDs are a selection and never a grant. Live text is
//! provisional: it is no receipt, notice or unread item, and only the
//! committed history has authority. Submit and history version 1 are
//! unchanged.

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU64},
};

use harw_types::{ContentDigest, ItemId, ThreadId};
use serde::{Deserialize, Deserializer, Serialize};

use super::submit_wire::{valid_item, valid_request_id};
use super::submit2::{AssistantProviderError, valid_pair, valid_thread};
use super::{AssistantCapability, AssistantInstanceId, AssistantInstanceRef, UiaProtocolError};

/// Encoded request or reply, including worst-case JSON escaping.
pub const MAX_ASSISTANT_LIVE_MESSAGE_BYTES: usize = 64 * 1024;
/// Reply text of one frame.
pub const MAX_ASSISTANT_LIVE_DELTA_BYTES: usize = 4 * 1024;
/// Frames of one reply.
pub const MAX_ASSISTANT_LIVE_BATCH_EVENTS: usize = 16;
/// Reply and provider text of all frames of one reply.
pub const MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES: usize = 8 * 1024;
/// Text a host keeps in memory per turn to continue a reader.
pub const MAX_ASSISTANT_LIVE_BUFFER_BYTES: usize = 64 * 1024;
/// Messages waiting in one conversation.
pub const MAX_ASSISTANT_LIVE_QUEUE: usize = 8;
/// Longest wait for a new frame, below the idle timeout of the carrier.
pub const MAX_ASSISTANT_LIVE_WAIT_MS: u16 = 25_000;

/// One in-memory stream of a conversation. A restarted host issues a new one.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantLiveStreamId(ContentDigest);

impl AssistantLiveStreamId {
    /// Wrap a server-issued random stream handle.
    #[must_use]
    pub const fn from_opaque_digest(value: ContentDigest) -> Self {
        Self(value)
    }
}

/// The last frame a reader has adopted.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLiveCursor {
    pub stream: AssistantLiveStreamId,
    pub sequence: NonZeroU64,
}

/// One call for one exact authorized conversation.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLiveRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    /// Absent selects the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub action: AssistantLiveAction,
}

/// `Stop` and `Withdraw` act only on the sender's own request.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLiveAction {
    /// Frames after the cursor, or the start of the stream without one.
    Next {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<AssistantLiveCursor>,
        /// Zero answers immediately.
        #[serde(default)]
        wait_ms: u16,
    },
    Queue,
    /// Cancel this foreground reply only, never a detached job.
    Stop {
        request_id: String,
    },
    /// Remove a message that is still queued.
    Withdraw {
        request_id: String,
    },
}

impl AssistantLiveAction {
    /// The permission the host has to check for this action.
    #[must_use]
    pub const fn capability(&self) -> AssistantCapability {
        match self {
            Self::Next { .. } => AssistantCapability::ReadConversation,
            Self::Queue | Self::Stop { .. } | Self::Withdraw { .. } => {
                AssistantCapability::SendMessage
            }
        }
    }

    const fn error(&self) -> UiaProtocolError {
        match self {
            Self::Next { .. } => UiaProtocolError::Page,
            Self::Queue | Self::Stop { .. } | Self::Withdraw { .. } => UiaProtocolError::Submit,
        }
    }
}

impl AssistantLiveRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        let valid = match &self.action {
            AssistantLiveAction::Next { wait_ms, .. } => *wait_ms <= MAX_ASSISTANT_LIVE_WAIT_MS,
            AssistantLiveAction::Queue => true,
            AssistantLiveAction::Stop { request_id }
            | AssistantLiveAction::Withdraw { request_id } => valid_request_id(request_id),
        };
        if !valid || !valid_thread(self.thread_id.as_ref()) {
            return Err(self.action.error());
        }
        Ok(())
    }
}

/// One frame at its position in the stream.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLiveEvent {
    pub sequence: NonZeroU64,
    pub frame: AssistantLiveFrame,
}

/// Each turn ends with exactly one `Committed` or `Ended`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLiveFrame {
    /// The newest committed item where the stream starts.
    Snapshot {
        /// Absent for an empty conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<ItemId>,
    },
    Started {
        turn: NonZeroU64,
        /// Only present for the device that sent the message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Provisional reply text at this byte offset, never reasoning.
    Delta {
        turn: NonZeroU64,
        offset: u32,
        text: String,
    },
    /// The text before this byte offset is missing.
    Gap {
        turn: NonZeroU64,
        resume_offset: u32,
    },
    /// The committed messages replace all provisional text of the turn.
    Committed {
        turn: NonZeroU64,
        user_message: ItemId,
        assistant_message: ItemId,
    },
    Ended {
        turn: NonZeroU64,
        reason: AssistantLiveEnd,
    },
}

impl AssistantLiveFrame {
    /// The turn of this frame, absent for a snapshot.
    #[must_use]
    pub const fn turn(&self) -> Option<NonZeroU64> {
        match self {
            Self::Snapshot { .. } => None,
            Self::Started { turn, .. }
            | Self::Delta { turn, .. }
            | Self::Gap { turn, .. }
            | Self::Committed { turn, .. }
            | Self::Ended { turn, .. } => Some(*turn),
        }
    }
}

/// Why a turn ended without a confirmed pair of messages.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLiveEnd {
    /// Stopped before the reply was committed.
    Stopped,
    /// It is certain that no reply was committed.
    Failed { error: AssistantProviderError },
    /// Inconclusive. Read the committed history and never resend blindly.
    RefreshRequired,
}

/// The answer to one call, for the exact conversation of the request.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLiveReply {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub result: AssistantLiveResult,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLiveResult {
    Frames {
        /// Position of the last frame. An empty batch repeats the old one.
        cursor: AssistantLiveCursor,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "deserialize_events"
        )]
        events: Vec<AssistantLiveEvent>,
    },
    /// The position is evicted, from before a restart or no longer readable.
    /// Load the committed history, then start without a cursor.
    UseHistory,
    Queue {
        /// Whether a reply is running in this conversation.
        running: bool,
        /// Only the caller's own messages.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "deserialize_waiting"
        )]
        waiting: Vec<AssistantQueuedMessage>,
    },
    Stop {
        request_id: String,
        outcome: AssistantStopOutcome,
    },
    Withdraw {
        request_id: String,
        outcome: AssistantWithdrawOutcome,
    },
}

/// The position counts all waiting messages, including those of others.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantQueuedMessage {
    pub request_id: String,
    pub position: NonZeroU16,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantStopOutcome {
    StoppedBeforeCommit,
    AlreadyCommitted {
        user_message: ItemId,
        assistant_message: ItemId,
    },
    /// Still queued. Withdraw it instead.
    NotRunning,
    /// Read the committed history.
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWithdrawOutcome {
    Withdrawn,
    AlreadyStarted,
    Unknown,
}

impl AssistantLiveReply {
    pub fn validate_for(&self, request: &AssistantLiveRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        self.instance.validate()?;
        let valid = match (&request.action, &self.result) {
            (
                AssistantLiveAction::Next { after, .. },
                AssistantLiveResult::Frames { cursor, events },
            ) => valid_frames(*after, *cursor, events),
            (AssistantLiveAction::Next { after, .. }, AssistantLiveResult::UseHistory) => {
                after.is_some()
            }
            (AssistantLiveAction::Queue, AssistantLiveResult::Queue { waiting, .. }) => {
                valid_queue(waiting)
            }
            (
                AssistantLiveAction::Stop { request_id },
                AssistantLiveResult::Stop {
                    request_id: stopped,
                    outcome,
                },
            ) => {
                stopped == request_id
                    && match outcome {
                        AssistantStopOutcome::AlreadyCommitted {
                            user_message,
                            assistant_message,
                        } => valid_pair(user_message, assistant_message),
                        AssistantStopOutcome::StoppedBeforeCommit
                        | AssistantStopOutcome::NotRunning
                        | AssistantStopOutcome::Unknown => true,
                    }
            }
            (
                AssistantLiveAction::Withdraw { request_id },
                AssistantLiveResult::Withdraw {
                    request_id: withdrawn,
                    ..
                },
            ) => withdrawn == request_id,
            _ => false,
        };
        if !valid
            || self.instance.key.instance_id != request.instance_id
            || self.config_revision != request.config_revision
            || self.thread_id != request.thread_id
        {
            return Err(request.action.error());
        }
        Ok(())
    }
}

fn valid_queue(waiting: &[AssistantQueuedMessage]) -> bool {
    let mut ids = HashSet::with_capacity(waiting.len());
    waiting.len() <= MAX_ASSISTANT_LIVE_QUEUE
        && waiting
            .iter()
            .all(|row| valid_request_id(&row.request_id) && ids.insert(row.request_id.as_str()))
        && waiting
            .windows(2)
            .all(|pair| pair[0].position < pair[1].position)
}

/// Check one batch against the position the reader named. After a cursor the
/// first text of a turn may start at any offset.
fn valid_frames(
    after: Option<AssistantLiveCursor>,
    cursor: AssistantLiveCursor,
    events: &[AssistantLiveEvent],
) -> bool {
    if events.len() > MAX_ASSISTANT_LIVE_BATCH_EVENTS
        || after.is_some_and(|after| after.stream != cursor.stream)
        // A stream without a cursor always starts with its durable position.
        || (after.is_none() && events.is_empty())
    {
        return false;
    }
    let mut sequence = after.map_or(0, |after| after.sequence.get());
    let (mut turn, mut closed, mut end, mut bytes) = (0, true, None::<u32>, 0usize);
    for (index, event) in events.iter().enumerate() {
        if event.sequence.get() <= sequence {
            return false;
        }
        sequence = event.sequence.get();
        let snapshot = matches!(event.frame, AssistantLiveFrame::Snapshot { .. });
        if snapshot != (index == 0 && after.is_none()) {
            return false;
        }
        if let Some(current) = event.frame.turn().map(NonZeroU64::get) {
            if current > turn {
                // Each turn ends with exactly one Committed or Ended.
                if !closed {
                    return false;
                }
                (turn, closed, end) = (current, false, None);
            } else if current < turn
                || closed
                || matches!(event.frame, AssistantLiveFrame::Started { .. })
            {
                return false;
            }
        }
        match &event.frame {
            AssistantLiveFrame::Snapshot { head } => {
                if !head.as_ref().is_none_or(valid_item) {
                    return false;
                }
            }
            AssistantLiveFrame::Started { request_id, .. } => {
                if !request_id.as_deref().is_none_or(valid_request_id) {
                    return false;
                }
                end = Some(0);
            }
            AssistantLiveFrame::Delta { offset, text, .. } => {
                let next = u32::try_from(text.len())
                    .ok()
                    .and_then(|len| offset.checked_add(len));
                if text.is_empty()
                    || text.len() > MAX_ASSISTANT_LIVE_DELTA_BYTES
                    || next.is_none()
                    || end.is_some_and(|end| end != *offset)
                {
                    return false;
                }
                end = next;
                bytes += text.len();
            }
            AssistantLiveFrame::Gap { resume_offset, .. } => {
                if *resume_offset <= end.unwrap_or(0) {
                    return false;
                }
                end = Some(*resume_offset);
            }
            AssistantLiveFrame::Committed {
                user_message,
                assistant_message,
                ..
            } => {
                if !valid_pair(user_message, assistant_message) {
                    return false;
                }
                closed = true;
            }
            AssistantLiveFrame::Ended { reason, .. } => {
                if let AssistantLiveEnd::Failed { error } = reason {
                    if error.validate().is_err() {
                        return false;
                    }
                    bytes += error.message.as_deref().map_or(0, str::len);
                }
                closed = true;
            }
        }
    }
    bytes <= MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES && cursor.sequence.get() == sequence
}

fn deserialize_events<'de, D>(deserializer: D) -> Result<Vec<AssistantLiveEvent>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_LIVE_BATCH_EVENTS>(deserializer)
}

fn deserialize_waiting<'de, D>(deserializer: D) -> Result<Vec<AssistantQueuedMessage>, D::Error>
where
    D: Deserializer<'de>,
{
    super::deserialize_rows::<_, _, MAX_ASSISTANT_LIVE_QUEUE>(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(action: Value) -> Value {
        json!({"instance_id": "assistant-1", "config_revision": 4,
               "thread_id": "thread-2", "action": action})
    }

    fn reply(result: Value) -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "config_revision": 4, "thread_id": "thread-2", "result": result
        })
    }

    fn check(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantLiveRequest =
            serde_json::from_value(request).map_err(ctx("live request"))?;
        let reply: AssistantLiveReply = serde_json::from_value(reply).map_err(ctx("live reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn cursor(sequence: u64) -> Value {
        json!({"stream": "c3".repeat(32), "sequence": sequence})
    }

    fn start() -> Value {
        request(json!({"kind": "next"}))
    }

    fn after(sequence: u64) -> Value {
        request(json!({"kind": "next", "after": cursor(sequence), "wait_ms": 25_000}))
    }

    /// Number the frames from `first` on and end with the matching cursor.
    fn frames(first: u64, frames: &[Value]) -> Value {
        let mut last = first.saturating_sub(1);
        let mut events = Vec::with_capacity(frames.len());
        for frame in frames {
            last += 1;
            events.push(json!({"sequence": last, "frame": frame}));
        }
        reply(json!({"kind": "frames", "cursor": cursor(last), "events": events}))
    }

    fn snapshot() -> Value {
        json!({"kind": "snapshot", "head": "item-1"})
    }

    fn started(turn: u64) -> Value {
        json!({"kind": "started", "turn": turn, "request_id": "request-1"})
    }

    fn delta(turn: u64, offset: u32, text: &str) -> Value {
        json!({"kind": "delta", "turn": turn, "offset": offset, "text": text})
    }

    fn gap(turn: u64, resume_offset: u32) -> Value {
        json!({"kind": "gap", "turn": turn, "resume_offset": resume_offset})
    }

    fn committed(turn: u64) -> Value {
        json!({"kind": "committed", "turn": turn,
               "user_message": "user-1", "assistant_message": "assistant-1"})
    }

    fn stopped(turn: u64) -> Value {
        json!({"kind": "ended", "turn": turn, "reason": {"kind": "stopped"}})
    }

    #[test]
    fn only_following_works_with_the_read_permission() -> TestResult {
        for (action, capability) in [
            (
                json!({"kind": "next"}),
                AssistantCapability::ReadConversation,
            ),
            (json!({"kind": "queue"}), AssistantCapability::SendMessage),
            (
                json!({"kind": "stop", "request_id": "request-1"}),
                AssistantCapability::SendMessage,
            ),
            (
                json!({"kind": "withdraw", "request_id": "request-1"}),
                AssistantCapability::SendMessage,
            ),
        ] {
            let decoded: AssistantLiveRequest =
                serde_json::from_value(request(action)).map_err(ctx("request"))?;
            decoded.validate().map_err(ctx("valid request"))?;
            assert_eq!(decoded.action.capability(), capability);
        }
        Ok(())
    }

    #[test]
    fn a_reply_is_followed_from_its_start_to_the_commit() -> TestResult {
        let whole = frames(
            1,
            &[
                snapshot(),
                started(1),
                delta(1, 0, "Grüße"),
                delta(1, 7, " an"),
                committed(1),
            ],
        );
        assert!(check(start(), whole.clone())?);
        let decoded: AssistantLiveReply =
            serde_json::from_value(whole.clone()).map_err(ctx("whole reply"))?;
        assert_eq!(
            serde_json::to_value(&decoded).map_err(ctx("encode reply"))?,
            whole
        );
        let empty = frames(1, &[json!({"kind": "snapshot"})]);
        assert!(check(start(), empty)?);
        let next_turn = [snapshot(), started(1), stopped(1), started(2)];
        assert!(check(start(), frames(1, &next_turn))?);
        Ok(())
    }

    #[test]
    fn a_reader_continues_after_its_cursor() -> TestResult {
        let rest = frames(4, &[delta(1, 7, " an"), gap(1, 40), delta(1, 40, "!")]);
        assert!(check(after(3), rest)?);
        assert!(check(after(3), frames(4, &[committed(1), started(2)]))?);
        // A wait without news repeats the cursor.
        assert!(check(after(3), frames(4, &[]))?);
        assert!(!check(after(3), frames(5, &[]))?);
        assert!(!check(start(), frames(4, &[]))?);
        let gone = reply(json!({"kind": "use_history"}));
        assert!(check(after(3), gone.clone())?);
        assert!(!check(start(), gone)?);
        Ok(())
    }

    #[test]
    fn frames_of_another_position_or_order_are_refused() -> TestResult {
        let mut other = frames(4, &[committed(1)]);
        other["result"]["cursor"]["stream"] = json!("d4".repeat(32));
        assert!(!check(after(3), other)?);
        let mut ahead = frames(4, &[committed(1)]);
        ahead["result"]["cursor"]["sequence"] = json!(5);
        assert!(!check(after(3), ahead)?);
        assert!(!check(after(4), frames(4, &[committed(1)]))?);
        let mut repeated = frames(1, &[snapshot(), started(1)]);
        repeated["result"]["events"][1]["sequence"] = json!(1);
        repeated["result"]["cursor"]["sequence"] = json!(1);
        assert!(!check(start(), repeated)?);
        assert!(!check(after(3), frames(4, &[snapshot()]))?);
        for bad in [
            vec![started(1)],
            vec![snapshot(), snapshot()],
            vec![snapshot(), started(1), started(1)],
            vec![snapshot(), started(1), started(2)],
            vec![snapshot(), started(2), stopped(2), started(1)],
            vec![snapshot(), started(1), delta(1, 1, "a")],
            vec![snapshot(), started(1), delta(1, 0, "ab"), delta(1, 3, "c")],
            vec![snapshot(), started(1), delta(1, 0, "ab"), gap(1, 2)],
            vec![snapshot(), started(1), gap(1, 0)],
            vec![snapshot(), started(1), delta(1, 0, "")],
            vec![snapshot(), started(1), committed(1), delta(1, 0, "a")],
            vec![snapshot(), started(1), committed(1), stopped(1)],
            vec![snapshot(), started(1), stopped(1), committed(1)],
        ] {
            assert!(!check(start(), frames(1, &bad))?);
        }
        Ok(())
    }

    #[test]
    fn frame_and_batch_text_is_bounded() -> TestResult {
        let full = "a".repeat(MAX_ASSISTANT_LIVE_DELTA_BYTES);
        let two = [delta(1, 0, &full), delta(1, 4096, &full)];
        assert!(check(after(3), frames(4, &two))?);
        let [first, second] = two;
        let three = [first, second, delta(1, 8192, "a")];
        assert!(!check(after(3), frames(4, &three))?);
        assert!(!check(
            after(3),
            frames(4, &[delta(1, 0, &format!("{full}a"))])
        )?);
        assert!(!check(after(3), frames(4, &[delta(1, u32::MAX, "a")]))?);
        let many: Vec<_> = (1..=17).map(stopped).collect();
        assert!(serde_json::from_value::<AssistantLiveReply>(frames(4, &many)).is_err());
        let mut waiting = start();
        waiting["action"]["wait_ms"] = json!(25_001);
        assert!(!check(waiting, frames(1, &[snapshot()]))?);
        Ok(())
    }

    #[test]
    fn stop_and_withdraw_answer_their_own_request() -> TestResult {
        let stop = request(json!({"kind": "stop", "request_id": "request-1"}));
        let withdraw = request(json!({"kind": "withdraw", "request_id": "request-1"}));
        let ended = |id: &str, outcome: Value| {
            reply(json!({"kind": "stop", "request_id": id, "outcome": outcome}))
        };
        let withdrawn =
            |id: &str| reply(json!({"kind": "withdraw", "request_id": id, "outcome": "withdrawn"}));
        for status in ["stopped_before_commit", "not_running", "unknown"] {
            let outcome = json!({"status": status});
            assert!(check(stop.clone(), ended("request-1", outcome.clone()))?);
            assert!(!check(stop.clone(), ended("request-2", outcome))?);
        }
        let pair = |assistant: &str| {
            json!({"status": "already_committed", "user_message": "user-1",
                   "assistant_message": assistant})
        };
        assert!(check(
            stop.clone(),
            ended("request-1", pair("assistant-1"))
        )?);
        assert!(!check(stop.clone(), ended("request-1", pair("user-1")))?);
        assert!(check(withdraw.clone(), withdrawn("request-1"))?);
        assert!(!check(withdraw, withdrawn("request-2"))?);
        assert!(!check(stop.clone(), withdrawn("request-1"))?);
        let mut thread = ended("request-1", json!({"status": "unknown"}));
        thread["thread_id"] = json!("thread-3");
        assert!(!check(stop, thread)?);
        Ok(())
    }

    #[test]
    fn queue_positions_are_ordered_and_distinct() -> TestResult {
        let queue = request(json!({"kind": "queue"}));
        let answer = |rows: &[(&str, u16)]| {
            let waiting: Vec<_> = rows
                .iter()
                .map(|(id, position)| json!({"request_id": id, "position": position}))
                .collect();
            reply(json!({"kind": "queue", "running": true, "waiting": waiting}))
        };
        assert!(check(queue.clone(), answer(&[]))?);
        assert!(check(queue.clone(), answer(&[("a", 1), ("b", 3)]))?);
        assert!(!check(queue.clone(), answer(&[("a", 3), ("b", 1)]))?);
        assert!(!check(queue.clone(), answer(&[("a", 2), ("b", 2)]))?);
        assert!(!check(queue, answer(&[("a", 1), ("a", 2)]))?);
        Ok(())
    }

    #[test]
    fn a_maximal_batch_fits_its_message_limit() -> TestResult {
        let text = "\u{1}".repeat(MAX_ASSISTANT_LIVE_DELTA_BYTES);
        let first = u64::MAX - 15;
        let mut batch = vec![delta(first, 0, &text), delta(first, 4096, &text)];
        for turn in 0..14 {
            batch.push(json!({"kind": "ended", "turn": first + turn, "reason": {
                "kind": "failed",
                "error": {"provider": "\"".repeat(256), "status": 599,
                          "retry_after_secs": u64::MAX}
            }}));
        }
        let mut value = frames(first, &batch);
        value["config_revision"] = json!(u64::MAX);
        value["thread_id"] = json!("t".repeat(96));
        let label = "\"".repeat(192);
        value["instance"] = json!({
            "key": {
                "scope": {"issuer": label.as_str(), "issuer_key_fingerprint": vec![255u8; 32],
                          "tenant": label.as_str(), "user_id": label.as_str()},
                "instance_id": "i".repeat(96)
            },
            "coordinator": {"node": label.as_str(), "key_fingerprint": vec![255u8; 32],
                            "epoch": u64::MAX}
        });
        let mut selection = after(first - 1);
        selection["instance_id"] = json!("i".repeat(96));
        selection["config_revision"] = json!(u64::MAX);
        selection["thread_id"] = json!("t".repeat(96));
        assert!(check(selection, value.clone())?);
        let decoded: AssistantLiveReply =
            serde_json::from_value(value).map_err(ctx("maximal reply"))?;
        let bytes = serde_json::to_vec(&decoded).map_err(ctx("encode maximal reply"))?;
        assert!(bytes.len() < MAX_ASSISTANT_LIVE_MESSAGE_BYTES);
        Ok(())
    }
}
