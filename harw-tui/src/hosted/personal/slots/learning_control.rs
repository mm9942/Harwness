//! What the assistant has learned. The offered commands carry plain data and no
//! right. The driver checks each one, and the host previews every change.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantLearnedField, AssistantLearnedPreference, AssistantLearningActivityReason,
    AssistantLearningActivityState, AssistantLearningConfidence, AssistantLearningControlChange,
    AssistantLearningFieldRow, AssistantLearningMode, AssistantLearningNoteAssertion,
    AssistantLearningNoteSource, AssistantLearningNoteState, AssistantLearningPolicy,
    AssistantLearningRefusal, AssistantLearningSlot, AssistantLearningSlotRow,
    AssistantLearningSource, AssistantSensitivity, AssistantSharedMemoryState,
};
use harw_types::ContentDigest;
use jiff::Timestamp;
use std::num::NonZeroU64;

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
}
