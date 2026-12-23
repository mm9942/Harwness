//! `harw-mobile-core` (experimental): the view model a phone client renders.
//!
//! A pure state machine: feed it the [`FrameEnvelope`]s of one attached
//! session and read the state back. It performs no I/O and owns no transport,
//! so the same model drives a terminal UI and a Rust GUI, and tests need no
//! runtime. Which approvals the user may resolve is decided by the host
//! (device opt-in); this crate only shows what the host sends.

#![forbid(unsafe_code)]

pub mod controller;
#[cfg(test)]
mod test_support;

pub use controller::Controller;
pub use harw_session_client::{
    ApprovalRequestIdentity, ApprovalResponseAttempt, ApprovalRoster, PendingApprovalsV1,
    allows_response,
};

use std::collections::VecDeque;

use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};
use harw_protocol::session_wire::{Cursor, FrameEnvelope, PresenceEntry, SessionFrame};
use harw_protocol::{ApprovalRequest, TurnEvent};
use harw_types::{ApprovalId, ReviewDecision, SessionId, TurnId};

/// What the client must do after a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing; re-render.
    None,
    /// Drop the view and re-attach from this cursor.
    Reattach(Cursor),
}

/// A decided approval, kept for the "recent" list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// The request that was decided.
    pub request_id: ApprovalId,
    /// The decision.
    pub decision: ReviewDecision,
    /// Host-derived label of who decided.
    pub by: String,
}

/// Turn activity of the root session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Activity {
    /// No turn running.
    #[default]
    Idle,
    /// A turn is running.
    Running(TurnId),
}

/// Entries kept in the chat view; the oldest are dropped first.
const KEEP_TRANSCRIPT: usize = 500;

/// How a tool call ended, as far as the phone knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// Requested, no result yet.
    Running,
    /// Completed successfully.
    Done,
    /// Completed with an error.
    Failed,
}

/// What one chat entry shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// What the user (on any device) sent.
    User(String),
    /// What the agent answered.
    Assistant(String),
    /// Provider-supplied display text, separate from the assistant answer.
    Reasoning(String),
    /// A tool call.
    Tool {
        /// Tool name.
        name: String,
        /// Where it stands.
        state: ToolState,
    },
    /// Background data delivered into the visible transcript.
    Notice(String),
    /// A turn-level error item.
    Error(String),
}

/// One line of the chat view. The key is the item or call id, so applying a
/// replayed frame never adds an entry twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    key: String,
    /// What it shows.
    pub kind: EntryKind,
    /// Stored images of a user message (from `ContentPart::Media`), in order.
    pub media: Vec<harw_protocol::MediaRef>,
    /// Original files attached to this user message, in their submitted order.
    pub files: Vec<harw_protocol::session_wire::SessionFileRef>,
    /// Typed presentation when the flattened user row would contain an image marker.
    /// The existing flattened text stays unchanged for exact displayed-fork proofs.
    pub user_presentation: Option<UserPresentation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPresentation {
    /// Authored text only, including any literal image-marker lines.
    pub text: String,
    /// Count of typed media parts, including legacy parts without a stored reference.
    pub image_count: u32,
}

impl Entry {
    /// The item or call id this entry was made from.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Plain text of a message; an image shows as a marker.
fn text_of(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            ContentPart::Text { text } => text.as_str(),
            ContentPart::ImageUrl { .. } | ContentPart::Media { .. } => "[image]",
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The chat row of a user message.
fn user_entry(message: &UserMessageItem) -> Entry {
    let media = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Media { media, .. } => Some(media.clone()),
            _ => None,
        })
        .collect();
    let flat = text_of(&message.content);
    let image_count = message
        .content
        .iter()
        .filter(|part| {
            matches!(
                part,
                ContentPart::Media { .. } | ContentPart::ImageUrl { .. }
            )
        })
        .count();
    let user_presentation = (image_count != 0 || flat.split('\n').any(|line| line == "[image]"))
        .then(|| UserPresentation {
            text: message
                .content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            image_count: u32::try_from(image_count).unwrap_or(u32::MAX),
        });
    Entry {
        key: message.id.as_str().to_owned(),
        kind: EntryKind::User(flat),
        media,
        files: message.files.clone(),
        user_presentation,
    }
}

