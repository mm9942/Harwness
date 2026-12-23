//! Suggestions for the owner to decide on. Every text of a suggestion is
//! foreign text. A part that is still open is worded as open, never as zero.

use super::persona_editor;
use crate::i18n::{tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantIntentBlock as Block, AssistantIntentBody as Body,
    AssistantIntentCondition as Condition, AssistantIntentDecision as Decision,
    AssistantIntentEnd as End, AssistantIntentQuestion as Question,
    AssistantIntentRepeat as Repeat, AssistantIntentRow as Row, AssistantIntentRule as Rule,
    AssistantIntentState as State, AssistantIntentTarget as Target,
    AssistantIntentTargetKind as TargetKind, AssistantIntentWeekday as Weekday,
    AssistantIntentWish as Wish, AssistantPersonaEdit, AssistantPersonaFieldEdit,
};
use jiff::{Timestamp, tz::TimeZone};

/// Characters of one row below a message.
const SUMMARY_CHARS: usize = 80;
/// The own words stay recognizable beside a long time or target.
const SUBJECT_CHARS: usize = 16;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// All open suggestions.
    Open,
    Show {
        id: String,
    },
    /// Host preview of exactly this decision.
    Preview {
        id: String,
        /// Revision of the suggestion on display.
        expected: u64,
        decision: Decision,
        /// Binds the choice to the page on display.
        review: String,
    },
    /// Sends exactly the previewed decision once.
    Apply(Box<Confirmed>),
    /// Reads what became of a sent decision. Nothing is sent again.
    Status {
        request_id: String,
    },
}

/// One decision as the host has previewed it.
#[derive(Clone)]
pub struct Confirmed {
    pub request_id: String,
    pub id: String,
    pub expected: u64,
    pub decision: Decision,
    /// Token of the host for exactly this preview.
    pub approval: String,
    pub until: Timestamp,
    pub review: String,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_proposals.title", "Suggestions")
}

