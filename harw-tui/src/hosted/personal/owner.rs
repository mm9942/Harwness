//! Local private input for human review routes. Edits cannot reach the chat
//! composer. Planning changes always obtain a server preview before Apply.

use super::{Command, clean, tr};
use harw_protocol::uia::{
    ASSISTANT_GOAL_CRITERIA, ASSISTANT_GOAL_DEPENDENCIES, ASSISTANT_MEMORY_BYTES,
    ASSISTANT_PLANNING_TEXT_BYTES, AssistantGoalPriority, AssistantGoalRow,
    AssistantLearningAction, AssistantMemoryAction as Memory, AssistantPlanningAction as Planning,
    AssistantPlanningChange as Change,
};
use jiff::Timestamp;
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
            action: Planning::InspectAll { offset: 0 },
            review: None,
        }
    }

    /// The own draft goal of this device.
    #[must_use]
    pub fn goal_draft() -> Self {
        Self::Planning {
            action: Planning::InspectDraft {},
            review: None,
        }
    }
}

/// The keys are part of the input, so they are the same in every language.
const GOAL_FORM: &str = "\
text: TEXT
priority: low|normal|high|none
due: YYYY-MM-DDThh:mm:ssZ|none
criterion: TEXT|none
goal: GOAL-ID|none";

/// The parts of a goal in the shared form of the terminal and the command
/// line. An absent text or list stays as it is. Priority and due date are
/// always complete, because the wire removes a value that is left out.
#[derive(Eq, PartialEq)]
struct GoalForm {
    statement: Option<String>,
    priority: Option<AssistantGoalPriority>,
    due_at: Option<Timestamp>,
    criteria: Option<Vec<String>>,
    depends_on: Option<Vec<String>>,
}

impl GoalForm {
    fn parse(draft: &str) -> Option<Self> {
        let (mut statement, mut priority, mut due_at) = (None, None, None);
        let (mut criteria, mut depends_on) = (Vec::new(), Vec::new());
        for line in draft.lines().filter(|line| !line.trim().is_empty()) {
            let (key, value) = line.split_once(':')?;
            // Every other space belongs to the text.
            let value = value.strip_prefix(' ').unwrap_or(value);
            match key {
                "text" if statement.is_none() && Change::valid_text(value) => {
                    statement = Some(value.to_owned());
                }
                "priority" if priority.is_none() => {
                    priority = Some(match value.trim() {
                        "none" => None,
                        "low" => Some(AssistantGoalPriority::Low),
                        "normal" => Some(AssistantGoalPriority::Normal),
                        "high" => Some(AssistantGoalPriority::High),
                        _ => return None,
                    });
                }
                "due" if due_at.is_none() => {
                    due_at = Some(match value.trim() {
                        "none" => None,
                        value => Some(value.parse::<Timestamp>().ok()?),
                    });
                }
                "criterion" => criteria.push(value),
                "goal" => depends_on.push(value.trim()),
                _ => return None,
            }
        }
        Some(Self {
            statement,
            priority: priority?,
            due_at: due_at?,
            criteria: form_list(&criteria, ASSISTANT_GOAL_CRITERIA, Change::valid_text)?,
            depends_on: form_list(&depends_on, ASSISTANT_GOAL_DEPENDENCIES, Change::valid_goal)?,
        })
    }

    fn write(&self) -> Zeroizing<String> {
        let mut form = Zeroizing::new(String::new());
        let mut line = |key: &str, value: &str| {
            form.push_str(key);
            form.push_str(": ");
            form.push_str(value);
            form.push('\n');
        };
        if let Some(text) = &self.statement {
            line("text", text);
        }
        line(
            "priority",
            match self.priority {
                None => "none",
                Some(AssistantGoalPriority::Low) => "low",
                Some(AssistantGoalPriority::Normal) => "normal",
                Some(AssistantGoalPriority::High) => "high",
            },
        );
        match self.due_at {
            Some(due) => line("due", &due.to_string()),
            None => line("due", "none"),
        }
        for (key, rows) in [("criterion", &self.criteria), ("goal", &self.depends_on)] {
            match rows.as_deref() {
                None => {}
                Some([]) => line(key, "none"),
                Some(rows) => rows.iter().for_each(|row| line(key, row)),
            }
        }
        form
    }

