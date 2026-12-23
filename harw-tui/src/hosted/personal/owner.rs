//! Local private input for human review routes. Edits cannot reach the chat
//! composer. Planning changes always obtain a server preview before Apply.

use super::{Command, clean, tr};
use harw_protocol::uia::{
    ASSISTANT_MEMORY_BYTES, ASSISTANT_PLANNING_TEXT_BYTES, AssistantLearningAction,
    AssistantMemoryAction as Memory, AssistantPlanningAction as Planning,
    AssistantPlanningChange as Change,
};
use zeroize::Zeroizing;

impl Command {
    #[must_use]
    pub fn learning() -> Self {
        Self::Learning {
            action: AssistantLearningAction::List,
            deadline: None,
        }
    }

    #[must_use]
    pub fn memory() -> Self {
        Self::Memory {
            action: Memory::Overview,
            review: None,
        }
    }

    #[must_use]
    pub fn planning() -> Self {
        Self::Planning {
            action: Planning::Inspect { offset: 0 },
            review: None,
        }
    }
}

#[derive(Clone)]
pub enum OwnerEditor {
    Timing(super::TimingEditor),
    Teams(super::slots::teams::Input),
    Persona(super::slots::persona_editor::Input),
    Topics(super::slots::topics::Input),
    Defense(super::slots::defense::Input),
    Threads(super::slots::threads::Input),
    Watches(super::slots::watches::Input),
    Policy(super::slots::policy::Input),
    Provisioning(super::slots::provisioning::Input),
    Approval(super::slots::approvals::Input),
    Goal {
        id: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    Task {
        id: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    Create {
        space: String,
        review: String,
    },
    Replace {
        space: String,
        fact: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    Search {
        review: String,
    },
}

impl OwnerEditor {
    pub(super) fn prompt(&self) -> &'static str {
        match self {
            Self::Timing(input) => input.prompt(),
            Self::Teams(input) => input.prompt(),
            Self::Persona(input) => input.prompt(),
            Self::Topics(input) => input.prompt(),
            Self::Defense(input) => input.prompt(),
            Self::Threads(input) => input.prompt(),
            Self::Watches(input) => input.prompt(),
            Self::Policy(input) => input.prompt(),
            Self::Provisioning(input) => input.prompt(),
            Self::Approval(input) => input.prompt(),
            Self::Search { .. } => tr(
                "personal.notes_search_prompt",
                "Search · Enter Submit · 256 bytes max",
            ),
            Self::Create { .. } | Self::Replace { .. } => tr(
                "personal.fact_input",
                "Memory · Enter Review · Ctrl+J New line",
            ),
            Self::Goal { .. } | Self::Task { .. } => tr(
                "personal.plan_input",
                "Single line · Enter Review · 512 bytes max",
            ),
        }
    }

    pub(super) const fn limit(&self) -> usize {
        match self {
            Self::Timing(input) => input.limit(),
            Self::Teams(input) => input.limit(),
            Self::Persona(input) => input.limit(),
            Self::Topics(input) => input.limit(),
            Self::Defense(input) => input.limit(),
            Self::Threads(input) => input.limit(),
            Self::Watches(input) => input.limit(),
            Self::Policy(input) => input.limit(),
            Self::Provisioning(input) => input.limit(),
            Self::Approval(input) => input.limit(),
            Self::Search { .. } => 256,
            Self::Create { .. } => ASSISTANT_MEMORY_BYTES + 61,
            Self::Replace { .. } => ASSISTANT_MEMORY_BYTES,
            Self::Goal { .. } | Self::Task { .. } => ASSISTANT_PLANNING_TEXT_BYTES,
        }
    }

    pub(super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        match self {
            Self::Timing(input) => input.heading(),
            Self::Teams(input) => input.open(draft),
            Self::Persona(input) => input.open(draft),
            Self::Topics(input) => input.open(draft),
            Self::Defense(input) => input.open(draft),
            Self::Threads(input) => input.open(draft),
            Self::Watches(input) => input.open(draft),
            Self::Policy(input) => input.open(draft),
            Self::Provisioning(input) => input.open(draft),
            Self::Approval(input) => input.open(draft),
            Self::Search { .. } => tr("personal.fact_search", "Search memories").into(),
            Self::Create { space, .. } => format!(
                "{space} · {}",
                tr(
                    "personal.fact_id",
                    "First line · ID with 1–60 lowercase letters, digits or hyphens. Ctrl+J then text."
                )
            ),
            Self::Replace {
                space,
                fact,
                expected,
                text,
                ..
            } => {
                *draft = std::mem::take(text);
                format!("{space} / {fact} · v{expected}")
            }
            Self::Goal {
                id, expected, text, ..
            }
            | Self::Task {
                id, expected, text, ..
            } => {
                *draft = std::mem::take(text);
                format!("{id} · v{expected}")
            }
        }
    }

    pub(super) fn finish(&self, draft: &str) -> Result<(Command, Option<String>), &'static str> {
        let invalid = tr(
            "personal.review_invalid",
            "Check the current selection, length and format.",
        );
        if draft.len() > self.limit()
            || clean(draft) != draft.replace('\t', " ")
            || draft.contains(['\u{2028}', '\u{2029}'])
        {
            return Err(invalid);
        }
        let (space, fact, text, expected, review) = match self {
            Self::Timing(input) => {
                return input
                    .preview(draft)
                    .map(|preview| (preview, None))
                    .ok_or(invalid);
            }
            Self::Persona(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Defense(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Topics(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Threads(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Policy(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Provisioning(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Watches(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Approval(input) => {
                return input
                    .finish(draft)
                    .map(|(command, prompt)| (command, Some(prompt)))
                    .ok_or(invalid);
            }
            Self::Teams(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
                    .ok_or(invalid);
            }
            Self::Search { review } => {
                if draft.chars().any(char::is_control) {
                    return Err(invalid);
                }
                return Ok((
                    Command::Memory {
                        action: Memory::Search {
                            query: draft.into(),
                            offset: 0,
                        },
                        review: Some(review.clone()),
                    },
                    None,
                ));
            }
            Self::Goal {
                id,
                expected,
                review,
                ..
            }
            | Self::Task {
                id,
                expected,
                review,
                ..
            } => {
                if draft.trim().is_empty() || draft.chars().any(char::is_control) {
                    return Err(invalid);
                }
                let change = if matches!(self, Self::Goal { .. }) {
                    Change::EditGoal {
                        id: id.clone(),
                        expected: *expected,
                        statement: draft.into(),
                    }
                } else {
                    Change::EditTask {
                        id: id.clone(),
                        expected: *expected,
                        objective: draft.into(),
                    }
                };
                return Ok((
                    Command::Planning {
                        action: Planning::Preview { change },
                        review: Some(review.clone()),
                    },
                    None,
                ));
            }
            Self::Create { space, review } => {
                let (fact, text) = draft.split_once('\n').ok_or(invalid)?;
                (space, fact, text, 0, review)
            }
            Self::Replace {
                space,
                fact,
                expected,
                review,
                ..
            } => (space, fact.as_str(), draft, *expected, review),
        };
        if !(1..=60).contains(&fact.len())
            || fact.starts_with('-')
            || !fact
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || text.trim().is_empty()
            || text.len() > ASSISTANT_MEMORY_BYTES
        {
            return Err(invalid);
        }
        let prompt = format!(
            "{} · {space} / {fact} · v{expected}\n\n{}",
            tr("personal.review_change", "Review this change"),
            text.replace('\t', "⇥")
        );
        Ok((
            Command::Memory {
                action: Memory::Save {
                    space: space.clone(),
                    fact: fact.into(),
                    expected,
                    text: text.into(),
                },
                review: Some(review.clone()),
            },
            Some(prompt),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_memory_and_plan_editors_never_send_or_apply() {
        let fact = OwnerEditor::Create {
            space: "private".into(),
            review: "scope".into(),
        };
        assert!(fact.finish("../bad\nprivate").is_err());
        assert!(matches!(
            fact.finish("coffee\nblack"),
            Ok((
                Command::Memory {
                    action: Memory::Save { expected: 0, .. },
                    ..
                },
                Some(_)
            ))
        ));
        let task = OwnerEditor::Task {
            id: "id".into(),
            expected: 9,
            text: Zeroizing::default(),
            review: "scope".into(),
        };
        assert!(task.finish("a\nb").is_err());
        assert!(task.finish(&"é".repeat(257)).is_err());
        assert!(matches!(
            task.finish("Change"),
            Ok((
                Command::Planning {
                    action: Planning::Preview {
                        change: Change::EditTask { expected: 9, .. }
                    },
                    ..
                },
                None
            ))
        ));
    }
}