#[must_use]
pub fn kind(language: UiLanguage, body: &Body) -> &'static str {
    let (key, english) = match body {
        Body::Note { .. } => ("uia_proposals.kind_note", "Note"),
        Body::Checklist { .. } => ("uia_proposals.kind_checklist", "Checklist"),
        Body::Remind { .. } => ("uia_proposals.kind_remind", "Reminder"),
        Body::Research { .. } => ("uia_proposals.kind_research", "Research"),
        Body::Watch { .. } => ("uia_proposals.kind_watch", "Watch"),
        Body::Plan { .. } => ("uia_proposals.kind_plan", "Plan"),
        Body::Execute { .. } => ("uia_proposals.kind_execute", "Job"),
        Body::Correct { .. } => ("uia_proposals.kind_correct", "Memory correction"),
        Body::Cancel { .. } => ("uia_proposals.kind_cancel", "End an entry"),
        Body::PersonaPatch { .. } => ("uia_proposals.kind_persona", "Personality change"),
        Body::LearningWish { .. } => ("uia_proposals.kind_learning", "Learning wish"),
        Body::Reflect { .. } => ("uia_proposals.kind_reflect", "Think again later"),
        Body::Briefing { .. } => ("uia_proposals.kind_briefing", "Regular overview"),
        Body::Survey { .. } => ("uia_proposals.kind_survey", "Topic research"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn state(language: UiLanguage, state: State) -> &'static str {
    let (key, english) = match state {
        State::Pending => ("uia_proposals.state_pending", "Waits for your decision"),
        State::NeedsAnswer => ("uia_proposals.state_question", "Still needs an answer"),
        State::Confirmed => (
            "uia_proposals.state_confirmed",
            "Confirmed, not started yet",
        ),
        State::Started => (
            "uia_proposals.state_started",
            "Is being carried out. It can no longer be withdrawn.",
        ),
        State::Applied => ("uia_proposals.state_applied", "Recorded"),
        State::Failed => ("uia_proposals.state_failed", "Could not be recorded"),
        State::Uncertain => (
            "uia_proposals.state_uncertain",
            "The outcome is unknown. It is not repeated.",
        ),
        State::Dismissed => ("uia_proposals.state_dismissed", "Dismissed"),
        State::Retracted => ("uia_proposals.state_retracted", "Withdrawn"),
        State::Expired => ("uia_proposals.state_expired", "Expired"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn question(language: UiLanguage, question: Question) -> &'static str {
    let (key, english) = match question {
        Question::Time => ("uia_proposals.question_time", "When should this happen?"),
        Question::Source => (
            "uia_proposals.question_source",
            "Which web address is meant?",
        ),
        Question::Schedule => (
            "uia_proposals.question_schedule",
            "Which schedule is meant?",
        ),
        Question::Target => ("uia_proposals.question_target", "Which entry is meant?"),
    };
    tr_for(language, key, english)
}

/// Why a suggestion cannot be confirmed now.
#[must_use]
pub fn block(language: UiLanguage, block: Block) -> &'static str {
    let (key, english) = match block {
        Block::NotSupported => (
            "uia_proposals.block_not_supported",
            "The host cannot carry out this suggestion.",
        ),
        Block::NotEnrolled => (
            "uia_proposals.block_not_enrolled",
            "This device may not do this yet. The owner can allow it on the server, see harw uia capabilities.",
        ),
        Block::Paused => (
            "uia_proposals.block_paused",
            "New work is paused right now.",
        ),
        Block::Expired => (
            "uia_proposals.block_expired",
            "The time for this suggestion is over.",
        ),
    };
    tr_for(language, key, english)
}

/// The step that only opens the preview.
#[must_use]
pub fn decision(language: UiLanguage, decision: Decision) -> &'static str {
    let (key, english) = match decision {
        Decision::Confirm => ("uia_proposals.decide_confirm", "Check and confirm"),
        Decision::Dismiss => ("uia_proposals.decide_dismiss", "Dismiss"),
        Decision::Retract => ("uia_proposals.decide_retract", "Withdraw"),
    };
    tr_for(language, key, english)
}

/// The step that sends the previewed decision.
#[must_use]
pub fn decide_now(language: UiLanguage, decision: Decision) -> &'static str {
    let (key, english) = match decision {
        Decision::Confirm => ("uia_proposals.now_confirm", "Confirm now"),
        Decision::Dismiss => ("uia_proposals.now_dismiss", "Dismiss now"),
        Decision::Retract => ("uia_proposals.now_retract", "Withdraw now"),
    };
    tr_for(language, key, english)
}

/// What a sent decision does.
#[must_use]
pub fn consequence(language: UiLanguage, decision: Decision) -> &'static str {
    let (key, english) = match decision {
        Decision::Confirm => (
            "uia_proposals.effect_confirm",
            "Exactly this is carried out once.",
        ),
        Decision::Dismiss => (
            "uia_proposals.effect_dismiss",
            "The suggestion is dismissed. It then has no effect.",
        ),
        Decision::Retract => (
            "uia_proposals.effect_retract",
            "The suggestion is withdrawn as long as it has not started.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn condition(language: UiLanguage, condition: Condition) -> &'static str {
    let (key, english) = match condition {
        Condition::NeedsInput => (
            "uia_proposals.condition_needs_input",
            "a question or approval waits",
        ),
        Condition::Completed => ("uia_proposals.condition_completed", "completion"),
        Condition::Failed => ("uia_proposals.condition_failed", "failure"),
        Condition::Stale => ("uia_proposals.condition_stale", "no more progress"),
        Condition::Changed => ("uia_proposals.condition_changed", "any change"),
    };
    tr_for(language, key, english)
}

fn target_kind(language: UiLanguage, kind: TargetKind) -> &'static str {
    let (key, english) = match kind {
        TargetKind::Schedule => ("uia_proposals.target_schedule", "Schedule"),
        TargetKind::Work => ("uia_proposals.target_work", "Job"),
        TargetKind::Session => ("uia_proposals.target_session", "Session"),
        TargetKind::Goal => ("uia_proposals.target_goal", "Goal"),
        TargetKind::Project => ("uia_proposals.target_project", "Project"),
        TargetKind::Memory => ("uia_proposals.target_memory", "Memory entry"),
        TargetKind::Note => ("uia_proposals.target_note", "Note"),
        TargetKind::Persona => ("uia_proposals.target_persona", "Personality"),
        TargetKind::Conversation => ("uia_proposals.target_conversation", "Conversation"),
        TargetKind::Watch => ("uia_proposals.target_watch", "Watch"),
        TargetKind::Topic => ("uia_proposals.target_topic", "Research topic"),
    };
    tr_for(language, key, english)
}