/// Whether two user rows show the same authored text and files. Images are
/// not compared: a local echo does not know the stored references.
fn same_prompt(left: &Entry, right: &Entry) -> bool {
    fn authored(entry: &Entry) -> Option<&str> {
        let EntryKind::User(flat) = &entry.kind else {
            return None;
        };
        Some(
            entry
                .user_presentation
                .as_ref()
                .map_or(flat.as_str(), |presentation| presentation.text.as_str()),
        )
    }
    authored(left).is_some()
        && authored(left) == authored(right)
        && left
            .files
            .iter()
            .map(|file| &file.file_id)
            .eq(right.files.iter().map(|file| &file.file_id))
}

/// The state of one attached session.
#[derive(Debug, Clone, Default)]
pub struct SessionView {
    cursor: Option<Cursor>,
    activity: Activity,
    pending: Vec<ApprovalRequest>,
    decided: Vec<Decided>,
    attached: Vec<PresenceEntry>,
    last_failure: Option<String>,
    transcript: Vec<Entry>,
    /// Keep only IDs from this attachment, never evicted notice bodies.
    evicted_notice_ids: VecDeque<String>,
    live: Option<(TurnId, String)>,
}

/// Decided approvals kept for display.
const KEEP_DECIDED: usize = 20;

impl SessionView {
    /// An empty view (before the first frame).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one frame. Frames strictly behind the current cursor (an older
    /// generation, or an earlier position in this one) are ignored: they are a
    /// late replay. Frames at the same position are applied, and applying a
    /// frame twice is harmless because each step is idempotent.
    pub fn apply(&mut self, envelope: &FrameEnvelope) -> Action {
        if let Some(seen) = &self.cursor
            && is_stale(seen, &envelope.cursor)
        {
            return Action::None;
        }
        self.cursor = Some(envelope.cursor);
        match &envelope.frame {
            SessionFrame::Turn(event) => self.turn(&envelope.session_id, event),
            SessionFrame::ApprovalRequested(request) => {
                self.pending.retain(|open| open.id != request.id);
                self.pending.push(request.clone());
            }
            SessionFrame::ApprovalResolved {
                request_id,
                decision,
                by,
            } => {
                self.pending.retain(|open| &open.id != request_id);
                self.decided.retain(|done| &done.request_id != request_id);
                self.decided.push(Decided {
                    request_id: request_id.clone(),
                    decision: *decision,
                    by: by.clone(),
                });
                if self.decided.len() > KEEP_DECIDED {
                    self.decided.remove(0);
                }
            }
            SessionFrame::Presence { attached } => self.attached.clone_from(attached),
            SessionFrame::Snapshot {
                turn_id,
                assistant_text,
                ..
            } => self.live = Some((turn_id.clone(), assistant_text.clone())),
            SessionFrame::Resync { head, .. } => {
                self.reset();
                return Action::Reattach(*head);
            }
            SessionFrame::Lagged { resume_from } => {
                return Action::Reattach(*resume_from);
            }
            _ => {}
        }
        Action::None
    }

    fn turn(&mut self, session: &SessionId, event: &TurnEvent) {
        match event {
            TurnEvent::TurnStarted { turn_id, .. } => {
                self.activity = Activity::Running(turn_id.clone());
                self.last_failure = None;
            }
            TurnEvent::TurnCompleted { .. } | TurnEvent::TurnAborted { .. } => {
                self.activity = Activity::Idle;
                self.live = None;
            }
            TurnEvent::TurnFailed { reason, .. } => {
                self.activity = Activity::Idle;
                self.live = None;
                self.last_failure = Some(reason.clone());
            }
            TurnEvent::ItemAdded { turn_id, item } => {
                if let TurnItem::BackgroundResult(background) = item
                    && (&background.turn != turn_id || !background.result.valid_for(session))
                {
                    return;
                }
                self.item(item);
            }
            TurnEvent::ToolCallCompleted {
                call_id, result, ..
            } => {
                let state = if result.is_success() {
                    ToolState::Done
                } else {
                    ToolState::Failed
                };
                for entry in &mut self.transcript {
                    if entry.key == call_id.as_str()
                        && let EntryKind::Tool { state: slot, .. } = &mut entry.kind
                    {
                        *slot = state;
                    }
                }
            }
            _ => {}
        }
    }

