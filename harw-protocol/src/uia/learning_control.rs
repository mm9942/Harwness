//! Owner control of learning: status, grants, pause, pins, correction, forget
//! and do-not-remember. No message text, prompt, model route, directive tag or
//! authority can cross this boundary. Rows describe the stored state only. The
//! installed definition and the local grant stay the ceiling of each change. A
//! page can be short, because the carrier limits its bytes.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, ItemId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, AssistantLearningScope, AssistantSharedMemoryState,
    DefinitionRef, UiaProtocolError,
    persona_editor::{fresh, page, token},
    safe_text,
    submit_wire::{valid_item, valid_request_id},
    threads::AssistantThreadId,
};

/// All valid combinations of a field and a scope.
pub const ASSISTANT_LEARNING_MAX_SLOTS: usize = 10;
pub const ASSISTANT_LEARNING_ACTIVITY_PAGE: usize = 32;
pub const ASSISTANT_LEARNING_NOTES_PAGE: usize = 16;
/// Own shared copies on one page.
pub const ASSISTANT_LEARNING_COPIES_PAGE: usize = 16;
/// Reading assistants that one destination names. The rest is only counted.
pub const ASSISTANT_LEARNING_DESTINATION_NAMES: usize = 8;
/// The longest time that an automatic mode of a note field can last.
pub const ASSISTANT_LEARNING_NOTE_MODE_DAYS: u16 = 90;
const MAX_FIELDS: usize = 4;
const MAX_ACTIVITY: u16 = 1040;
const MAX_BUDGET: u16 = 64;
const MAX_INTERVAL: u32 = 86_400;
const MAX_NOTES: u16 = 96;
const MAX_COPIES: u16 = 256;
const MAX_DESTINATIONS: usize = 32;
const MAX_READERS: usize = 64;
const MAX_NOTE_CHARS: usize = 400;
const MAX_REASON_CHARS: usize = 200;
const MAX_PROJECT_CHARS: usize = 80;
const MAX_NOTE_FIELD_BYTES: usize = 40;
const MAX_NOTE_SOURCES: usize = 4;
const MAX_NOTE_FIELD_ROWS: usize = 32;
const MAX_NAME_BYTES: usize = 60;
const MAX_ROUTE_CHARS: usize = 128;

/// Wider vocabulary than the released `AssistantLearningField`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearnedField {
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearnedValue {
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
    VerifiedCheckpoint,
    EvidenceFirst,
    AttemptAware,
}

impl AssistantLearnedValue {
    #[must_use]
    pub const fn field(self) -> AssistantLearnedField {
        match self {
            Self::Concise | Self::Detailed | Self::Conversational | Self::Formal => {
                AssistantLearnedField::CommunicationStyle
            }
            Self::Music | Self::Science | Self::Literature | Self::Art => {
                AssistantLearnedField::Interests
            }
            Self::VerifiedCheckpoint => AssistantLearnedField::SelfDescription,
            Self::EvidenceFirst | Self::AttemptAware => AssistantLearnedField::WorkingStyle,
        }
    }
}

/// One independently controlled learned value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningSlot {
    pub field: AssistantLearnedField,
    pub scope: AssistantLearningScope,
}

impl AssistantLearningSlot {
    pub(super) fn valid(self) -> bool {
        match self.field {
            AssistantLearnedField::SelfDescription | AssistantLearnedField::Interests => {
                self.scope == AssistantLearningScope::Instance
            }
            AssistantLearnedField::WorkingStyle => matches!(
                self.scope,
                AssistantLearningScope::Plan | AssistantLearningScope::Draft
            ),
            AssistantLearnedField::CommunicationStyle => true,
        }
    }