/// Kind and name. The ID of a target is never shown.
#[must_use]
pub fn target(language: UiLanguage, target: &Target) -> String {
    format!("{} · {}", target_kind(language, target.kind), target.label)
}

fn weekday(language: UiLanguage, day: Weekday) -> &'static str {
    let (key, english) = match day {
        Weekday::Monday => ("uia_proposals.day_monday", "Monday"),
        Weekday::Tuesday => ("uia_proposals.day_tuesday", "Tuesday"),
        Weekday::Wednesday => ("uia_proposals.day_wednesday", "Wednesday"),
        Weekday::Thursday => ("uia_proposals.day_thursday", "Thursday"),
        Weekday::Friday => ("uia_proposals.day_friday", "Friday"),
        Weekday::Saturday => ("uia_proposals.day_saturday", "Saturday"),
        Weekday::Sunday => ("uia_proposals.day_sunday", "Sunday"),
    };
    tr_for(language, key, english)
}

/// How often and until when, in the time zone of the suggestion.
#[must_use]
pub fn repeat(language: UiLanguage, repeat: &Repeat, zone: &str) -> String {
    let rule = match &repeat.rule {
        Rule::Daily {} => tr_for(language, "uia_proposals.repeat_daily", "every day").to_owned(),
        Rule::Weekdays { days } => {
            let days: Vec<&str> = days.iter().map(|day| weekday(language, *day)).collect();
            tr_args_for(
                language,
                "uia_proposals.repeat_weekly",
                "every week: {days}",
                &[("days", &days.join(", "))],
            )
        }
        Rule::MonthDay { day } => tr_args_for(
            language,
            "uia_proposals.repeat_monthly",
            "every month on day {day}",
            &[("day", &day.to_string())],
        ),
    };
    let end = match &repeat.end {
        None => tr_for(language, "uia_proposals.end_none", "no end named").to_owned(),
        Some(End::Until { at }) => tr_args_for(
            language,
            "uia_proposals.end_until",
            "until {time}",
            &[("time", &when(*at, zone))],
        ),
        Some(End::Count { runs }) => tr_args_for(
            language,
            "uia_proposals.end_count",
            "number of times: {count}",
            &[("count", &runs.to_string())],
        ),
    };
    format!("{rule} · {end}")
}

/// Local time in the time zone of the suggestion, with its name. A zone that
/// this device does not know shows the time in UTC.
#[must_use]
pub fn when(at: Timestamp, zone: &str) -> String {
    match TimeZone::get(zone) {
        Ok(found) => format!("{} {zone}", at.to_zoned(found).strftime("%Y-%m-%d %H:%M")),
        Err(_) => format!("{at} ({zone})"),
    }
}

