//! Typed proposals from ordinary messages, bound to their source message. No
//! path, session, tool argument, key or authority can cross this boundary. A
//! proposal has no effect before its reviewed confirmation, which still needs
//! the right of the target feature. A page can be short, because the carrier
//! limits its bytes.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, AssistantLearningScope, DefinitionRef, UiaProtocolError,
    activity_work_id,
    persona_editor::{AssistantPersonaFieldEdit, edits_valid, fresh, page, token, zone},
    safe_text,
    submit_wire::{valid_item, valid_request_id},
    threads::AssistantThreadId,
    workbench::text_valid,
};

pub const ASSISTANT_INTENTS_PAGE: usize = 16;
pub const ASSISTANT_INTENT_TEXT_BYTES: usize = 4096;
const MAX_INTENTS: u16 = 256;
const MAX_ITEMS: usize = 32;
const MAX_CANDIDATES: usize = 8;
const MAX_LABEL_CHARS: usize = 96;
const MAX_LINE_CHARS: usize = 256;
const MAX_URL_BYTES: usize = 2048;
/// An open proposal stays until it is confirmed, dismissed or retracted, but
/// for at most 30 days.
const MAX_LIFETIME_HOURS: i64 = 30 * 24;

fn text(value: &str) -> bool {
    !value.trim().is_empty() && text_valid(value, ASSISTANT_INTENT_TEXT_BYTES, true)
}