    /// Learned from verified work and never from messages.
    fn work(self) -> bool {
        matches!(
            self.field,
            AssistantLearnedField::SelfDescription | AssistantLearnedField::WorkingStyle
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningSource {
    OwnerMessages,
    VerifiedWork,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningMode {
    /// Without a policy nothing is learned for this slot.
    Manual,
    Propose,
    Automatic,
}

/// `Unspecified` is not `Normal`: nobody has classified the item yet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSensitivity {
    #[default]
    Unspecified,
    Normal,
    Sensitive,
}

/// Limits of every stored or requested policy. A slot has exactly one source.
fn policy_valid(
    slot: AssistantLearningSlot,
    mode: AssistantLearningMode,
    sources: &[AssistantLearningSource],
    interval_seconds: u32,
    allow_model: bool,
    allow_remote_review: bool,
) -> bool {
    let work = slot.work();
    let source = if work {
        AssistantLearningSource::VerifiedWork
    } else {
        AssistantLearningSource::OwnerMessages
    };
    slot.valid()
        && sources == [source]
        && (1..=MAX_INTERVAL).contains(&interval_seconds)
        && (!allow_model || work)
        && match mode {
            AssistantLearningMode::Manual => false,
            AssistantLearningMode::Propose => !allow_remote_review || (!work && !allow_model),
            AssistantLearningMode::Automatic => !work && !allow_remote_review,
        }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningPolicy {
    pub sources: Vec<AssistantLearningSource>,
    pub interval_seconds: u32,
    /// Checks that are left before the policy ends.
    pub remaining: u16,
    /// A past time is a visible, expired policy that permits nothing.
    pub expires_at: Timestamp,
    pub allow_model: bool,
    pub allow_remote_review: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningSlotRow {
    pub slot: AssistantLearningSlot,
    pub mode: AssistantLearningMode,
    /// None exactly for the manual mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AssistantLearningPolicy>,
    /// None means that no check is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<Timestamp>,
    /// The host could not consider every message since the last check.
    pub incomplete: bool,
}

impl AssistantLearningSlotRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.slot.valid()
            && match &self.policy {
                None => self.mode == AssistantLearningMode::Manual,
                Some(policy) => {
                    policy.remaining <= MAX_BUDGET
                        && policy_valid(
                            self.slot,
                            self.mode,
                            &policy.sources,
                            policy.interval_seconds,
                            policy.allow_model,
                            policy.allow_remote_review,
                        )
                }
            }
            && self.last_check.is_none_or(|time| time <= checked_at)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningFieldRow {
    pub field: AssistantLearnedField,
    /// The most that the installed definition permits, not a grant.
    pub ceiling: AssistantLearningMode,
    /// The owner set this field, so no learned value applies.
    pub owner_set: bool,
    pub pinned: bool,
}

/// Kind and time of the evidence, never its text.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningEvidence {
    pub source: AssistantLearningSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<Timestamp>,
    /// Present only if this device may read that conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<ItemId>,
}

impl AssistantLearningEvidence {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.observed_at.is_none_or(|time| time <= checked_at)
            && self.message.as_ref().is_none_or(valid_item)
    }
}

/// One active learned value.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearnedPreference {
    pub slot: AssistantLearningSlot,
    pub value: AssistantLearnedValue,
    /// Names this exact record in a correction.
    pub reference: ContentDigest,
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<AssistantLearningEvidence>,
    pub sensitivity: AssistantSensitivity,
    /// None means no known end. An expired value is no longer active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
}

impl AssistantLearnedPreference {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.slot.valid()
            && self.value.field() == self.slot.field
            && self
                .evidence
                .as_ref()
                .is_none_or(|evidence| evidence.valid(checked_at))
            && self.valid_until.is_none_or(|time| time > checked_at)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantConversationMemory {
    /// None selects the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<AssistantThreadId>,
    pub remember: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteState {
    /// Waits for the owner and has no effect.
    Proposed,
    Active,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteAssertion {
    Stated,
    Observed,
    /// Unconfirmed. A client must show it as such.
    Guess,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningConfidence {
    Low,
    Medium,
    High,
}

/// Only the kind of a source. No message, work or receipt ID crosses here.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteSource {
    OwnerEntry,
    OwnerMessage,
    VerifiedWork,
}

/// One short note of the assistant. It is data and never an instruction. No
/// `Debug`, because the text is private.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningNote {
    /// Names the statement. A change names the note by it.
    pub id: ContentDigest,
    /// A built-in field or one that the owner defined.
    pub field: String,
    pub text: String,
    pub reason: String,
    pub sources: Vec<AssistantLearningNoteSource>,
    pub assertion: AssistantLearningNoteAssertion,
    pub scope: AssistantLearningScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// None means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<AssistantLearningConfidence>,
    /// None means unknown. It is never estimated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
    pub expired: bool,
    pub sensitivity: AssistantSensitivity,
    /// The note may reach the model once its field is also disclosed.
    pub for_model: bool,
    pub state: AssistantLearningNoteState,
    /// Shown only. The host decides again with every step.
    pub shareable: bool,
}

impl AssistantLearningNote {
    fn valid(&self, checked_at: Timestamp) -> bool {
        note_field(&self.field)
            && safe_text(&self.text, MAX_NOTE_CHARS)
            && safe_text(&self.reason, MAX_REASON_CHARS)
            && self
                .project
                .as_deref()
                .is_none_or(|project| safe_text(project, MAX_PROJECT_CHARS))
            && (1..=MAX_NOTE_SOURCES).contains(&self.sources.len())
            && self.observed_at.is_none_or(|time| time <= checked_at)
            && self.expired == self.valid_until.is_some_and(|until| until <= checked_at)
            && !(self.shareable
                && (self.expired
                    || self.state != AssistantLearningNoteState::Active
                    || self.assertion == AssistantLearningNoteAssertion::Guess
                    || self.sensitivity != AssistantSensitivity::Normal))
    }
}

/// Name of a note field, built in or defined by the owner.
fn note_field(value: &str) -> bool {
    (1..=MAX_NOTE_FIELD_BYTES).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// One change of the short notes or of the automatic mode of a note field.
/// The text is private, so there is no `Debug`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningNoteChange {
    /// Accept a proposed note. On an active one it only changes who may read
    /// it. None keeps the stored value, which starts as "owner only".
    Accept {
        note: ContentDigest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        for_model: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sensitivity: Option<AssistantSensitivity>,
    },
    /// Discard a note that still waits for the owner.
    Reject {
        note: ContentDigest,
    },
    /// An entry of the owner for the whole assistant.
    Add {
        field: String,
        text: String,
        reason: String,
        #[serde(default)]
        for_model: bool,
        /// None uses the value of the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sensitivity: Option<AssistantSensitivity>,
        /// None uses the longest time that the field allows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        valid_until: Option<Timestamp>,
        /// This note is removed in the same step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<ContentDigest>,
    },
    Remove {
        note: ContentDigest,
    },
    /// Take over later notes of this field without a review. Only messages of
    /// the owner count as evidence.
    Automatic {
        field: String,
        /// Number of notes until the mode ends.
        budget: u16,
        expires_at: Timestamp,
        #[serde(default)]
        for_model: bool,
        /// None uses the value of the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sensitivity: Option<AssistantSensitivity>,
    },
    /// End the automatic mode. Notes that were taken over stay.
    StopAutomatic {
        field: String,
    },
}

impl AssistantLearningNoteChange {
    fn narrows(&self) -> bool {
        matches!(
            self,
            Self::Reject { .. } | Self::Remove { .. } | Self::StopAutomatic { .. }
        )
    }

    fn valid(&self) -> bool {
        // A sensitive text never goes to the model.
        let released = |for_model: bool, sensitivity: Option<AssistantSensitivity>| {
            !(for_model && sensitivity == Some(AssistantSensitivity::Sensitive))
        };
        match self {
            Self::Accept {
                for_model,
                sensitivity,
                ..
            } => released(*for_model == Some(true), *sensitivity),
            Self::Reject { .. } | Self::Remove { .. } => true,
            Self::Add {
                field,
                text,
                reason,
                for_model,
                sensitivity,
                ..
            } => {
                note_field(field)
                    && safe_text(text, MAX_NOTE_CHARS)
                    && safe_text(reason, MAX_REASON_CHARS)
                    && released(*for_model, *sensitivity)
            }
            Self::Automatic {
                field,
                budget,
                for_model,
                sensitivity,
                ..
            } => {
                note_field(field)
                    && (1..=MAX_BUDGET).contains(budget)
                    && released(*for_model, *sensitivity)
            }
            Self::StopAutomatic { field } => note_field(field),
        }
    }
}

/// Whom or what the notes of a field describe.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteSubject {
    Assistant,
    User,
    Interaction,
}

/// What a note does after the change. No effect ever gives a right, a tool or
/// a budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteEffect {
    /// Nothing stays in effect.
    Removed,
    /// Only the owner reads it. The model never gets it.
    OwnerOnly,
    /// Meant for the model but not marked as normal, so it stays away from it.
    Unclassified,
    /// It belongs to one project, so it stays away from the model.
    Project,
    /// The model may read it only while a disclosure approval names the field.
    /// Whether one exists is not stated here.
    WhenDisclosed,
}

/// The live automatic mode of one note field.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningNoteMode {
    /// Notes that can still be taken over.
    pub remaining: u16,
    pub expires_at: Timestamp,
    pub for_model: bool,
    pub sensitivity: AssistantSensitivity,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningNoteFieldRow {
    pub field: String,
    /// Otherwise the owner defined it.
    pub built_in: bool,
    pub subject: AssistantLearningNoteSubject,
    pub max_chars: u16,
    pub max_entries: u8,
    /// Stored notes of this field, waiting ones included.
    pub used: u16,
    /// None means that a note of this field can last without an end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_days: Option<u16>,
    pub sensitivity: AssistantSensitivity,
    /// Whether the assistant may propose notes for it at all.
    pub proposals: bool,
    /// Shown only. The host decides again with every step.
    pub automatic_allowed: bool,
    /// None means that each note waits for the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic: Option<AssistantLearningNoteMode>,
}

/// Why a note change was refused. Only such a change can get one of these.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningNoteRefusal {
    UnknownNote,
    UnknownField,
    /// Empty, too long or not one plain line.
    Text,
    /// Private data or wording that addresses the model.
    Screened,
    /// Scope, time or classification do not fit the field.
    Terms,
    NoRoom,
    /// The conversation or a message behind the note is excluded.
    SourceExcluded,
}

/// A shared space that this assistant may write lessons to. The owner created
/// it and gave the right. Nothing here creates or widens either.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningDestination {
    pub space: String,
    /// End of the write right. None lasts until the owner withdraws it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
    /// The first assistants with a stored read right.
    pub readers: Vec<AssistantInstanceId>,
    /// All of them, also those that `readers` does not name.
    pub reader_count: u16,
}

impl AssistantLearningDestination {
    fn valid(&self, checked_at: Timestamp) -> bool {
        name(&self.space)
            && self.until.is_none_or(|until| until > checked_at)
            && self.readers.len() <= ASSISTANT_LEARNING_DESTINATION_NAMES
            && usize::from(self.reader_count) >= self.readers.len()
            && usize::from(self.reader_count) <= MAX_READERS
            && unique(&self.readers)
    }
}

/// One assistant with a read right, whatever that right is worth now.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningReader {
    pub instance: AssistantInstanceId,
    pub state: AssistantSharedMemoryState,
    /// Approved route of the read right. None means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AssistantLearningReader {
    fn valid(&self) -> bool {
        self.provider.is_some() == self.model.is_some()
            && [&self.provider, &self.model]
                .into_iter()
                .flatten()
                .all(|id| safe_text(id, MAX_ROUTE_CHARS))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningCopyState {
    Current,
    /// The note changed, ended or its conversation was excluded. The copy
    /// stays until the owner takes it back.
    SourceChanged,
}

/// A lesson that this assistant wrote to a shared space.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningSharedCopy {
    pub space: String,
    pub fact: String,
    pub revision: u64,
    pub updated: Timestamp,
    /// None means that the text cannot be read now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub state: AssistantLearningCopyState,
}

impl AssistantLearningSharedCopy {
    fn valid(&self, checked_at: Timestamp) -> bool {
        name(&self.space)
            && name(&self.fact)
            && (1..u64::MAX).contains(&self.revision)
            && self.updated <= checked_at
            && self
                .text
                .as_deref()
                .is_none_or(|text| safe_text(text, MAX_NOTE_CHARS))
    }
}

