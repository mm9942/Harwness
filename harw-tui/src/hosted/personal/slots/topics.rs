//! Topics the assistant researches. A draft is plain data that travels inside
//! the offered commands. It carries no right, and only the driver turns it
//! into a change that the host previews first.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_TOPIC_GAPS, ASSISTANT_TOPIC_HYPOTHESES, ASSISTANT_TOPIC_QUESTIONS,
    ASSISTANT_TOPIC_STOPPING, AssistantEvidenceStance, AssistantEvidenceState, AssistantHypothesis,
    AssistantHypothesisActor, AssistantHypothesisStatus, AssistantTopic, AssistantTopicChange,
    AssistantTopicHypothesis, AssistantTopicState, AssistantTopicsAction,
};
use harw_types::WorkId;
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use zeroize::Zeroizing;

const TITLE_BYTES: usize = 256;
const BODY_BYTES: usize = 2_048;
const LINE_BYTES: usize = 512;
const REASON_BYTES: usize = 256;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// One read. An empty review reads the current release first.
    Read {
        action: Box<AssistantTopicsAction>,
        review: String,
    },
    /// A draft stays local. With `check` the driver asks for a preview of it.
    Form {
        form: Box<Form>,
        review: String,
        check: bool,
    },
    Preview {
        change: Box<AssistantTopicChange>,
        /// Names of the changed parts. Without them the driver reads the topic.
        about: Option<String>,
        review: String,
    },
    /// Sends exactly the previewed change once.
    Apply {
        change: Box<AssistantTopicChange>,
        about: Option<String>,
        /// Draft of this change, to return to if the host refuses it.
        form: Option<Box<Form>>,
        approval: String,
        until: Timestamp,
        review: String,
    },
    /// Finished checks of this device. They have their own release, so
    /// `checks` is never the review of a topic page.
    Checks {
        topic: Option<Box<AssistantTopic>>,
        offset: u16,
        checks: Option<String>,
        review: String,
    },
    Runs {
        topic: Option<Box<AssistantTopic>>,
        schedule: String,
        after: Option<WorkId>,
        checks: Option<String>,
        review: String,
    },
    /// Local choice of what one finished run speaks for or against.
    Attach {
        topic: Box<AssistantTopic>,
        schedule: String,
        run: WorkId,
        source: String,
        review: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_topics.title", "Research topics")
}

#[derive(Clone)]
pub struct HypothesisDraft {
    /// None for a new hypothesis. The driver names it.
    pub id: Option<String>,
    pub statement: String,
}

/// The whole text of one topic. Untouched values stay exactly as loaded.
#[derive(Clone, Default)]
pub struct TopicForm {
    /// None for a new topic. The driver names it.
    pub id: Option<String>,
    pub expected: u64,
    /// Title of the loaded topic.
    pub name: String,
    pub title: String,
    pub objective: String,
    pub questions: Vec<String>,
    pub hypotheses: Vec<HypothesisDraft>,
    pub baseline: Option<String>,
    pub gaps: Vec<String>,
    pub next_review_at: Option<Timestamp>,
    pub stopping: Vec<String>,
    /// Every loaded hypothesis, also those this draft removes.
    pub original: Vec<AssistantTopicHypothesis>,
    /// Loaded hypotheses that the host does not let go.
    pub fixed: Vec<String>,
}

impl TopicForm {
    #[must_use]
    pub fn edit(topic: &AssistantTopic) -> Self {
        let original: Vec<_> = topic
            .hypotheses
            .iter()
            .map(|row| AssistantTopicHypothesis {
                id: row.id.clone(),
                statement: row.statement.clone(),
            })
            .collect();
        Self {
            id: Some(topic.row.id.clone()),
            expected: topic.row.revision,
            name: topic.row.title.clone(),
            title: topic.row.title.clone(),
            objective: topic.objective.clone(),
            questions: topic.questions.clone(),
            hypotheses: original
                .iter()
                .map(|row| HypothesisDraft {
                    id: Some(row.id.clone()),
                    statement: row.statement.clone(),
                })
                .collect(),
            baseline: topic.baseline.clone(),
            gaps: topic.gaps.clone(),
            next_review_at: topic.row.next_review_at,
            stopping: topic.stopping.clone(),
            original,
            fixed: topic
                .hypotheses
                .iter()
                .filter(|row| settled(row))
                .map(|row| row.id.clone())
                .collect(),
        }
    }

