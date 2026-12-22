//! What the assistant has learned. The offered commands carry plain data and no
//! right. The driver checks each one, and the host previews every change.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantLearnedField, AssistantLearnedPreference, AssistantLearningActivityReason,
    AssistantLearningActivityState, AssistantLearningControlChange, AssistantLearningFieldRow,
    AssistantLearningMode, AssistantLearningPolicy, AssistantLearningRefusal,
    AssistantLearningSlot, AssistantLearningSlotRow, AssistantLearningSource, AssistantSensitivity,
};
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
    /// Host preview of exactly this change.
    Preview {
        owner: String,
        expected: u64,
        change: AssistantLearningControlChange,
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
    /// None means unknown and never counts as remembered.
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
    fn an_unclassified_value_is_never_called_normal() {
        for language in UiLanguage::ALL {
            assert_ne!(
                sensitivity(language, AssistantSensitivity::Unspecified),
                sensitivity(language, AssistantSensitivity::Normal)
            );
        }
    }
}
