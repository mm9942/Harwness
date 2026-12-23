//! Starting, stopping, pausing, resuming and instructing a job. Every change
//! is previewed by the host first and confirmed separately.

use super::super::{Command, clean};
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_WORK_INSTRUCTION_BYTES, AssistantWorkChange, AssistantWorkFilter,
};
use jiff::Timestamp;
use zeroize::Zeroizing;

/// Typed inputs of this function. The driver checks each one against its
/// live selection. `review` belongs to the page that offered the input.
#[derive(Clone)]
pub enum Action {
    /// The first running and waiting jobs.
    Open,
    /// `after` is an opaque cursor of the host for the same filter.
    Page {
        state: AssistantWorkFilter,
        after: String,
    },
    Inspect {
        work: String,
    },
    /// Prepares new work from exactly this message. This alone starts nothing.
    Start {
        item: String,
    },
    Preview {
        change: AssistantWorkChange,
        review: String,
    },
    /// Sends exactly the previewed change once.
    Apply {
        request_id: String,
        change: AssistantWorkChange,
        /// The host's own review of this change and its end.
        approval: String,
        until: Timestamp,
        review: String,
    },
    /// Reads what became of a sent change. Nothing is sent again.
    Receipt {
        request_id: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_work_control.title", "Steer or stop jobs")
}

/// Local input of the task for new work or of one instruction. A finished
/// text only leads to the host's review.
#[derive(Clone)]
pub struct TextInput {
    pub change: AssistantWorkChange,
    pub review: String,
}

impl TextInput {
    const fn starts(&self) -> bool {
        matches!(self.change, AssistantWorkChange::Admit { .. })
    }

    pub(in crate::hosted::personal) fn prompt(&self) -> &'static str {
        if self.starts() {
            tr(
                "uia_work_control.objective_prompt",
                "Task · Enter Review · Ctrl+J New line · 4096 bytes max",
            )
        } else {
            tr(
                "uia_work_control.instruction_prompt",
                "Instruction · Enter Review · Ctrl+J New line · 4096 bytes max",
            )
        }
    }

    pub(in crate::hosted::personal) const fn limit(&self) -> usize {
        ASSISTANT_WORK_INSTRUCTION_BYTES
    }

    pub(in crate::hosted::personal) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        let text = match &mut self.change {
            AssistantWorkChange::Admit { objective, .. } => std::mem::take(objective),
            AssistantWorkChange::Steer { text, .. } => std::mem::take(text),
            _ => String::new(),
        };
        *draft = Zeroizing::new(text);
        match (self.starts(), draft.is_empty()) {
            (true, false) => tr(
                "uia_work_control.objective_heading",
                "What should the job do? Your message is filled in.",
            ),
            (true, true) => tr(
                "uia_work_control.objective_empty",
                "What should the job do? Your message cannot be used as it is.",
            ),
            (false, _) => tr(
                "uia_work_control.instruction_heading",
                "What should the job do differently?",
            ),
        }
        .to_owned()
    }

    pub(in crate::hosted::personal) fn finish(&self, draft: &str) -> Result<Command, &'static str> {
        let invalid = tr(
            "uia_work_control.text_invalid",
            "Check the text. It needs readable text, 4096 bytes max.",
        );
        if clean(draft) != draft.replace('\t', " ") || draft.contains(['\u{2028}', '\u{2029}']) {
            return Err(invalid);
        }
        let mut change = self.change.clone();
        match &mut change {
            AssistantWorkChange::Admit { objective, .. } => draft.clone_into(objective),
            AssistantWorkChange::Steer { text, .. } => draft.clone_into(text),
            _ => return Err(invalid),
        }
        change.validate().map_err(|_| invalid)?;
        Ok(Command::Domain(Domain::WorkControl(Action::Preview {
            change,
            review: self.review.clone(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::{ContentDigest, ItemId};

    fn start(objective: &str) -> TextInput {
        TextInput {
            change: AssistantWorkChange::Admit {
                source: ItemId("personal-1".into()),
                source_digest: ContentDigest::of(b"Compare the offers"),
                thread: None,
                objective: objective.into(),
                workspace: Some("notes".into()),
            },
            review: "page".into(),
        }
    }

    fn tell() -> TextInput {
        TextInput {
            change: AssistantWorkChange::Steer {
                work: "job".into(),
                expected: 4,
                lease_epoch: 2,
                text: String::new(),
            },
            review: "page".into(),
        }
    }

    #[test]
    fn a_finished_text_only_asks_the_host_for_a_review() {
        assert!(matches!(
            tell().finish("Leave out the travel costs"),
            Ok(Command::Domain(Domain::WorkControl(Action::Preview {
                change: AssistantWorkChange::Steer { work, expected: 4, lease_epoch: 2, text },
                review,
            }))) if work == "job" && text == "Leave out the travel costs" && review == "page"
        ));
        assert!(matches!(
            start("").finish("Compare only two offers"),
            Ok(Command::Domain(Domain::WorkControl(Action::Preview {
                change: AssistantWorkChange::Admit { source, source_digest, objective, .. },
                ..
            }))) if source.as_str() == "personal-1"
                && source_digest == ContentDigest::of(b"Compare the offers")
                && objective == "Compare only two offers"
        ));
        for text in [
            String::new(),
            " \n".into(),
            "a".repeat(ASSISTANT_WORK_INSTRUCTION_BYTES + 1),
            "hidden\u{200b}mark".into(),
            "line\u{2028}break".into(),
        ] {
            assert!(tell().finish(&text).is_err());
            assert!(start("").finish(&text).is_err());
        }
    }

    #[test]
    fn a_finished_task_keeps_its_conversation() {
        let mut input = start("");
        if let AssistantWorkChange::Admit { thread, .. } = &mut input.change {
            *thread = Some("house".into());
        }
        assert!(matches!(
            input.finish("Compare only two offers"),
            Ok(Command::Domain(Domain::WorkControl(Action::Preview {
                change: AssistantWorkChange::Admit { thread: Some(thread), .. },
                ..
            }))) if thread == "house"
        ));
        assert!(matches!(
            start("").finish("Compare only two offers"),
            Ok(Command::Domain(Domain::WorkControl(Action::Preview {
                change: AssistantWorkChange::Admit { thread: None, .. },
                ..
            })))
        ));
    }

    #[test]
    fn a_change_without_a_text_has_no_input() {
        let stop = TextInput {
            change: AssistantWorkChange::Cancel {
                work: "job".into(),
                expected: 4,
                lease_epoch: 2,
            },
            review: "page".into(),
        };
        assert!(stop.finish("Stop").is_err());
    }

    #[test]
    fn an_opened_task_starts_with_the_message() {
        let mut draft = Zeroizing::default();
        let filled = start("Compare the offers").open(&mut draft);
        assert_eq!(draft.as_str(), "Compare the offers");
        let empty = start("").open(&mut draft);
        assert!(draft.is_empty());
        assert_ne!(filled, empty);
        assert_ne!(empty, tell().open(&mut draft));
        assert_ne!(start("").prompt(), tell().prompt());
        assert_eq!(tell().limit(), ASSISTANT_WORK_INSTRUCTION_BYTES);
    }
}