    #[must_use]
    pub fn complete(&self) -> bool {
        !self.title.is_empty() && !self.objective.is_empty()
    }

    #[must_use]
    pub fn may_add(&self) -> bool {
        self.hypotheses.len() < ASSISTANT_TOPIC_HYPOTHESES
    }

    #[must_use]
    pub fn removable(&self, index: usize) -> bool {
        self.hypotheses
            .get(index)
            .is_some_and(|row| row.id.as_ref().is_none_or(|id| !self.fixed.contains(id)))
    }

    #[must_use]
    pub fn without(&self, index: usize) -> Option<Self> {
        if !self.removable(index) {
            return None;
        }
        let mut form = self.clone();
        form.hypotheses.remove(index);
        Some(form)
    }

    /// Loaded hypotheses that saving this draft removes.
    pub fn removed(&self) -> impl Iterator<Item = &AssistantTopicHypothesis> {
        self.original.iter().filter(move |row| {
            !self
                .hypotheses
                .iter()
                .any(|kept| kept.id.as_ref() == Some(&row.id))
        })
    }
}

/// The host keeps a hypothesis with a decision, a proposal or evidence.
fn settled(row: &AssistantHypothesis) -> bool {
    row.reason.is_some()
        || !row.history.is_empty()
        || row.proposal.is_some()
        || row.supporting > 0
        || row.opposing > 0
}

/// The owner's own conclusion about one hypothesis.
#[derive(Clone)]
pub struct ReviewForm {
    pub topic: String,
    pub expected: u64,
    /// Title of the topic.
    pub name: String,
    pub hypothesis: String,
    pub statement: String,
    pub status: AssistantHypothesisStatus,
    pub reason: String,
}