    /// Add the chat entry of `item` unless one with its key exists.
    fn item(&mut self, item: &TurnItem) {
        let (key, kind) = match item {
            TurnItem::UserMessage(m) => {
                self.push(user_entry(m));
                return;
            }
            TurnItem::AssistantMessage(m) => {
                // The full message replaces the partial text shown so far.
                self.live = None;
                (m.id.as_str(), EntryKind::Assistant(text_of(&m.content)))
            }
            TurnItem::ToolCall(call) => (
                call.call_id.as_str(),
                EntryKind::Tool {
                    name: call.tool_name.clone(),
                    state: ToolState::Running,
                },
            ),
            TurnItem::BackgroundResult(item) => {
                // turn() has already checked the enclosing turn, recipient and digest.
                let id = item.result.id().as_str();
                if self.evicted_notice_ids.iter().any(|seen| seen == id) {
                    return;
                }
                (id, EntryKind::Notice(item.result.body().to_owned()))
            }
            TurnItem::Error(e) => (e.id.as_str(), EntryKind::Error(e.message.clone())),
            TurnItem::Reasoning(reasoning) => {
                // This is the same display field as Harw TUI. Never expose raw_content.
                let text = reasoning.summary_text.join("\n");
                if text.trim().is_empty() {
                    return;
                }
                let cut = text.floor_char_boundary(
                    text.len()
                        .min(harw_protocol::session_wire::MAX_VISIBLE_REASONING_BYTES),
                );
                (
                    reasoning.id.as_str(),
                    EntryKind::Reasoning(text[..cut].to_owned()),
                )
            }
            TurnItem::ToolResult(_) => return,
        };
        let entry = Entry {
            key: key.to_owned(),
            kind,
            media: Vec::new(),
            files: Vec::new(),
            user_presentation: None,
        };
        self.push(entry);
    }

    fn push(&mut self, entry: Entry) {
        if self.transcript.iter().any(|shown| shown.key == entry.key) {
            return;
        }
        self.transcript.push(entry);
        if self.transcript.len() > KEEP_TRANSCRIPT {
            let oldest = self.transcript.remove(0);
            if matches!(oldest.kind, EntryKind::Notice(_)) {
                // A durable copy of a live notice can have a newer cursor.
                // Do not let it displace a more recent row after truncation.
                if self.evicted_notice_ids.len() == KEEP_TRANSCRIPT {
                    self.evicted_notice_ids.pop_front();
                }
                self.evicted_notice_ids.push_back(oldest.key);
            }
        }
    }

    /// Put the stored prompt in the place of its oldest local echo.
    ///
    /// An echo has a key that starts with `prefix` and the authored text and
    /// files of `stored`. At most one row changes, so two equal prompts stay
    /// two rows. `false`: `stored` is itself an echo, is already shown, or has
    /// no echo.
    pub fn replace_local_echo(&mut self, prefix: &str, stored: &UserMessageItem) -> bool {
        if stored.id.as_str().starts_with(prefix)
            || self
                .transcript
                .iter()
                .any(|entry| entry.key == stored.id.as_str())
        {
            return false;
        }
        let row = user_entry(stored);
        let Some(echo) = self
            .transcript
            .iter_mut()
            .find(|entry| entry.key.starts_with(prefix) && same_prompt(entry, &row))
        else {
            return false;
        };
        *echo = row;
        true
    }

    fn reset(&mut self) {
        self.cursor = None;
        self.activity = Activity::Idle;
        self.pending.clear();
        self.decided.clear();
        self.last_failure = None;
        self.transcript.clear();
        self.evicted_notice_ids.clear();
        self.live = None;
    }

    /// Cursor of the last applied frame, to resume from after a reconnect.
    #[must_use]
    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    /// Current turn activity.
    #[must_use]
    pub fn activity(&self) -> &Activity {
        &self.activity
    }

    /// Open approvals, oldest first.
    pub fn pending_approvals(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.pending.iter()
    }

    /// Recently decided approvals, oldest first.
    #[must_use]
    pub fn decided(&self) -> &[Decided] {
        &self.decided
    }

    /// The chat so far, oldest first.
    #[must_use]
    pub fn transcript(&self) -> &[Entry] {
        &self.transcript
    }

    /// The agent's partial answer of the running turn, if the host sent one.
    #[must_use]
    pub fn live_text(&self) -> Option<&str> {
        self.live.as_ref().map(|(_, text)| text.as_str())
    }

    /// Who is attached.
    #[must_use]
    pub fn attached(&self) -> &[PresenceEntry] {
        &self.attached
    }

