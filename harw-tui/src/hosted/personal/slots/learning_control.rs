//! What the assistant has learned. The offered commands carry plain data and no
//! right. The driver checks each one, and the host previews every change.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_args, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_LEARNING_NOTE_MODE_DAYS, AssistantLearnedField, AssistantLearnedPreference,
    AssistantLearningActivityReason, AssistantLearningActivityState, AssistantLearningConfidence,
    AssistantLearningControlChange, AssistantLearningFieldRow, AssistantLearningMode,
    AssistantLearningNote, AssistantLearningNoteAssertion, AssistantLearningNoteChange,
    AssistantLearningNoteEffect, AssistantLearningNoteFieldRow, AssistantLearningNoteRefusal,
    AssistantLearningNoteSource, AssistantLearningNoteState, AssistantLearningNoteSubject,
    AssistantLearningPolicy, AssistantLearningRefusal, AssistantLearningSlot,
    AssistantLearningSlotRow, AssistantLearningSource, AssistantSensitivity,
    AssistantSharedMemoryState,
};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use std::num::NonZeroU64;
use zeroize::Zeroizing;

// These bounds mirror the request, which the driver validates as a whole.
const TEXT_CHARS: u16 = 400;
const REASON_CHARS: u16 = 200;
/// Notes of one automatic mode.
const BUDGET: u16 = 64;
/// Longest encoding of one character.
const CHAR_BYTES: usize = 4;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// The current state.
    Open,
    /// Local page of one field and scope. Nothing is sent.
    Slot(Box<Choice>),
    /// Newest first. A later page names its offset and the generation of the
    /// first page.
    Activity { from: Option<(u16, u64)> },
    /// The short notes, paged like the activity.
    Notes { from: Option<(u16, u64)> },
    /// The own copies in shared spaces.
    Sharing { from: Option<u16> },
    /// Choice of the shared space for one lesson. The spaces are read afresh
    /// and nothing is shared by it.
    ShareTo {
        owner: String,
        expected: u64,
        note: ContentDigest,
        /// Stored wording. It is only shown and never sent.
        text: String,
    },
    /// The note fields with their automatic mode.
    NoteFields,
    /// Local page of one note field. Nothing is sent.
    NoteField(Box<NoteFieldChoice>),
    /// Local page of one note. Nothing is sent.
    Note(Box<NoteChoice>),
    /// Local entries for one note change. Nothing is sent.
    Form(Box<NoteForm>),
    /// Host preview of the change that these entries make.
    Check(Box<NoteForm>),
    /// Host preview of exactly this change.
    Preview {
        owner: String,
        expected: u64,
        change: AssistantLearningControlChange,
        /// What applied when the owner chose the change. It is only shown in
        /// the review and never sent.
        before: Option<Box<Choice>>,
    },
    /// Sends exactly the previewed change once.
    Apply(Box<Confirmed>),
}

/// One field and scope with everything that the host has told about it.
#[derive(Clone)]
pub struct Choice {
    /// Binds the choice to one assistant. The driver compares it.
    pub owner: String,
    pub expected: u64,
    pub checked_at: Timestamp,
    pub writable: bool,
    pub paused: bool,
    /// The choice of the main conversation, which a correction needs. None
    /// means unknown, also while another conversation is open, and never counts
    /// as remembered.
    pub remembered: Option<bool>,
    pub slot: AssistantLearningSlot,
    pub field: Option<AssistantLearningFieldRow>,
    pub row: Option<AssistantLearningSlotRow>,
    pub preference: Option<AssistantLearnedPreference>,
}

/// One host preview with the request ID that names it forever.
#[derive(Clone)]
pub struct Confirmed {
    pub owner: String,
    pub expected: u64,
    pub change: AssistantLearningControlChange,
    pub review: String,
    pub review_until: Timestamp,
    pub request_id: String,
    pub grant: NonZeroU64,
}

impl Choice {
    /// The permission that this device may narrow. This only hides commands
    /// that the host would refuse. The host decides again.
    #[must_use]
    pub fn limitable(&self) -> Option<&AssistantLearningPolicy> {
        let row = self.row.as_ref()?;
        let field = self.field.as_ref()?;
        row.policy.as_ref().filter(|policy| {
            self.writable
                && !self.paused
                && row.mode == AssistantLearningMode::Propose
                && policy.allow_remote_review
                && !policy.allow_model
                && policy.remaining > 0
                && policy.expires_at > self.checked_at
                && matches!(
                    self.slot.field,
                    AssistantLearnedField::CommunicationStyle | AssistantLearnedField::Interests
                )
                && !field.pinned
                && !field.owner_set
                && field.ceiling != AssistantLearningMode::Manual
        })
    }