#[derive(Clone)]
pub enum Form {
    Topic(TopicForm),
    Review(ReviewForm),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Field {
    Title,
    Objective,
    Questions,
    /// One entry by position. Its ID stays.
    Hypothesis(usize),
    AddHypothesis,
    Baseline,
    Gaps,
    NextReview,
    Stopping,
    Reason,
}

impl Field {
    const fn multiline(self) -> bool {
        matches!(
            self,
            Self::Objective | Self::Questions | Self::Baseline | Self::Gaps | Self::Stopping
        )
    }
}

/// One entry per line.
fn lines(draft: &str, most: usize) -> Option<Vec<String>> {
    let rows: Vec<_> = draft
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (rows.len() <= most && rows.iter().all(|row| single(row, LINE_BYTES).is_some())).then_some(rows)
}

fn single(draft: &str, bytes: usize) -> Option<String> {
    let text = draft.trim();
    (!text.is_empty() && text.len() <= bytes && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn body(draft: &str) -> Option<String> {
    let text = draft.trim();
    (!text.is_empty() && text.len() <= BODY_BYTES).then(|| text.to_owned())
}

/// The local calendar day, as the owner reads and writes it.
#[must_use]
pub fn day(at: Timestamp) -> String {
    at.to_zoned(TimeZone::system()).date().to_string()
}

/// Start of a local day in the form YYYY-MM-DD.
fn start_of(line: &str) -> Option<Timestamp> {
    let date = line
        .parse::<Date>()
        .ok()
        .filter(|date| date.year() >= 1 && date.to_string() == line)?;
    let start = date.to_zoned(TimeZone::system()).ok()?;
    Some(start.timestamp())
}

impl Form {
    #[must_use]
    pub fn value(&self, field: Field) -> String {
        match (self, field) {
            (Self::Topic(form), Field::Title) => form.title.clone(),
            (Self::Topic(form), Field::Objective) => form.objective.clone(),
            (Self::Topic(form), Field::Questions) => form.questions.join("\n"),
            (Self::Topic(form), Field::Hypothesis(index)) => form
                .hypotheses
                .get(index)
                .map(|row| row.statement.clone())
                .unwrap_or_default(),
            (Self::Topic(form), Field::Baseline) => form.baseline.clone().unwrap_or_default(),
            (Self::Topic(form), Field::Gaps) => form.gaps.join("\n"),
            (Self::Topic(form), Field::NextReview) => {
                form.next_review_at.map(day).unwrap_or_default()
            }
            (Self::Topic(form), Field::Stopping) => form.stopping.join("\n"),
            (Self::Review(form), Field::Reason) => form.reason.clone(),
            (Self::Topic(_), Field::AddHypothesis | Field::Reason) | (Self::Review(_), _) => {
                String::new()
            }
        }
    }

    /// None keeps the editor open, so nothing the owner wrote is lost.
    #[must_use]
    pub fn with(&self, field: Field, draft: &str) -> Option<Self> {
        // An untouched value keeps its exact text and its exact time.
        if field != Field::AddHypothesis && draft == self.value(field) {
            return Some(self.clone());
        }
        let empty = draft.trim().is_empty();
        let mut next = self.clone();
        match (&mut next, field) {
            (Self::Topic(form), Field::Title) => form.title = single(draft, TITLE_BYTES)?,
            (Self::Topic(form), Field::Objective) => form.objective = body(draft)?,
            (Self::Topic(form), Field::Questions) => {
                form.questions = lines(draft, ASSISTANT_TOPIC_QUESTIONS)?;
            }
            (Self::Topic(form), Field::Hypothesis(index)) => {
                form.hypotheses.get_mut(index)?.statement = single(draft, LINE_BYTES)?;
            }
            (Self::Topic(form), Field::AddHypothesis) => {
                if !form.may_add() {
                    return None;
                }
                form.hypotheses.push(HypothesisDraft {
                    id: None,
                    statement: single(draft, LINE_BYTES)?,
                });
            }
            (Self::Topic(form), Field::Baseline) => {
                form.baseline = if empty { None } else { Some(body(draft)?) };
            }
            (Self::Topic(form), Field::Gaps) => form.gaps = lines(draft, ASSISTANT_TOPIC_GAPS)?,
            (Self::Topic(form), Field::NextReview) => {
                form.next_review_at = if empty {
                    None
                } else {
                    Some(start_of(draft.trim())?)
                };
            }
            (Self::Topic(form), Field::Stopping) => {
                form.stopping = lines(draft, ASSISTANT_TOPIC_STOPPING)?;
            }
            (Self::Review(form), Field::Reason) => form.reason = single(draft, REASON_BYTES)?,
            (Self::Topic(_), Field::Reason) | (Self::Review(_), _) => return None,
        }
        Some(next)
    }
}

/// Editor for one value of a draft.
#[derive(Clone)]
pub struct Input {
    form: Box<Form>,
    field: Field,
    review: String,
}

impl Input {
    #[must_use]
    pub fn new(form: Form, field: Field, review: String) -> Self {
        Self {
            form: Box::new(form),
            field,
            review,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        if self.field.multiline() {
            tr(
                "uia_topics.input_lines",
                "Enter Keep in the draft · Ctrl+J New line",
            )
        } else {
            tr(
                "uia_topics.input_line",
                "Single line · Enter Keep in the draft",
            )
        }
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match self.field {
            Field::Title => TITLE_BYTES,
            Field::Objective | Field::Baseline => BODY_BYTES,
            Field::Questions => ASSISTANT_TOPIC_QUESTIONS * (LINE_BYTES + 1),
            Field::Hypothesis(_) | Field::AddHypothesis => LINE_BYTES,
            Field::Gaps => ASSISTANT_TOPIC_GAPS * (LINE_BYTES + 1),
            Field::NextReview => 32,
            Field::Stopping => ASSISTANT_TOPIC_STOPPING * (LINE_BYTES + 1),
            Field::Reason => REASON_BYTES,
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(self.form.value(self.field));
        let (key, english) = field_text(self.field);
        format!("{}\n{}", tr(key, english), hint(self.field))
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let form = self.form.with(self.field, draft)?;
        Some(Command::Domain(Domain::Topics(Action::Form {
            form: Box::new(form),
            review: self.review.clone(),
            check: false,
        })))
    }
}

#[must_use]
pub fn field(language: UiLanguage, field: Field) -> &'static str {
    let (key, english) = field_text(field);
    tr_for(language, key, english)
}

const fn field_text(field: Field) -> (&'static str, &'static str) {
    match field {
        Field::Title => ("uia_topics.field_title", "Title"),
        Field::Objective => ("uia_topics.field_objective", "Goal"),
        Field::Questions => ("uia_topics.field_questions", "Questions"),
        Field::Hypothesis(_) => ("uia_topics.field_hypothesis", "Hypothesis"),
        Field::AddHypothesis => ("uia_topics.field_add", "New hypothesis"),
        Field::Baseline => ("uia_topics.field_baseline", "Starting point"),
        Field::Gaps => ("uia_topics.field_gaps", "Open gaps"),
        Field::NextReview => ("uia_topics.field_next_review", "Next review"),
        Field::Stopping => ("uia_topics.field_stopping", "When to stop"),
        Field::Reason => ("uia_topics.field_reason", "Your reason"),
    }
}

fn hint(field: Field) -> &'static str {
    let (key, english) = match field {
        Field::Title => ("uia_topics.hint_title", "Up to 256 bytes"),
        Field::Objective => (
            "uia_topics.hint_objective",
            "What do you want to find out? Up to 2,048 bytes.",
        ),
        Field::Questions | Field::Gaps | Field::Stopping => (
            "uia_topics.hint_lines",
            "One entry per line, up to 8, each with up to 512 bytes. An empty text removes all entries.",
        ),
        Field::Hypothesis(_) => (
            "uia_topics.hint_hypothesis",
            "Up to 512 bytes. A changed wording keeps the status and the evidence. Add a new hypothesis for another statement.",
        ),
        Field::AddHypothesis => ("uia_topics.hint_add", "One statement of up to 512 bytes"),
        Field::Baseline => (
            "uia_topics.hint_baseline",
            "What is known so far? Up to 2,048 bytes. An empty text removes it.",
        ),
        Field::NextReview => (
            "uia_topics.hint_next_review",
            "Day as YYYY-MM-DD. An empty entry removes it. The date schedules nothing.",
        ),
        Field::Reason => (
            "uia_topics.hint_reason",
            "Required, up to 256 bytes. Your reason is saved with the status.",
        ),
    };
    tr(key, english)
}

#[must_use]
pub fn state(language: UiLanguage, state: AssistantTopicState) -> &'static str {
    let (key, english) = match state {
        AssistantTopicState::Active => ("uia_topics.state_active", "Active"),
        AssistantTopicState::Paused => ("uia_topics.state_paused", "Paused"),
        AssistantTopicState::Closed => ("uia_topics.state_closed", "Closed"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn status(language: UiLanguage, status: AssistantHypothesisStatus) -> &'static str {
    let (key, english) = match status {
        AssistantHypothesisStatus::Open => ("uia_topics.status_open", "Open"),
        AssistantHypothesisStatus::Supported => ("uia_topics.status_supported", "Supported"),
        AssistantHypothesisStatus::Weakened => ("uia_topics.status_weakened", "Weakened"),
        AssistantHypothesisStatus::Rejected => ("uia_topics.status_rejected", "Rejected"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn stance(language: UiLanguage, stance: AssistantEvidenceStance) -> &'static str {
    let (key, english) = match stance {
        AssistantEvidenceStance::For => ("uia_topics.stance_for", "Speaks for"),
        AssistantEvidenceStance::Against => ("uia_topics.stance_against", "Speaks against"),
    };
    tr_for(language, key, english)
}

/// Withdrawn and expired evidence always says that it proves nothing.
#[must_use]
pub fn evidence_state(language: UiLanguage, state: AssistantEvidenceState) -> &'static str {
    let (key, english) = match state {
        AssistantEvidenceState::Available => ("uia_topics.evidence_available", "Available"),
        AssistantEvidenceState::Withdrawn => (
            "uia_topics.evidence_withdrawn",
            "Withdrawn. It no longer supports a conclusion.",
        ),
        AssistantEvidenceState::Expired => (
            "uia_topics.evidence_expired",
            "Expired. It no longer supports a conclusion.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn actor(language: UiLanguage, actor: AssistantHypothesisActor) -> &'static str {
    let (key, english) = match actor {
        AssistantHypothesisActor::Owner => ("uia_topics.actor_owner", "You"),
        AssistantHypothesisActor::Assistant => ("uia_topics.actor_assistant", "Assistant"),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn topic() -> TestResult<AssistantTopic> {
        Ok(serde_json::from_value(json!({
            "row": {
                "id": "topic-1", "revision": 4, "title": "Routes", "state": "active",
                "updated_at": "2026-01-02T00:00:00Z",
                "next_review_at": "2026-02-03T04:05:06.789Z",
                "questions": 1, "hypotheses": 2, "evidence": 1, "needs_review": false
            },
            "objective": "Compare both routes",
            "questions": ["Which one is cheaper?"],
            "hypotheses": [
                {"id": "h1", "statement": "North is cheaper", "status": "open",
                 "supporting": 1, "opposing": 0, "unavailable": 0, "needs_review": true},
                {"id": "h2", "statement": "South is faster", "status": "open",
                 "supporting": 0, "opposing": 0, "unavailable": 0, "needs_review": false}
            ]
        }))?)
    }

    fn review() -> Form {
        Form::Review(ReviewForm {
            topic: "topic-1".into(),
            expected: 4,
            name: "Routes".into(),
            hypothesis: "h1".into(),
            statement: "North is cheaper".into(),
            status: AssistantHypothesisStatus::Supported,
            reason: String::new(),
        })
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_of_the_host_is_translated() {
        use AssistantHypothesisStatus as Status;
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend(
                [
                    AssistantTopicState::Active,
                    AssistantTopicState::Paused,
                    AssistantTopicState::Closed,
                ]
                .map(|item| state(language, item)),
            );
            words.extend(
                [
                    Status::Open,
                    Status::Supported,
                    Status::Weakened,
                    Status::Rejected,
                ]
                .map(|item| status(language, item)),
            );
            words.extend(
                [
                    AssistantEvidenceStance::For,
                    AssistantEvidenceStance::Against,
                ]
                .map(|item| stance(language, item)),
            );
            words.extend(
                [
                    AssistantEvidenceState::Available,
                    AssistantEvidenceState::Withdrawn,
                    AssistantEvidenceState::Expired,
                ]
                .map(|item| evidence_state(language, item)),
            );
            words.extend(
                [
                    AssistantHypothesisActor::Owner,
                    AssistantHypothesisActor::Assistant,
                ]
                .map(|item| actor(language, item)),
            );
            words
        };
        let english = words(UiLanguage::English);
        for (index, word) in english.iter().enumerate() {
            assert!(!english[..index].contains(word), "{word}");
        }
        for language in [UiLanguage::German, UiLanguage::Japanese] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
    }

    #[test]
    fn an_untouched_review_date_keeps_its_exact_time() -> TestResult {
        let topic = topic()?;
        let form = Form::Topic(TopicForm::edit(&topic));
        let shown = form.value(Field::NextReview);
        let same = form.with(Field::NextReview, &shown).ok_or("same")?;
        let Form::Topic(same) = same else {
            return Err("other form".into());
        };
        assert_eq!(same.next_review_at, topic.row.next_review_at);
        let moved = form.with(Field::NextReview, "2026-03-04").ok_or("moved")?;
        assert_eq!(moved.value(Field::NextReview), "2026-03-04");
        let emptied = form.with(Field::NextReview, " ").ok_or("empty")?;
        assert!(matches!(emptied, Form::Topic(form) if form.next_review_at.is_none()));
        for wrong in ["2026-02-30", "3.4.2026", "2026-03-04T01:00:00"] {
            assert!(form.with(Field::NextReview, wrong).is_none(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn a_hypothesis_keeps_its_id_and_a_supported_one_stays() -> TestResult {
        let form = TopicForm::edit(&topic()?);
        // The first one has evidence, so the host would refuse to drop it.
        assert!(form.without(0).is_none() && !form.removable(9));
        let shorter = form.without(1).ok_or("removable")?;
        assert!(shorter.removed().map(|row| row.id.as_str()).eq(["h2"]));
        let added = Form::Topic(shorter)
            .with(Field::AddHypothesis, "South is faster")
            .and_then(|form| form.with(Field::Hypothesis(0), "North costs less"))
            .ok_or("edited")?;
        let Form::Topic(added) = added else {
            return Err("other form".into());
        };
        assert_eq!(added.hypotheses[0].id.as_deref(), Some("h1"));
        assert_eq!(added.hypotheses[0].statement, "North costs less");
        // Equal words do not bring a removed hypothesis back.
        assert!(added.hypotheses[1].id.is_none());
        assert!(added.removed().map(|row| row.id.as_str()).eq(["h2"]));
        assert!(form.removed().next().is_none());
        Ok(())
    }

    #[test]
    fn texts_beyond_the_limits_of_the_host_stay_in_the_editor() -> TestResult {
        let form = Form::Topic(TopicForm::edit(&topic()?));
        let nine: Vec<_> = (0..9).map(|index| format!("question {index}")).collect();
        assert!(form.with(Field::Questions, &nine.join("\n")).is_none());
        let eight = form
            .with(Field::Questions, &nine[..8].join("\n"))
            .ok_or("eight")?;
        assert_eq!(eight.value(Field::Questions), nine[..8].join("\n"));
        assert!(form.with(Field::Gaps, &"x".repeat(513)).is_none());
        assert!(form.with(Field::Title, "").is_none());
        assert!(form.with(Field::Title, "two\nlines").is_none());
        assert!(form.with(Field::Hypothesis(0), " ").is_none());
        assert!(form.with(Field::Reason, "not here").is_none());
        assert!(review().with(Field::Reason, &"x".repeat(257)).is_none());
        let cleared = form.with(Field::Questions, "").ok_or("cleared")?;
        assert!(matches!(cleared, Form::Topic(form) if form.questions.is_empty()));
        Ok(())
    }

    #[test]
    fn an_editor_only_returns_to_the_draft() -> TestResult {
        let edit = Form::Topic(TopicForm::edit(&topic()?));
        for (form, field, draft) in [
            (edit.clone(), Field::Objective, "Compare\nall routes"),
            (edit, Field::Stopping, "Both prices are known"),
            (Form::Topic(TopicForm::default()), Field::Title, "Routes"),
            (review(), Field::Reason, "Two sources agree"),
        ] {
            let input = Input::new(form, field, "review".into());
            assert!(draft.len() <= input.limit());
            assert!(matches!(
                input.finish(draft),
                Some(Command::Domain(Domain::Topics(Action::Form {
                    form,
                    review,
                    check: false,
                }))) if review == "review" && form.value(field) == draft
            ));
        }
        Ok(())
    }
}