/// An HTTPS address without credentials. The host still applies its own
/// network policy before any request.
fn https(url: &str) -> bool {
    url.len() <= MAX_URL_BYTES
        && url.bytes().all(|b| b.is_ascii_graphic())
        && url.strip_prefix("https://").is_some_and(|rest| {
            let host = rest.split('/').next().unwrap_or_default();
            !host.is_empty() && !host.contains('@')
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentTargetKind {
    Schedule,
    Work,
    Session,
    Goal,
    Project,
    Memory,
    Note,
    /// The persona of the assistant, named by its new revision.
    Persona,
    /// The switch that keeps a conversation out of learning and memory.
    Conversation,
    /// A watch that this device created.
    Watch,
    /// A research topic of the notebook.
    Topic,
}

impl AssistantIntentTargetKind {
    /// Whether an older client can read the name of this kind. Only the
    /// answer to `list_all` names another one.
    #[must_use]
    pub const fn in_first_view(self) -> bool {
        !matches!(self, Self::Watch | Self::Topic)
    }
}

/// A selection resolved by the host. The ID grants no access to the target.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentTarget {
    pub kind: AssistantIntentTargetKind,
    pub id: String,
    /// None means that the target has no known revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub label: String,
}

impl AssistantIntentTarget {
    /// Whether the selection fits the wire. A host checks it before storing.
    #[must_use]
    pub fn valid(&self) -> bool {
        activity_work_id(&self.id) && safe_text(&self.label, MAX_LABEL_CHARS)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentWeekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentRule {
    Daily {},
    Weekdays { days: Vec<AssistantIntentWeekday> },
    MonthDay { day: u8 },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentEnd {
    Until { at: Timestamp },
    Count { runs: u16 },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentRepeat {
    pub rule: AssistantIntentRule,
    /// None means that the owner named no end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<AssistantIntentEnd>,
}

impl AssistantIntentRepeat {
    fn valid(&self) -> bool {
        !matches!(self.end, Some(AssistantIntentEnd::Count { runs: 0 }))
            && match &self.rule {
                AssistantIntentRule::Daily {} => true,
                AssistantIntentRule::Weekdays { days } => {
                    (1..=7).contains(&days.len())
                        && days
                            .iter()
                            .enumerate()
                            .all(|(i, day)| !days[..i].contains(day))
                }
                AssistantIntentRule::MonthDay { day } => (1..=31).contains(day),
            }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentCondition {
    NeedsInput,
    Completed,
    Failed,
    Stale,
    Changed,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentWish {
    Remember {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<AssistantLearningScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
    },
    SkipConversation {},
    DoNotGeneralize {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentBody {
    Note {
        text: String,
    },
    Checklist {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        items: Vec<String>,
    },
    Remind {
        text: String,
        /// None means that the message named no time that can be used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        time_zone: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<AssistantIntentRepeat>,
    },
    Research {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        /// None means that the message named no time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        time_zone: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<AssistantIntentRepeat>,
    },
    Watch {
        /// None means that the message named no single target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<AssistantIntentTarget>,
        condition: AssistantIntentCondition,
        /// None lasts until the watch is removed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
    },
    Plan {
        objective: String,
    },
    Execute {
        objective: String,
        /// A name issued by the host, never a path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    /// Corrects one memory item.
    Correct {
        target: AssistantIntentTarget,
        text: String,
    },
    Cancel {
        /// None means that the message named no single target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<AssistantIntentTarget>,
    },
    PersonaPatch {
        fields: Vec<AssistantPersonaFieldEdit>,
    },
    LearningWish {
        wish: AssistantIntentWish,
    },
    /// Think about a question of the owner again later.
    Reflect {
        text: String,
        /// None means that the message named no time that can be used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        time_zone: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<AssistantIntentRepeat>,
    },
    /// A regular short overview of new results.
    Briefing {
        /// What the overview should look at first.
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        time_zone: String,
        /// None is a question, because an overview always repeats.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<AssistantIntentRepeat>,
    },
    /// Research on one existing topic over several sources.
    Survey {
        /// None means that the message named no single topic.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<AssistantIntentTarget>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        time_zone: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<AssistantIntentRepeat>,
    },
}

impl AssistantIntentBody {
    /// Whether an older client can read this body. Only the answer to
    /// `list_all` holds another one.
    #[must_use]
    pub fn in_first_view(&self) -> bool {
        match self {
            Self::Reflect { .. } | Self::Briefing { .. } | Self::Survey { .. } => false,
            Self::Watch { target, .. } | Self::Cancel { target } => target
                .as_ref()
                .is_none_or(|target| target.kind.in_first_view()),
            _ => true,
        }
    }

    /// Whether nothing that a confirmation needs is missing.
    #[must_use]
    pub fn complete(&self) -> bool {
        match self {
            Self::Remind { due_at, .. } | Self::Reflect { due_at, .. } => due_at.is_some(),
            Self::Briefing { due_at, repeat, .. } => due_at.is_some() && repeat.is_some(),
            Self::Survey { target, due_at, .. } => target.is_some() && due_at.is_some(),
            Self::Watch { target, .. } | Self::Cancel { target } => target.is_some(),
            _ => true,
        }
    }

    /// Whether the body fits the wire. A host checks it before storing.
    #[must_use]
    pub fn valid(&self) -> bool {
        let line = |value: &String| safe_text(value, MAX_LINE_CHARS);
        let repeats = |repeat: &Option<AssistantIntentRepeat>| {
            repeat.as_ref().is_none_or(AssistantIntentRepeat::valid)
        };
        match self {
            Self::Note { text: note } => text(note),
            Self::Checklist { title, items } => {
                title.as_ref().is_none_or(line)
                    && (1..=MAX_ITEMS).contains(&items.len())
                    && items.iter().all(line)
            }
            Self::Remind {
                text: note,
                time_zone,
                repeat,
                ..
            }
            | Self::Reflect {
                text: note,
                time_zone,
                repeat,
                ..
            }
            | Self::Briefing {
                text: note,
                time_zone,
                repeat,
                ..
            } => text(note) && zone(time_zone) && repeats(repeat),
            Self::Survey {
                target,
                text: note,
                time_zone,
                repeat,
                ..
            } => {
                target.as_ref().is_none_or(|target| {
                    target.kind == AssistantIntentTargetKind::Topic && target.valid()
                }) && text(note)
                    && zone(time_zone)
                    && repeats(repeat)
            }
            Self::Research {
                topic,
                url,
                time_zone,
                repeat,
                ..
            } => {
                line(topic)
                    && url.as_deref().is_none_or(https)
                    && zone(time_zone)
                    && repeats(repeat)
            }
            Self::Watch { target, .. } | Self::Cancel { target } => {
                target.as_ref().is_none_or(AssistantIntentTarget::valid)
            }
            Self::Plan { objective } => text(objective),
            Self::Execute {
                objective,
                workspace,
            } => {
                text(objective)
                    && workspace
                        .as_deref()
                        .is_none_or(|name| safe_text(name, MAX_LABEL_CHARS))
            }
            Self::Correct {
                target,
                text: correction,
            } => {
                target.kind == AssistantIntentTargetKind::Memory
                    && target.valid()
                    && text(correction)
            }
            Self::PersonaPatch { fields } => edits_valid(fields),
            Self::LearningWish { wish } => match wish {
                AssistantIntentWish::Remember {
                    text: wanted,
                    context,
                    ..
                } => {
                    text(wanted)
                        && context
                            .as_deref()
                            .is_none_or(|context| safe_text(context, MAX_LABEL_CHARS))
                }
                AssistantIntentWish::SkipConversation {}
                | AssistantIntentWish::DoNotGeneralize {} => true,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentState {
    Pending,
    NeedsAnswer,
    Confirmed,
    Started,
    /// The target feature recorded the confirmed change. This does not say
    /// that any work has finished.
    Applied,
    Failed,
    /// The outcome is unknown. It is never tried again.
    Uncertain,
    Dismissed,
    Retracted,
    Expired,
}

impl AssistantIntentState {
    fn open(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::NeedsAnswer | Self::Confirmed | Self::Started | Self::Uncertain
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentQuestion {
    Time,
    Source,
    Schedule,
    Target,
}

/// Why a proposal cannot be confirmed now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentBlock {
    NotSupported,
    NotEnrolled,
    Paused,
    Expired,
}

/// The exact message of the owner from which the proposal was read.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentSource {
    pub message: ItemId,
    pub digest: ContentDigest,
    /// None is the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<AssistantThreadId>,
}

/// Receipt of the target feature for the confirmed change.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentReceipt {
    pub target: AssistantIntentTarget,
    pub receipt: ContentDigest,
    pub recorded_at: Timestamp,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentRow {
    pub id: String,
    pub revision: u64,
    pub source: AssistantIntentSource,
    pub body: AssistantIntentBody,
    pub state: AssistantIntentState,
    /// Present exactly while an answer is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<AssistantIntentQuestion>,
    /// Possible answers to the question.
    pub candidates: Vec<AssistantIntentTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<AssistantIntentBlock>,
    /// Present exactly for an applied change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<AssistantIntentReceipt>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

impl AssistantIntentRow {
    /// Whether an older client can read every part of this row.
    #[must_use]
    pub fn in_first_view(&self) -> bool {
        self.body.in_first_view()
            && self
                .candidates
                .iter()
                .all(|target| target.kind.in_first_view())
            && self
                .receipt
                .as_ref()
                .is_none_or(|receipt| receipt.target.kind.in_first_view())
    }

    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantIntentState as S;
        token(&self.id)
            && self.revision >= 1
            && valid_item(&self.source.message)
            && self.body.valid()
            // Only a question or an end without an effect can miss a part.
            && (self.body.complete()
                || matches!(
                    self.state,
                    S::NeedsAnswer | S::Dismissed | S::Retracted | S::Expired
                ))
            && self.question.is_some() == (self.state == AssistantIntentState::NeedsAnswer)
            && (self.candidates.is_empty() || self.question.is_some())
            && self.candidates.len() <= MAX_CANDIDATES
            && self.candidates.iter().enumerate().all(|(i, row)| {
                row.valid()
                    && !self.candidates[..i]
                        .iter()
                        .any(|other| other.kind == row.kind && other.id == row.id)
            })
            && self.receipt.is_some() == (self.state == AssistantIntentState::Applied)
            && self
                .receipt
                .as_ref()
                .is_none_or(|row| row.target.valid() && row.recorded_at <= checked_at)
            && self.created_at <= checked_at
            && self.expires_at > self.created_at
            && self.expires_at.duration_since(self.created_at)
                <= SignedDuration::from_hours(MAX_LIFETIME_HOURS)
    }

    /// Whether a client may offer the confirmation. The host decides again.
    #[must_use]
    pub fn confirmable(&self, now: Timestamp) -> bool {
        self.state == AssistantIntentState::Pending && self.block.is_none() && now < self.expires_at
    }

    fn accepts(&self, decision: AssistantIntentDecision, now: Timestamp) -> bool {
        use AssistantIntentState as S;
        match decision {
            AssistantIntentDecision::Confirm => self.confirmable(now),
            AssistantIntentDecision::Dismiss => matches!(self.state, S::Pending | S::NeedsAnswer),
            AssistantIntentDecision::Retract => {
                matches!(self.state, S::Pending | S::NeedsAnswer | S::Confirmed)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantIntentDecision {
    Confirm,
    Dismiss,
    /// Withdraw a proposal whose effect has not started.
    Retract,
}

impl AssistantIntentDecision {
    /// A replay can show that a confirmed proposal was retracted later.
    fn leads_to(self, state: AssistantIntentState, replayed: bool) -> bool {
        use AssistantIntentState as S;
        match self {
            Self::Confirm => {
                matches!(
                    state,
                    S::Confirmed | S::Started | S::Applied | S::Failed | S::Uncertain
                ) || (replayed && state == S::Retracted)
            }
            Self::Dismiss => state == S::Dismissed,
            Self::Retract => state == S::Retracted,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentsAction {
    /// Later pages need the list revision of the first page.
    List {
        /// None selects only the canonical conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
        include_closed: bool,
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<u64>,
    },
    /// Like `list`, and also with proposals that an older client cannot read.
    /// An older host refuses it.
    ListAll {
        /// None selects only the canonical conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
        include_closed: bool,
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<u64>,
    },
    /// Resolve an unknown outcome without acting again.
    Status { request_id: String },
    Preview {
        id: String,
        expected: u64,
        decision: AssistantIntentDecision,
    },
    Apply {
        id: String,
        expected: u64,
        decision: AssistantIntentDecision,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
}

impl AssistantIntentsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantIntentsAction,
}

impl AssistantIntentsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantIntentsAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::List {
                offset, expected, ..
            }
            | A::ListAll {
                offset, expected, ..
            } => *offset < MAX_INTENTS && (*offset == 0 || expected.is_some()),
            A::Status { request_id } => valid_request_id(request_id),
            A::Preview { id, expected, .. } => token(id) && (1..u64::MAX).contains(expected),
            A::Apply {
                id,
                expected,
                review,
                request_id,
                ..
            } => {
                token(id)
                    && (1..u64::MAX).contains(expected)
                    && token(review)
                    && valid_request_id(request_id)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantIntentsResult {
    Proposals {
        rows: Vec<AssistantIntentRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Outcome {
        /// None means that the host does not know this request ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row: Option<Box<AssistantIntentRow>>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        row: Box<AssistantIntentRow>,
    },
    Applied {
        row: Box<AssistantIntentRow>,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    Refused {
        reason: AssistantIntentBlock,
    },
    Conflict {},
    /// This device may read but not write here.
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantIntentsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Revision of the whole list.
    pub revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantIntentsResult,
}

impl AssistantIntentsReply {
    pub fn validate_for(&self, request: &AssistantIntentsRequest) -> Result<(), UiaProtocolError> {
        use AssistantIntentsAction as A;
        use AssistantIntentsResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                list @ (A::List {
                    thread,
                    include_closed,
                    offset,
                    expected,
                }
                | A::ListAll {
                    thread,
                    include_closed,
                    offset,
                    expected,
                }),
                R::Proposals { rows, next_offset },
            ) => {
                expected.is_none_or(|expected| expected == self.revision)
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_INTENTS_PAGE,
                        MAX_INTENTS,
                    )
                    && rows.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && row.source.thread == *thread
                            && (*include_closed || row.state.open())
                            // An older client could not read the whole page.
                            && (row.in_first_view() || matches!(list, A::ListAll { .. }))
                            && !rows[..i].iter().any(|other| other.id == row.id)
                    })
            }
            (A::List { expected, .. } | A::ListAll { expected, .. }, R::Conflict {}) => {
                expected.is_some_and(|expected| expected != self.revision)
            }
            (A::Status { .. }, R::Outcome { row }) => {
                row.as_ref().is_none_or(|row| row.valid(self.checked_at))
            }
            (
                A::Preview {
                    id,
                    expected,
                    decision,
                },
                R::Review {
                    review,
                    review_until,
                    row,
                },
            ) => {
                self.writable
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && *review_until <= row.expires_at
                    && row.valid(self.checked_at)
                    && row.id == *id
                    && row.revision == *expected
                    && row.accepts(*decision, self.checked_at)
            }
            (
                A::Apply {
                    id,
                    expected,
                    decision,
                    review_until,
                    ..
                },
                R::Applied { row, replayed },
            ) => {
                self.writable
                    && row.valid(self.checked_at)
                    && row.id == *id
                    && row.revision > *expected
                    && decision.leads_to(row.state, *replayed)
                    && (*replayed || fresh(self.checked_at, *review_until))
            }
            (
                A::Preview { .. } | A::Apply { .. },
                R::Refused { .. } | R::Conflict {} | R::Protected {},
            ) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(action: Value) -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "action":action
        })
    }

    fn reply(result: Value) -> Value {
        let mut reply = request(Value::Null);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["revision"] = json!(9);
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantIntentsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantIntentsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantIntentsReply = serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn list(offset: u16, expected: Option<u64>) -> Value {
        let mut action = json!({"kind":"list","include_closed":false,"offset":offset});
        if let Some(expected) = expected {
            action["expected"] = json!(expected);
        }
        request(action)
    }

    /// The same page, asked for with the kinds that an older client lacks.
    fn list_all(offset: u16, expected: Option<u64>) -> Value {
        let mut all = list(offset, expected);
        all["action"]["kind"] = json!("list_all");
        all
    }

    fn row(id: &str, revision: u64, state: &str) -> Value {
        json!({
            "id":id.repeat(32),"revision":revision,
            "source":{"message":"item-1","digest":"b2".repeat(32)},
            "body":{"kind":"remind","text":"Water the garden","due_at":"2026-01-03T08:00:00Z",
                    "time_zone":"Europe/Berlin"},
            "state":state,"candidates":[],
            "created_at":"2026-01-02T09:00:00Z","expires_at":"2026-01-03T09:00:00Z"
        })
    }

    fn target(kind: &str) -> Value {
        json!({"kind":kind,"id":"target-1","label":"Garden"})
    }

    /// Bodies whose last part only the owner can name.
    fn incomplete() -> [Value; 3] {
        [
            json!({"kind":"remind","text":"x","time_zone":"UTC"}),
            json!({"kind":"watch","condition":"failed"}),
            json!({"kind":"cancel"}),
        ]
    }

    /// Complete bodies that an older client cannot read.
    fn later_bodies() -> [Value; 5] {
        let due = "2026-01-03T08:00:00Z";
        [
            json!({"kind":"reflect","text":"x","due_at":due,"time_zone":"UTC"}),
            json!({"kind":"briefing","text":"x","due_at":due,"time_zone":"UTC",
                   "repeat":{"rule":{"kind":"daily"},"end":{"kind":"count","runs":4}}}),
            json!({"kind":"survey","target":target("topic"),"text":"x","due_at":due,
                   "time_zone":"UTC","repeat":{"rule":{"kind":"month_day","day":2}}}),
            json!({"kind":"survey","target":target("topic"),"text":"x","due_at":due,
                   "time_zone":"UTC"}),
            json!({"kind":"cancel","target":target("watch")}),
        ]
    }

    /// Later bodies without a part that only the owner can name.
    fn later_incomplete() -> [Value; 5] {
        let due = "2026-01-03T08:00:00Z";
        [
            json!({"kind":"reflect","text":"x","time_zone":"UTC"}),
            json!({"kind":"briefing","text":"x","due_at":due,"time_zone":"UTC"}),
            json!({"kind":"briefing","text":"x","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"daily"}}}),
            json!({"kind":"survey","text":"x","due_at":due,"time_zone":"UTC"}),
            json!({"kind":"survey","target":target("topic"),"text":"x","time_zone":"UTC"}),
        ]
    }

    fn completed(revision: u64) -> Value {
        let mut row = row("a1", revision, "applied");
        row["receipt"] = json!({"target":target("schedule"),"receipt":"ef".repeat(32),
                                "recorded_at":"2026-01-02T10:00:00Z"});
        row
    }

    fn proposals(rows: Vec<Value>, next: Option<u16>) -> Value {
        let mut proposals = json!({"kind":"proposals","rows":rows});
        if let Some(next) = next {
            proposals["next_offset"] = json!(next);
        }
        reply(proposals)
    }

    fn preview(decision: &str) -> Value {
        request(json!({"kind":"preview","id":"a1".repeat(32),"expected":1,"decision":decision}))
    }

    fn review(row: Value) -> Value {
        reply(json!({"kind":"review","review":"cd".repeat(32),
                     "review_until":"2026-01-02T10:01:00Z","row":row}))
    }

    fn apply(decision: &str) -> Value {
        request(json!({
            "kind":"apply","id":"a1".repeat(32),"expected":1,"decision":decision,
            "review":"cd".repeat(32),"review_until":"2026-01-02T10:01:00Z",
            "request_id":"request-1"
        }))
    }

    fn applied(row: Value, replayed: bool) -> Value {
        reply(json!({"kind":"applied","row":row,"replayed":replayed}))
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let bodies = [
            json!({"kind":"note","text":"a\nb"}),
            json!({"kind":"checklist","title":"Trip","items":["Tent","Map"]}),
            json!({"kind":"remind","text":"x","due_at":"2026-01-03T08:00:00Z","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"weekdays","days":["monday","friday"]},
                             "end":{"kind":"count","runs":4}}}),
            json!({"kind":"research","topic":"Tomatoes","url":"https://example.org/a?b=c",
                   "time_zone":"UTC","repeat":{"rule":{"kind":"daily"}}}),
            json!({"kind":"watch","target":target("work"),"condition":"needs_input",
                   "expires_at":"2026-02-01T00:00:00Z"}),
            json!({"kind":"watch","target":target("work"),"condition":"changed"}),
            json!({"kind":"plan","objective":"x"}),
            json!({"kind":"execute","objective":"x"}),
            json!({"kind":"execute","objective":"x","workspace":"site"}),
            json!({"kind":"correct","target":target("memory"),"text":"x"}),
            json!({"kind":"cancel","target":target("schedule")}),
            json!({"kind":"persona_patch","fields":[
                {"field":"name","edit":{"kind":"set","value":{"kind":"text","text":"Mira"}}}]}),
            json!({"kind":"learning_wish","wish":{"kind":"skip_conversation"}}),
            json!({"kind":"learning_wish","wish":{"kind":"remember","text":"x","scope":"plan",
                   "context":"technical work"}}),
        ];
        let mut rows = Vec::new();
        for (i, body) in bodies.into_iter().enumerate() {
            let mut proposal = row(&format!("{i:02x}"), 1, "pending");
            proposal["body"] = body;
            rows.push(proposal);
        }
        let mut question = row("ff", 1, "needs_answer");
        question["question"] = json!("target");
        question["candidates"] = json!([target("schedule"), target("work")]);
        rows.push(question);
        for (i, body) in incomplete().into_iter().enumerate() {
            let mut open = row(&format!("e{i}"), 1, "needs_answer");
            open["body"] = body;
            open["question"] = json!("time");
            rows.push(open);
        }
        // One page holds 16 rows.
        assert!(rows.len() > ASSISTANT_INTENTS_PAGE);
        let later = rows.split_off(ASSISTANT_INTENTS_PAGE);
        for (sent, answer) in [
            (list(0, None), proposals(rows, None)),
            (list(16, Some(9)), proposals(later, None)),
            (
                request(json!({"kind":"status","request_id":"request-1"})),
                reply(json!({"kind":"outcome","row":completed(2)})),
            ),
            (
                request(json!({"kind":"status","request_id":"request-1"})),
                reply(json!({"kind":"outcome"})),
            ),
            (preview("confirm"), review(row("a1", 1, "pending"))),
            (apply("confirm"), applied(completed(2), false)),
            (
                apply("confirm"),
                reply(json!({"kind":"refused","reason":"not_enrolled"})),
            ),
        ] {
            let typed: AssistantIntentsRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantIntentsReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        Ok(())
    }

    #[test]
    fn later_kinds_round_trip_only_in_the_whole_list() -> TestResult {
        let mut rows = Vec::new();
        for (i, body) in later_bodies().into_iter().enumerate() {
            let mut proposal = row(&format!("{i:02x}"), 1, "pending");
            proposal["body"] = body;
            rows.push(proposal);
        }
        for (i, kind) in ["watch", "topic"].into_iter().enumerate() {
            let mut question = row(&format!("e{i}"), 1, "needs_answer");
            question["question"] = json!("target");
            question["candidates"] = json!([target(kind)]);
            rows.push(question);
        }
        let mut done = completed(1);
        done["receipt"]["target"] = target("watch");
        for row in &rows {
            assert!(!accepts(list(0, None), proposals(vec![row.clone()], None))?);
        }
        for (sent, answer) in [
            (list_all(0, None), proposals(rows, None)),
            // It also holds what an older client can read.
            (
                list_all(16, Some(9)),
                proposals(vec![row("a1", 1, "pending")], None),
            ),
        ] {
            let typed: AssistantIntentsRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert!(!typed.action.writes());
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantIntentsReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        let closed = |mut request: Value| {
            request["action"]["include_closed"] = json!(true);
            request
        };
        assert!(accepts(
            closed(list_all(0, None)),
            proposals(vec![done.clone()], None)
        )?);
        assert!(!accepts(
            closed(list(0, None)),
            proposals(vec![done], None)
        )?);
        assert!(!valid(list_all(16, None))?);
        let conflict = || reply(json!({"kind":"conflict"}));
        assert!(accepts(list_all(16, Some(8)), conflict())?);
        assert!(!accepts(list_all(16, Some(9)), conflict())?);
        Ok(())
    }

    #[test]
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let good = || proposals(vec![], None);
        assert!(accepts(list(0, None), good())?);
        let mut foreign = good();
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(list(0, None), foreign)?);
        let mut definition = good();
        definition["definition"]["revision"] = json!(2);
        assert!(!accepts(list(0, None), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
        ] {
            let mut other = good();
            other[field] = value;
            assert!(!accepts(list(0, None), other)?);
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantIntentsRequest>(value).is_ok();
        assert!(decoded(apply("confirm")));
        let mut top = apply("confirm");
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply("confirm");
        action["action"]["tool"] = json!("x");
        assert!(!decoded(action));
        assert!(
            serde_json::from_value::<AssistantIntentWish>(
                json!({"kind":"skip_conversation","session":"x"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<AssistantIntentRule>(json!({"kind":"daily","cron":"x"}))
                .is_err()
        );
    }

    #[test]
    fn an_apply_needs_an_exact_review_and_request_id() -> TestResult {
        assert!(valid(apply("confirm"))?);
        for (field, value) in [
            ("id", json!("target-1")),
            ("expected", json!(0)),
            ("expected", json!(u64::MAX)),
            ("review", json!("CD".repeat(32))),
            ("request_id", json!("")),
        ] {
            let mut wrong = apply("confirm");
            wrong["action"][field] = value;
            assert!(!valid(wrong)?, "{field}");
        }
        let mut missing = apply("confirm");
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantIntentsRequest>(missing).is_err());
        Ok(())
    }

    #[test]
    fn only_an_open_and_unblocked_proposal_can_be_confirmed() -> TestResult {
        let pending = row("a1", 1, "pending");
        assert!(accepts(preview("confirm"), review(pending.clone()))?);
        let mut question = row("a1", 1, "needs_answer");
        question["question"] = json!("time");
        assert!(!accepts(preview("confirm"), review(question.clone()))?);
        assert!(accepts(preview("dismiss"), review(question))?);
        let mut blocked = pending.clone();
        blocked["block"] = json!("paused");
        assert!(!accepts(preview("confirm"), review(blocked))?);
        assert!(!accepts(
            preview("confirm"),
            review(row("a1", 2, "pending"))
        )?);
        assert!(!accepts(
            preview("confirm"),
            review(row("a2", 1, "pending"))
        )?);
        assert!(!accepts(
            preview("dismiss"),
            review(row("a1", 1, "confirmed"))
        )?);
        assert!(accepts(
            preview("retract"),
            review(row("a1", 1, "confirmed"))
        )?);
        assert!(!accepts(
            preview("retract"),
            review(row("a1", 1, "started"))
        )?);
        let mut ending = pending;
        ending["expires_at"] = json!("2026-01-02T10:00:30Z");
        assert!(!accepts(preview("confirm"), review(ending))?);
        Ok(())
    }

    #[test]
    fn a_decision_has_only_its_own_outcomes() -> TestResult {
        assert!(accepts(apply("confirm"), applied(completed(3), false))?);
        assert!(!accepts(apply("confirm"), applied(completed(1), false))?);
        let state = |state: &str| row("a1", 2, state);
        assert!(!accepts(
            apply("confirm"),
            applied(state("dismissed"), false)
        )?);
        assert!(accepts(
            apply("confirm"),
            applied(state("uncertain"), false)
        )?);
        assert!(!accepts(
            apply("confirm"),
            applied(state("retracted"), false)
        )?);
        assert!(accepts(
            apply("confirm"),
            applied(state("retracted"), true)
        )?);
        assert!(accepts(
            apply("dismiss"),
            applied(state("dismissed"), false)
        )?);
        assert!(!accepts(
            apply("retract"),
            applied(state("dismissed"), false)
        )?);
        let mut stale = apply("dismiss");
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), applied(state("dismissed"), false))?);
        assert!(accepts(stale, applied(state("dismissed"), true))?);
        Ok(())
    }

    #[test]
    fn a_row_states_its_question_receipt_and_lifetime_exactly() -> TestResult {
        let shown = |row: Value| accepts(list(0, None), proposals(vec![row], None));
        assert!(shown(row("a1", 1, "pending"))?);
        assert!(!shown(row("a1", 1, "needs_answer"))?);
        let mut candidate = row("a1", 1, "pending");
        candidate["candidates"] = json!([target("work")]);
        assert!(!shown(candidate)?);
        let mut receipt = completed(1);
        receipt["state"] = json!("started");
        assert!(!shown(receipt)?);
        let mut late = row("a1", 1, "pending");
        late["expires_at"] = json!("2026-02-01T09:00:00Z");
        assert!(shown(late.clone())?);
        late["expires_at"] = json!("2026-02-01T09:00:01Z");
        assert!(!shown(late)?);
        let mut never = row("a1", 1, "pending");
        never["expires_at"] = never["created_at"].clone();
        assert!(!shown(never)?);
        let mut future = row("a1", 1, "pending");
        future["created_at"] = json!("2026-01-02T10:00:01Z");
        assert!(!shown(future)?);
        Ok(())
    }

    #[test]
    fn a_proposal_without_its_last_part_can_only_wait_or_end() -> TestResult {
        for body in incomplete().into_iter().chain(later_incomplete()) {
            let shown = |state: &str| -> TestResult<bool> {
                let mut row = row("a1", 1, state);
                row["body"] = body.clone();
                if state == "needs_answer" {
                    row["question"] = json!("target");
                }
                let mut all = list_all(0, None);
                all["action"]["include_closed"] = json!(true);
                accepts(all, proposals(vec![row], None))
            };
            for state in ["needs_answer", "dismissed", "retracted", "expired"] {
                assert!(shown(state)?, "{state}");
            }
            for state in ["pending", "confirmed", "started", "failed", "uncertain"] {
                assert!(!shown(state)?, "{state}");
            }
        }
        Ok(())
    }

    #[test]
    fn bodies_stay_in_their_bounds() -> TestResult {
        for body in [
            json!({"kind":"note","text":" \n"}),
            json!({"kind":"note","text":"ä".repeat(ASSISTANT_INTENT_TEXT_BYTES / 2 + 1)}),
            json!({"kind":"checklist","items":[]}),
            json!({"kind":"checklist","items":vec!["x"; 33]}),
            json!({"kind":"remind","text":"x","due_at":"2026-01-03T08:00:00Z","time_zone":"+01"}),
            json!({"kind":"research","topic":"x","url":"http://example.org","time_zone":"UTC"}),
            json!({"kind":"research","topic":"x","url":"https://a@example.org/","time_zone":"UTC"}),
            json!({"kind":"research","topic":"x","url":"https:///a","time_zone":"UTC"}),
            json!({"kind":"research","topic":"x","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"weekdays","days":["monday","monday"]}}}),
            json!({"kind":"research","topic":"x","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"month_day","day":32}}}),
            json!({"kind":"research","topic":"x","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"daily"},"end":{"kind":"count","runs":0}}}),
            json!({"kind":"correct","target":target("work"),"text":"x"}),
            json!({"kind":"cancel","target":{"kind":"work","id":"a/b","label":"x"}}),
            json!({"kind":"reflect","text":" ","time_zone":"UTC"}),
            json!({"kind":"briefing","text":"x","time_zone":"+01"}),
            json!({"kind":"survey","target":target("work"),"text":"x","time_zone":"UTC"}),
            json!({"kind":"survey","text":"x","time_zone":"UTC",
                   "repeat":{"rule":{"kind":"daily"},"end":{"kind":"count","runs":0}}}),
            json!({"kind":"persona_patch","fields":[]}),
            json!({"kind":"execute","objective":"x","workspace":"a\nb"}),
        ] {
            let body: AssistantIntentBody = serde_json::from_value(body).map_err(ctx("body"))?;
            assert!(!body.valid());
        }
        Ok(())
    }

    #[test]
    fn a_list_holds_one_conversation_and_one_revision() -> TestResult {
        let mut thread = list(0, None);
        thread["action"]["thread"] = json!("thread-1");
        let mut bound = row("a1", 1, "pending");
        bound["source"]["thread"] = json!("thread-1");
        assert!(accepts(
            thread.clone(),
            proposals(vec![bound.clone()], None)
        )?);
        assert!(!accepts(list(0, None), proposals(vec![bound], None))?);
        assert!(!accepts(
            thread,
            proposals(vec![row("a1", 1, "pending")], None)
        )?);
        let closed = || proposals(vec![row("a1", 1, "expired")], None);
        assert!(!accepts(list(0, None), closed())?);
        let mut all = list(0, None);
        all["action"]["include_closed"] = json!(true);
        assert!(accepts(all, closed())?);

        let rows = |count: usize| -> Vec<Value> {
            (0..count)
                .map(|i| row(&format!("{i:02x}"), 1, "pending"))
                .collect()
        };
        assert!(accepts(list(0, None), proposals(rows(16), Some(16)))?);
        assert!(!accepts(list(0, None), proposals(rows(17), None))?);
        let twice = vec![row("a1", 1, "pending"), row("a1", 1, "pending")];
        assert!(!accepts(list(0, None), proposals(twice, None))?);
        assert!(!valid(list(16, None))?);
        assert!(accepts(list(16, Some(9)), proposals(rows(1), None))?);
        assert!(!accepts(list(16, Some(8)), proposals(rows(1), None))?);
        let conflict = || reply(json!({"kind":"conflict"}));
        assert!(accepts(list(16, Some(8)), conflict())?);
        assert!(!accepts(list(16, Some(9)), conflict())?);
        Ok(())
    }
}