    /// The learned value that this device may correct.
    #[must_use]
    pub fn correctable(&self) -> Option<&AssistantLearnedPreference> {
        self.limitable()?;
        self.preference
            .as_ref()
            .filter(|_| self.remembered == Some(true))
    }
}

/// One note field as the host has described it.
#[derive(Clone)]
pub struct NoteFieldChoice {
    /// Binds the choice to one assistant. The driver compares it.
    pub owner: String,
    pub expected: u64,
    pub checked_at: Timestamp,
    pub writable: bool,
    pub row: AssistantLearningNoteFieldRow,
}

/// One note that this device may change. No `Debug`, because the text is
/// private. The same applies to the entries below.
#[derive(Clone)]
pub struct NoteChoice {
    pub owner: String,
    pub expected: u64,
    pub checked_at: Timestamp,
    pub note: AssistantLearningNote,
    /// Taken over without a review.
    pub automatic: bool,
    /// Limit of its field for a text that replaces it.
    pub max_chars: u16,
}

/// Entries for one note change that is not previewed yet.
#[derive(Clone)]
pub struct NoteForm {
    pub owner: String,
    pub expected: u64,
    /// Time of the host. The end of an automatic mode counts from it.
    pub checked_at: Timestamp,
    pub entry: NoteEntry,
    /// None keeps the stored value. A new entry then stays with the owner.
    pub for_model: Option<bool>,
    /// None keeps the stored value or uses the one of the field.
    pub sensitivity: Option<AssistantSensitivity>,
}

#[derive(Clone)]
pub enum NoteEntry {
    Accept {
        note: Box<AssistantLearningNote>,
    },
    Add {
        field: String,
        max_chars: u16,
        text: String,
        reason: String,
        /// This note is removed in the same step.
        replaces: Option<Box<AssistantLearningNote>>,
    },
    Automatic {
        field: String,
        budget: u16,
        days: u16,
    },
}

impl NoteForm {
    /// The exact change, or None while an entry is missing or does not fit.
    #[must_use]
    pub fn change(&self) -> Option<AssistantLearningNoteChange> {
        use AssistantLearningNoteChange as Change;
        // A sensitive text never goes to the model.
        if self.for_model == Some(true) && self.sensitivity == Some(AssistantSensitivity::Sensitive)
        {
            return None;
        }
        let for_model = self.for_model.unwrap_or(false);
        let sensitivity = self.sensitivity;
        match &self.entry {
            NoteEntry::Accept { note } => Some(Change::Accept {
                note: note.id,
                for_model: self.for_model,
                sensitivity,
            }),
            NoteEntry::Add {
                field,
                text,
                reason,
                replaces,
                ..
            } => (!text.is_empty() && !reason.is_empty()).then(|| Change::Add {
                field: field.clone(),
                text: text.clone(),
                reason: reason.clone(),
                for_model,
                sensitivity,
                // The longest time that the field allows. The review shows it.
                valid_until: None,
                replaces: replaces.as_ref().map(|note| note.id),
            }),
            NoteEntry::Automatic {
                field,
                budget,
                days,
            } => {
                if !(1..=BUDGET).contains(budget)
                    || !(1..=ASSISTANT_LEARNING_NOTE_MODE_DAYS).contains(days)
                {
                    return None;
                }
                let time = SignedDuration::from_hours(24 * i64::from(*days));
                Some(Change::Automatic {
                    field: field.clone(),
                    budget: *budget,
                    expires_at: self.checked_at.checked_add(time).ok()?,
                    for_model,
                    sensitivity,
                })
            }
        }
    }

    /// Chooses who may read it. The model never gets a sensitive note.
    #[must_use]
    pub fn release(mut self, for_model: Option<bool>) -> Self {
        self.for_model = for_model;
        if for_model == Some(true) && self.sensitivity == Some(AssistantSensitivity::Sensitive) {
            self.sensitivity = None;
        }
        self
    }

    /// Chooses the classification. A sensitive note stays with the owner.
    #[must_use]
    pub fn classify(mut self, sensitivity: Option<AssistantSensitivity>) -> Self {
        self.sensitivity = sensitivity;
        if sensitivity == Some(AssistantSensitivity::Sensitive) {
            self.for_model = Some(false);
        }
        self
    }
}

/// The part of a form that is typed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    Text,
    Reason,
    Budget,
    Days,
}