    /// Reason of the last failed turn, cleared when the next turn starts.
    #[must_use]
    pub fn last_failure(&self) -> Option<&str> {
        self.last_failure.as_deref()
    }
}

/// `true` when `next` is strictly behind `seen`: an older generation, or an
/// earlier position within the same generation. Equal positions are not
/// stale: a cursor is a stream position, not a frame id, and the host sends
/// several frames at the same head (every pending approval, a snapshot,
/// presence). Replays stay harmless because every reducer step is idempotent.
fn is_stale(seen: &Cursor, next: &Cursor) -> bool {
    match next.generation.cmp(&seen.generation) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => (next.durable, next.live) < (seen.durable, seen.live),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::ApprovalKind;
    use harw_types::{RiskLevel, SessionId, ThreadId, WorkId};

    use crate::test_support::{TestResult, ensure};

    fn at(durable: u64, frame: SessionFrame) -> FrameEnvelope {
        FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor {
                generation: 1,
                durable,
                live: 0,
            },
            frame,
        }
    }

    fn request(id: &str) -> ApprovalRequest {
        let now = jiff::Timestamp::UNIX_EPOCH;
        ApprovalRequest {
            id: ApprovalId::from_str(id),
            work_id: WorkId::from_str("w1"),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::from_str("t1"),
                tool_name: "shell".to_owned(),
                arguments: serde_json::Value::Null,
            },
            summary: "run ls".to_owned(),
            risk: RiskLevel::Medium,
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        }
    }

    #[test]
    fn approval_request_then_resolution_clears_the_inbox() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&at(1, SessionFrame::ApprovalRequested(request("a1"))));
        ensure(view.pending_approvals().count() == 1, "one open approval")?;
        view.apply(&at(
            2,
            SessionFrame::ApprovalResolved {
                request_id: ApprovalId::from_str("a1"),
                decision: ReviewDecision::Approved,
                by: "phone".to_owned(),
            },
        ));
        ensure(view.pending_approvals().count() == 0, "inbox empty")?;
        ensure(view.decided().len() == 1, "kept in recent list")
    }

    #[test]
    fn replays_are_idempotent_and_older_positions_are_ignored() -> TestResult {
        let mut view = SessionView::new();
        let frame = at(5, SessionFrame::ApprovalRequested(request("a1")));
        view.apply(&frame);
        view.apply(&frame);
        ensure(view.pending_approvals().count() == 1, "replay is harmless")?;
        view.apply(&at(4, SessionFrame::ApprovalRequested(request("a2"))));
        ensure(
            view.pending_approvals().count() == 1,
            "older position ignored",
        )?;
        ensure(view.cursor().map(|c| c.durable) == Some(5), "cursor stays")?;
        let resolved = at(
            6,
            SessionFrame::ApprovalResolved {
                request_id: ApprovalId::from_str("a1"),
                decision: ReviewDecision::Approved,
                by: "phone".to_owned(),
            },
        );
        view.apply(&resolved);
        view.apply(&resolved);
        ensure(
            view.decided().len() == 1,
            "a replayed decision is kept once",
        )
    }

    #[test]
    fn frames_at_the_same_cursor_are_all_applied() -> TestResult {
        // The host sends every pending approval with the same head cursor.
        let mut view = SessionView::new();
        view.apply(&at(5, SessionFrame::ApprovalRequested(request("a1"))));
        view.apply(&at(5, SessionFrame::ApprovalRequested(request("a2"))));
        view.apply(&at(5, SessionFrame::ApprovalRequested(request("a3"))));
        ensure(
            view.pending_approvals().count() == 3,
            "equal positions are not stale",
        )
    }

    #[test]
    fn a_frame_from_an_older_generation_is_ignored() -> TestResult {
        let mut view = SessionView::new();
        let newer = FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor {
                generation: 2,
                durable: 0,
                live: 0,
            },
            frame: SessionFrame::ApprovalRequested(request("a2")),
        };
        view.apply(&newer);
        view.apply(&at(99, SessionFrame::ApprovalRequested(request("old"))));
        ensure(view.pending_approvals().count() == 1, "rollback ignored")?;
        ensure(
            view.cursor().map(|c| c.generation) == Some(2),
            "generation stays",
        )
    }

    #[test]
    fn turn_lifecycle_drives_activity_and_failure() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&at(
            1,
            SessionFrame::Turn(TurnEvent::TurnStarted {
                turn_id: TurnId::from_str("t1"),
                thread_id: ThreadId::from_str("th"),
            }),
        ));
        ensure(
            *view.activity() == Activity::Running(TurnId::from_str("t1")),
            "running",
        )?;
        view.apply(&at(
            2,
            SessionFrame::Turn(TurnEvent::TurnFailed {
                turn_id: TurnId::from_str("t1"),
                reason: "boom".to_owned(),
                retryable: false,
            }),
        ));
        ensure(*view.activity() == Activity::Idle, "idle after failure")?;
        ensure(view.last_failure() == Some("boom"), "failure shown")
    }

    #[test]
    fn resync_resets_the_view_and_asks_to_reattach() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&at(1, SessionFrame::ApprovalRequested(request("a1"))));
        let head = Cursor {
            generation: 2,
            durable: 0,
            live: 0,
        };
        let action = view.apply(&at(
            2,
            SessionFrame::Resync {
                reason: "compaction".to_owned(),
                head,
            },
        ));
        ensure(action == Action::Reattach(head), "reattach from head")?;
        ensure(view.pending_approvals().count() == 0, "view dropped")?;
        ensure(view.cursor().is_none(), "cursor dropped")
    }

    #[test]
    fn a_new_generation_is_never_stale() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&at(9, SessionFrame::ApprovalRequested(request("a1"))));
        let newer = FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor {
                generation: 2,
                durable: 0,
                live: 0,
            },
            frame: SessionFrame::ApprovalRequested(request("a2")),
        };
        view.apply(&newer);
        ensure(
            view.pending_approvals().count() == 2,
            "generation 2 applied",
        )
    }

    fn item(durable: u64, item: TurnItem) -> FrameEnvelope {
        at(
            durable,
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("t1"),
                item,
            }),
        )
    }

    fn assistant(id: &str, text: &str) -> TurnItem {
        TurnItem::AssistantMessage(harw_protocol::items::AssistantMessageItem {
            id: harw_types::ItemId::from_str(id),
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
            phase: None,
        })
    }

    #[test]
    fn the_chat_shows_user_and_assistant_messages_once() -> TestResult {
        let mut view = SessionView::new();
        let user = TurnItem::UserMessage(harw_protocol::items::UserMessageItem {
            id: harw_types::ItemId::from_str("u1"),
            files: Vec::new(),
            file_context: String::new(),
            content: vec![ContentPart::Text {
                text: "hi".to_owned(),
            }],
        });
        view.apply(&item(1, user));
        view.apply(&item(2, assistant("m1", "hello")));
        view.apply(&item(2, assistant("m1", "hello")));
        let kinds: Vec<&EntryKind> = view.transcript().iter().map(|e| &e.kind).collect();
        ensure(
            kinds
                == [
                    &EntryKind::User("hi".to_owned()),
                    &EntryKind::Assistant("hello".to_owned()),
                ],
            "two entries, the replayed message is not doubled",
        )
    }

    #[test]
    fn file_only_row_preserves_references_on_replay() {
        let file = harw_protocol::session_wire::SessionFileRef {
            file_id: "attachment-1".into(),
            name: "notes.txt".into(),
            mime: "text/plain".into(),
            size_bytes: 5,
            sha256: "ab".repeat(32),
        };
        let message = item(
            1,
            TurnItem::UserMessage(harw_protocol::items::UserMessageItem {
                id: harw_types::ItemId::from_str("file-message"),
                content: Vec::new(),
                files: vec![file.clone()],
                file_context: "model-visible text".into(),
            }),
        );
        let mut view = SessionView::new();
        view.apply(&message);
        view.apply(&message);
        let rows = view.transcript();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key(), "file-message");
        assert_eq!(rows[0].kind, EntryKind::User(String::new()));
        assert_eq!(rows[0].files, vec![file]);
    }

    #[test]
    fn a_tool_call_runs_then_finishes_or_fails() -> TestResult {
        let mut view = SessionView::new();
        let call = |id: &str, name: &str| {
            TurnItem::ToolCall(harw_protocol::items::ToolCallItem {
                id: harw_types::ItemId::from_str(format!("item-{id}")),
                call_id: harw_types::ToolCallId::from_str(id),
                tool_name: name.to_owned(),
                arguments: serde_json::Value::Null,
            })
        };
        view.apply(&item(1, call("c1", "fs.read")));
        view.apply(&item(2, call("c2", "shell")));
        let done = |durable: u64, id: &str, ok: bool| {
            at(
                durable,
                SessionFrame::Turn(TurnEvent::ToolCallCompleted {
                    turn_id: TurnId::from_str("t1"),
                    call_id: harw_types::ToolCallId::from_str(id),
                    result: if ok {
                        harw_protocol::items::ToolCallResult::success(serde_json::Value::Null)
                    } else {
                        harw_protocol::items::ToolCallResult::error("denied")
                    },
                    duration_ms: 3,
                    placement: None,
                }),
            )
        };
        view.apply(&done(3, "c1", true));
        view.apply(&done(4, "c2", false));
        let states: Vec<ToolState> = view
            .transcript()
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool { state, .. } => Some(*state),
                _ => None,
            })
            .collect();
        ensure(
            states == [ToolState::Done, ToolState::Failed],
            "each call keeps its own outcome",
        )
    }

    #[test]
    fn only_user_visible_reasoning_survives_durable_replay() -> TestResult {
        let mut view = SessionView::new();
        let item_with_reasoning = |id: &str, summary_text: Vec<String>| {
            TurnItem::Reasoning(harw_protocol::items::ReasoningItem {
                id: harw_types::ItemId::from_str(id),
                summary_text,
                raw_content: vec!["do not render this".to_owned()],
            })
        };
        view.apply(&item(
            1,
            item_with_reasoning("public", vec!["Provider-visible reasoning".into()]),
        ));
        view.apply(&item(2, item_with_reasoning("private", Vec::new())));
        ensure(view.transcript().len() == 1, "ignore opaque-only reasoning")?;
        ensure(
            view.transcript()[0].kind
                == EntryKind::Reasoning("Provider-visible reasoning".to_owned()),
            "show only the public display text",
        )
    }

    #[test]
    fn partial_text_is_shown_until_the_full_message_or_the_turn_end() -> TestResult {
        let mut view = SessionView::new();
        let snapshot = |durable: u64, text: &str| {
            at(
                durable,
                SessionFrame::Snapshot {
                    turn_id: TurnId::from_str("t1"),
                    assistant_text: text.to_owned(),
                    reasoning_collapsed: true,
                    reasoning_text: None,
                },
            )
        };
        view.apply(&snapshot(1, "Let me"));
        ensure(view.live_text() == Some("Let me"), "partial text")?;
        view.apply(&snapshot(2, "Let me check"));
        ensure(
            view.live_text() == Some("Let me check"),
            "the newest snapshot",
        )?;
        view.apply(&item(3, assistant("m1", "Let me check the files.")));
        ensure(view.live_text().is_none(), "the full message replaces it")?;
        view.apply(&snapshot(4, "next"));
        view.apply(&at(
            5,
            SessionFrame::Turn(TurnEvent::TurnCompleted {
                turn_id: TurnId::from_str("t1"),
                usage: None,
            }),
        ));
        ensure(view.live_text().is_none(), "the turn end clears it")
    }

    #[test]
    fn notice_replay_after_truncation_does_not_displace_an_answer() -> TestResult {
        use harw_protocol::items::BackgroundResultItem;
        use harw_types::background_result::{BackgroundResult, BackgroundSource};

        let result = BackgroundResult::capture(
            SessionId::from_str("s1"),
            BackgroundSource::OperatorShell {
                request: harw_types::ItemId::new(),
            },
            "worker result".to_owned(),
        )
        .ok_or(crate::test_support::TestError::Missing("background result"))?;
        let notice = TurnItem::BackgroundResult(BackgroundResultItem {
            turn: TurnId::from_str("t1"),
            result,
        });
        let mut view = SessionView::new();
        let mut live = item(1, notice.clone());
        live.cursor.live = 1;
        view.apply(&live);
        for n in (2_u32..).take(KEEP_TRANSCRIPT) {
            let mut answer = item(1, assistant(&format!("answer-{n}"), "answer"));
            answer.cursor.live = n;
            view.apply(&answer);
        }
        let before = view.transcript().to_vec();
        ensure(before.len() == KEEP_TRANSCRIPT, "history was not full")?;
        view.apply(&item(2, notice.clone()));
        ensure(
            view.transcript() == before.as_slice(),
            "replay displaced a newer row",
        )?;
        ensure(
            view.cursor().is_some_and(|c| c.durable == 2),
            "cursor stalled",
        )?;

        let head = Cursor::start(2);
        view.apply(&at(
            3,
            SessionFrame::Resync {
                reason: "compaction".to_owned(),
                head,
            },
        ));
        let mut fresh = item(1, notice);
        fresh.cursor.generation = head.generation;
        view.apply(&fresh);
        ensure(
            matches!(
                view.transcript(),
                [Entry { kind: EntryKind::Notice(text), .. }] if text == "worker result"
            ),
            "fresh replay lost its notice",
        )
    }

    fn prompt(id: &str, content: Vec<ContentPart>, files: &[&str]) -> UserMessageItem {
        UserMessageItem {
            id: harw_types::ItemId::from_str(id),
            content,
            files: files
                .iter()
                .map(|id| harw_protocol::session_wire::SessionFileRef {
                    file_id: (*id).to_owned(),
                    name: "notes.txt".to_owned(),
                    mime: "text/plain".to_owned(),
                    size_bytes: 1,
                    sha256: String::new(),
                })
                .collect(),
            file_context: String::new(),
        }
    }

    fn text(text: &str) -> ContentPart {
        ContentPart::Text {
            text: text.to_owned(),
        }
    }

    fn keys(view: &SessionView) -> Vec<&str> {
        view.transcript().iter().map(Entry::key).collect()
    }

    #[test]
    fn a_stored_prompt_takes_the_place_of_its_echo() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&item(
            1,
            TurnItem::UserMessage(prompt("mobile-1", vec![text("look")], &["f1"])),
        ));
        view.apply(&item(1, assistant("a1", "answer")));
        let stored = prompt(
            "u1",
            vec![
                text("look"),
                ContentPart::ImageUrl {
                    url: "u".to_owned(),
                    detail: None,
                },
            ],
            &["f1"],
        );
        ensure(view.replace_local_echo("mobile-", &stored), "echo replaced")?;
        ensure(keys(&view) == ["u1", "a1"], "the row keeps its place")?;
        view.apply(&item(2, TurnItem::UserMessage(stored.clone())));
        ensure(keys(&view) == ["u1", "a1"], "the stored row shows once")?;
        ensure(
            view.transcript()[0]
                .user_presentation
                .as_ref()
                .is_some_and(|shown| shown.text == "look" && shown.image_count == 1),
            "the stored images are shown",
        )
    }

    #[test]
    fn equal_prompts_replace_one_echo_each() -> TestResult {
        let mut view = SessionView::new();
        for id in ["mobile-1", "mobile-2"] {
            view.apply(&item(
                1,
                TurnItem::UserMessage(prompt(id, vec![text("again")], &[])),
            ));
        }
        let first = prompt("u1", vec![text("again")], &[]);
        ensure(view.replace_local_echo("mobile-", &first), "first echo")?;
        ensure(keys(&view) == ["u1", "mobile-2"], "the oldest goes first")?;
        ensure(
            !view.replace_local_echo("mobile-", &first),
            "a shown prompt takes no second echo",
        )?;
        let second = prompt("u2", vec![text("again")], &[]);
        ensure(view.replace_local_echo("mobile-", &second), "second echo")?;
        ensure(keys(&view) == ["u1", "u2"], "two prompts stay two rows")
    }

    #[test]
    fn an_echo_of_another_prompt_stays() -> TestResult {
        let mut view = SessionView::new();
        view.apply(&item(
            1,
            TurnItem::UserMessage(prompt("mobile-1", vec![text("one")], &["f1"])),
        ));
        for other in [
            prompt("u1", vec![text("two")], &["f1"]),
            prompt("u2", vec![text("one")], &["f2"]),
            prompt("mobile-3", vec![text("one")], &["f1"]),
        ] {
            ensure(
                !view.replace_local_echo("mobile-", &other),
                "a different prompt matched",
            )?;
        }
        ensure(keys(&view) == ["mobile-1"], "the echo stays")
    }

    #[test]
    fn the_chat_is_bounded_and_drops_the_oldest() -> TestResult {
        let mut view = SessionView::new();
        for n in 0..(KEEP_TRANSCRIPT as u64 + 10) {
            view.apply(&item(n + 1, assistant(&format!("m{n}"), "x")));
        }
        ensure(view.transcript().len() == KEEP_TRANSCRIPT, "bounded")?;
        ensure(
            view.transcript().first().map(|e| e.key.as_str()) == Some("m10"),
            "the oldest were dropped",
        )
    }
}