    /// Whether every part that this form names already has this value there.
    fn repeats(&self, shown: &Self) -> bool {
        self.priority == shown.priority
            && self.due_at == shown.due_at
            && (self.statement.is_none() || self.statement == shown.statement)
            && (self.criteria.is_none() || self.criteria == shown.criteria)
            && (self.depends_on.is_none() || self.depends_on == shown.depends_on)
    }

    /// Whether this form names a part that the other one had to leave out.
    fn exceeds(&self, shown: &Self) -> bool {
        self.statement.is_some() && shown.statement.is_none()
            || self.criteria.is_some() && shown.criteria.is_none()
            || self.depends_on.is_some() && shown.depends_on.is_none()
    }

    fn edit(self, id: &str, expected: u64) -> Change {
        Change::EditGoalDetails {
            id: id.to_owned(),
            expected,
            statement: self.statement,
            priority: self.priority,
            due_at: self.due_at,
            criteria: self.criteria,
            depends_on: self.depends_on,
        }
    }
}

/// The outer `None` is a wrong list, the inner one a list without any line.
/// `none` alone is the empty list.
fn form_list(rows: &[&str], most: usize, valid: fn(&str) -> bool) -> Option<Option<Vec<String>>> {
    match rows {
        [] => Some(None),
        [row] if row.trim() == "none" => Some(Some(Vec::new())),
        rows => (rows.len() <= most
            && rows.iter().enumerate().all(|(index, row)| {
                row.trim() != "none" && valid(row) && !rows[..index].contains(row)
            }))
        .then(|| Some(rows.iter().map(|row| (*row).to_owned()).collect())),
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
    Learning(super::slots::learning_control::Input),
    Goal {
        id: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    /// The one draft goal of this device.
    NewGoal {
        expected: u64,
        review: String,
    },
    /// Text, priority, due date, success criteria and dependencies. `text` is
    /// the form as it was shown.
    GoalParts {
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
    /// Longest goal form. All rows at their limits need less.
    pub const GOAL_FORM_BYTES: usize = 10 * 1024;

    /// The draft goal in a form. `None` if the form is wrong or has no text.
    #[must_use]
    pub fn new_goal(expected: u64, draft: &str) -> Option<Change> {
        let form = GoalForm::parse(draft)?;
        Some(Change::CreateGoal {
            expected,
            statement: form.statement?,
            priority: form.priority,
            due_at: form.due_at,
            criteria: form.criteria.unwrap_or_default(),
            depends_on: form.depends_on.unwrap_or_default(),
        })
    }

    /// The edit in a form. `None` if the form is wrong.
    #[must_use]
    pub fn goal_parts(id: &str, expected: u64, draft: &str) -> Option<Change> {
        GoalForm::parse(draft).map(|form| form.edit(id, expected))
    }

    /// An editor for exactly this goal, without the parts that the host does
    /// not let this device change. `None` if nothing can change or if the form
    /// cannot hold a value unchanged, for example the criterion `none`.
    #[must_use]
    pub fn goal(row: &AssistantGoalRow, review: String) -> Option<Self> {
        let details = row.details.as_ref().filter(|details| details.can_edit)?;
        let form = GoalForm {
            statement: row.can_edit.then(|| row.statement.clone()),
            priority: details.priority,
            due_at: details.due_at,
            criteria: details.can_edit_criteria.then(|| details.criteria.clone()),
            depends_on: details
                .can_edit_dependencies
                .then(|| details.depends_on.clone()),
        };
        let text = form.write();
        if text.len() > Self::GOAL_FORM_BYTES
            || clean(&text) != *text
            || GoalForm::parse(&text).as_ref() != Some(&form)
        {
            return None;
        }
        Some(Self::GoalParts {
            id: row.id.clone(),
            expected: row.revision,
            text,
            review,
        })
    }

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
            Self::Learning(input) => input.prompt(),
            Self::Search { .. } => tr(
                "personal.notes_search_prompt",
                "Search · Enter Submit · 256 bytes max",
            ),
            Self::Create { .. } | Self::Replace { .. } => tr(
                "personal.fact_input",
                "Memory · Enter Review · Ctrl+J New line",
            ),
            Self::NewGoal { .. } | Self::GoalParts { .. } => tr(
                "uia_goals.form_prompt",
                "Goal form · Enter Review · Ctrl+J New line",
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
            Self::Learning(input) => input.limit(),
            Self::Search { .. } => 256,
            Self::Create { .. } => ASSISTANT_MEMORY_BYTES + 61,
            Self::Replace { .. } => ASSISTANT_MEMORY_BYTES,
            Self::NewGoal { .. } | Self::GoalParts { .. } => Self::GOAL_FORM_BYTES,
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
            Self::Learning(input) => input.open(draft),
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
            Self::NewGoal { .. } => {
                *draft = Zeroizing::new(
                    "text: \npriority: none\ndue: none\ncriterion: none\ngoal: none".into(),
                );
                format!("{GOAL_FORM}\n\n{}", form_help())
            }
            Self::GoalParts {
                id, expected, text, ..
            } => {
                // `finish` compares with it.
                draft.clone_from(text);
                let key = |line: &str| line.split_once(':').map(|(key, _)| key.to_owned());
                let offered: Vec<_> = GOAL_FORM
                    .lines()
                    .filter(|line| text.lines().any(|row| key(row) == key(line)))
                    .collect();
                format!(
                    "{id} · v{expected}\n{}\n\n{}",
                    offered.join("\n"),
                    form_help()
                )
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
            Self::Learning(input) => {
                return input
                    .finish(draft)
                    .map(|command| (command, None))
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
            Self::NewGoal { expected, review } => {
                let change = Self::new_goal(*expected, draft).ok_or_else(form_invalid)?;
                return Ok((
                    Command::Planning {
                        action: Planning::Preview { change },
                        review: Some(review.clone()),
                    },
                    None,
                ));
            }
            Self::GoalParts {
                id,
                expected,
                text,
                review,
            } => {
                let shown = GoalForm::parse(text).ok_or_else(form_invalid)?;
                let form = GoalForm::parse(draft)
                    .filter(|form| !form.exceeds(&shown))
                    .ok_or_else(form_invalid)?;
                // The host would call this protected.
                if form.repeats(&shown) {
                    return Err(tr("uia_goals.form_unchanged", "Nothing was changed."));
                }
                return Ok((
                    Command::Planning {
                        action: Planning::Preview {
                            change: form.edit(id, *expected),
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

fn form_help() -> &'static str {
    tr(
        "uia_goals.form_help",
        "Always keep the priority and due lines. none removes a value. Without a text, criterion or goal line that part stays as it is. Use one line for each criterion and each goal ID.",
    )
}

fn form_invalid() -> &'static str {
    tr(
        "uia_goals.form_invalid",
        "Check the form. The priority and due lines are required, and each text has at most 512 bytes.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantGoalDetails;

    const FORM: &str = "text:  Plant a garden: beds\npriority: high\n\
        due: 2030-01-01T00:00:00.123456789Z\ncriterion: Two beds\ncriterion: One tree\n\
        goal: g-other\n";

    fn row() -> AssistantGoalRow {
        AssistantGoalRow {
            id: "ab".repeat(8),
            revision: 4,
            // The second space belongs to the text.
            statement: " Plant a garden: beds".into(),
            status: "draft".into(),
            can_edit: true,
            can_block: false,
            details: Some(Box::new(AssistantGoalDetails {
                priority: Some(AssistantGoalPriority::High),
                due_at: "2030-01-01T00:00:00.123456789Z".parse().ok(),
                criteria: vec!["Two beds".into(), "One tree".into()],
                criteria_total: 2,
                depends_on: vec!["g-other".into()],
                can_edit: true,
                can_edit_criteria: true,
                can_edit_dependencies: true,
            })),
        }
    }

    fn opened(row: &AssistantGoalRow) -> Option<(OwnerEditor, Zeroizing<String>, String)> {
        let mut editor = OwnerEditor::goal(row, "scope".into())?;
        let mut draft = Zeroizing::default();
        let heading = editor.open(&mut draft);
        Some((editor, draft, heading))
    }

    #[test]
    fn the_goal_form_returns_every_value_exactly() -> Result<(), &'static str> {
        let (editor, draft, _) = opened(&row()).ok_or("editor")?;
        assert_eq!(*draft, FORM);
        // Nothing differs, so nothing is sent.
        assert!(editor.finish(&draft).is_err());
        let (command, prompt) = editor.finish(&draft.replace("Two beds", "Three beds"))?;
        assert!(prompt.is_none());
        let details = row().details.ok_or("details")?;
        assert!(matches!(
            command,
            Command::Planning {
                action: Planning::Preview {
                    change: Change::EditGoalDetails {
                        id,
                        expected: 4,
                        statement: Some(text),
                        priority: Some(AssistantGoalPriority::High),
                        due_at,
                        criteria: Some(criteria),
                        depends_on: Some(goals),
                    }
                },
                review: Some(review),
            } if id == row().id
                && review == "scope"
                && text == row().statement
                && due_at == details.due_at
                && criteria == ["Three beds", "One tree"]
                && goals == ["g-other"]
        ));
        // The criterion would read as an empty list.
        let mut unfit = row();
        if let Some(details) = &mut unfit.details {
            details.criteria = vec!["none".into()];
        }
        assert!(OwnerEditor::goal(&unfit, "scope".into()).is_none());
        Ok(())
    }

    #[test]
    fn a_goal_form_never_drops_a_value_silently() {
        for wrong in [
            "priority: low",
            "due: none",
            "priority: low\ndue: none\npriority: low",
            "priority: urgent\ndue: none",
            "priority: none\ndue: tomorrow",
            "priority: none\ndue: none\nstatus: active",
            "priority: none\ndue: none\ntext:",
            "priority: none\ndue: none\ntext: a\ntext: b",
            "priority: none\ndue: none\ncriterion: a\ncriterion: a",
            "priority: none\ndue: none\ncriterion: none\ncriterion: a",
            "priority: none\ndue: none\ngoal: a\ngoal: none",
            "priority: none\ndue: none\ngoal: ../a",
        ] {
            assert!(OwnerEditor::goal_parts("id", 1, wrong).is_none(), "{wrong}");
        }
        let rows = |key: &str, count: usize| {
            (0..count).fold("priority: none\ndue: none".to_owned(), |form, index| {
                format!("{form}\n{key}: r{index}")
            })
        };
        for (key, most) in [("criterion", 16), ("goal", 8)] {
            assert!(OwnerEditor::goal_parts("id", 1, &rows(key, most)).is_some());
            assert!(OwnerEditor::goal_parts("id", 1, &rows(key, most + 1)).is_none());
        }
        assert!(matches!(
            OwnerEditor::goal_parts("id", 1, "\ndue: none\n\npriority: none\ncriterion: none\n"),
            Some(Change::EditGoalDetails {
                statement: None,
                priority: None,
                due_at: None,
                criteria: Some(criteria),
                depends_on: None,
                ..
            }) if criteria.is_empty()
        ));
    }

    #[test]
    fn a_list_that_cannot_change_is_not_offered_and_not_sent() -> Result<(), &'static str> {
        let mut limited = row();
        limited.can_edit = false;
        if let Some(details) = &mut limited.details {
            details.can_edit_criteria = false;
        }
        let (editor, draft, heading) = opened(&limited).ok_or("editor")?;
        for text in [draft.as_str(), heading.as_str()] {
            assert!(!text.contains("criterion: ") && !text.contains("text: "));
            assert!(text.contains("goal: "));
        }
        for added in ["criterion: Other", "criterion: none", "text: Other"] {
            assert!(editor.finish(&format!("{}{added}", *draft)).is_err());
        }
        assert!(matches!(
            editor.finish(&draft.replace("high", "low"))?.0,
            Command::Planning {
                action: Planning::Preview {
                    change: Change::EditGoalDetails {
                        statement: None,
                        criteria: None,
                        ..
                    }
                },
                ..
            }
        ));
        // Neither an active goal nor one without reported details.
        if let Some(details) = &mut limited.details {
            details.can_edit = false;
        }
        assert!(OwnerEditor::goal(&limited, "scope".into()).is_none());
        limited.details = None;
        assert!(OwnerEditor::goal(&limited, "scope".into()).is_none());
        Ok(())
    }

    #[test]
    fn a_new_goal_needs_its_text_and_is_only_previewed() -> Result<(), &'static str> {
        let mut editor = OwnerEditor::NewGoal {
            expected: 0,
            review: "scope".into(),
        };
        let mut draft = Zeroizing::default();
        editor.open(&mut draft);
        assert!(editor.finish(&draft).is_err());
        assert!(matches!(
            editor.finish(&draft.replace("text: ", "text: Plant a garden"))?,
            (
                Command::Planning {
                    action: Planning::Preview {
                        change: Change::CreateGoal {
                            expected: 0,
                            statement,
                            priority: None,
                            due_at: None,
                            criteria,
                            depends_on,
                        }
                    },
                    ..
                },
                None
            ) if statement == "Plant a garden" && criteria.is_empty() && depends_on.is_empty()
        ));
        Ok(())
    }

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