/// Name of a shared space or of one entry in it, as the memory store has it.
fn name(value: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&value.len())
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn unique<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(i, row)| !rows[..i].contains(row))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningControlChange {
    Configure {
        slot: AssistantLearningSlot,
        mode: AssistantLearningMode,
        sources: Vec<AssistantLearningSource>,
        interval_seconds: u32,
        budget: u16,
        expires_at: Timestamp,
        allow_model: bool,
        allow_remote_review: bool,
    },
    /// Remove the policy and keep the learned value.
    SetManual {
        slot: AssistantLearningSlot,
    },
    Pause {},
    Resume {},
    Pin {
        field: AssistantLearnedField,
    },
    Unpin {
        field: AssistantLearnedField,
    },
    Correct {
        slot: AssistantLearningSlot,
        value: AssistantLearnedValue,
        replaces: ContentDigest,
    },
    Forget {
        slot: AssistantLearningSlot,
    },
    Conversation {
        /// None selects the canonical conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
        remember: bool,
    },
    /// Copy one lesson to a shared space. Only the exact text of the review
    /// leaves the assistant.
    Share {
        note: ContentDigest,
        space: String,
        /// None keeps the stored wording.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Take back one own copy. The note itself stays.
    Unshare {
        space: String,
        fact: String,
        revision: u64,
    },
    /// Change the short notes. It has its own review and its own refusals.
    Note {
        change: AssistantLearningNoteChange,
    },
}

impl AssistantLearningControlChange {
    /// Narrowing needs only the existing learning right. Everything else
    /// widens or replaces something and needs an exact confirmation. Both go
    /// through a review. The host decides again and never trusts this value.
    #[must_use]
    pub fn narrows(&self) -> bool {
        if let Self::Note { change } = self {
            return change.narrows();
        }
        matches!(
            self,
            Self::SetManual { .. }
                | Self::Pause {}
                | Self::Pin { .. }
                | Self::Forget { .. }
                | Self::Unshare { .. }
                | Self::Conversation {
                    remember: false,
                    ..
                }
        )
    }

    /// These two change a shared space and never the learning state. They have
    /// their own review, result and refusals, so that no older client can meet
    /// one of them.
    fn shares(&self) -> bool {
        matches!(self, Self::Share { .. } | Self::Unshare { .. })
    }

    /// These change the learning state and have their own review and refusals,
    /// so that no older client can meet one of them.
    fn notes(&self) -> bool {
        matches!(self, Self::Note { .. })
    }

    fn valid(&self) -> bool {
        match self {
            Self::Configure {
                slot,
                mode,
                sources,
                interval_seconds,
                budget,
                allow_model,
                allow_remote_review,
                ..
            } => {
                (1..=MAX_BUDGET).contains(budget)
                    && policy_valid(
                        *slot,
                        *mode,
                        sources,
                        *interval_seconds,
                        *allow_model,
                        *allow_remote_review,
                    )
            }
            Self::SetManual { slot } | Self::Forget { slot } => slot.valid(),
            Self::Correct { slot, value, .. } => slot.valid() && value.field() == slot.field,
            Self::Share { space, text, .. } => {
                name(space)
                    && text
                        .as_deref()
                        .is_none_or(|text| safe_text(text, MAX_NOTE_CHARS))
            }
            Self::Unshare {
                space,
                fact,
                revision,
            } => name(space) && name(fact) && (1..u64::MAX).contains(revision),
            Self::Note { change } => change.valid(),
            Self::Pause {}
            | Self::Resume {}
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::Conversation { .. } => true,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningControlAction {
    Status {
        /// Conversation whose memory switch is shown. None is the canonical one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
    },
    /// Later pages need the generation of the first page.
    Activity {
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<u64>,
    },
    Preview {
        expected: u64,
        change: AssistantLearningControlChange,
    },
    Apply {
        expected: u64,
        change: AssistantLearningControlChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
    /// The short notes of the assistant. Later pages need the generation of
    /// the first page.
    Notes {
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<u64>,
    },
    /// Where a lesson can go and which own copies are already shared.
    Sharing { offset: u16 },
    /// The note fields with their limits and automatic modes. An older host
    /// refuses it as an invalid request.
    NoteFields {},
}

impl AssistantLearningControlAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningControlRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantLearningControlAction,
}

impl AssistantLearningControlRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantLearningControlAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::Status { .. } | A::NoteFields {} => true,
            A::Activity { offset, expected } => {
                *offset < MAX_ACTIVITY && (*offset == 0 || expected.is_some())
            }
            A::Notes { offset, expected } => {
                *offset < MAX_NOTES && (*offset == 0 || expected.is_some())
            }
            A::Sharing { offset } => *offset < MAX_COPIES,
            A::Preview { expected, change } => *expected < u64::MAX && change.valid(),
            A::Apply {
                expected,
                change,
                review,
                request_id,
                ..
            } => {
                *expected < u64::MAX
                    && change.valid()
                    && token(review)
                    && valid_request_id(request_id)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningActivityState {
    Running,
    Completed,
    NoChange,
    Blocked,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningActivityReason {
    Rejected,
    Inconclusive,
    ModelDeclined,
    ModelUnavailable,
    BudgetUsed,
    Expired,
    Pinned,
    NotRemembered,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningActivityRow {
    pub id: ContentDigest,
    pub slot: AssistantLearningSlot,
    pub state: AssistantLearningActivityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AssistantLearningActivityReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<AssistantLearningEvidence>,
    /// None means that the check has no recorded time yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<Timestamp>,
    /// Persona revisions around the check. Only a completed one moves it.
    pub before: u64,
    pub after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ContentDigest>,
}

impl AssistantLearningActivityRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantLearningActivityState as S;
        let revision = if self.state == S::Completed {
            self.before.checked_add(1)
        } else {
            Some(self.before)
        };
        self.slot.valid()
            && revision == Some(self.after)
            && match self.state {
                S::Running | S::Completed => self.reason.is_none(),
                S::Blocked | S::Failed => self.reason.is_some(),
                S::NoChange => true,
            }
            && self
                .evidence
                .as_ref()
                .is_none_or(|evidence| evidence.valid(checked_at))
            && self.checked_at.is_none_or(|time| time <= checked_at)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningRefusal {
    NotPermitted,
    OwnerSet,
    Pinned,
    Paused,
    OutsideTime,
    NotSupported,
    /// Only an answer to a share or its withdrawal, as are the next three.
    NotShareable,
    /// The conversation behind the lesson is excluded from learning.
    SourceExcluded,
    /// This assistant may not write lessons to that space now.
    NoDestination,
    /// The space, its readers or the copy changed after the review.
    DestinationChanged,
}

impl AssistantLearningRefusal {
    fn shares(self) -> bool {
        matches!(
            self,
            Self::NotShareable
                | Self::SourceExcluded
                | Self::NoDestination
                | Self::DestinationChanged
        )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningControlResult {
    Status {
        paused: bool,
        fields: Vec<AssistantLearningFieldRow>,
        slots: Vec<AssistantLearningSlotRow>,
        preferences: Vec<AssistantLearnedPreference>,
        pending: u16,
        /// None means that the state is unknown. A client must not show it
        /// as remembered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<AssistantConversationMemory>,
    },
    Activity {
        rows: Vec<AssistantLearningActivityRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Queued items that the change removes.
        discards: u16,
        preferences_removed: u16,
    },
    Applied {
        revision: u64,
        receipt: ContentDigest,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    Unchanged {},
    Refused {
        reason: AssistantLearningRefusal,
    },
    Conflict {},
    /// This device may read but not write here.
    Protected {},
    Notes {
        rows: Vec<AssistantLearningNote>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Sharing {
        /// Only on the first page.
        destinations: Vec<AssistantLearningDestination>,
        copies: Vec<AssistantLearningSharedCopy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    /// Everything that a share sends or a withdrawal removes.
    ShareReview {
        review: String,
        review_until: Timestamp,
        space: String,
        /// The exact text. None occurs only for a withdrawal and means that
        /// the copy cannot be read now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Every assistant with a stored read right on the space.
        readers: Vec<AssistantLearningReader>,
        /// End of the write right of this assistant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<Timestamp>,
        sources: Vec<AssistantLearningNoteSource>,
        /// An earlier copy of the same lesson is corrected.
        replaces: bool,
        /// The space already holds this exact text under another name.
        duplicate: bool,
    },
    NoteFields {
        rows: Vec<AssistantLearningNoteFieldRow>,
        /// Active notes that were taken over without a review.
        automatic_notes: Vec<ContentDigest>,
    },
    /// The whole effect of a note change.
    NoteReview {
        review: String,
        review_until: Timestamp,
        effect: AssistantLearningNoteEffect,
        /// The note as it is afterwards, or the one that is removed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<Box<AssistantLearningNote>>,
        /// The note that an added one takes the place of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<Box<AssistantLearningNote>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<AssistantLearningNoteMode>,
    },
    NoteRefused {
        reason: AssistantLearningNoteRefusal,
    },
    /// The learning state is unchanged. The revision is the one of the copy.
    Shared {
        revision: u64,
        receipt: ContentDigest,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningControlReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Revision of the learning state. Every `expected` refers to it.
    pub generation: u64,
    pub persona_revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantLearningControlResult,
}

impl AssistantLearningControlReply {
    pub fn validate_for(
        &self,
        request: &AssistantLearningControlRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantLearningControlAction as A;
        use AssistantLearningControlResult as R;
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
                A::Status { thread },
                R::Status {
                    fields,
                    slots,
                    preferences,
                    conversation,
                    ..
                },
            ) => {
                fields.len() <= MAX_FIELDS
                    && fields
                        .iter()
                        .enumerate()
                        .all(|(i, row)| !fields[..i].iter().any(|other| other.field == row.field))
                    && slots.len() <= ASSISTANT_LEARNING_MAX_SLOTS
                    && slots.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !slots[..i].iter().any(|other| other.slot == row.slot)
                    })
                    && preferences.len() <= ASSISTANT_LEARNING_MAX_SLOTS
                    && preferences.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !preferences[..i].iter().any(|other| other.slot == row.slot)
                    })
                    && conversation
                        .as_ref()
                        .is_none_or(|memory| memory.thread == *thread)
            }
            (A::Activity { offset, expected }, R::Activity { rows, next_offset }) => {
                expected.is_none_or(|expected| expected == self.generation)
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_LEARNING_ACTIVITY_PAGE,
                        MAX_ACTIVITY,
                    )
                    && rows.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !rows[..i].iter().any(|other| other.id == row.id)
                    })
            }
            (A::Activity { expected, .. }, R::Conflict {}) => {
                expected.is_some_and(|expected| expected != self.generation)
            }
            (A::Notes { offset, expected }, R::Notes { rows, next_offset }) => {
                expected.is_none_or(|expected| expected == self.generation)
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_LEARNING_NOTES_PAGE,
                        MAX_NOTES,
                    )
                    && rows.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !rows[..i].iter().any(|other| other.id == row.id)
                    })
            }
            (A::Notes { expected, .. }, R::Conflict {}) => {
                expected.is_some_and(|expected| expected != self.generation)
            }
            (
                A::Sharing { offset },
                R::Sharing {
                    destinations,
                    copies,
                    next_offset,
                },
            ) => {
                page(
                    *offset,
                    copies.len(),
                    *next_offset,
                    ASSISTANT_LEARNING_COPIES_PAGE,
                    MAX_COPIES,
                ) && (*offset == 0 || destinations.is_empty())
                    && destinations.len() <= MAX_DESTINATIONS
                    && destinations.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !destinations[..i]
                                .iter()
                                .any(|other| other.space == row.space)
                    })
                    && copies.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !copies[..i]
                                .iter()
                                .any(|other| other.space == row.space && other.fact == row.fact)
                    })
            }
            (
                A::NoteFields {},
                R::NoteFields {
                    rows,
                    automatic_notes,
                },
            ) => {
                rows.len() <= MAX_NOTE_FIELD_ROWS
                    && rows.iter().enumerate().all(|(i, row)| {
                        note_field(&row.field)
                            && row
                                .automatic
                                .is_none_or(|mode| mode.remaining <= MAX_BUDGET)
                            && !rows[..i].iter().any(|other| other.field == row.field)
                    })
                    && automatic_notes.len() <= usize::from(MAX_NOTES)
                    && unique(automatic_notes)
            }
            (
                A::Preview {
                    expected,
                    change: AssistantLearningControlChange::Note { change },
                },
                R::NoteReview {
                    review,
                    review_until,
                    effect,
                    note,
                    replaces,
                    mode,
                },
            ) => {
                reviews(change, *effect, note.as_deref(), replaces.as_deref(), *mode)
                    && self.writable
                    && self.generation == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && [note, replaces]
                        .into_iter()
                        .flatten()
                        .all(|note| note.valid(self.checked_at))
            }
            (A::Preview { change, .. } | A::Apply { change, .. }, R::NoteRefused { .. }) => {
                change.notes()
            }
            (
                A::Preview { expected, change },
                R::ShareReview {
                    review,
                    review_until,
                    space,
                    text,
                    readers,
                    until,
                    sources,
                    ..
                },
            ) => {
                let named = match change {
                    AssistantLearningControlChange::Share {
                        space: wanted,
                        text: edited,
                        ..
                    } => {
                        wanted == space
                            && text.is_some()
                            && (edited.is_none() || edited == text)
                            && !sources.is_empty()
                    }
                    AssistantLearningControlChange::Unshare { space: wanted, .. } => {
                        wanted == space
                    }
                    _ => false,
                };
                named
                    && self.writable
                    && self.generation == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && text
                        .as_deref()
                        .is_none_or(|text| safe_text(text, MAX_NOTE_CHARS))
                    && until.is_none_or(|until| until > self.checked_at)
                    && sources.len() <= MAX_NOTE_SOURCES
                    && readers.len() <= MAX_READERS
                    && readers.iter().enumerate().all(|(i, row)| {
                        row.valid()
                            && !readers[..i]
                                .iter()
                                .any(|other| other.instance == row.instance)
                    })
            }
            (
                A::Apply {
                    expected,
                    change,
                    review_until,
                    ..
                },
                R::Shared {
                    revision, replayed, ..
                },
            ) => {
                change.shares()
                    && self.writable
                    && *revision > 0
                    && (*replayed
                        || (self.generation == *expected && fresh(self.checked_at, *review_until)))
            }
            (
                A::Preview { expected, change },
                R::Review {
                    review,
                    review_until,
                    ..
                },
            ) if !change.shares() && !change.notes() => {
                self.writable
                    && self.generation == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    expected,
                    change,
                    review_until,
                    ..
                },
                R::Applied {
                    revision, replayed, ..
                },
            ) if !change.shares() => {
                self.writable
                    && *revision == expected + 1
                    && self.generation >= *revision
                    && (*replayed
                        || (self.generation == *revision && fresh(self.checked_at, *review_until)))
            }
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Unchanged {}) => {
                *expected == self.generation
            }
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Conflict {}) => {
                *expected != self.generation
            }
            (A::Preview { change, .. } | A::Apply { change, .. }, R::Refused { reason }) => {
                !reason.shares() || change.shares()
            }
            (A::Preview { .. } | A::Apply { .. }, R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Whether a review shows exactly the note or the mode that was asked for.
fn reviews(
    change: &AssistantLearningNoteChange,
    effect: AssistantLearningNoteEffect,
    note: Option<&AssistantLearningNote>,
    replaces: Option<&AssistantLearningNote>,
    mode: Option<AssistantLearningNoteMode>,
) -> bool {
    use AssistantLearningNoteChange as C;
    let removed = effect == AssistantLearningNoteEffect::Removed;
    match change {
        C::Accept { note: id, .. } => {
            !removed
                && note.is_some_and(|note| {
                    note.id == *id && note.state == AssistantLearningNoteState::Active
                })
                && replaces.is_none()
                && mode.is_none()
        }
        C::Reject { note: id } | C::Remove { note: id } => {
            removed
                && note.is_some_and(|note| note.id == *id)
                && replaces.is_none()
                && mode.is_none()
        }
        C::Add {
            field,
            text,
            replaces: old,
            ..
        } => {
            !removed
                && note.is_some_and(|note| {
                    note.field == *field
                        && note.text == *text
                        && note.state == AssistantLearningNoteState::Active
                })
                && replaces.map(|note| note.id) == *old
                && mode.is_none()
        }
        C::Automatic { .. } => {
            !removed
                && note.is_none()
                && replaces.is_none()
                && mode.is_some_and(|mode| (1..=MAX_BUDGET).contains(&mode.remaining))
        }
        C::StopAutomatic { .. } => {
            removed && note.is_none() && replaces.is_none() && mode.is_none()
        }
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

    fn reply(generation: u64, result: Value) -> Value {
        let mut reply = request(Value::Null);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["generation"] = json!(generation);
        reply["persona_revision"] = json!(4);
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantLearningControlRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantLearningControlRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantLearningControlReply =
            serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn preview(change: Value) -> Value {
        request(json!({"kind":"preview","expected":7,"change":change}))
    }

    fn apply(expected: u64) -> Value {
        request(json!({
            "kind":"apply","expected":expected,"change":{"kind":"pause"},
            "review":"cd".repeat(32),"review_until":"2026-01-02T10:01:00Z",
            "request_id":"request-1"
        }))
    }

    fn applied(revision: u64, replayed: bool) -> Value {
        json!({"kind":"applied","revision":revision,"receipt":"ef".repeat(32),
               "replayed":replayed})
    }

    fn configure(field: &str, scope: &str) -> Value {
        json!({
            "kind":"configure","slot":{"field":field,"scope":scope},"mode":"propose",
            "sources":["owner_messages"],"interval_seconds":60,"budget":8,
            "expires_at":"2026-01-02T20:00:00Z","allow_model":false,"allow_remote_review":false
        })
    }

    fn status() -> Value {
        json!({
            "kind":"status","paused":false,
            "fields":[{"field":"interests","ceiling":"propose","owner_set":false,"pinned":true}],
            "slots":[
                {"slot":{"field":"interests","scope":"instance"},"mode":"propose",
                 "policy":{"sources":["owner_messages"],"interval_seconds":60,"remaining":3,
                           "expires_at":"2026-01-01T10:00:00Z","allow_model":false,
                           "allow_remote_review":true},
                 "last_check":"2026-01-02T09:00:00Z","incomplete":false},
                {"slot":{"field":"working_style","scope":"plan"},"mode":"manual",
                 "incomplete":false}
            ],
            "preferences":[
                {"slot":{"field":"interests","scope":"instance"},"value":"music",
                 "reference":"a1".repeat(32),"explicit":true,
                 "evidence":{"source":"owner_messages","observed_at":"2026-01-02T09:00:00Z",
                             "message":"item-1"},
                 "sensitivity":"unspecified","valid_until":"2026-02-01T00:00:00Z"}
            ],
            "pending":0,"conversation":{"thread":"thread-1","remember":false}
        })
    }

    fn check(id: &str, state: &str, after: u64) -> Value {
        json!({"id":id.repeat(32),"slot":{"field":"interests","scope":"instance"},
               "state":state,"before":4,"after":after})
    }

    fn activity(rows: Vec<Value>, next: Option<u16>) -> Value {
        let mut activity = json!({"kind":"activity","rows":rows});
        if let Some(next) = next {
            activity["next_offset"] = json!(next);
        }
        activity
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        for (sent, answer) in [
            (
                request(json!({"kind":"status","thread":"thread-1"})),
                reply(7, status()),
            ),
            (
                request(json!({"kind":"activity","offset":0})),
                reply(7, activity(vec![check("a1", "completed", 5)], Some(1))),
            ),
            (
                preview(configure("communication_style", "plan")),
                reply(
                    7,
                    json!({"kind":"review","review":"cd".repeat(32),
                           "review_until":"2026-01-02T10:01:00Z","discards":2,
                           "preferences_removed":0}),
                ),
            ),
            (apply(7), reply(8, applied(8, false))),
            (
                preview(json!({"kind":"conversation","remember":true})),
                reply(7, json!({"kind":"refused","reason":"not_permitted"})),
            ),
        ] {
            let typed: AssistantLearningControlRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantLearningControlReply =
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
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let ask = request(json!({"kind":"activity","offset":0}));
        assert!(accepts(ask.clone(), reply(7, activity(vec![], None)))?);
        let mut foreign = reply(7, activity(vec![], None));
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(ask.clone(), foreign)?);
        let mut definition = reply(7, activity(vec![], None));
        definition["definition"]["revision"] = json!(2);
        assert!(!accepts(ask.clone(), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
        ] {
            let mut other = reply(7, activity(vec![], None));
            other[field] = value;
            assert!(!accepts(ask.clone(), other)?);
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantLearningControlRequest>(value).is_ok();
        assert!(decoded(apply(7)));
        let mut top = apply(7);
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply(7);
        action["action"]["prompt"] = json!("x");
        assert!(!decoded(action));
        let mut pause = apply(7);
        pause["action"]["change"]["slot"] = json!("x");
        assert!(!decoded(pause));
    }

    #[test]
    fn an_apply_needs_an_exact_review_and_request_id() -> TestResult {
        assert!(valid(apply(7))?);
        assert!(!valid(apply(u64::MAX))?);
        for (field, value) in [
            ("review", json!("xy".repeat(32))),
            ("request_id", json!("")),
        ] {
            let mut wrong = apply(7);
            wrong["action"][field] = value;
            assert!(!valid(wrong)?);
        }
        let mut missing = apply(7);
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantLearningControlRequest>(missing).is_err());
        Ok(())
    }

    #[test]
    fn a_result_is_new_and_fresh_or_an_explicit_replay() -> TestResult {
        assert!(accepts(apply(7), reply(8, applied(8, false)))?);
        assert!(!accepts(apply(7), reply(9, applied(9, false)))?);
        assert!(!accepts(apply(7), reply(9, applied(8, false)))?);
        let mut stale = apply(7);
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), reply(8, applied(8, false)))?);
        assert!(accepts(stale, reply(9, applied(8, true)))?);
        assert!(accepts(apply(7), reply(8, json!({"kind":"conflict"})))?);
        assert!(!accepts(apply(7), reply(7, json!({"kind":"conflict"})))?);
        assert!(accepts(apply(7), reply(7, json!({"kind":"unchanged"})))?);
        assert!(!accepts(apply(7), reply(8, json!({"kind":"unchanged"})))?);
        Ok(())
    }

    #[test]
    fn the_slot_table_has_exactly_ten_entries() {
        use AssistantLearnedField as F;
        use AssistantLearningScope as S;
        let mut slots = 0;
        for field in [
            F::CommunicationStyle,
            F::Interests,
            F::SelfDescription,
            F::WorkingStyle,
        ] {
            for scope in [
                S::Instance,
                S::Converse,
                S::Explain,
                S::ExploreIdea,
                S::Draft,
                S::Plan,
            ] {
                let expected = match field {
                    F::CommunicationStyle => true,
                    F::Interests | F::SelfDescription => scope == S::Instance,
                    F::WorkingStyle => scope == S::Plan || scope == S::Draft,
                };
                let slot = AssistantLearningSlot { field, scope };
                assert_eq!(slot.valid(), expected, "{slot:?}");
                slots += usize::from(expected);
            }
        }
        assert_eq!(slots, ASSISTANT_LEARNING_MAX_SLOTS);
    }

    #[test]
    fn a_policy_stays_inside_the_limits_of_its_slot() -> TestResult {
        let work = || {
            let mut change = configure("working_style", "plan");
            change["sources"] = json!(["verified_work"]);
            change
        };
        assert!(valid(preview(configure("interests", "instance")))?);
        assert!(valid(preview(work()))?);
        let mut model = work();
        model["allow_model"] = json!(true);
        assert!(valid(preview(model.clone()))?);
        model["allow_remote_review"] = json!(true);
        assert!(!valid(preview(model))?);
        let mut remote = configure("interests", "instance");
        remote["allow_remote_review"] = json!(true);
        assert!(valid(preview(remote.clone()))?);
        remote["mode"] = json!("automatic");
        assert!(!valid(preview(remote))?);
        let mut automatic = work();
        automatic["mode"] = json!("automatic");
        assert!(!valid(preview(automatic))?);
        for (field, value) in [
            ("mode", json!("manual")),
            ("budget", json!(0)),
            ("budget", json!(65)),
            ("interval_seconds", json!(0)),
            ("interval_seconds", json!(86_401)),
            ("sources", json!([])),
            ("sources", json!(["verified_work"])),
            ("sources", json!(["owner_messages", "owner_messages"])),
            ("allow_model", json!(true)),
            ("slot", json!({"field":"interests","scope":"plan"})),
        ] {
            let mut wrong = configure("interests", "instance");
            wrong[field] = value;
            assert!(!valid(preview(wrong))?, "{field}");
        }
        assert!(!valid(preview(json!({
            "kind":"correct","slot":{"field":"interests","scope":"instance"},
            "value":"formal","replaces":"a1".repeat(32)
        })))?);
        Ok(())
    }

    #[test]
    fn only_restrictive_changes_narrow() -> TestResult {
        let slot = json!({"field":"interests","scope":"instance"});
        for (change, narrows) in [
            (configure("interests", "instance"), false),
            (json!({"kind":"set_manual","slot":slot}), true),
            (json!({"kind":"pause"}), true),
            (json!({"kind":"resume"}), false),
            (json!({"kind":"pin","field":"interests"}), true),
            (json!({"kind":"unpin","field":"interests"}), false),
            (
                json!({"kind":"correct","slot":slot,"value":"art","replaces":"a1".repeat(32)}),
                false,
            ),
            (json!({"kind":"forget","slot":slot}), true),
            (json!({"kind":"conversation","remember":false}), true),
            (json!({"kind":"conversation","remember":true}), false),
        ] {
            let change: AssistantLearningControlChange =
                serde_json::from_value(change).map_err(ctx("change"))?;
            assert!(change.valid());
            assert_eq!(change.narrows(), narrows);
        }
        Ok(())
    }

    #[test]
    fn an_unknown_memory_switch_differs_from_an_off_switch() -> TestResult {
        let ask = request(json!({"kind":"status","thread":"thread-1"}));
        assert!(accepts(ask.clone(), reply(7, status()))?);
        let mut unknown = status();
        if let Some(result) = unknown.as_object_mut() {
            result.remove("conversation");
        }
        assert!(accepts(ask.clone(), reply(7, unknown.clone()))?);
        let unknown: AssistantLearningControlResult =
            serde_json::from_value(unknown).map_err(ctx("unknown"))?;
        let off: AssistantLearningControlResult =
            serde_json::from_value(status()).map_err(ctx("off"))?;
        assert!(unknown != off);
        let mut other = status();
        other["conversation"]["thread"] = json!("thread-2");
        assert!(!accepts(ask, reply(7, other))?);
        assert!(!accepts(
            request(json!({"kind":"status"})),
            reply(7, status())
        )?);
        Ok(())
    }

    #[test]
    fn status_rows_are_unique_and_consistent() -> TestResult {
        let ask = request(json!({"kind":"status","thread":"thread-1"}));
        for list in ["fields", "slots", "preferences"] {
            let mut twice = status();
            let row = twice[list][0].clone();
            twice[list] = json!([row, row]);
            assert!(!accepts(ask.clone(), reply(7, twice))?, "{list}");
        }
        let mut manual = status();
        manual["slots"][0]["mode"] = json!("manual");
        assert!(!accepts(ask.clone(), reply(7, manual))?);
        let mut missing = status();
        missing["slots"][1]["mode"] = json!("propose");
        assert!(!accepts(ask.clone(), reply(7, missing))?);
        let mut expired = status();
        expired["preferences"][0]["valid_until"] = json!("2026-01-02T10:00:00Z");
        assert!(!accepts(ask, reply(7, expired))?);
        Ok(())
    }

    #[test]
    fn activity_pages_are_bounded_and_follow_one_generation() -> TestResult {
        let ask = |offset: u16, expected: Option<u64>| {
            let mut action = json!({"kind":"activity","offset":offset});
            if let Some(expected) = expected {
                action["expected"] = json!(expected);
            }
            request(action)
        };
        let rows = |count: usize| -> Vec<Value> {
            (0..count)
                .map(|i| check(&format!("{i:02x}"), "running", 4))
                .collect()
        };
        assert!(accepts(
            ask(0, None),
            reply(7, activity(rows(32), Some(32)))
        )?);
        assert!(!accepts(ask(0, None), reply(7, activity(rows(33), None)))?);
        assert!(!accepts(
            ask(0, None),
            reply(7, activity(rows(2), Some(3)))
        )?);
        assert!(!accepts(ask(0, None), reply(7, activity(vec![], Some(0))))?);
        let twice = vec![check("a1", "running", 4), check("a1", "running", 4)];
        assert!(!accepts(ask(0, None), reply(7, activity(twice, None)))?);
        assert!(!valid(ask(32, None))?);
        assert!(accepts(
            ask(32, Some(7)),
            reply(7, activity(rows(2), None))
        )?);
        assert!(!accepts(
            ask(32, Some(6)),
            reply(7, activity(rows(2), None))
        )?);
        assert!(accepts(
            ask(32, Some(6)),
            reply(7, json!({"kind":"conflict"}))
        )?);
        assert!(!accepts(
            ask(32, Some(7)),
            reply(7, json!({"kind":"conflict"}))
        )?);

        let one = |row: Value| reply(7, activity(vec![row], None));
        assert!(!accepts(ask(0, None), one(check("a1", "completed", 4)))?);
        assert!(!accepts(ask(0, None), one(check("a1", "no_change", 5)))?);
        assert!(!accepts(ask(0, None), one(check("a1", "blocked", 4)))?);
        let mut blocked = check("a1", "blocked", 4);
        blocked["reason"] = json!("pinned");
        assert!(accepts(ask(0, None), one(blocked))?);
        Ok(())
    }

    fn note(id: &str) -> Value {
        json!({"id":id.repeat(32),"field":"lessons_learned","text":"Check the plan first",
               "reason":"Two plans had gaps","sources":["verified_work"],
               "assertion":"observed","scope":"instance",
               "observed_at":"2026-01-02T09:00:00Z","valid_until":"2026-02-01T00:00:00Z",
               "expired":false,"sensitivity":"normal","for_model":true,"state":"active",
               "shareable":true})
    }

    fn notes(rows: Vec<Value>, next: Option<u16>) -> Value {
        let mut notes = json!({"kind":"notes","rows":rows});
        if let Some(next) = next {
            notes["next_offset"] = json!(next);
        }
        notes
    }

    fn copy(fact: &str) -> Value {
        json!({"space":"team","fact":fact,"revision":2,"updated":"2026-01-02T09:00:00Z",
               "text":"Check the plan first","state":"current"})
    }

    fn sharing(copies: Vec<Value>) -> Value {
        json!({"kind":"sharing",
               "destinations":[{"space":"team","until":"2026-01-03T00:00:00Z",
                                "readers":["assistant-2"],"reader_count":9}],
               "copies":copies})
    }

    fn share() -> Value {
        json!({"kind":"share","note":"a1".repeat(32),"space":"team"})
    }

    fn unshare() -> Value {
        json!({"kind":"unshare","space":"team","fact":"lesson-1","revision":2})
    }

    fn share_review() -> Value {
        json!({"kind":"share_review","review":"cd".repeat(32),
               "review_until":"2026-01-02T10:01:00Z","space":"team",
               "text":"Check the plan first",
               "readers":[{"instance":"assistant-2","state":"active",
                           "provider":"local","model":"small"},
                          {"instance":"assistant-3","state":"unavailable"}],
               "until":"2026-01-03T00:00:00Z","sources":["verified_work"],
               "replaces":false,"duplicate":true})
    }

    fn shared(replayed: bool) -> Value {
        json!({"kind":"shared","revision":3,"receipt":"ef".repeat(32),"replayed":replayed})
    }

    fn confirm(change: Value) -> Value {
        let mut confirm = apply(7);
        confirm["action"]["change"] = change;
        confirm
    }

    #[test]
    fn notes_and_sharing_round_trip_with_their_exact_bytes() -> TestResult {
        let mut edited = share();
        edited["text"] = json!("Check the plan first");
        for (sent, answer) in [
            (
                request(json!({"kind":"notes","offset":0})),
                reply(7, notes(vec![note("a1")], Some(1))),
            ),
            (
                request(json!({"kind":"notes","offset":1,"expected":7})),
                reply(7, notes(vec![note("a2")], None)),
            ),
            (
                request(json!({"kind":"sharing","offset":0})),
                reply(7, sharing(vec![copy("lesson-1"), copy("lesson-2")])),
            ),
            (preview(share()), reply(7, share_review())),
            (preview(edited), reply(7, share_review())),
            (preview(unshare()), reply(7, share_review())),
            (confirm(share()), reply(7, shared(false))),
            (confirm(unshare()), reply(9, shared(true))),
            (
                confirm(share()),
                reply(7, json!({"kind":"refused","reason":"destination_changed"})),
            ),
        ] {
            let typed: AssistantLearningControlRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantLearningControlReply =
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
    fn a_share_and_an_older_change_never_get_the_answer_of_the_other() -> TestResult {
        let review = json!({"kind":"review","review":"cd".repeat(32),
                            "review_until":"2026-01-02T10:01:00Z","discards":0,
                            "preferences_removed":0});
        for change in [share(), unshare()] {
            assert!(!accepts(preview(change.clone()), reply(7, review.clone()))?);
            assert!(!accepts(
                confirm(change.clone()),
                reply(8, applied(8, false))
            )?);
            assert!(!accepts(confirm(change), reply(8, applied(8, true)))?);
        }
        let pause = json!({"kind":"pause"});
        assert!(!accepts(preview(pause.clone()), reply(7, share_review()))?);
        assert!(!accepts(confirm(pause.clone()), reply(7, shared(false)))?);
        assert!(!accepts(confirm(pause.clone()), reply(7, shared(true)))?);
        for reason in [
            "not_shareable",
            "source_excluded",
            "no_destination",
            "destination_changed",
        ] {
            let refused = reply(7, json!({"kind":"refused","reason":reason}));
            assert!(accepts(preview(share()), refused.clone())?, "{reason}");
            assert!(accepts(confirm(unshare()), refused.clone())?, "{reason}");
            assert!(!accepts(preview(pause.clone()), refused)?, "{reason}");
        }
        Ok(())
    }

    fn change(change: Value) -> Value {
        json!({"kind":"note","change":change})
    }

    fn add() -> Value {
        json!({"kind":"add","field":"lessons_learned","text":"Check the plan first",
               "reason":"The owner wrote it","for_model":true,"sensitivity":"normal",
               "valid_until":"2026-02-01T00:00:00Z","replaces":"a2".repeat(32)})
    }

    fn automatic() -> Value {
        json!({"kind":"automatic","field":"shared_history","budget":3,
               "expires_at":"2026-01-20T00:00:00Z","for_model":false})
    }

    fn mode() -> Value {
        json!({"remaining":3,"expires_at":"2026-01-20T00:00:00Z","for_model":false,
               "sensitivity":"unspecified"})
    }

    fn note_review(effect: &str, members: &[(&str, Value)]) -> Value {
        let mut review = json!({"kind":"note_review","review":"cd".repeat(32),
                                "review_until":"2026-01-02T10:01:00Z","effect":effect});
        for (name, value) in members {
            review[*name] = value.clone();
        }
        review
    }

    fn note_fields() -> Value {
        json!({"kind":"note_fields",
               "rows":[{"field":"shared_history","built_in":true,"subject":"interaction",
                        "max_chars":300,"max_entries":8,"used":2,"max_days":90,
                        "sensitivity":"unspecified","proposals":true,
                        "automatic_allowed":true,"automatic":mode()},
                       {"field":"my_field","built_in":false,"subject":"user",
                        "max_chars":100,"max_entries":4,"used":0,
                        "sensitivity":"sensitive","proposals":false,
                        "automatic_allowed":false}],
               "automatic_notes":["a1".repeat(32)]})
    }

    /// Every note change with the review that belongs to it.
    fn note_changes() -> Vec<(Value, Value)> {
        let id = "a1".repeat(32);
        vec![
            (
                json!({"kind":"accept","note":id}),
                note_review("owner_only", &[("note", note("a1"))]),
            ),
            (
                json!({"kind":"accept","note":id,"for_model":true,"sensitivity":"normal"}),
                note_review("when_disclosed", &[("note", note("a1"))]),
            ),
            (
                json!({"kind":"reject","note":id}),
                note_review("removed", &[("note", note("a1"))]),
            ),
            (
                add(),
                note_review(
                    "when_disclosed",
                    &[("note", note("a1")), ("replaces", note("a2"))],
                ),
            ),
            (
                json!({"kind":"remove","note":id}),
                note_review("removed", &[("note", note("a1"))]),
            ),
            (automatic(), note_review("owner_only", &[("mode", mode())])),
            (
                json!({"kind":"stop_automatic","field":"shared_history"}),
                note_review("removed", &[]),
            ),
        ]
    }

    #[test]
    fn note_changes_round_trip_with_their_exact_bytes() -> TestResult {
        let mut exchanges = vec![(
            request(json!({"kind":"note_fields"})),
            reply(7, note_fields()),
        )];
        for (asked, review) in note_changes() {
            exchanges.push((preview(change(asked.clone())), reply(7, review)));
            exchanges.push((confirm(change(asked.clone())), reply(8, applied(8, false))));
            for reason in [
                "unknown_note",
                "unknown_field",
                "text",
                "screened",
                "terms",
                "no_room",
                "source_excluded",
            ] {
                exchanges.push((
                    preview(change(asked.clone())),
                    reply(7, json!({"kind":"note_refused","reason":reason})),
                ));
            }
        }
        for (sent, answer) in exchanges {
            let typed: AssistantLearningControlRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantLearningControlReply =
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
    fn a_note_change_and_an_older_one_never_get_the_answer_of_the_other() -> TestResult {
        let review = json!({"kind":"review","review":"cd".repeat(32),
                            "review_until":"2026-01-02T10:01:00Z","discards":0,
                            "preferences_removed":0});
        let refused = json!({"kind":"note_refused","reason":"unknown_note"});
        for (asked, own) in note_changes() {
            assert!(!accepts(
                preview(change(asked.clone())),
                reply(7, review.clone())
            )?);
            assert!(!accepts(
                confirm(change(asked.clone())),
                reply(7, shared(false))
            )?);
            for older in [json!({"kind":"pause"}), share()] {
                assert!(!accepts(preview(older.clone()), reply(7, own.clone()))?);
                assert!(!accepts(preview(older.clone()), reply(7, refused.clone()))?);
                assert!(!accepts(confirm(older), reply(7, refused.clone()))?);
            }
            // The refusals of a share are none of a note.
            assert!(!accepts(
                preview(change(asked)),
                reply(7, json!({"kind":"refused","reason":"not_shareable"}))
            )?);
        }
        assert!(!accepts(
            request(json!({"kind":"notes","offset":0})),
            reply(7, note_fields())
        )?);
        Ok(())
    }

    #[test]
    fn a_note_review_shows_exactly_what_was_asked() -> TestResult {
        let id = "a1".repeat(32);
        let accept = json!({"kind":"accept","note":id});
        let mut waiting = note("a1");
        waiting["state"] = json!("proposed");
        waiting["shareable"] = json!(false);
        for wrong in [
            note_review("owner_only", &[]),
            note_review("owner_only", &[("note", note("a2"))]),
            note_review("removed", &[("note", note("a1"))]),
            note_review("owner_only", &[("note", waiting)]),
            note_review("owner_only", &[("note", note("a1")), ("mode", mode())]),
        ] {
            assert!(!accepts(preview(change(accept.clone())), reply(7, wrong))?);
        }
        let remove = json!({"kind":"remove","note":id});
        assert!(!accepts(
            preview(change(remove)),
            reply(7, note_review("owner_only", &[("note", note("a1"))]))
        )?);
        let mut alone = add();
        if let Some(members) = alone.as_object_mut() {
            members.remove("replaces");
        }
        let both = note_review(
            "when_disclosed",
            &[("note", note("a1")), ("replaces", note("a2"))],
        );
        assert!(!accepts(preview(change(alone)), reply(7, both.clone()))?);
        let mut other = add();
        other["text"] = json!("Another wording");
        assert!(!accepts(preview(change(other)), reply(7, both.clone()))?);
        assert!(!accepts(
            preview(change(automatic())),
            reply(7, note_review("owner_only", &[]))
        )?);
        let mut closed = reply(7, both);
        closed["writable"] = json!(false);
        assert!(!accepts(preview(change(add())), closed)?);
        Ok(())
    }

    #[test]
    fn a_note_change_is_bounded_and_never_sends_sensitive_text() -> TestResult {
        let id = "a1".repeat(32);
        for (asked, _) in note_changes() {
            assert!(valid(preview(change(asked)))?);
        }
        for (field, value) in [
            ("field", json!("Lessons")),
            ("field", json!("")),
            ("text", json!("two\nlines")),
            ("text", json!("a".repeat(401))),
            ("reason", json!("a".repeat(201))),
            ("sensitivity", json!("sensitive")),
        ] {
            let mut wrong = add();
            wrong[field] = value;
            assert!(!valid(preview(change(wrong)))?, "{field}");
        }
        for (field, value) in [
            ("field", json!("a b")),
            ("budget", json!(0)),
            ("budget", json!(65)),
        ] {
            let mut wrong = automatic();
            wrong[field] = value;
            assert!(!valid(preview(change(wrong)))?, "{field}");
        }
        assert!(!valid(preview(change(
            json!({"kind":"accept","note":id,"for_model":true,"sensitivity":"sensitive"})
        )))?);
        assert!(valid(preview(change(
            json!({"kind":"accept","note":id,"for_model":false,"sensitivity":"sensitive"})
        )))?);
        assert!(
            serde_json::from_value::<AssistantLearningNoteChange>(
                json!({"kind":"remove","note":id,"actor":"owner"})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_a_note_change_that_takes_away_narrows() -> TestResult {
        for (asked, _) in note_changes() {
            let kind = asked["kind"].clone();
            let typed: AssistantLearningControlChange =
                serde_json::from_value(change(asked)).map_err(ctx("change"))?;
            assert_eq!(
                typed.narrows(),
                ["reject", "remove", "stop_automatic"]
                    .iter()
                    .any(|name| kind == *name),
                "{kind}"
            );
        }
        Ok(())
    }

    #[test]
    fn note_field_rows_are_unique_and_bounded() -> TestResult {
        let ask = request(json!({"kind":"note_fields"}));
        let mut twice = note_fields();
        twice["rows"][1]["field"] = json!("shared_history");
        assert!(!accepts(ask.clone(), reply(7, twice))?);
        let mut much = note_fields();
        much["rows"][0]["automatic"]["remaining"] = json!(65);
        assert!(!accepts(ask.clone(), reply(7, much))?);
        let mut marks = note_fields();
        marks["automatic_notes"] = json!(["a1".repeat(32), "a1".repeat(32)]);
        assert!(!accepts(ask, reply(7, marks))?);
        Ok(())
    }

    #[test]
    fn a_share_keeps_the_generation_unless_it_is_a_replay() -> TestResult {
        assert!(accepts(confirm(share()), reply(7, shared(false)))?);
        assert!(!accepts(confirm(share()), reply(8, shared(false)))?);
        assert!(accepts(confirm(share()), reply(8, shared(true)))?);
        let mut stale = confirm(share());
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), reply(7, shared(false)))?);
        assert!(accepts(stale, reply(7, shared(true)))?);
        let mut none = shared(true);
        none["revision"] = json!(0);
        assert!(!accepts(confirm(share()), reply(7, none))?);
        Ok(())
    }

    #[test]
    fn a_share_review_names_the_exact_text_space_and_readers() -> TestResult {
        let mut edited = share();
        edited["text"] = json!("Another wording");
        assert!(!accepts(preview(edited), reply(7, share_review()))?);
        for (field, value) in [
            ("space", json!("other")),
            ("text", json!("two\nlines")),
            ("text", json!(null)),
            ("sources", json!([])),
            ("review", json!("cd")),
            ("review_until", json!("2026-01-02T10:01:31Z")),
            ("until", json!("2026-01-02T10:00:00Z")),
            (
                "readers",
                json!([{"instance":"assistant-2","state":"active"},
                       {"instance":"assistant-2","state":"paused"}]),
            ),
            (
                "readers",
                json!([{"instance":"assistant-2","state":"active","model":"small"}]),
            ),
        ] {
            let mut wrong = share_review();
            wrong[field] = value;
            assert!(!accepts(preview(share()), reply(7, wrong))?, "{field}");
        }
        let mut unreadable = share_review();
        unreadable["text"] = json!(null);
        unreadable["sources"] = json!([]);
        assert!(accepts(preview(unshare()), reply(7, unreadable))?);
        let mut closed = reply(7, share_review());
        closed["writable"] = json!(false);
        assert!(!accepts(preview(share()), closed)?);
        Ok(())
    }

    #[test]
    fn a_share_names_only_a_plain_space_and_text() -> TestResult {
        assert!(valid(preview(share()))?);
        assert!(valid(preview(unshare()))?);
        for (field, value) in [
            ("space", json!("")),
            ("space", json!("-team")),
            ("space", json!("Team")),
            ("space", json!("a/b")),
            ("space", json!("a".repeat(61))),
            ("text", json!("")),
            ("text", json!(" x")),
            ("text", json!("a".repeat(401))),
        ] {
            let mut wrong = share();
            wrong[field] = value;
            assert!(!valid(preview(wrong))?, "{field}");
        }
        for (field, value) in [
            ("fact", json!("../x")),
            ("revision", json!(0)),
            ("revision", json!(u64::MAX)),
        ] {
            let mut wrong = unshare();
            wrong[field] = value;
            assert!(!valid(preview(wrong))?, "{field}");
        }
        let narrows = |change: Value| {
            serde_json::from_value::<AssistantLearningControlChange>(change)
                .map(|change| change.narrows())
                .map_err(ctx("change"))
        };
        assert!(!narrows(share())?);
        assert!(narrows(unshare())?);
        Ok(())
    }

    #[test]
    fn note_pages_follow_one_generation_and_stay_consistent() -> TestResult {
        let ask = |offset: u16, expected: Option<u64>| {
            let mut action = json!({"kind":"notes","offset":offset});
            if let Some(expected) = expected {
                action["expected"] = json!(expected);
            }
            request(action)
        };
        assert!(accepts(ask(0, None), reply(7, notes(vec![], None)))?);
        assert!(!valid(ask(16, None))?);
        assert!(!valid(ask(96, Some(7)))?);
        assert!(!accepts(
            ask(1, Some(6)),
            reply(7, notes(vec![note("a1")], None))
        )?);
        assert!(accepts(
            ask(1, Some(6)),
            reply(7, json!({"kind":"conflict"}))
        )?);
        assert!(!accepts(
            ask(0, None),
            reply(7, notes(vec![note("a1"), note("a1")], None))
        )?);
        for (field, value) in [
            ("field", json!("Lessons")),
            ("text", json!("")),
            ("reason", json!("a".repeat(201))),
            ("sources", json!([])),
            ("expired", json!(true)),
            ("observed_at", json!("2026-01-02T11:00:00Z")),
            ("state", json!("proposed")),
            ("assertion", json!("guess")),
            ("sensitivity", json!("sensitive")),
        ] {
            let mut wrong = note("a1");
            wrong[field] = value;
            assert!(
                !accepts(ask(0, None), reply(7, notes(vec![wrong], None)))?,
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn sharing_pages_are_unique_and_name_destinations_once() -> TestResult {
        let ask = |offset: u16| request(json!({"kind":"sharing","offset":offset}));
        assert!(!accepts(
            ask(0),
            reply(7, sharing(vec![copy("lesson-1"), copy("lesson-1")]))
        )?);
        assert!(!accepts(
            ask(16),
            reply(7, sharing(vec![copy("lesson-1")]))
        )?);
        let mut later = sharing(vec![copy("lesson-1")]);
        later["destinations"] = json!([]);
        assert!(accepts(ask(16), reply(7, later))?);
        assert!(!valid(ask(256))?);
        let mut twice = sharing(vec![]);
        twice["destinations"] = json!([twice["destinations"][0], twice["destinations"][0]]);
        assert!(!accepts(ask(0), reply(7, twice))?);
        let mut fewer = sharing(vec![]);
        fewer["destinations"][0]["reader_count"] = json!(0);
        assert!(!accepts(ask(0), reply(7, fewer))?);
        assert!(!accepts(ask(0), reply(7, json!({"kind":"conflict"})))?);
        Ok(())
    }

    #[test]
    fn an_older_status_reply_keeps_its_exact_fields() -> TestResult {
        let typed: AssistantLearningControlResult =
            serde_json::from_value(status()).map_err(ctx("status"))?;
        let encoded = serde_json::to_value(&typed).map_err(ctx("encode"))?;
        assert_eq!(encoded, status());
        let mut keys: Vec<_> = encoded
            .as_object()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        assert_eq!(
            keys,
            [
                "conversation",
                "fields",
                "kind",
                "paused",
                "pending",
                "preferences",
                "slots"
            ]
        );
        Ok(())
    }
}