/// Date and time of this device, for a time without a zone of its own.
#[must_use]
pub fn moment(at: Timestamp) -> String {
    at.to_zoned(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M %Z")
        .to_string()
}

fn line(language: UiLanguage, key: &str, english: &str, value: &str) -> String {
    tr_args_for(language, key, english, &[("value", value)])
}

fn time_line(language: UiLanguage, due_at: Option<Timestamp>, zone: &str) -> String {
    match due_at {
        Some(at) => line(
            language,
            "uia_proposals.line_time",
            "Time: {value}",
            &when(at, zone),
        ),
        None => tr_for(language, "uia_proposals.time_open", "Time: still open").to_owned(),
    }
}

fn repeat_line(language: UiLanguage, rule: &Repeat, zone: &str) -> String {
    line(
        language,
        "uia_proposals.line_repeat",
        "Repeats: {value}",
        &repeat(language, rule, zone),
    )
}

fn target_line(language: UiLanguage, found: Option<&Target>) -> String {
    match found {
        Some(found) => line(
            language,
            "uia_proposals.line_target",
            "Target: {value}",
            &target(language, found),
        ),
        None => tr_for(language, "uia_proposals.target_open", "Target: still open").to_owned(),
    }
}

fn persona_line(language: UiLanguage, row: &AssistantPersonaFieldEdit) -> String {
    let value = match &row.edit {
        AssistantPersonaEdit::Inherit {} => tr_for(
            language,
            "uia_persona_editor.inherit",
            "Use the inherited value",
        )
        .to_owned(),
        AssistantPersonaEdit::Set { value } => persona_editor::value_text(language, value),
    };
    format!("{}: {value}", persona_editor::field(language, row.field))
}

fn wish_lines(language: UiLanguage, wish: &Wish) -> Vec<String> {
    match wish {
        Wish::Remember {
            text,
            scope,
            context,
        } => {
            let mut lines = vec![line(
                language,
                "uia_proposals.line_remember",
                "Remember: {value}",
                text,
            )];
            lines.extend(scope.map(|scope| {
                line(
                    language,
                    "uia_proposals.line_scope",
                    "Applies: {value}",
                    persona_editor::learned_scope(language, scope),
                )
            }));
            lines.extend(context.as_ref().map(|context| {
                line(
                    language,
                    "uia_proposals.line_context",
                    "Context: {value}",
                    context,
                )
            }));
            lines
        }
        Wish::SkipConversation {} => vec![skip_text(language).to_owned()],
        Wish::DoNotGeneralize {} => vec![single_text(language).to_owned()],
    }
}

fn skip_text(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_proposals.skip_conversation",
        "This conversation stays out of learning and memory.",
    )
}

fn single_text(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_proposals.do_not_generalize",
        "Nothing general is concluded from this message.",
    )
}

/// The whole effect. No text is ever shortened here.
#[must_use]
pub fn effect(language: UiLanguage, body: &Body) -> Vec<String> {
    let text = |value: &str| line(language, "uia_proposals.line_text", "Text: {value}", value);
    let task = |value: &str| {
        line(
            language,
            "uia_proposals.line_objective",
            "Task: {value}",
            value,
        )
    };
    match body {
        Body::Note { text: note } => vec![text(note)],
        Body::Checklist { title, items } => title
            .iter()
            .map(|title| {
                line(
                    language,
                    "uia_proposals.line_title",
                    "Title: {value}",
                    title,
                )
            })
            .chain(items.iter().map(|item| format!("- {item}")))
            .collect(),
        Body::Remind {
            text: note,
            due_at,
            time_zone,
            repeat,
        }
        | Body::Reflect {
            text: note,
            due_at,
            time_zone,
            repeat,
        } => {
            let mut lines = vec![text(note), time_line(language, *due_at, time_zone)];
            lines.extend(
                repeat
                    .as_ref()
                    .map(|rule| repeat_line(language, rule, time_zone)),
            );
            lines
        }
        // An overview always repeats, so a missing rule is an open question.
        Body::Briefing {
            text: note,
            due_at,
            time_zone,
            repeat,
        } => vec![
            text(note),
            time_line(language, *due_at, time_zone),
            match repeat {
                Some(rule) => repeat_line(language, rule, time_zone),
                None => {
                    tr_for(language, "uia_proposals.repeat_open", "Repeats: still open").to_owned()
                }
            },
        ],
        Body::Survey {
            target,
            text: note,
            due_at,
            time_zone,
            repeat,
        } => {
            let mut lines = vec![
                target_line(language, target.as_ref()),
                text(note),
                time_line(language, *due_at, time_zone),
            ];
            lines.extend(
                repeat
                    .as_ref()
                    .map(|rule| repeat_line(language, rule, time_zone)),
            );
            lines
        }
        Body::Research {
            topic,
            url,
            due_at,
            time_zone,
            repeat,
        } => {
            let address = match url {
                Some(url) => line(
                    language,
                    "uia_proposals.line_address",
                    "Web address: {value}",
                    url,
                ),
                None => tr_for(
                    language,
                    "uia_proposals.address_open",
                    "Web address: still open",
                )
                .to_owned(),
            };
            let mut lines = vec![
                line(
                    language,
                    "uia_proposals.line_topic",
                    "Topic: {value}",
                    topic,
                ),
                address,
                time_line(language, *due_at, time_zone),
            ];
            lines.extend(
                repeat
                    .as_ref()
                    .map(|rule| repeat_line(language, rule, time_zone)),
            );
            lines
        }
        Body::Watch {
            target,
            condition: reported,
            expires_at,
        } => vec![
            target_line(language, target.as_ref()),
            line(
                language,
                "uia_proposals.line_condition",
                "Reports: {value}",
                condition(language, *reported),
            ),
            match expires_at {
                Some(at) => tr_args_for(
                    language,
                    "uia_proposals.watch_until",
                    "Lasts until {time}",
                    &[("time", &moment(*at))],
                ),
                None => tr_for(
                    language,
                    "uia_proposals.watch_open_end",
                    "Lasts until removed",
                )
                .to_owned(),
            },
        ],
        Body::Plan { objective } => vec![task(objective)],
        Body::Execute {
            objective,
            workspace,
        } => vec![
            task(objective),
            match workspace {
                Some(name) => line(
                    language,
                    "uia_proposals.line_workspace",
                    "Workspace: {value}",
                    name,
                ),
                None => tr_for(
                    language,
                    "uia_proposals.workspace_open",
                    "Workspace: not named",
                )
                .to_owned(),
            },
        ],
        Body::Correct {
            target,
            text: correction,
        } => vec![
            target_line(language, Some(target)),
            line(
                language,
                "uia_proposals.line_new_text",
                "New text: {value}",
                correction,
            ),
        ],
        Body::Cancel { target } => vec![target_line(language, target.as_ref())],
        Body::PersonaPatch { fields } => fields
            .iter()
            .map(|row| persona_line(language, row))
            .collect(),
        Body::LearningWish { wish } => wish_lines(language, wish),
    }
}