/// Local editor for one part of a form. It only returns to the form and never
/// asks for a preview or confirms a change.
#[derive(Clone)]
pub struct Input {
    form: Box<NoteForm>,
    part: Part,
}

impl Input {
    #[must_use]
    pub const fn new(form: Box<NoteForm>, part: Part) -> Self {
        Self { form, part }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        tr(
            "uia_persona_editor.input_line",
            "Single line · Enter Accept",
        )
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match self.part {
            Part::Text => TEXT_CHARS as usize * CHAR_BYTES,
            Part::Reason => REASON_CHARS as usize * CHAR_BYTES,
            Part::Budget | Part::Days => 3,
        }
    }

    /// The most characters or the highest number.
    fn most(&self) -> u16 {
        match (self.part, &self.form.entry) {
            (Part::Text, NoteEntry::Add { max_chars, .. }) => (*max_chars).min(TEXT_CHARS),
            (Part::Text, _) => TEXT_CHARS,
            (Part::Reason, _) => REASON_CHARS,
            (Part::Budget, _) => BUDGET,
            (Part::Days, _) => ASSISTANT_LEARNING_NOTE_MODE_DAYS,
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(match (self.part, &self.form.entry) {
            (Part::Text, NoteEntry::Add { text, .. }) => text.clone(),
            (Part::Reason, NoteEntry::Add { reason, .. }) => reason.clone(),
            (Part::Budget, NoteEntry::Automatic { budget, .. }) => budget.to_string(),
            (Part::Days, NoteEntry::Automatic { days, .. }) => days.to_string(),
            _ => String::new(),
        });
        let (key, english) = part_text(self.part);
        let most = self.most().to_string();
        let hint = match self.part {
            Part::Text | Part::Reason => tr_args(
                "uia_learning_control.hint_line",
                "One line with up to {max} characters",
                &[("max", &most)],
            ),
            Part::Budget | Part::Days => tr_args(
                "uia_learning_control.hint_number",
                "A whole number from 1 to {max}",
                &[("max", &most)],
            ),
        };
        format!("{}\n{hint}", tr(key, english))
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let entry = draft.trim();
        let line = || {
            (!entry.is_empty()
                && entry.chars().count() <= usize::from(self.most())
                && !entry.chars().any(char::is_control))
            .then(|| entry.to_owned())
        };
        let number = || {
            entry
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| entry.parse::<u16>().ok())?
                .filter(|number| (1..=self.most()).contains(number))
        };
        let mut form = self.form.clone();
        match (self.part, &mut form.entry) {
            (Part::Text, NoteEntry::Add { text, .. }) => *text = line()?,
            (Part::Reason, NoteEntry::Add { reason, .. }) => *reason = line()?,
            (Part::Budget, NoteEntry::Automatic { budget, .. }) => *budget = number()?,
            (Part::Days, NoteEntry::Automatic { days, .. }) => *days = number()?,
            _ => return None,
        }
        Some(Command::Domain(Domain::LearningControl(Action::Form(form))))
    }
}

const fn part_text(part: Part) -> (&'static str, &'static str) {
    match part {
        Part::Text => ("uia_learning_control.enter_text", "Enter the text"),
        Part::Reason => ("uia_learning_control.enter_reason", "Enter the reason"),
        Part::Budget => (
            "uia_learning_control.enter_budget",
            "Enter the number of notes",
        ),
        Part::Days => (
            "uia_learning_control.enter_days",
            "Enter the number of days",
        ),
    }
}

/// Label of the step that opens the editor for this part.
#[must_use]
pub fn part_label(language: UiLanguage, part: Part) -> &'static str {
    let (key, english) = part_text(part);
    tr_for(language, key, english)
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.title",
        "What the UIA has learned",
    )
}

