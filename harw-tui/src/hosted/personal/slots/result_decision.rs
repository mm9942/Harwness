//! Decisions on finished results. A decision is a receipt. It starts,
//! publishes and grants nothing, and a question about a result stays a draft
//! until the owner sends it.

use super::super::{Command, clean};
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_DECISION_NOTE_BYTES, AssistantResultDecision, AssistantResultDecisionChange,
    AssistantResultTarget,
};
use jiff::Timestamp;
use zeroize::Zeroizing;

/// Typed inputs of this function. The driver checks each one against its
/// live selection. `review` belongs to the page that offered the input.
#[derive(Clone)]
pub enum Action {
    /// The newest results, those without a decision first. Also results from
    /// other servers.
    Open,
    Inspect {
        target: AssistantResultTarget,
    },
    /// The answers to the task of this result next to each other.
    Compare {
        target: AssistantResultTarget,
    },
    Preview {
        change: AssistantResultDecisionChange,
        review: String,
    },
    /// Repeats exactly the previewed change.
    Apply {
        change: AssistantResultDecisionChange,
        /// The host's own review of this change and its end.
        approval: String,
        until: Timestamp,
        review: String,
    },
    /// Offers a prepared chat message. This alone never sends it.
    Ask {
        text: Zeroizing<String>,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_result_decision.title", "Decide on results")
}

/// Local input of the note for one decision. A finished note only leads to
/// the host's review.
#[derive(Clone)]
pub struct NoteInput {
    pub change: AssistantResultDecisionChange,
    pub review: String,
}

impl NoteInput {
    fn asks(&self) -> bool {
        self.change.decision == AssistantResultDecision::ClarificationRequested
    }

    pub(in crate::hosted::personal) fn prompt(&self) -> &'static str {
        tr(
            "uia_result_decision.note_prompt",
            "Note · Enter Review · Ctrl+J New line · 1024 bytes max",
        )
    }

    pub(in crate::hosted::personal) const fn limit(&self) -> usize {
        ASSISTANT_DECISION_NOTE_BYTES
    }

    pub(in crate::hosted::personal) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(self.change.note.take().unwrap_or_default());
        if self.asks() {
            tr(
                "uia_result_decision.note_ask",
                "What should be clarified? A note is required.",
            )
        } else {
            tr(
                "uia_result_decision.note_reject",
                "Why do you reject the result? The note can stay empty.",
            )
        }
        .to_owned()
    }

    pub(in crate::hosted::personal) fn finish(&self, draft: &str) -> Result<Command, &'static str> {
        let invalid = tr(
            "uia_result_decision.note_invalid",
            "Check the note. A question needs readable text, 1024 bytes max.",
        );
        if clean(draft) != draft.replace('\t', " ") || draft.contains(['\u{2028}', '\u{2029}']) {
            return Err(invalid);
        }
        let mut change = self.change.clone();
        change.note = (!draft.trim().is_empty()).then(|| draft.to_owned());
        change.validate().map_err(|_| invalid)?;
        Ok(Command::Domain(Domain::ResultDecision(Action::Preview {
            change,
            review: self.review.clone(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantResultReference;
    use harw_types::{ContentDigest, WorkId};
    use std::num::NonZeroU64;

    fn input(decision: AssistantResultDecision) -> NoteInput {
        NoteInput {
            change: AssistantResultDecisionChange {
                target: AssistantResultTarget::Contribution {
                    work: WorkId("work".into()),
                },
                result: AssistantResultReference {
                    digest: ContentDigest::of(b"result"),
                    revision: NonZeroU64::MIN,
                },
                expected: 3,
                decision,
                note: None,
            },
            review: "page".into(),
        }
    }

    #[test]
    fn a_finished_note_only_asks_the_host_for_a_review() {
        let ask = input(AssistantResultDecision::ClarificationRequested);
        assert!(matches!(
            ask.finish("Which line?\nAnd why?"),
            Ok(Command::Domain(Domain::ResultDecision(Action::Preview { change, review })))
                if change.note.as_deref() == Some("Which line?\nAnd why?")
                    && change.expected == 3
                    && review == "page"
        ));
        assert!(ask.finish("").is_err() && ask.finish(" \n").is_err());

        let reject = input(AssistantResultDecision::Rejected);
        assert!(matches!(
            reject.finish(" "),
            Ok(Command::Domain(Domain::ResultDecision(Action::Preview { change, .. })))
                if change.note.is_none()
        ));
        for note in [
            "a".repeat(ASSISTANT_DECISION_NOTE_BYTES + 1),
            "hidden\u{200b}mark".into(),
            "line\u{2028}break".into(),
        ] {
            assert!(reject.finish(&note).is_err());
        }
    }

    #[test]
    fn a_note_on_a_result_from_another_server_keeps_its_target() {
        let target = AssistantResultTarget::Peer {
            work: WorkId("work".into()),
        };
        let mut reject = input(AssistantResultDecision::Rejected);
        reject.change.target = target.clone();
        assert!(matches!(
            reject.finish("Too old"),
            Ok(Command::Domain(Domain::ResultDecision(Action::Preview { change, .. })))
                if change.target == target
        ));
    }

    #[test]
    fn an_opened_note_keeps_its_text_and_says_if_it_is_required() {
        let mut ask = input(AssistantResultDecision::ClarificationRequested);
        ask.change.note = Some("Which line?".into());
        let mut draft = Zeroizing::default();
        let heading = ask.open(&mut draft);
        assert_eq!(draft.as_str(), "Which line?");
        let mut reject = input(AssistantResultDecision::Rejected);
        assert_ne!(heading, reject.open(&mut draft));
        assert!(draft.is_empty());
        assert_eq!(ask.limit(), ASSISTANT_DECISION_NOTE_BYTES);
        assert!(!ask.prompt().is_empty());
    }
}