/// The words of a suggestion, without its time or target.
fn subject(language: UiLanguage, body: &Body) -> Option<String> {
    Some(match body {
        Body::Note { text }
        | Body::Remind { text, .. }
        | Body::Correct { text, .. }
        | Body::Reflect { text, .. }
        | Body::Briefing { text, .. }
        | Body::Survey { text, .. } => text.clone(),
        Body::Checklist { title, items } => title.clone().unwrap_or_else(|| items.join(", ")),
        Body::Research { topic, .. } => topic.clone(),
        Body::Watch {
            condition: reported,
            ..
        } => condition(language, *reported).to_owned(),
        Body::Plan { objective } | Body::Execute { objective, .. } => objective.clone(),
        Body::Cancel { .. } => return None,
        Body::PersonaPatch { fields } => {
            let names: Vec<&str> = fields
                .iter()
                .map(|row| persona_editor::field(language, row.field))
                .collect();
            names.join(", ")
        }
        Body::LearningWish { wish } => match wish {
            Wish::Remember { text, .. } => text.clone(),
            Wish::SkipConversation {} => skip_text(language).to_owned(),
            Wish::DoNotGeneralize {} => single_text(language).to_owned(),
        },
    })
}

/// Time, target or workspace of a suggestion.
fn place(language: UiLanguage, body: &Body) -> Option<String> {
    match body {
        Body::Remind {
            due_at, time_zone, ..
        }
        | Body::Research {
            due_at, time_zone, ..
        }
        | Body::Reflect {
            due_at, time_zone, ..
        }
        | Body::Briefing {
            due_at, time_zone, ..
        }
        | Body::Survey {
            due_at, time_zone, ..
        } => Some(match due_at {
            Some(at) => when(*at, time_zone),
            None => time_line(language, None, time_zone),
        }),
        Body::Watch { target, .. } | Body::Cancel { target } => Some(target.as_ref().map_or_else(
            || target_line(language, None),
            |found| self::target(language, found),
        )),
        Body::Correct { target, .. } => Some(self::target(language, target)),
        Body::Execute { workspace, .. } => workspace.clone(),
        _ => None,
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut short: String = line.chars().take(limit.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// One row below a message. The page of the suggestion shows everything.
#[must_use]
pub fn summary(language: UiLanguage, row: &Row) -> String {
    let name = kind(language, &row.body);
    let place = place(language, &row.body);
    let used = name.chars().count() + place.as_ref().map_or(0, |place| place.chars().count() + 3);
    let room = SUMMARY_CHARS.saturating_sub(used + 3).max(SUBJECT_CHARS);
    let subject = subject(language, &row.body).map(|text| one_line(&text, room));
    let parts: Vec<String> = [Some(name.to_owned()), subject, place]
        .into_iter()
        .flatten()
        .collect();
    one_line(&parts.join(" · "), SUMMARY_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ENGLISH: UiLanguage = UiLanguage::English;
    const JAPANESE: UiLanguage = UiLanguage::Japanese;

    fn body(value: Value) -> Result<Body, serde_json::Error> {
        serde_json::from_value(value)
    }

    fn row(body: Value) -> Result<Row, serde_json::Error> {
        serde_json::from_value(json!({
            "id":"a1".repeat(32), "revision":1,
            "source":{"message":"item-1", "digest":"b2".repeat(32)},
            "body":body, "state":"pending", "candidates":[],
            "created_at":"2026-01-02T09:00:00Z", "expires_at":"2026-01-20T09:00:00Z",
        }))
    }

    fn bodies() -> Vec<Value> {
        let garden = json!({"kind":"work", "id":"private-id", "label":"Garden"});
        let memory = json!({"kind":"memory", "id":"private-id", "label":"Garden"});
        let watch = json!({"kind":"watch", "id":"private-id", "label":"Garden"});
        let topic = json!({"kind":"topic", "id":"private-id", "label":"Garden"});
        vec![
            json!({"kind":"note", "text":"x"}),
            json!({"kind":"checklist", "title":"x", "items":["x"]}),
            json!({"kind":"remind", "text":"x", "time_zone":"UTC"}),
            json!({"kind":"research", "topic":"x", "time_zone":"UTC"}),
            json!({"kind":"watch", "target":garden, "condition":"changed"}),
            json!({"kind":"plan", "objective":"x"}),
            json!({"kind":"execute", "objective":"x"}),
            json!({"kind":"correct", "target":memory, "text":"x"}),
            json!({"kind":"cancel", "target":garden}),
            json!({"kind":"cancel", "target":watch}),
            json!({"kind":"persona_patch", "fields":[
                {"field":"humor", "edit":{"kind":"inherit"}}]}),
            json!({"kind":"learning_wish", "wish":{"kind":"skip_conversation"}}),
            json!({"kind":"reflect", "text":"x", "time_zone":"UTC"}),
            json!({"kind":"briefing", "text":"x", "time_zone":"UTC"}),
            json!({"kind":"survey", "target":topic, "text":"x", "time_zone":"UTC"}),
        ]
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_is_translated() -> TestResult {
        for value in bodies() {
            let body = body(value)?;
            assert_ne!(kind(ENGLISH, &body), kind(JAPANESE, &body));
            assert_ne!(effect(ENGLISH, &body), effect(JAPANESE, &body));
        }
        let both = |word: &dyn Fn(UiLanguage) -> &'static str| {
            assert_ne!(word(ENGLISH), word(JAPANESE));
        };
        for value in [
            State::Pending,
            State::NeedsAnswer,
            State::Confirmed,
            State::Started,
            State::Applied,
            State::Failed,
            State::Uncertain,
            State::Dismissed,
            State::Retracted,
            State::Expired,
        ] {
            both(&|language| state(language, value));
        }
        for value in [
            Question::Time,
            Question::Source,
            Question::Schedule,
            Question::Target,
        ] {
            both(&|language| question(language, value));
        }
        for value in [
            Block::NotSupported,
            Block::NotEnrolled,
            Block::Paused,
            Block::Expired,
        ] {
            both(&|language| block(language, value));
        }
        for value in [Decision::Confirm, Decision::Dismiss, Decision::Retract] {
            both(&|language| decision(language, value));
            both(&|language| decide_now(language, value));
            both(&|language| consequence(language, value));
        }
        for value in [
            Condition::NeedsInput,
            Condition::Completed,
            Condition::Failed,
            Condition::Stale,
            Condition::Changed,
        ] {
            both(&|language| condition(language, value));
        }
        for value in [
            TargetKind::Schedule,
            TargetKind::Work,
            TargetKind::Session,
            TargetKind::Goal,
            TargetKind::Project,
            TargetKind::Memory,
            TargetKind::Note,
            TargetKind::Persona,
            TargetKind::Conversation,
            TargetKind::Watch,
            TargetKind::Topic,
        ] {
            both(&|language| target_kind(language, value));
        }
        for value in [
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
            Weekday::Saturday,
            Weekday::Sunday,
        ] {
            both(&|language| weekday(language, value));
        }
        both(&skip_text);
        both(&single_text);
        Ok(())
    }

    #[test]
    fn a_time_is_shown_in_the_zone_of_the_suggestion() -> TestResult {
        let at: Timestamp = "2026-01-03T08:00:00Z".parse()?;
        assert_eq!(when(at, "Europe/Berlin"), "2026-01-03 09:00 Europe/Berlin");
        assert_eq!(
            when(at, "Unknown/Place"),
            "2026-01-03T08:00:00Z (Unknown/Place)"
        );
        let weekly: Repeat = serde_json::from_value(json!({
            "rule":{"kind":"weekdays", "days":["monday", "friday"]},
            "end":{"kind":"until", "at":"2026-02-01T08:00:00Z"},
        }))?;
        assert_eq!(
            repeat(ENGLISH, &weekly, "Europe/Berlin"),
            "every week: Monday, Friday · until 2026-02-01 09:00 Europe/Berlin"
        );
        Ok(())
    }

    #[test]
    fn an_open_part_is_worded_as_open() -> TestResult {
        let text = |value| -> Result<String, serde_json::Error> {
            Ok(effect(ENGLISH, &body(value)?).join("\n"))
        };
        let remind = text(json!({"kind":"remind", "text":"x", "time_zone":"UTC"}))?;
        assert!(remind.contains("Time: still open") && !remind.contains("1970"));
        let research = text(json!({"kind":"research", "topic":"x", "time_zone":"UTC"}))?;
        assert!(research.contains("Web address: still open"));
        assert!(text(json!({"kind":"cancel"}))?.contains("Target: still open"));
        let watch = text(json!({"kind":"watch", "condition":"failed"}))?;
        assert!(watch.contains("Target: still open") && watch.contains("until removed"));
        assert!(text(json!({"kind":"execute", "objective":"x"}))?.contains("not named"));
        let briefing = text(json!({"kind":"briefing", "text":"x", "time_zone":"UTC"}))?;
        assert!(briefing.contains("Time: still open") && briefing.contains("Repeats: still open"));
        let survey = text(json!({"kind":"survey", "text":"x", "time_zone":"UTC"}))?;
        assert!(survey.contains("Target: still open") && survey.contains("Time: still open"));
        // Elsewhere a missing repetition only means once.
        let reflect = text(json!({"kind":"reflect", "text":"x", "time_zone":"UTC"}))?;
        assert!(reflect.contains("Time: still open") && !reflect.contains("Repeats"));
        Ok(())
    }

    #[test]
    fn a_target_is_shown_without_its_id() -> TestResult {
        for value in bodies() {
            let row = row(value)?;
            assert!(!effect(ENGLISH, &row.body).join("\n").contains("private"));
            assert!(!summary(ENGLISH, &row).contains("private"));
        }
        Ok(())
    }

    #[test]
    fn a_summary_is_one_short_line() -> TestResult {
        let long = "Water\nthe garden and the ünusual plants ".repeat(9);
        let shown = summary(
            ENGLISH,
            &row(
                json!({"kind":"remind", "text":long, "time_zone":"Europe/Berlin",
                "due_at":"2026-01-03T08:00:00Z"}),
            )?,
        );
        assert!(!shown.contains('\n') && shown.chars().count() <= SUMMARY_CHARS);
        assert!(shown.starts_with("Reminder · Water the garden"));
        assert!(shown.ends_with("2026-01-03 09:00 Europe/Berlin"));
        let zone = format!("{}/{}", "a".repeat(40), "b".repeat(50));
        let wide = summary(
            ENGLISH,
            &row(json!({"kind":"remind", "text":long, "time_zone":zone,
                "due_at":"2026-01-03T08:00:00Z"}))?,
        );
        assert!(wide.chars().count() <= SUMMARY_CHARS);
        assert_eq!(
            summary(ENGLISH, &row(json!({"kind":"cancel"}))?),
            "End an entry · Target: still open"
        );
        Ok(())
    }
}