#[must_use]
pub fn mode(language: UiLanguage, mode: AssistantLearningMode) -> &'static str {
    use AssistantLearningMode as Mode;
    let (key, english) = match mode {
        Mode::Manual => ("uia_learning_control.mode_manual", "manual"),
        Mode::Propose => ("uia_learning_control.mode_propose", "proposals"),
        Mode::Automatic => ("uia_learning_control.mode_automatic", "automatic"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn source(language: UiLanguage, source: AssistantLearningSource) -> &'static str {
    use AssistantLearningSource as Source;
    let (key, english) = match source {
        Source::OwnerMessages => ("uia_learning_control.source_messages", "your messages"),
        Source::VerifiedWork => ("uia_learning_control.source_work", "verified work"),
    };
    tr_for(language, key, english)
}

/// Nobody has classified an unspecified value, so it is never called normal.
#[must_use]
pub fn sensitivity(language: UiLanguage, level: AssistantSensitivity) -> &'static str {
    use AssistantSensitivity as Level;
    let (key, english) = match level {
        Level::Unspecified => ("uia_learning_control.sensitivity_unknown", "unknown"),
        Level::Normal => ("uia_learning_control.sensitivity_normal", "normal"),
        Level::Sensitive => ("uia_learning_control.sensitivity_sensitive", "sensitive"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn activity_state(language: UiLanguage, state: AssistantLearningActivityState) -> &'static str {
    use AssistantLearningActivityState as State;
    let (key, english) = match state {
        State::Running => ("uia_learning_control.state_running", "Waiting or running"),
        State::Completed => ("uia_learning_control.state_completed", "Completed"),
        State::NoChange => ("uia_learning_control.state_no_change", "No change"),
        State::Blocked => ("uia_learning_control.state_blocked", "Blocked"),
        State::Failed => ("uia_learning_control.state_failed", "Failed"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn activity_reason(
    language: UiLanguage,
    reason: AssistantLearningActivityReason,
) -> &'static str {
    use AssistantLearningActivityReason as Reason;
    let (key, english) = match reason {
        Reason::Rejected => (
            "uia_learning_control.reason_rejected",
            "the proposal was rejected",
        ),
        Reason::Inconclusive => (
            "uia_learning_control.reason_inconclusive",
            "no clear result",
        ),
        Reason::ModelDeclined => (
            "uia_learning_control.reason_declined",
            "the model did not confirm it",
        ),
        Reason::ModelUnavailable => (
            "uia_learning_control.reason_unavailable",
            "the model was not available",
        ),
        Reason::BudgetUsed => ("uia_learning_control.reason_budget", "no checks left"),
        Reason::Expired => (
            "uia_learning_control.reason_expired",
            "the time has run out",
        ),
        Reason::Pinned => ("uia_learning_control.reason_pinned", "the field is pinned"),
        Reason::NotRemembered => (
            "uia_learning_control.reason_excluded",
            "the conversation is excluded or its state is unknown",
        ),
    };
    tr_for(language, key, english)
}

/// A field that the owner added keeps its own name.
#[must_use]
pub fn note_field(language: UiLanguage, field: &str) -> &str {
    let (key, english) = match field {
        "personality_profile" => ("uia_learning_control.field_personality", "Personality"),
        "identity_narrative" => ("uia_learning_control.field_identity", "Identity"),
        "user_understanding" => ("uia_learning_control.field_user", "Understanding of you"),
        "strengths" => ("uia_learning_control.field_strengths", "Strengths"),
        "limitations" => ("uia_learning_control.field_limitations", "Limitations"),
        "lessons_learned" => ("uia_learning_control.field_lessons", "Lesson from work"),
        "development_goals" => ("uia_learning_control.field_goals", "Development goals"),
        "open_questions" => ("uia_learning_control.field_questions", "Open questions"),
        "current_focus" => ("uia_learning_control.field_focus", "Current focus"),
        "shared_history" => ("uia_learning_control.field_history", "Shared history"),
        "cooperation_preferences" => ("uia_learning_control.field_cooperation", "Working together"),
        own => return own,
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn note_state(language: UiLanguage, state: AssistantLearningNoteState) -> &'static str {
    use AssistantLearningNoteState as State;
    let (key, english) = match state {
        State::Proposed => (
            "uia_learning_control.note_proposed",
            "waits for your decision",
        ),
        State::Active => ("uia_learning_control.note_active", "accepted"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn note_assertion(
    language: UiLanguage,
    assertion: AssistantLearningNoteAssertion,
) -> &'static str {
    use AssistantLearningNoteAssertion as Assertion;
    let (key, english) = match assertion {
        Assertion::Stated => ("uia_learning_control.note_stated", "Stated directly"),
        Assertion::Observed => ("uia_learning_control.note_observed_fact", "Observed"),
        Assertion::Guess => ("uia_learning_control.note_guess", "A guess, not confirmed"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn note_source(language: UiLanguage, source: AssistantLearningNoteSource) -> &'static str {
    use AssistantLearningNoteSource as Source;
    let (key, english) = match source {
        Source::OwnerEntry => ("uia_learning_control.note_source_entry", "your own entry"),
        Source::OwnerMessage => ("uia_learning_control.note_source_message", "your message"),
        Source::VerifiedWork => ("uia_learning_control.note_source_work", "verified work"),
    };
    tr_for(language, key, english)
}

/// None stays unknown and is never shown as low.
#[must_use]
pub fn confidence(
    language: UiLanguage,
    level: Option<AssistantLearningConfidence>,
) -> &'static str {
    use AssistantLearningConfidence as Level;
    let (key, english) = match level {
        Some(Level::Low) => ("uia_learning_control.confidence_low", "low"),
        Some(Level::Medium) => ("uia_learning_control.confidence_medium", "medium"),
        Some(Level::High) => ("uia_learning_control.confidence_high", "high"),
        None => ("uia_learning_control.confidence_unknown", "unknown"),
    };
    tr_for(language, key, english)
}

/// Whom or what the notes of a field describe.
#[must_use]
pub fn note_subject(language: UiLanguage, subject: AssistantLearningNoteSubject) -> &'static str {
    use AssistantLearningNoteSubject as Subject;
    let (key, english) = match subject {
        Subject::Assistant => ("uia_learning_control.about_assistant", "about the UIA"),
        Subject::User => ("uia_learning_control.about_user", "about you"),
        Subject::Interaction => (
            "uia_learning_control.about_interaction",
            "about working together",
        ),
    };
    tr_for(language, key, english)
}

/// Who can get a stored note, by the same rule as on the host. It is only
/// shown. A review names the effect of the host itself.
#[must_use]
pub fn note_reach(note: &AssistantLearningNote) -> AssistantLearningNoteEffect {
    use AssistantLearningNoteEffect as Effect;
    if !note.for_model {
        Effect::OwnerOnly
    } else if note.sensitivity != AssistantSensitivity::Normal {
        Effect::Unclassified
    } else if note.project.is_some() {
        Effect::Project
    } else {
        Effect::WhenDisclosed
    }
}

/// No effect claims that the model reads a note.
#[must_use]
pub fn note_effect(language: UiLanguage, effect: AssistantLearningNoteEffect) -> &'static str {
    use AssistantLearningNoteEffect as Effect;
    let (key, english) = match effect {
        Effect::Removed => (
            "uia_learning_control.effect_removed",
            "The note is removed and has no effect any more.",
        ),
        Effect::OwnerOnly => (
            "uia_learning_control.note_owner_only",
            "The model does not get this note.",
        ),
        Effect::Unclassified => (
            "uia_learning_control.effect_unclassified",
            "This note is meant for the model but not marked as normal, so the model does not get it.",
        ),
        Effect::Project => (
            "uia_learning_control.effect_project",
            "This note belongs to one project, so the model does not get it.",
        ),
        Effect::WhenDisclosed => (
            "uia_learning_control.note_model",
            "The model may read this note if its field is also released.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn note_refusal(language: UiLanguage, reason: AssistantLearningNoteRefusal) -> &'static str {
    use AssistantLearningNoteRefusal as Refusal;
    let (key, english) = match reason {
        Refusal::UnknownNote => (
            "uia_learning_control.refused_note_unknown",
            "The server refused this: this note no longer exists or no longer waits for you.",
        ),
        Refusal::UnknownField => (
            "uia_learning_control.refused_note_field",
            "The server refused this: this note field does not exist.",
        ),
        Refusal::Text => (
            "uia_learning_control.refused_note_text",
            "The server refused this: the text or the reason is empty, too long or not one plain line.",
        ),
        Refusal::Screened => (
            "uia_learning_control.refused_note_screened",
            "The server refused this: the text looks like private access data or an instruction.",
        ),
        Refusal::Terms => (
            "uia_learning_control.refused_note_terms",
            "The server refused this: scope, time or sensitivity do not fit this field.",
        ),
        Refusal::NoRoom => (
            "uia_learning_control.refused_note_room",
            "The server refused this: this field has no room for another note. Remove or replace one first.",
        ),
        Refusal::SourceExcluded => (
            "uia_learning_control.refused_note_source",
            "The server refused this: the conversation or a message behind this note is excluded, or its state is unknown.",
        ),
    };
    tr_for(language, key, english)
}

/// What the read right of an assistant is worth now, in the words of the
/// shared memory view.
#[must_use]
pub fn reader_state(language: UiLanguage, state: AssistantSharedMemoryState) -> &'static str {
    use AssistantSharedMemoryState as State;
    let (key, english) = match state {
        State::Active => ("personal.shared_active", "Active"),
        State::Expired => ("personal.shared_expired", "Expired"),
        State::Paused => ("personal.shared_paused", "Assistant paused"),
        State::Unavailable => ("personal.shared_unavailable", "Assistant not available"),
        State::ModelChanged => (
            "personal.shared_model_changed",
            "Model changed. Grant again to continue.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantLearningRefusal) -> &'static str {
    use AssistantLearningRefusal as Refusal;
    let (key, english) = match reason {
        Refusal::NotPermitted => (
            "uia_learning_control.refused_permission",
            "The server refused this: this device has no matching permission.",
        ),
        Refusal::OwnerSet => (
            "uia_learning_control.refused_owner",
            "The server refused this: you set this field yourself.",
        ),
        Refusal::Pinned => (
            "uia_learning_control.refused_pinned",
            "The server refused this: the field is pinned.",
        ),
        Refusal::Paused => (
            "uia_learning_control.refused_paused",
            "The server refused this: learning is paused.",
        ),
        Refusal::OutsideTime => (
            "uia_learning_control.refused_time",
            "The server refused this: the permission has expired, the end does not fit, or the next check is not due yet.",
        ),
        Refusal::NotSupported => (
            "uia_learning_control.refused_unsupported",
            "The server does not support this change.",
        ),
        Refusal::NotShareable => (
            "uia_learning_control.refused_not_shareable",
            "The server refused this: only a confirmed, current lesson without a project or sensitive content can be shared, and its text must not contain access data or an instruction.",
        ),
        Refusal::SourceExcluded => (
            "uia_learning_control.refused_source_excluded",
            "The server refused this: the conversation behind this lesson is excluded, or its state is unknown.",
        ),
        Refusal::NoDestination => (
            "uia_learning_control.refused_no_destination",
            "The server refused this: this UIA may not write lessons to that shared space now.",
        ),
        Refusal::DestinationChanged => (
            "uia_learning_control.refused_destination_changed",
            "The server refused this: the shared space, its readers or the copy may have changed. Check the current state and review it again.",
        ),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn choice() -> Result<Choice, Box<dyn std::error::Error>> {
        let slot = serde_json::json!({"field":"communication_style","scope":"instance"});
        Ok(Choice {
            owner: "owner".into(),
            expected: 4,
            checked_at: "2026-01-02T10:00:00Z".parse()?,
            writable: true,
            paused: false,
            remembered: Some(true),
            slot: serde_json::from_value(slot.clone())?,
            field: Some(serde_json::from_value(serde_json::json!({
                "field":"communication_style", "ceiling":"propose", "owner_set":false,
                "pinned":false,
            }))?),
            row: Some(serde_json::from_value(serde_json::json!({
                "slot":slot.clone(), "mode":"propose", "incomplete":false, "policy":{
                    "sources":["owner_messages"], "interval_seconds":60, "remaining":8,
                    "expires_at":"2026-01-03T10:00:00Z", "allow_model":false,
                    "allow_remote_review":true,
                },
            }))?),
            preference: Some(serde_json::from_value(serde_json::json!({
                "slot":slot, "value":"concise", "reference":"ab".repeat(32), "explicit":true,
                "sensitivity":"unspecified",
            }))?),
        })
    }

    fn policy(choice: &mut Choice) -> Option<&mut AssistantLearningPolicy> {
        choice.row.as_mut()?.policy.as_mut()
    }

    #[test]
    fn a_limit_needs_a_current_permission_for_this_device() -> TestResult {
        let open = choice()?;
        assert!(open.limitable().is_some() && open.correctable().is_some());
        let changes: [fn(&mut Choice); 12] = [
            |choice| choice.writable = false,
            |choice| choice.paused = true,
            |choice| choice.slot.field = AssistantLearnedField::WorkingStyle,
            |choice| choice.field = None,
            |choice| choice.row = None,
            |choice| {
                if let Some(row) = &mut choice.row {
                    row.mode = AssistantLearningMode::Automatic;
                }
            },
            |choice| {
                if let Some(field) = &mut choice.field {
                    field.pinned = true;
                }
            },
            |choice| {
                if let Some(field) = &mut choice.field {
                    field.owner_set = true;
                }
            },
            |choice| {
                if let Some(field) = &mut choice.field {
                    field.ceiling = AssistantLearningMode::Manual;
                }
            },
            |choice| {
                if let Some(policy) = policy(choice) {
                    policy.remaining = 0;
                }
            },
            |choice| {
                if let Some(policy) = policy(choice) {
                    policy.allow_remote_review = false;
                }
            },
            |choice| {
                if let Some(policy) = policy(choice) {
                    policy.allow_model = true;
                }
            },
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut other = open.clone();
            change(&mut other);
            assert!(other.limitable().is_none(), "{index}");
            assert!(other.correctable().is_none(), "{index}");
        }
        // The permission ends exactly at its time.
        let mut ended = open;
        if let Some(policy) = policy(&mut ended) {
            ended.checked_at = policy.expires_at;
        }
        assert!(ended.limitable().is_none());
        Ok(())
    }

    #[test]
    fn a_correction_needs_a_value_and_a_remembered_conversation() -> TestResult {
        for remembered in [None, Some(false)] {
            let mut other = choice()?;
            other.remembered = remembered;
            assert!(other.limitable().is_some());
            assert!(other.correctable().is_none());
        }
        let mut other = choice()?;
        other.preference = None;
        assert!(other.correctable().is_none());
        Ok(())
    }

    #[test]
    fn a_field_of_the_owner_keeps_its_name() {
        for language in UiLanguage::ALL {
            assert_eq!(note_field(language, "own_travel"), "own_travel");
            assert_ne!(note_field(language, "lessons_learned"), "lessons_learned");
        }
    }

    #[test]
    fn an_unknown_confidence_is_never_called_low() {
        for language in UiLanguage::ALL {
            assert_ne!(
                confidence(language, None),
                confidence(language, Some(AssistantLearningConfidence::Low))
            );
        }
    }

    #[test]
    fn an_unclassified_value_is_never_called_normal() {
        for language in UiLanguage::ALL {
            assert_ne!(
                sensitivity(language, AssistantSensitivity::Unspecified),
                sensitivity(language, AssistantSensitivity::Normal)
            );
        }
    }

    fn note() -> Result<AssistantLearningNote, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "id":"a1".repeat(32), "field":"current_focus", "text":"Plans a move",
            "reason":"Said so twice", "sources":["owner_message"], "assertion":"guess",
            "scope":"instance", "expired":false, "sensitivity":"normal", "for_model":true,
            "state":"proposed", "shareable":false,
        }))
    }

    fn form(entry: NoteEntry) -> Result<NoteForm, jiff::Error> {
        Ok(NoteForm {
            owner: "owner".into(),
            expected: 4,
            checked_at: "2026-01-02T10:00:00Z".parse()?,
            entry,
            for_model: None,
            sensitivity: None,
        })
    }

    fn added(text: &str, reason: &str) -> NoteEntry {
        NoteEntry::Add {
            field: "current_focus".into(),
            max_chars: 12,
            text: text.into(),
            reason: reason.into(),
            replaces: None,
        }
    }

    fn automatic(budget: u16, days: u16) -> NoteEntry {
        NoteEntry::Automatic {
            field: "current_focus".into(),
            budget,
            days,
        }
    }

    #[test]
    fn an_automatic_mode_has_a_budget_and_ends_by_the_time_of_the_host() -> TestResult {
        for (budget, days, fits) in [
            (0, 30, false),
            (1, 1, true),
            (64, 90, true),
            (65, 30, false),
            (8, 0, false),
            (8, 91, false),
        ] {
            let change = form(automatic(budget, days))?.change();
            assert_eq!(change.is_some(), fits, "{budget} {days}");
        }
        let latest: Timestamp = "2026-04-02T10:00:00Z".parse()?;
        assert!(matches!(
            form(automatic(8, 90))?.change(),
            Some(AssistantLearningNoteChange::Automatic {
                budget: 8,
                expires_at,
                for_model: false,
                sensitivity: None,
                ..
            }) if expires_at == latest
        ));
        let mut late = form(automatic(8, 1))?;
        late.checked_at = Timestamp::MAX;
        assert!(late.change().is_none());
        Ok(())
    }

    #[test]
    fn a_sensitive_note_never_goes_to_the_model() -> TestResult {
        let accept = form(NoteEntry::Accept {
            note: Box::new(note()?),
        })?;
        // Without a choice the stored values stay.
        assert!(matches!(
            accept.change(),
            Some(AssistantLearningNoteChange::Accept {
                for_model: None,
                sensitivity: None,
                ..
            })
        ));
        let sensitive = Some(AssistantSensitivity::Sensitive);
        let mut both = accept.clone();
        both.for_model = Some(true);
        both.sensitivity = sensitive;
        assert!(both.change().is_none());
        let released = accept.clone().classify(sensitive).release(Some(true));
        assert!(released.for_model == Some(true) && released.sensitivity.is_none());
        let kept = accept.release(Some(true)).classify(sensitive);
        assert!(kept.for_model == Some(false) && kept.sensitivity == sensitive);
        assert!(released.change().is_some() && kept.change().is_some());
        Ok(())
    }

    #[test]
    fn a_new_note_needs_a_text_and_a_reason() -> TestResult {
        for (text, reason, fits) in [
            ("", "Reason", false),
            ("Text", "", false),
            ("Text", "Reason", true),
        ] {
            assert_eq!(form(added(text, reason))?.change().is_some(), fits);
        }
        let mut replacing = form(added("Text", "Reason"))?;
        if let NoteEntry::Add { replaces, .. } = &mut replacing.entry {
            *replaces = Some(Box::new(note()?));
        }
        let id = note()?.id;
        assert!(matches!(
            replacing.change(),
            Some(AssistantLearningNoteChange::Add {
                for_model: false,
                valid_until: None,
                replaces: Some(old),
                ..
            }) if old == id
        ));
        Ok(())
    }

    fn returned(command: Option<Command>) -> Option<NoteForm> {
        match command {
            Some(Command::Domain(Domain::LearningControl(Action::Form(form)))) => Some(*form),
            _ => None,
        }
    }

    #[test]
    fn an_editor_only_returns_to_the_form() -> TestResult {
        for (entry, part, text) in [
            (added("", ""), Part::Text, "Plans a move"),
            (added("", ""), Part::Reason, "Said so"),
            (automatic(8, 30), Part::Budget, "64"),
            (automatic(8, 30), Part::Days, "90"),
        ] {
            let input = Input::new(Box::new(form(entry)?), part);
            assert!(text.len() <= input.limit());
            let filled = returned(input.finish(&format!(" {text} "))).ok_or("form")?;
            assert!(filled.owner == "owner" && filled.expected == 4);
            // It opens again as it was typed.
            let mut opened = Zeroizing::default();
            let _ = Input::new(Box::new(filled), part).open(&mut opened);
            assert_eq!(opened.as_str(), text);
        }
        for (entry, part, text) in [
            (added("", ""), Part::Text, ""),
            (added("", ""), Part::Text, "Plans a move."),
            (added("", ""), Part::Text, "two\nlines"),
            (added("", ""), Part::Budget, "8"),
            (automatic(8, 30), Part::Budget, "0"),
            (automatic(8, 30), Part::Budget, "65"),
            (automatic(8, 30), Part::Budget, "+8"),
            (automatic(8, 30), Part::Budget, ""),
            (automatic(8, 30), Part::Days, "91"),
            (automatic(8, 30), Part::Text, "text"),
        ] {
            let input = Input::new(Box::new(form(entry)?), part);
            assert!(input.finish(text).is_none(), "{part:?} {text}");
        }
        let long = "x".repeat(201);
        let input = Input::new(Box::new(form(added("", ""))?), Part::Reason);
        assert!(input.finish(&long).is_none() && input.finish(&long[..200]).is_some());
        Ok(())
    }

    #[test]
    fn a_release_for_the_model_alone_is_not_enough() -> TestResult {
        use AssistantLearningNoteEffect as Effect;
        let mut note = note()?;
        assert_eq!(note_reach(&note), Effect::WhenDisclosed);
        note.project = Some("House".into());
        assert_eq!(note_reach(&note), Effect::Project);
        note.sensitivity = AssistantSensitivity::Unspecified;
        assert_eq!(note_reach(&note), Effect::Unclassified);
        note.for_model = false;
        assert_eq!(note_reach(&note), Effect::OwnerOnly);
        Ok(())
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_about_notes_is_translated() {
        use AssistantLearningNoteEffect as Effect;
        use AssistantLearningNoteRefusal as Refusal;
        use AssistantLearningNoteSubject as Subject;
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend(
                [Subject::Assistant, Subject::User, Subject::Interaction]
                    .map(|item| note_subject(language, item)),
            );
            words.extend(
                [
                    Effect::Removed,
                    Effect::OwnerOnly,
                    Effect::Unclassified,
                    Effect::Project,
                    Effect::WhenDisclosed,
                ]
                .map(|item| note_effect(language, item)),
            );
            words.extend(
                [
                    Refusal::UnknownNote,
                    Refusal::UnknownField,
                    Refusal::Text,
                    Refusal::Screened,
                    Refusal::Terms,
                    Refusal::NoRoom,
                    Refusal::SourceExcluded,
                ]
                .map(|item| note_refusal(language, item)),
            );
            words.extend(
                [Part::Text, Part::Reason, Part::Budget, Part::Days]
                    .map(|item| part_label(language, item)),
            );
            words
        };
        let english = words(UiLanguage::English);
        for language in [UiLanguage::German, UiLanguage::Japanese] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
    }
}
