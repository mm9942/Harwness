//! Topics the assistant researches. Every page is one host read. A draft is
//! plain local data, and only a host preview makes one change confirmable.
//! A topic grants no network access and starts nothing. Nothing is sent
//! twice, and page texts, sources and proposals stay unverified data.

use std::{
    io::{IsTerminal as _, Read as _},
    num::NonZeroU64,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            topics::{
                Action, Field, Form, Input, ReviewForm, TopicForm, actor, day, evidence_state,
                field, stance, state, status, title,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::WorkId;
use harwness_sdk::{
    AssistantAutomationAction as Checks, AssistantAutomationKind, AssistantAutomationReply,
    AssistantAutomationRequest, AssistantAutomationResult as ChecksOutcome, AssistantAutomationRow,
    AssistantEvidenceStance as Stance, AssistantEvidenceState, AssistantHypothesis,
    AssistantHypothesisStatus as Status, AssistantRunOutcome, AssistantRunRow,
    AssistantTopic as Topic, AssistantTopicChange as Change, AssistantTopicContent as Content,
    AssistantTopicEdit as Edit, AssistantTopicEvidence, AssistantTopicHypothesis as Hypothesis,
    AssistantTopicRow, AssistantTopicState as TopicState, AssistantTopicsAction as Call,
    AssistantTopicsReply as Reply, AssistantTopicsRequest, AssistantTopicsResult as Outcome,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// Binds the pages of the topics.
const TOPICS: &str = "harw.cli.personal.topics.v1";
/// Binds the pages of the finished checks, which have their own release.
const CHECKS: &str = "harw.cli.personal.topics.checks.v1";
/// Host data is shown no longer than this, whatever the grant allows.
const PAGE_TIME: Duration = Duration::from_secs(90);
const CONTENT_BYTES: usize = 32 * 1_024;
const CONTENT_ERROR: &str =
    "Erwartet den vollständigen Inhalt des Themas als JSON über stdin mit höchstens 32768 Bytes.";

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && !chat.topics.refused,
    menu: true,
    run,
    ..Slot::HIDDEN
};

#[derive(Default)]
pub(in super::super) struct State {
    /// The host has refused the function for this selection.
    refused: bool,
}

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.topics(action))
}

/// Liest Recherchethemen und ändert sie nach Vorschau. Ein Thema gibt keinen
/// Netzzugriff frei und startet nichts.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Listet die Themen.
    List {
        /// Zeigt auch geschlossene Themen.
        #[arg(long)]
        closed: bool,
        #[arg(long, requires = "review")]
        offset: Option<u16>,
        /// Prüfwert der gezeigten Seite.
        #[arg(long)]
        review: Option<String>,
    },
    /// Zeigt ein Thema mit Hypothesen, Vorschlägen und früheren Ständen.
    Show {
        #[arg(long)]
        id: String,
    },
    /// Listet die Belege eines Themas.
    Evidence {
        #[arg(long)]
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: u16,
    },
    /// Speichert den vollständigen Inhalt aus stdin (JSON) nach Vorschau.
    /// Was darin fehlt, wird entfernt.
    Save {
        /// Ohne Angabe entsteht ein neues Thema.
        #[arg(long, requires = "expected")]
        id: Option<String>,
        /// Gezeigte Revision, 0 für ein neues Thema.
        #[arg(long, requires = "id")]
        expected: Option<u64>,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Entscheidet mit eigener Begründung über eine Hypothese.
    Review {
        #[command(flatten)]
        shown: Shown,
        #[arg(long)]
        hypothesis: String,
        #[arg(long, value_enum)]
        status: StatusChoice,
        /// Höchstens 256 Bytes in einer Zeile.
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Pausiert, schließt oder öffnet ein Thema.
    State {
        #[command(flatten)]
        shown: Shown,
        #[arg(long, value_enum)]
        state: StateChoice,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Hängt eine fertige Prüfung als Beleg an. Es startet keine neue.
    AddEvidence {
        #[command(flatten)]
        shown: Shown,
        #[arg(long)]
        schedule: String,
        #[arg(long)]
        run: String,
        /// Ohne Angabe gehört der Beleg nur zum Thema.
        #[arg(long, requires = "stance")]
        hypothesis: Option<String>,
        #[arg(long, value_enum, requires = "hypothesis")]
        stance: Option<StanceChoice>,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Listet die Rechercheprüfungen dieses Geräts.
    Checks {
        #[arg(long, default_value_t = 0)]
        offset: u16,
    },
    /// Listet verwendbare fertige Ergebnisse einer Prüfung.
    Runs {
        #[arg(long)]
        schedule: String,
        /// Letztes Ergebnis der vorigen Seite.
        #[arg(long)]
        after: Option<String>,
    },
}

#[derive(Debug, Args)]
struct Shown {
    #[arg(long)]
    id: String,
    /// Gezeigte Revision des Themas.
    #[arg(long)]
    expected: u64,
}

#[derive(Debug, Args)]
struct Confirmation {
    /// Prüfwert der gezeigten Seite.
    #[arg(long)]
    review: String,
    /// Freigabe aus der unveränderten Vorschau.
    #[arg(long, requires = "until")]
    confirm: Option<String>,
    /// Ende dieser Freigabe.
    #[arg(long, requires = "confirm")]
    until: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StatusChoice {
    Open,
    Supported,
    Weakened,
    Rejected,
}

impl From<StatusChoice> for Status {
    fn from(choice: StatusChoice) -> Self {
        match choice {
            StatusChoice::Open => Self::Open,
            StatusChoice::Supported => Self::Supported,
            StatusChoice::Weakened => Self::Weakened,
            StatusChoice::Rejected => Self::Rejected,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StateChoice {
    Active,
    Paused,
    Closed,
}

impl From<StateChoice> for TopicState {
    fn from(choice: StateChoice) -> Self {
        match choice {
            StateChoice::Active => Self::Active,
            StateChoice::Paused => Self::Paused,
            StateChoice::Closed => Self::Closed,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StanceChoice {
    For,
    Against,
}

impl From<StanceChoice> for Stance {
    fn from(choice: StanceChoice) -> Self {
        match choice {
            StanceChoice::For => Self::For,
            StanceChoice::Against => Self::Against,
        }
    }
}

impl Confirmation {
    fn action(self, change: Change) -> Action {
        let change = Box::new(change);
        match (self.confirm, self.until) {
            (Some(approval), Some(until)) => Action::Apply {
                change,
                about: None,
                form: None,
                approval,
                until,
                review: self.review,
            },
            _ => Action::Preview {
                change,
                about: None,
                review: self.review,
            },
        }
    }
}

impl Shown {
    fn change(self, edit: Edit) -> Change {
        Change {
            id: self.id,
            expected: self.expected,
            edit,
        }
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Operation::List {
                closed,
                offset,
                review,
            } => read(
                Call::Page {
                    offset: offset.unwrap_or(0),
                    closed,
                },
                review.unwrap_or_default(),
            ),
            Operation::Show { id } => read(Call::Get { id }, String::new()),
            Operation::Evidence { id, offset } => {
                read(Call::Evidence { id, offset }, String::new())
            }
            Operation::Save {
                id,
                expected,
                confirmation,
            } => {
                let stdin = std::io::stdin();
                if stdin.is_terminal() {
                    return Err(CONTENT_ERROR.into());
                }
                save(id, expected, content(stdin.lock())?, confirmation)?
            }
            Operation::Review {
                shown,
                hypothesis,
                status,
                reason,
                confirmation,
            } => confirmation.action(shown.change(Edit::ReviewHypothesis {
                hypothesis,
                status: status.into(),
                reason,
            })),
            Operation::State {
                shown,
                state,
                confirmation,
            } => confirmation.action(shown.change(Edit::SetState {
                state: state.into(),
            })),
            Operation::AddEvidence {
                shown,
                schedule,
                run,
                hypothesis,
                stance,
                confirmation,
            } => confirmation.action(shown.change(Edit::AddEvidence {
                hypothesis,
                stance: stance.map(Into::into),
                schedule,
                run: WorkId::try_from_str(run).map_err(|_| CHANGED)?,
            })),
            Operation::Checks { offset } => Action::Checks {
                topic: None,
                offset,
                checks: None,
                review: String::new(),
            },
            Operation::Runs { schedule, after } => Action::Runs {
                topic: None,
                schedule,
                after: after
                    .map(WorkId::try_from_str)
                    .transpose()
                    .map_err(|_| CHANGED)?,
                checks: None,
                review: String::new(),
            },
        })
    }
}

fn read(action: Call, review: String) -> Action {
    Action::Read {
        action: Box::new(action),
        review,
    }
}

fn content(input: impl std::io::Read) -> Result<Content, String> {
    let mut text = Zeroizing::new(Vec::new());
    input
        .take((CONTENT_BYTES + 1) as u64)
        .read_to_end(&mut text)
        .map_err(|_| CONTENT_ERROR)?;
    if text.len() > CONTENT_BYTES {
        return Err(CONTENT_ERROR.into());
    }
    serde_json::from_slice(&text).map_err(|_| CONTENT_ERROR.into())
}

fn save(
    id: Option<String>,
    expected: Option<u64>,
    content: Content,
    confirmation: Confirmation,
) -> Result<Action, String> {
    let id = match id {
        Some(id) => id,
        None => topic_id(&content)?,
    };
    Ok(confirmation.action(Change {
        id,
        expected: expected.unwrap_or(0),
        edit: Edit::Save {
            content: Box::new(content),
        },
    }))
}

/// The same new text always names the same topic, so the host can tell a
/// repeated request from another one.
fn topic_id(content: &Content) -> Result<String, String> {
    let digest = digest(&("harw.cli.personal.topics.topic.v1", content))?;
    Ok(format!("topic-{}", &digest[..32]))
}

/// A new hypothesis never takes the ID of a loaded one, also not of one that
/// the draft removes. It would inherit a foreign status and evidence.
fn hypothesis_id(
    form: &TopicForm,
    topic: &str,
    statement: &str,
    position: usize,
    taken: &[String],
) -> Result<String, String> {
    let known: Vec<_> = form.original.iter().map(|row| row.id.as_str()).collect();
    for round in 0..=u8::MAX {
        let digest = digest(&(
            "harw.cli.personal.topics.hypothesis.v1",
            topic,
            form.expected,
            &known,
            statement,
            position,
            round,
        ))?;
        let id = format!("h-{}", &digest[..32]);
        if !known.contains(&id.as_str()) && !taken.contains(&id) {
            return Ok(id);
        }
    }
    Err(CHANGED.into())
}

/// The text of a draft. New hypotheses still have an empty ID.
fn text_of(form: &TopicForm) -> Content {
    Content {
        title: form.title.clone(),
        objective: form.objective.clone(),
        questions: form.questions.clone(),
        hypotheses: form
            .hypotheses
            .iter()
            .map(|row| Hypothesis {
                id: row.id.clone().unwrap_or_default(),
                statement: row.statement.clone(),
            })
            .collect(),
        baseline: form.baseline.clone(),
        gaps: form.gaps.clone(),
        next_review_at: form.next_review_at,
        stopping: form.stopping.clone(),
    }
}

/// None while a required text is missing.
fn change(form: &Form) -> Result<Option<Change>, String> {
    Ok(match form {
        Form::Topic(form) => {
            if !form.complete() {
                return Ok(None);
            }
            let mut content = text_of(form);
            let id = match &form.id {
                Some(id) => id.clone(),
                None => topic_id(&content)?,
            };
            let mut taken: Vec<_> = content.hypotheses.iter().map(|row| row.id.clone()).collect();
            for (position, row) in content.hypotheses.iter_mut().enumerate() {
                if row.id.is_empty() {
                    row.id = hypothesis_id(form, &id, &row.statement, position, &taken)?;
                    taken.push(row.id.clone());
                }
            }
            Some(Change {
                id,
                expected: form.expected,
                edit: Edit::Save {
                    content: Box::new(content),
                },
            })
        }
        Form::Review(form) => (!form.reason.is_empty()).then(|| Change {
            id: form.topic.clone(),
            expected: form.expected,
            edit: Edit::ReviewHypothesis {
                hypothesis: form.hypothesis.clone(),
                status: form.status,
                reason: form.reason.clone(),
            },
        }),
    })
}

enum Refusal {
    /// The function is not installed for this device.
    NotOffered,
    /// The owner has not released it.
    NotShared,
    /// The release of the shown page is no longer the current one.
    Changed,
}

enum Answer {
    /// The reply, the end of its page and the token of the next page.
    Reply(Box<Reply>, Instant, String),
    Refused(Refusal),
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing release. If the call named the
/// release of a page, there may be a newer one, which only a new read can tell.
fn refusal(error: &SdkError, bound: bool) -> Option<Refusal> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Refusal::NotOffered)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(if bound {
            Refusal::Changed
        } else {
            Refusal::NotShared
        }),
        _ => None,
    }
}

/// Binds a page and its rows to the exact selection, grant and release. The
/// domain keeps the releases of topics and checks apart.
fn token(
    domain: &str,
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(domain, binding, selection, grant, sharing))?;
    Ok(format!("{sharing}.{digest}"))
}

/// The release of the page that this token came from.
fn reviewed(
    domain: &str,
    review: &str,
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
) -> Result<NonZeroU64, String> {
    let sharing = review
        .split_once('.')
        .and_then(|(sharing, _)| sharing.parse().ok())
        .ok_or(CHANGED)?;
    if token(domain, binding, selection, grant, sharing)? != review {
        return Err(CHANGED.into());
    }
    Ok(sharing)
}

/// One answer as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

/// What every row of one page needs.
struct Context<'a> {
    language: UiLanguage,
    review: &'a str,
    writable: bool,
}

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::Topics(action)),
        confirmation: None,
    }
}

/// Keeps every line of a foreign text under its heading.
fn indented(rows: &mut Vec<String>, text: &str) {
    rows.extend(text.lines().map(|line| format!("  {line}")));
}

/// One shell word that keeps the exact text.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The wire word of a plain value, which is also its CLI word.
fn word(value: impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        _ => String::new(),
    }
}

/// The CLI call that previews this change. The text of a topic comes from
/// stdin again and is not part of it.
fn command(change: &Change, review: &str) -> String {
    let (name, rest) = match &change.edit {
        Edit::Save { .. } => ("save", String::new()),
        Edit::AddEvidence {
            hypothesis,
            stance,
            schedule,
            run,
        } => {
            let side = match (hypothesis, stance) {
                (Some(hypothesis), Some(stance)) => format!(
                    " --hypothesis {} --stance {}",
                    quoted(hypothesis),
                    word(stance)
                ),
                _ => String::new(),
            };
            let rest = format!(
                " --schedule {} --run {}{side}",
                quoted(schedule),
                quoted(run.as_str())
            );
            ("add-evidence", rest)
        }
        Edit::ReviewHypothesis {
            hypothesis,
            status,
            reason,
        } => (
            "review",
            // The equals sign allows a reason that starts with a hyphen.
            format!(
                " --hypothesis {} --status {} --reason={}",
                quoted(hypothesis),
                word(status),
                quoted(reason)
            ),
        ),
        Edit::SetState { state } => ("state", format!(" --state {}", word(state))),
    };
    format!(
        "topics {name} --id {} --expected {}{rest} --review {review}",
        quoted(&change.id),
        change.expected
    )
}

impl Context<'_> {
    fn text(&self, key: &str, english: &'static str) -> &'static str {
        tr_for(self.language, key, english)
    }

    fn with(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.language, key, english, args)
    }

    fn read(&self, label: &str, action: Call) -> OptionRow {
        offer(label.into(), read(action, self.review.to_owned()))
    }

    fn preview(&self, label: String, change: Change, about: String) -> OptionRow {
        let action = Action::Preview {
            change: Box::new(change),
            about: Some(about),
            review: self.review.to_owned(),
        };
        offer(label, action)
    }

    fn draft(&self, label: String, form: Form, check: bool) -> OptionRow {
        let action = Action::Form {
            form: Box::new(form),
            review: self.review.to_owned(),
            check,
        };
        offer(label, action)
    }

    fn input(&self, label: String, form: &Form, field: Field) -> OptionRow {
        let input = Input::new(form.clone(), field, self.review.to_owned());
        OptionRow {
            label,
            command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Topics(input))),
            confirmation: None,
        }
    }

    fn to_list(&self) -> OptionRow {
        let label = self.text("uia_topics.to_list", "Back to the list");
        offer(label.into(), Action::Open)
    }

    fn to_topic(&self, id: &str) -> OptionRow {
        let label = self.text("uia_topics.to_topic", "Open the topic again");
        self.read(label, Call::Get { id: id.to_owned() })
    }

    fn effect(&self) -> &'static str {
        self.text(
            "uia_topics.effect",
            "A topic grants no network access and starts nothing. The review date schedules nothing.",
        )
    }

    fn read_only(&self) -> String {
        self.text(
            "uia_topics.read_only",
            "This device may only read the topics.",
        )
        .into()
    }

    fn at(&self, key: &str, english: &str, time: Timestamp) -> String {
        self.with(key, english, &[("time", &time.to_string())])
    }

    fn review_day(&self, at: Option<Timestamp>) -> String {
        at.map_or_else(
            || {
                self.text("uia_topics.no_next_review", "No review date")
                    .into()
            },
            |at| {
                self.with(
                    "uia_topics.next_review",
                    "Next review: {day}",
                    &[("day", &day(at))],
                )
            },
        )
    }

    /// An absent text is not an empty one.
    fn body(&self, rows: &mut Vec<String>, heading: Field, text: Option<&str>) {
        rows.push(field(self.language, heading).into());
        let missing = self.text("uia_topics.not_given", "Not given");
        indented(
            rows,
            text.filter(|text| !text.is_empty()).unwrap_or(missing),
        );
    }

    fn section<'t>(
        &self,
        rows: &mut Vec<String>,
        heading: &str,
        texts: impl IntoIterator<Item = &'t str>,
    ) {
        rows.push(heading.to_owned());
        let known = rows.len();
        rows.extend(
            texts
                .into_iter()
                .enumerate()
                .map(|(index, text)| format!("  {}. {text}", index + 1)),
        );
        if rows.len() == known {
            rows.push(format!("  {}", self.text("uia_topics.none", "None")));
        }
    }

    fn list_of(&self, rows: &mut Vec<String>, heading: Field, texts: &[String]) {
        self.section(
            rows,
            field(self.language, heading),
            texts.iter().map(String::as_str),
        );
    }

    fn hypotheses(&self) -> &'static str {
        self.text("uia_topics.hypotheses", "Hypotheses")
    }

    /// The whole text of a topic as the owner confirms it.
    fn written(&self, rows: &mut Vec<String>, content: &Content) {
        self.body(rows, Field::Title, Some(&content.title));
        self.body(rows, Field::Objective, Some(&content.objective));
        self.list_of(rows, Field::Questions, &content.questions);
        self.section(
            rows,
            self.hypotheses(),
            content.hypotheses.iter().map(|row| row.statement.as_str()),
        );
        self.body(rows, Field::Baseline, content.baseline.as_deref());
        self.list_of(rows, Field::Gaps, &content.gaps);
        self.list_of(rows, Field::Stopping, &content.stopping);
        rows.push(self.review_day(content.next_review_at));
    }

    fn head(&self, row: &AssistantTopicRow) -> Vec<String> {
        let mut rows = vec![
            format!("{} · {}", row.title, state(self.language, row.state)),
            self.at(
                "uia_topics.updated",
                "  Last change: {time}",
                row.updated_at,
            ),
            self.with(
                "uia_topics.counts",
                "  Questions: {questions}, hypotheses: {hypotheses}, evidence: {evidence}",
                &[
                    ("questions", &row.questions.to_string()),
                    ("hypotheses", &row.hypotheses.to_string()),
                    ("evidence", &row.evidence.to_string()),
                ],
            ),
        ];
        if row.next_review_at.is_some() {
            rows.push(format!("  {}", self.review_day(row.next_review_at)));
        }
        if row.needs_review {
            rows.push(format!("  {}", self.needs_review()));
        }
        rows
    }

    fn needs_review(&self) -> &'static str {
        self.text("uia_topics.needs_review", "Needs your review")
    }

    fn list(&self, rows: &[AssistantTopicRow], next: Option<u16>, closed: bool) -> Page {
        let mut page = Page::default();
        if rows.is_empty() {
            page.text
                .push(self.text("uia_topics.empty", "No topics to show.").into());
        }
        for row in rows {
            page.text.extend(self.head(row));
            page.options.push(self.read(
                &self.with(
                    "uia_topics.open_topic",
                    "Open topic: {title}",
                    &[("title", &row.title)],
                ),
                Call::Get { id: row.id.clone() },
            ));
            page.commands
                .push(format!("topics show --id {}", quoted(&row.id)));
        }
        page.text.push(self.effect().into());
        if let Some(offset) = next {
            let label = self.text("uia_topics.next_page", "Next page");
            page.options
                .push(self.read(label, Call::Page { offset, closed }));
            page.commands.push(format!(
                "topics list{} --offset {offset} --review {}",
                if closed { " --closed" } else { "" },
                self.review
            ));
        }
        if self.writable {
            page.options.push(self.draft(
                self.text("uia_topics.new", "New topic").into(),
                Form::Topic(TopicForm::default()),
                false,
            ));
            page.commands
                .push(format!("topics save --review {}", self.review));
        } else {
            page.text.push(self.read_only());
        }
        let label = if closed {
            self.text("uia_topics.hide_closed", "Hide closed topics")
        } else {
            self.text("uia_topics.show_closed", "Also show closed topics")
        };
        page.options.push(self.read(
            label,
            Call::Page {
                offset: 0,
                closed: !closed,
            },
        ));
        page
    }

    fn hypothesis(&self, rows: &mut Vec<String>, number: usize, row: &AssistantHypothesis) {
        rows.push(format!("{number}. {}", row.statement));
        let mut line = self.with(
            "uia_topics.status_line",
            "  Status: {status}",
            &[("status", status(self.language, row.status))],
        );
        if row.needs_review {
            line.push_str(" · ");
            line.push_str(self.needs_review());
        }
        rows.push(line);
        match &row.reason {
            Some(reason) => rows.push(self.with(
                "uia_topics.reason_line",
                "  Reason: {reason}",
                &[("reason", reason)],
            )),
            None => rows.push(format!("  {}", self.initial())),
        }
        if let Some(at) = row.reviewed_at {
            rows.push(self.at("uia_topics.decided", "  Decided: {time}", at));
        }
        rows.push(self.with(
            "uia_topics.sides",
            "  Evidence for: {supporting}, against: {opposing}",
            &[
                ("supporting", &row.supporting.to_string()),
                ("opposing", &row.opposing.to_string()),
            ],
        ));
        if row.unavailable > 0 {
            rows.push(self.with(
                "uia_topics.unavailable",
                "  Of these no longer available: {count}",
                &[("count", &row.unavailable.to_string())],
            ));
        }
        if let Some(proposal) = &row.proposal {
            rows.push(self.with(
                "uia_topics.proposal",
                "  Proposal of the assistant, not decided: {status}",
                &[("status", status(self.language, proposal.status))],
            ));
            rows.push(self.with(
                "uia_topics.proposal_reason",
                "    Its reason: {reason}",
                &[("reason", &proposal.reason)],
            ));
            rows.push(self.at(
                "uia_topics.proposed",
                "    Proposed: {time}",
                proposal.proposed_at,
            ));
        }
        if !row.history.is_empty() {
            rows.push(
                self.text("uia_topics.history", "  Earlier statuses:")
                    .into(),
            );
        }
        for step in &row.history {
            rows.push(format!(
                "    {} · {} · {} · {}",
                status(self.language, step.status),
                step.at,
                actor(self.language, step.by),
                step.reason.as_deref().unwrap_or(self.initial())
            ));
        }
    }

    fn initial(&self) -> &'static str {
        self.text("uia_topics.initial", "Initial status, without a reason")
    }

    fn topic(&self, topic: &Topic) -> Page {
        let row = &topic.row;
        let mut page = Page {
            text: self.head(row),
            ..Page::default()
        };
        self.body(&mut page.text, Field::Objective, Some(&topic.objective));
        self.list_of(&mut page.text, Field::Questions, &topic.questions);
        if topic.hypotheses.is_empty() {
            self.section(&mut page.text, self.hypotheses(), []);
        } else {
            page.text.push(self.hypotheses().into());
        }
        for (index, hypothesis) in topic.hypotheses.iter().enumerate() {
            self.hypothesis(&mut page.text, index + 1, hypothesis);
        }
        self.body(&mut page.text, Field::Baseline, topic.baseline.as_deref());
        self.list_of(&mut page.text, Field::Gaps, &topic.gaps);
        self.list_of(&mut page.text, Field::Stopping, &topic.stopping);
        page.text.push(self.effect().into());
        page.options.push(self.read(
            self.text("uia_topics.show_evidence", "Show the evidence"),
            Call::Evidence {
                id: row.id.clone(),
                offset: 0,
            },
        ));
        page.commands
            .push(format!("topics evidence --id {}", quoted(&row.id)));
        if self.writable {
            self.topic_changes(&mut page, topic);
        } else {
            page.text.push(self.read_only());
        }
        page.options.push(self.to_list());
        page
    }

    /// A closed topic accepts nothing but opening it again.
    fn topic_changes(&self, page: &mut Page, topic: &Topic) {
        let row = &topic.row;
        let edit = TopicForm::edit(topic);
        let mut states = Vec::new();
        if row.state == TopicState::Closed {
            let label = self.text("uia_topics.reopen", "Reopen this topic");
            states.push((label, TopicState::Active));
        } else {
            let ask = |label: String, hypothesis: &AssistantHypothesis, status| {
                let form = ReviewForm {
                    topic: row.id.clone(),
                    expected: row.revision,
                    name: row.title.clone(),
                    hypothesis: hypothesis.id.clone(),
                    statement: hypothesis.statement.clone(),
                    status,
                    reason: String::new(),
                };
                self.draft(label, Form::Review(form), false)
            };
            for (index, hypothesis) in topic.hypotheses.iter().enumerate() {
                let number = (index + 1).to_string();
                if let Some(proposal) = &hypothesis.proposal {
                    let label = self.with(
                        "uia_topics.accept",
                        "Accept the proposal for hypothesis {number} with your own reason",
                        &[("number", &number)],
                    );
                    page.options.push(ask(label, hypothesis, proposal.status));
                }
                let label = self.with(
                    "uia_topics.review_hypothesis",
                    "Decide about hypothesis {number}",
                    &[("number", &number)],
                );
                page.options.push(ask(label, hypothesis, hypothesis.status));
                page.commands.push(format!(
                    "topics review --id {} --expected {} --hypothesis {} --status STATUS --reason TEXT --review {}",
                    quoted(&row.id),
                    row.revision,
                    quoted(&hypothesis.id),
                    self.review
                ));
            }
            page.options.push(self.draft(
                self.text("uia_topics.edit", "Edit the text").into(),
                Form::Topic(edit.clone()),
                false,
            ));
            page.commands.push(format!(
                "topics save --id {} --expected {} --review {}",
                quoted(&row.id),
                row.revision,
                self.review
            ));
            page.options.push(offer(
                self.text("uia_topics.add_evidence", "Add a finished check as evidence")
                    .into(),
                Action::Checks {
                    topic: Some(Box::new(topic.clone())),
                    offset: 0,
                    checks: None,
                    review: self.review.to_owned(),
                },
            ));
            page.commands.push("topics checks".into());
            states.push(if row.state == TopicState::Paused {
                (
                    self.text("uia_topics.resume", "Resume this topic"),
                    TopicState::Active,
                )
            } else {
                (
                    self.text("uia_topics.pause", "Pause this topic"),
                    TopicState::Paused,
                )
            });
            let label = self.text("uia_topics.close", "Close this topic");
            states.push((label, TopicState::Closed));
        }
        for (label, state) in states {
            let change = Change {
                id: row.id.clone(),
                expected: row.revision,
                edit: Edit::SetState { state },
            };
            let about = self.about(&change, &row.title, &edit.original);
            page.commands.push(command(&change, self.review));
            page.options.push(self.preview(label.into(), change, about));
        }
    }

    fn evidence(&self, topic: &Topic, rows: &[AssistantTopicEvidence], next: Option<u16>) -> Page {
        let mut page = Page {
            text: vec![self.named(&topic.row.title)],
            ..Page::default()
        };
        if rows.is_empty() {
            page.text
                .push(self.text("uia_topics.no_evidence", "No evidence yet.").into());
        }
        for row in rows {
            let unnamed = self.text("uia_topics.no_source", "The source is no longer named.");
            page.text
                .push(row.url.as_deref().unwrap_or(unnamed).to_owned());
            page.text.push(self.at(
                "uia_topics.observed",
                "  Read: {time}",
                row.observed_at,
            ));
            page.text.push(match (&row.hypothesis, row.stance) {
                (Some(id), Some(side)) => {
                    let statement = topic
                        .hypotheses
                        .iter()
                        .find(|known| known.id == *id)
                        .map_or_else(|| self.gone(), |known| known.statement.as_str());
                    format!("  {}: {statement}", stance(self.language, side))
                }
                _ => format!("  {}", self.topic_only()),
            });
            page.text
                .push(format!("  {}", evidence_state(self.language, row.state)));
        }
        if let Some(offset) = next {
            let id = topic.row.id.clone();
            page.commands.push(format!(
                "topics evidence --id {} --offset {offset}",
                quoted(&id)
            ));
            let label = self.text("uia_topics.next_page", "Next page");
            page.options
                .push(self.read(label, Call::Evidence { id, offset }));
        }
        page.options.push(self.to_topic(&topic.row.id));
        page
    }

    fn gone(&self) -> &'static str {
        self.text(
            "uia_topics.hypothesis_gone",
            "a hypothesis that no longer exists",
        )
    }

    fn topic_only(&self) -> &'static str {
        self.text("uia_topics.topic_only", "Belongs to the topic only")
    }

    fn named(&self, title: &str) -> String {
        self.with("uia_topics.named", "Topic: {title}", &[("title", title)])
    }

    /// Names what a change refers to only by ID.
    fn about(&self, change: &Change, title: &str, known: &[Hypothesis]) -> String {
        if change.expected == 0 {
            return self
                .text("uia_topics.creates", "Creates a new topic.")
                .into();
        }
        let mut rows = vec![self.named(title)];
        match &change.edit {
            Edit::Save { content } => {
                let gone: Vec<_> = known
                    .iter()
                    .filter(|row| !content.hypotheses.iter().any(|kept| kept.id == row.id))
                    .map(|row| row.statement.as_str())
                    .collect();
                if !gone.is_empty() {
                    let heading = self.text(
                        "uia_topics.removed",
                        "Removes these hypotheses from the topic:",
                    );
                    self.section(&mut rows, heading, gone);
                }
            }
            Edit::ReviewHypothesis { hypothesis, .. }
            | Edit::AddEvidence {
                hypothesis: Some(hypothesis),
                ..
            } => {
                let statement = known
                    .iter()
                    .find(|row| row.id == *hypothesis)
                    .map_or_else(|| self.gone(), |row| row.statement.as_str());
                rows.push(self.with(
                    "uia_topics.hypothesis_line",
                    "Hypothesis: {statement}",
                    &[("statement", statement)],
                ));
            }
            Edit::AddEvidence { .. } | Edit::SetState { .. } => {}
        }
        rows.join("\n")
    }

    /// The whole change in the words the owner confirms.
    fn whole(&self, change: &Change, about: &str) -> String {
        let mut rows = vec![about.to_owned()];
        match &change.edit {
            Edit::Save { content } => {
                if change.expected > 0 {
                    rows.push(
                        self.text(
                            "uia_topics.replaces",
                            "This text replaces the whole previous one:",
                        )
                        .into(),
                    );
                }
                self.written(&mut rows, content);
                rows.push(self.keeps_status());
            }
            Edit::AddEvidence {
                stance: side,
                schedule,
                run,
                ..
            } => {
                rows.push(self.with(
                    "uia_topics.adds_evidence",
                    "Adds result {run} of check {check} as evidence.",
                    &[("run", run.as_str()), ("check", schedule)],
                ));
                rows.push(
                    side.map_or_else(
                        || self.topic_only(),
                        |side| match side {
                            Stance::For => self.text(
                                "uia_topics.adds_for",
                                "It speaks for the hypothesis.",
                            ),
                            Stance::Against => self.text(
                                "uia_topics.adds_against",
                                "It speaks against the hypothesis.",
                            ),
                        },
                    )
                    .into(),
                );
            }
            Edit::ReviewHypothesis {
                status: next,
                reason,
                ..
            } => {
                rows.push(self.with(
                    "uia_topics.new_status",
                    "New status: {status}",
                    &[("status", status(self.language, *next))],
                ));
                rows.push(self.with(
                    "uia_topics.own_reason",
                    "Your reason: {reason}",
                    &[("reason", reason)],
                ));
            }
            Edit::SetState { state: next } => rows.push(self.with(
                "uia_topics.new_state",
                "New state: {state}",
                &[("state", state(self.language, *next))],
            )),
        }
        rows.push(self.effect().into());
        rows.join("\n")
    }

    fn keeps_status(&self) -> String {
        self.text(
            "uia_topics.keeps_status",
            "Saving the text decides no hypothesis. A changed wording keeps its status and evidence.",
        )
        .into()
    }

    fn confirm(
        &self,
        change: &Change,
        about: String,
        form: Option<Box<Form>>,
        approval: String,
        until: Timestamp,
    ) -> Page {
        let back = self.back(change, form.as_deref());
        let exact = self.whole(change, &about);
        let mut commands = vec![format!(
            "{} --confirm {approval} --until {until}",
            command(change, self.review)
        )];
        if matches!(change.edit, Edit::Save { .. }) {
            commands.push(
                self.text(
                    "uia_topics.same_input",
                    "Give the same text through stdin again.",
                )
                .into(),
            );
        }
        let apply = OptionRow {
            label: self.text("uia_topics.save", "Save this change").into(),
            command: Command::Domain(Domain::Topics(Action::Apply {
                change: Box::new(change.clone()),
                about: Some(about),
                form,
                approval,
                until,
                review: self.review.to_owned(),
            })),
            confirmation: Some(exact.clone()),
        };
        let mut options = vec![apply];
        options.extend(back);
        Page {
            text: vec![exact],
            options,
            commands,
        }
    }

    /// A draft stays reachable, and the row that drops it says so. A topic
    /// that was never saved cannot be opened.
    fn back(&self, change: &Change, form: Option<&Form>) -> Vec<OptionRow> {
        let topic = (change.expected > 0).then_some(change.id.as_str());
        match (form, topic) {
            (Some(form), topic) => vec![self.to_draft(form), self.discard(topic)],
            (None, Some(id)) => vec![self.to_topic(id)],
            (None, None) => vec![self.to_list()],
        }
    }

    fn to_draft(&self, form: &Form) -> OptionRow {
        let label = self.text("uia_topics.to_draft", "Back to the draft");
        self.draft(label.into(), form.clone(), false)
    }

    fn saved(
        &self,
        change: &Change,
        about: Option<&str>,
        form: Option<&Form>,
        result: &Outcome,
    ) -> Option<Page> {
        let mut page = Page::default();
        match result {
            Outcome::Applied {
                revision,
                current_revision,
                replay,
                ..
            } => {
                page.text.push(if *replay {
                    self.text(
                        "uia_topics.saved_before",
                        "This change was already saved before.",
                    )
                    .into()
                } else {
                    self.with(
                        "uia_topics.saved",
                        "Saved as revision {revision}.",
                        &[("revision", &revision.to_string())],
                    )
                });
                if current_revision > revision {
                    page.text.push(self.with(
                        "uia_topics.newer",
                        "The topic has a newer revision by now: {revision}.",
                        &[("revision", &current_revision.to_string())],
                    ));
                }
                page.text.extend(about.map(str::to_owned));
                page.options.push(self.to_topic(&change.id));
                page.commands
                    .push(format!("topics show --id {}", quoted(&change.id)));
            }
            Outcome::Conflict {
                current_revision, ..
            } => return Some(self.conflict(&change.id, *current_revision, form)),
            Outcome::Protected { .. } => {
                page.text.push(
                    self.text(
                        "uia_topics.protected",
                        "Nothing was saved. The topic is closed or full, a hypothesis or its evidence does not fit, or the text contains credentials.",
                    )
                    .into(),
                );
                page.options.extend(self.back(change, form));
                if form.is_some() {
                    return Some(page);
                }
            }
            _ => return None,
        }
        page.options.push(self.to_list());
        Some(page)
    }

    /// A kept draft still names its old revision, so it can be read but no
    /// longer saved over the newer topic.
    fn conflict(&self, id: &str, current: Option<u64>, form: Option<&Form>) -> Page {
        let mut page = Page::default();
        match current {
            Some(revision) => {
                page.text.push(self.with(
                    "uia_topics.conflict",
                    "Nothing was saved. The topic is at revision {revision} now.",
                    &[("revision", &revision.to_string())],
                ));
                if form.is_none() {
                    page.options.push(self.to_topic(id));
                }
                page.commands
                    .push(format!("topics show --id {}", quoted(id)));
            }
            None => page.text.push(
                self.text(
                    "uia_topics.conflict_gone",
                    "Nothing was saved. The topic does not exist any more.",
                )
                .into(),
            ),
        }
        match form {
            Some(form) => page
                .options
                .extend([self.to_draft(form), self.discard(current.map(|_| id))]),
            None => page.options.push(self.to_list()),
        }
        page
    }

    fn form(&self, form: &Form, ready: bool) -> Page {
        let mut page = Page::default();
        page.text.push(
            self.text("uia_topics.draft", "Draft. Nothing is saved yet.")
                .into(),
        );
        if ready {
            page.options.push(self.draft(
                self.text("uia_topics.check", "Check this change").into(),
                form.clone(),
                true,
            ));
        }
        match form {
            Form::Topic(topic) => self.topic_form(&mut page, form, topic, ready),
            Form::Review(review) => self.review_form(&mut page, form, review, ready),
        }
        page
    }

    fn change_field(&self, form: &Form, entry: Field) -> OptionRow {
        let label = self.with(
            "uia_topics.change_field",
            "Change: {field}",
            &[("field", field(self.language, entry))],
        );
        self.input(label, form, entry)
    }

    fn topic_form(&self, page: &mut Page, whole: &Form, form: &TopicForm, ready: bool) {
        if !ready {
            page.text.push(
                self.text("uia_topics.incomplete", "Title and goal are required.")
                    .into(),
            );
        }
        self.written(&mut page.text, &text_of(form));
        let gone: Vec<_> = form.removed().map(|row| row.statement.as_str()).collect();
        if !gone.is_empty() {
            let heading = self.text(
                "uia_topics.removed",
                "Removes these hypotheses from the topic:",
            );
            self.section(&mut page.text, heading, gone);
        }
        page.text.push(self.keeps_status());
        if !form.fixed.is_empty() {
            page.text.push(
                self.text(
                    "uia_topics.fixed",
                    "A hypothesis with a decision, a proposal or evidence cannot be removed.",
                )
                .into(),
            );
        }
        for entry in [
            Field::Title,
            Field::Objective,
            Field::Questions,
            Field::Baseline,
            Field::Gaps,
            Field::Stopping,
            Field::NextReview,
        ] {
            page.options.push(self.change_field(whole, entry));
        }
        for index in 0..form.hypotheses.len() {
            let number = (index + 1).to_string();
            let label = self.with(
                "uia_topics.edit_hypothesis",
                "Change hypothesis {number}",
                &[("number", &number)],
            );
            page.options
                .push(self.input(label, whole, Field::Hypothesis(index)));
            if let Some(shorter) = form.without(index) {
                let label = self.with(
                    "uia_topics.remove_hypothesis",
                    "Remove hypothesis {number}",
                    &[("number", &number)],
                );
                page.options
                    .push(self.draft(label, Form::Topic(shorter), false));
            }
        }
        if form.may_add() {
            let label = self.text("uia_topics.add_hypothesis", "Add a hypothesis");
            page.options
                .push(self.input(label.into(), whole, Field::AddHypothesis));
        }
        page.options.push(self.discard(form.id.as_deref()));
    }

    fn review_form(&self, page: &mut Page, whole: &Form, form: &ReviewForm, ready: bool) {
        page.text.push(self.named(&form.name));
        page.text.push(self.with(
            "uia_topics.hypothesis_line",
            "Hypothesis: {statement}",
            &[("statement", &form.statement)],
        ));
        page.text.push(self.with(
            "uia_topics.new_status",
            "New status: {status}",
            &[("status", status(self.language, form.status))],
        ));
        self.body(&mut page.text, Field::Reason, Some(&form.reason));
        if !ready {
            page.text.push(
                self.text(
                    "uia_topics.reason_rule",
                    "Your own reason is required. Keeping the present status declines a proposal.",
                )
                .into(),
            );
        }
        page.options.push(self.change_field(whole, Field::Reason));
        for next in [
            Status::Open,
            Status::Supported,
            Status::Weakened,
            Status::Rejected,
        ] {
            if next != form.status {
                let label = self.with(
                    "uia_topics.choose_status",
                    "Choose status: {status}",
                    &[("status", status(self.language, next))],
                );
                let form = ReviewForm {
                    status: next,
                    ..form.clone()
                };
                page.options
                    .push(self.draft(label, Form::Review(form), false));
            }
        }
        page.options.push(self.discard(Some(&form.topic)));
    }

    fn discard(&self, topic: Option<&str>) -> OptionRow {
        let label = self.text("uia_topics.discard", "Discard this draft");
        match topic {
            Some(id) => self.read(label, Call::Get { id: id.to_owned() }),
            None => offer(label.into(), Action::Open),
        }
    }

    fn checks(
        &self,
        topic: Option<&Topic>,
        rows: &[AssistantAutomationRow],
        next: Option<u16>,
        checks: &str,
    ) -> Page {
        let mut page = Page {
            text: vec![
                self.text(
                    "uia_topics.checks_hint",
                    "Choose a finished check of this device. No new check starts.",
                )
                .into(),
            ],
            ..Page::default()
        };
        let mut empty = true;
        for row in rows
            .iter()
            .filter(|row| row.kind == AssistantAutomationKind::Research)
        {
            empty = false;
            let source = row.url.as_deref().unwrap_or(&row.id);
            page.text.push(source.to_owned());
            if let Some(term) = &row.term {
                page.text.push(self.with(
                    "uia_topics.term",
                    "  Search term: {term}",
                    &[("term", term)],
                ));
            }
            page.text.push(row.last_run_at.map_or_else(
                || {
                    self.text("uia_topics.never_ran", "  No run recorded")
                        .into()
                },
                |at| self.at("uia_topics.last_run", "  Last run: {time}", at),
            ));
            page.options.push(offer(
                self.with(
                    "uia_topics.show_runs",
                    "Show results: {source}",
                    &[("source", source)],
                ),
                Action::Runs {
                    topic: topic.cloned().map(Box::new),
                    schedule: row.id.clone(),
                    after: None,
                    checks: Some(checks.to_owned()),
                    review: self.review.to_owned(),
                },
            ));
            page.commands
                .push(format!("topics runs --schedule {}", quoted(&row.id)));
        }
        if empty {
            page.text.push(
                self.text(
                    "uia_topics.no_checks",
                    "No research check on this page.",
                )
                .into(),
            );
        }
        // A page without a fitting row can still have a next one.
        if let Some(offset) = next {
            let label = self.text("uia_topics.next_page", "Next page");
            page.options.push(offer(
                label.into(),
                Action::Checks {
                    topic: topic.cloned().map(Box::new),
                    offset,
                    checks: Some(checks.to_owned()),
                    review: self.review.to_owned(),
                },
            ));
            page.commands
                .push(format!("topics checks --offset {offset}"));
        }
        page.options.push(self.leave(topic));
        page
    }

    fn leave(&self, topic: Option<&Topic>) -> OptionRow {
        match topic {
            Some(topic) => self.to_topic(&topic.row.id),
            None => self.to_list(),
        }
    }

    fn runs(
        &self,
        topic: Option<&Topic>,
        schedule: &str,
        rows: &[AssistantRunRow],
        next: Option<&WorkId>,
        checks: &str,
    ) -> Page {
        let mut page = Page::default();
        for row in rows {
            let AssistantRunOutcome::Measured {
                url,
                observed_at,
                evidence: AssistantEvidenceState::Available,
                excerpt,
                ..
            } = &row.outcome
            else {
                continue;
            };
            page.text.push(url.clone());
            page.text
                .push(self.at("uia_topics.observed", "  Read: {time}", *observed_at));
            if let Some(excerpt) = excerpt {
                page.text.push(
                    self.text("uia_topics.excerpt", "  Text of the page, not checked:")
                        .into(),
                );
                page.text
                    .extend(excerpt.lines().map(|line| format!("    {line}")));
            }
            if let Some(topic) = topic {
                let time = observed_at.to_string();
                page.options.push(offer(
                    self.with(
                        "uia_topics.use_run",
                        "Use the result of {time}",
                        &[("time", &time)],
                    ),
                    Action::Attach {
                        topic: Box::new(topic.clone()),
                        schedule: schedule.to_owned(),
                        run: row.work.clone(),
                        source: format!("{url} · {time}"),
                        review: self.review.to_owned(),
                    },
                ));
            }
            page.commands.push(format!(
                "topics add-evidence --id ID --expected REVISION --schedule {} --run {} --review REVIEW",
                quoted(schedule),
                quoted(row.work.as_str())
            ));
        }
        if page.text.is_empty() {
            page.text.push(
                self.text("uia_topics.no_runs", "No usable result on this page.")
                    .into(),
            );
        }
        if let Some(after) = next {
            let label = self.text("uia_topics.next_page", "Next page");
            page.options.push(offer(
                label.into(),
                Action::Runs {
                    topic: topic.cloned().map(Box::new),
                    schedule: schedule.to_owned(),
                    after: Some(after.clone()),
                    checks: Some(checks.to_owned()),
                    review: self.review.to_owned(),
                },
            ));
            page.commands.push(format!(
                "topics runs --schedule {} --after {}",
                quoted(schedule),
                quoted(after.as_str())
            ));
        }
        let label = self.text("uia_topics.other_check", "Choose another check");
        page.options.push(offer(
            label.into(),
            Action::Checks {
                topic: topic.cloned().map(Box::new),
                offset: 0,
                checks: None,
                review: self.review.to_owned(),
            },
        ));
        page.options.push(self.leave(topic));
        page
    }

    fn attach(&self, topic: &Topic, schedule: &str, run: &WorkId, source: &str) -> Page {
        let known = TopicForm::edit(topic).original;
        let offer = |label: String, side: Option<(&Hypothesis, Stance)>| {
            let change = Change {
                id: topic.row.id.clone(),
                expected: topic.row.revision,
                edit: Edit::AddEvidence {
                    hypothesis: side.map(|(row, _)| row.id.clone()),
                    stance: side.map(|(_, side)| side),
                    schedule: schedule.to_owned(),
                    run: run.clone(),
                },
            };
            let about = format!(
                "{}\n{source}",
                self.about(&change, &topic.row.title, &known)
            );
            self.preview(label, change, about)
        };
        let mut page = Page {
            text: vec![
                self.named(&topic.row.title),
                source.to_owned(),
                self.text("uia_topics.choose_side", "What does this result speak for?")
                    .into(),
            ],
            ..Page::default()
        };
        for row in &known {
            for side in [Stance::For, Stance::Against] {
                let label = format!("{}: {}", stance(self.language, side), row.statement);
                page.options.push(offer(label, Some((row, side))));
            }
        }
        page.options.push(offer(self.topic_only().into(), None));
        page.options.push(self.to_topic(&topic.row.id));
        page
    }
}

fn envelope(reply: &Reply, review: &str) -> Value {
    json!({
        "sharing_revision": reply.sharing_revision,
        "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
        "expires_at": reply.expires_at, "writable": reply.writable,
        "review": review, "result": reply.result,
    })
}

impl Chat {
    async fn topics(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        match action {
            Action::Open => {
                let first = Call::Page {
                    offset: 0,
                    closed: false,
                };
                self.topics_read(first, "").await
            }
            Action::Read { action, review } => self.topics_read(*action, &review).await,
            Action::Form {
                form,
                review,
                check,
            } => {
                self.topics_reviewed(TOPICS, &review)?;
                let change = change(&form)?;
                let context = self.topics_context(&review, true);
                if let Some(change) = change.as_ref().filter(|_| check) {
                    let about = match &*form {
                        Form::Topic(form) => context.about(change, &form.name, &form.original),
                        Form::Review(form) => {
                            let known = Hypothesis {
                                id: form.hypothesis.clone(),
                                statement: form.statement.clone(),
                            };
                            context.about(change, &form.name, &[known])
                        }
                    };
                    return self
                        .topics_preview(change.clone(), Some(about), Some(form), &review)
                        .await;
                }
                let page = context.form(&form, change.is_some());
                // A draft is no host data and keeps the time of the grant.
                self.topics_page(json!({ "status": "draft" }), page, None)
            }
            Action::Preview {
                change,
                about,
                review,
            } => self.topics_preview(*change, about, None, &review).await,
            Action::Apply {
                change,
                about,
                form,
                approval,
                until,
                review,
            } => {
                let shown = (about.as_deref(), form.as_deref());
                self.topics_apply(&change, shown, approval, until, &review)
                    .await
            }
            Action::Checks {
                topic,
                offset,
                checks,
                review,
            } => {
                let action = Checks::Page { offset };
                self.topics_checks(topic.as_deref(), action, checks, &review)
                    .await
            }
            Action::Runs {
                topic,
                schedule,
                after,
                checks,
                review,
            } => {
                let action = Checks::Runs { schedule, after };
                self.topics_checks(topic.as_deref(), action, checks, &review)
                    .await
            }
            Action::Attach {
                topic,
                schedule,
                run,
                source,
                review,
            } => {
                self.topics_reviewed(TOPICS, &review)?;
                let context = self.topics_context(&review, true);
                let page = context.attach(&topic, &schedule, &run, &source);
                self.topics_page(json!({ "status": "choose" }), page, None)
            }
        }
    }

    fn topics_context<'a>(&self, review: &'a str, writable: bool) -> Context<'a> {
        Context {
            language: self.language,
            review,
            writable,
        }
    }

    fn topics_grant(&self) -> Result<NonZeroU64, String> {
        Ok(self
            .permissions
            .as_ref()
            .ok_or(UNAVAILABLE)?
            .grant_revision)
    }

    /// A page of another selection, grant, server or function never continues.
    fn topics_reviewed(&self, domain: &str, review: &str) -> Result<NonZeroU64, String> {
        let selection = selection_review(self.selected()?)?;
        reviewed(
            domain,
            review,
            self.store.binding(),
            &selection,
            self.topics_grant()?,
        )
    }

    fn topics_page(
        &self,
        json: Value,
        page: Page,
        until: Option<Instant>,
    ) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json)?;
        if let Some(until) = until {
            let end = report.view.valid_until.map_or(until, |end| end.min(until));
            report.view.valid_until = Some(end);
        }
        report.view.rows.extend(page.text);
        report.view.options.extend(page.options);
        report.cli_notes.extend(page.commands);
        Ok(report)
    }

    /// One request. A lost change is reported as unconfirmed and never
    /// repeated.
    async fn topics_send(
        &mut self,
        action: Call,
        sharing_revision: Option<NonZeroU64>,
    ) -> Result<Answer, String> {
        let grant = self.topics_grant()?;
        let selected = self.selected()?;
        let selection = selection_review(selected)?;
        let request = AssistantTopicsRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        let writes = request.action.writes();
        let failure = if writes {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        };
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        if start >= lease {
            return Err(CHANGED.into());
        }
        let call = self.client.topics_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < lease,
        );
        let reply = match tokio::time::timeout_at(lease.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                let refused = refusal(&error, sharing_revision.is_some()).ok_or(failure)?;
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            _ => return Err(failure.into()),
        };
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(reply.grant_revision)
            .map_err(|_| failure)?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let end =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        self.valid_until = Some(lease.min(end));
        let mut until = end.min(start + PAGE_TIME);
        if let Outcome::Review { review_until, .. } = &reply.result {
            let review = projection_deadline(start, reply.checked_at, *review_until)?;
            until = until.min(review);
        }
        let review = token(
            TOPICS,
            self.store.binding(),
            &selection,
            grant,
            reply.sharing_revision,
        )
        .map_err(|_| failure)?;
        Ok(Answer::Reply(Box::new(reply), until, review))
    }

    /// Without a token the first page names the current release.
    async fn topics_bound(&mut self, review: &str) -> Result<Result<NonZeroU64, Refusal>, String> {
        if !review.is_empty() {
            return self.topics_reviewed(TOPICS, review).map(Ok);
        }
        let first = Call::Page {
            offset: 0,
            closed: true,
        };
        Ok(match self.topics_send(first, None).await? {
            Answer::Reply(reply, ..) => Ok(reply.sharing_revision),
            Answer::Refused(refusal) => Err(refusal),
        })
    }

    async fn topics_read(&mut self, action: Call, review: &str) -> Result<Report, String> {
        if matches!(action, Call::Preview { .. } | Call::Apply { .. }) {
            return Err(CHANGED.into());
        }
        let first = matches!(action, Call::Page { offset: 0, .. }) && review.is_empty();
        let sharing = if first {
            None
        } else {
            match self.topics_bound(review).await? {
                Ok(sharing) => Some(sharing),
                Err(refusal) => return self.topics_refused(&refusal),
            }
        };
        // Evidence names its hypothesis only by ID.
        let topic = match &action {
            Call::Evidence { id, .. } => {
                let get = Call::Get { id: id.clone() };
                match self.topics_send(get, sharing).await? {
                    Answer::Refused(refusal) => return self.topics_refused(&refusal),
                    Answer::Reply(reply, ..) => match reply.result {
                        Outcome::Topic { topic } => Some(topic),
                        _ => return Err(UNAVAILABLE.into()),
                    },
                }
            }
            _ => None,
        };
        let (reply, until, review) = match self.topics_send(action.clone(), sharing).await? {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.topics_refused(&refusal),
        };
        let context = self.topics_context(&review, reply.writable);
        let page = match (&action, &reply.result) {
            (Call::Page { closed, .. }, Outcome::Topics { rows, next_offset }) => {
                context.list(rows, *next_offset, *closed)
            }
            (Call::Get { .. }, Outcome::Topic { topic }) => context.topic(topic),
            (
                Call::Evidence { .. },
                Outcome::Evidence {
                    revision,
                    rows,
                    next_offset,
                    ..
                },
            ) => match topic.filter(|topic| topic.row.revision == *revision) {
                Some(topic) => context.evidence(&topic, rows, *next_offset),
                None => return self.topics_refused(&Refusal::Changed),
            },
            _ => return Err(UNAVAILABLE.into()),
        };
        self.topics_page(envelope(&reply, &review), page, Some(until))
    }

    async fn topics_preview(
        &mut self,
        change: Change,
        about: Option<String>,
        form: Option<Box<Form>>,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.topics_reviewed(TOPICS, review)?;
        let about = match about {
            Some(about) => about,
            None if change.expected == 0 => {
                self.topics_context(review, true).about(&change, "", &[])
            }
            None => {
                let get = Call::Get {
                    id: change.id.clone(),
                };
                let (reply, until, review) = match self.topics_send(get, Some(sharing)).await? {
                    Answer::Reply(reply, until, review) => (reply, until, review),
                    Answer::Refused(refusal) => return self.topics_refused(&refusal),
                };
                let Outcome::Topic { topic } = &reply.result else {
                    return Err(UNAVAILABLE.into());
                };
                let context = self.topics_context(&review, reply.writable);
                if topic.row.revision != change.expected {
                    let page = context.conflict(
                        &change.id,
                        Some(topic.row.revision),
                        form.as_deref(),
                    );
                    return self.topics_page(envelope(&reply, &review), page, Some(until));
                }
                if !reply.writable {
                    let page = Page {
                        text: vec![context.read_only()],
                        options: vec![context.to_topic(&change.id), context.to_list()],
                        commands: Vec::new(),
                    };
                    return self.topics_page(envelope(&reply, &review), page, Some(until));
                }
                let known = TopicForm::edit(topic).original;
                context.about(&change, &topic.row.title, &known)
            }
        };
        let action = Call::Preview {
            change: change.clone(),
        };
        let (reply, until, review) = match self.topics_send(action, Some(sharing)).await? {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.topics_refused(&refusal),
        };
        let context = self.topics_context(&review, reply.writable);
        let page = match &reply.result {
            Outcome::Review {
                review: approval,
                review_until,
            } => context.confirm(&change, about, form, approval.clone(), *review_until),
            result => context
                .saved(&change, None, form.as_deref(), result)
                .ok_or(UNAVAILABLE)?,
        };
        self.topics_page(envelope(&reply, &review), page, Some(until))
    }

    async fn topics_apply(
        &mut self,
        change: &Change,
        (about, form): (Option<&str>, Option<&Form>),
        approval: String,
        review_until: Timestamp,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.topics_reviewed(TOPICS, review)?;
        let action = Call::Apply {
            change: change.clone(),
            review: approval,
            review_until,
        };
        let answer = self.topics_send(action, Some(sharing)).await?;
        // The change was sent. Whatever cannot be shown now is unconfirmed.
        let lost = self.label(
            "personal.review_lost",
            "Change unconfirmed. Reopen the current status before any retry.",
        );
        let Answer::Reply(reply, until, review) = answer else {
            return Err(lost.into());
        };
        let page = self
            .topics_context(&review, reply.writable)
            .saved(change, about, form, &reply.result)
            .ok_or(lost)?;
        self.topics_page(envelope(&reply, &review), page, Some(until))
            .map_err(|_| lost.into())
    }

    /// One read of finished checks. None if they are not released here.
    async fn topics_checks_send(
        &mut self,
        action: Checks,
        sharing_revision: Option<NonZeroU64>,
    ) -> Result<Option<(AssistantAutomationReply, Instant, String)>, String> {
        let grant = self.topics_grant()?;
        let selected = self.selected()?;
        let selection = selection_review(selected)?;
        let request = AssistantAutomationRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        // Topics only read here. They never change or start a check.
        if !matches!(request.action, Checks::Page { .. } | Checks::Runs { .. }) {
            return Err(CHANGED.into());
        }
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        if start >= lease {
            return Err(CHANGED.into());
        }
        let call = self.client.automation_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < lease,
        );
        let reply = match tokio::time::timeout_at(lease.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => {
                refusal(&error, sharing_revision.is_some()).ok_or(UNAVAILABLE)?;
                self.verify().await?;
                return Ok(None);
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| UNAVAILABLE)?;
        let end = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(lease.min(end));
        let checks = token(
            CHECKS,
            self.store.binding(),
            &selection,
            grant,
            reply.sharing_revision,
        )?;
        Ok(Some((reply, end.min(start + PAGE_TIME), checks)))
    }

    /// Finished checks for one topic, or only to look at without one.
    async fn topics_checks(
        &mut self,
        topic: Option<&Topic>,
        action: Checks,
        checks: Option<String>,
        review: &str,
    ) -> Result<Report, String> {
        if topic.is_some() {
            self.topics_reviewed(TOPICS, review)?;
        }
        let sharing = match checks {
            Some(checks) => Some(self.topics_reviewed(CHECKS, &checks)?),
            None if matches!(action, Checks::Page { offset: 0 }) => None,
            None => {
                let first = Checks::Page { offset: 0 };
                match self.topics_checks_send(first, None).await? {
                    Some((reply, ..)) => Some(reply.sharing_revision),
                    None => return self.topics_no_checks(topic, review),
                }
            }
        };
        let Some((reply, until, checks)) = self.topics_checks_send(action, sharing).await? else {
            return self.topics_no_checks(topic, review);
        };
        let context = self.topics_context(review, true);
        let page = match &reply.result {
            ChecksOutcome::Schedules { rows, next_offset } => {
                context.checks(topic, rows, *next_offset, &checks)
            }
            ChecksOutcome::Runs {
                schedule,
                rows,
                next,
            } => context.runs(topic, schedule, rows, next.as_ref(), &checks),
            _ => return Err(UNAVAILABLE.into()),
        };
        let json = json!({
            "status": "checks", "checked_at": reply.checked_at, "result": reply.result,
        });
        self.topics_page(json, page, Some(until))
    }

    fn topics_no_checks(&self, topic: Option<&Topic>, review: &str) -> Result<Report, String> {
        let context = self.topics_context(review, true);
        let page = Page {
            text: vec![
                context
                    .text(
                        "uia_topics.checks_refused",
                        "Finished checks cannot be read on this device. The topics stay usable.",
                    )
                    .into(),
            ],
            options: vec![context.leave(topic)],
            commands: Vec::new(),
        };
        self.topics_page(json!({ "status": "checks_unavailable" }), page, None)
    }

    fn topics_refused(&mut self, refusal: &Refusal) -> Result<Report, String> {
        let again = offer(
            self.label("uia_topics.reload", "Read the topics again")
                .into(),
            Action::Open,
        );
        let (status, text, options) = match refusal {
            Refusal::NotOffered => {
                self.topics.refused = true;
                let text = self.label(
                    "uia_topics.not_offered",
                    "This server does not offer research topics to this device. It needs a current harw version and a running gateway.",
                );
                ("not_offered", vec![text.into()], Vec::new())
            }
            Refusal::Changed => {
                let text = self.label(
                    "uia_topics.changed",
                    "The topic or its release has changed. Nothing was saved. Read the topics again.",
                );
                ("changed", vec![text.into()], vec![again])
            }
            Refusal::NotShared => {
                let command = format!(
                    "harw uia notebook --device {} --instance {} share --access edit",
                    self.source.enrollment.local.node_id().as_str(),
                    self.selected()?.instance.key.instance_id.as_str()
                );
                let text = vec![
                    self.label(
                        "uia_topics.not_shared",
                        "The topics are not released for this device. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
                    )
                    .into(),
                    format!("  {command}"),
                    format!("  {command} --confirm CODE"),
                    self.label(
                        "uia_topics.share_modes",
                        "With “read” instead of “edit” this device can only read the topics.",
                    )
                    .into(),
                ];
                ("not_shared", text, vec![again])
            }
        };
        let page = Page {
            text,
            options,
            commands: Vec::new(),
        };
        self.topics_page(json!({ "status": status }), page, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_tui::hosted::personal::slots::topics::HypothesisDraft;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    const REVIEW: &str = "7.token";

    fn context(writable: bool) -> Context<'static> {
        Context {
            language: UiLanguage::English,
            review: REVIEW,
            writable,
        }
    }

    fn topic(state: &str) -> TestResult<Topic> {
        Ok(serde_json::from_value(json!({
            "row": {
                "id": "topic-1", "revision": 4, "title": "Routes", "state": state,
                "updated_at": "2026-01-02T00:00:00Z",
                "questions": 0, "hypotheses": 2, "evidence": 1, "needs_review": true
            },
            "objective": "Compare both routes",
            "hypotheses": [
                {"id": "h1", "statement": "North is cheaper", "status": "weakened",
                 "reason": "One source is old", "reviewed_at": "2026-01-01T00:00:00Z",
                 "supporting": 1, "opposing": 0, "unavailable": 1, "needs_review": true,
                 "proposal": {"status": "supported", "reason": "A second source agrees",
                              "proposed_at": "2026-01-02T00:00:00Z"},
                 "history": [{"status": "open", "at": "2025-12-01T00:00:00Z", "by": "owner"}]},
                {"id": "h2", "statement": "South is faster", "status": "open",
                 "supporting": 0, "opposing": 0, "unavailable": 0, "needs_review": false}
            ]
        }))?)
    }

    /// The changes that these rows would preview.
    fn previews(options: &[OptionRow]) -> Vec<&Change> {
        options
            .iter()
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::Topics(Action::Preview { change, review, .. }))
                    if review == REVIEW =>
                {
                    Some(&**change)
                }
                _ => None,
            })
            .collect()
    }

    /// Splits a shown command like a shell. Its only escape is `\'`.
    fn parsed(command: &str) -> TestResult<Action> {
        let (mut words, mut word, mut quoted) = (Vec::new(), String::new(), false);
        let mut chars = command.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\'' => quoted = !quoted,
                '\\' if !quoted => word.extend(chars.next()),
                ' ' if !quoted => words.push(std::mem::take(&mut word)),
                ch => word.push(ch),
            }
        }
        words.push(word);
        let shell = <Shell as clap::Parser>::try_parse_from(words)?;
        Ok(shell.arguments.action()?)
    }

    #[test]
    fn a_token_of_another_grant_release_selection_or_function_is_refused() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let review = token(TOPICS, "binding", "selection", first, first)?;
        let read = |domain, binding, selection, grant| {
            reviewed(domain, &review, binding, selection, grant)
        };
        assert_eq!(read(TOPICS, "binding", "selection", first)?, first);
        assert!(read(TOPICS, "binding", "selection", second).is_err());
        assert!(read(TOPICS, "binding", "other", first).is_err());
        assert!(read(TOPICS, "other", "selection", first).is_err());
        // The release of the checks is never that of the topics.
        assert!(read(CHECKS, "binding", "selection", first).is_err());
        let digest = review.split_once('.').ok_or("no digest")?.1;
        let moved = format!("2.{digest}");
        assert!(reviewed(TOPICS, &moved, "binding", "selection", first).is_err());
        Ok(())
    }

    #[test]
    fn only_a_fresh_read_reports_a_missing_release() {
        for kind in [
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::AuthorityDenied,
        ] {
            let error = SdkError::RemoteCall(kind);
            assert!(matches!(refusal(&error, false), Some(Refusal::NotShared)));
            assert!(matches!(refusal(&error, true), Some(Refusal::Changed)));
        }
        let error = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert!(refusal(&error, false).is_none());
        assert!(refusal(&error, true).is_none());
    }

    #[test]
    fn a_reading_device_gets_no_change_and_a_closed_topic_only_reopens() -> TestResult {
        let page = context(false).topic(&topic("active")?);
        assert!(previews(&page.options).is_empty());
        assert!(page.options.iter().all(|row| matches!(
            row.command,
            Command::Domain(Domain::Topics(Action::Read { .. } | Action::Open))
        )));
        assert!(page.text.iter().any(|line| line.contains("only read")));
        let list = context(false).list(&[topic("active")?.row], None, false);
        assert!(!list.options.iter().any(|row| matches!(
            row.command,
            Command::Domain(Domain::Topics(Action::Form { .. }))
        )));
        let closed = context(true).topic(&topic("closed")?);
        assert!(matches!(
            previews(&closed.options).as_slice(),
            [Change {
                expected: 4,
                edit: Edit::SetState {
                    state: TopicState::Active
                },
                ..
            }]
        ));
        assert!(!closed.options.iter().any(|row| matches!(
            row.command,
            Command::Domain(Domain::Topics(Action::Form { .. } | Action::Checks { .. }))
        )));
        Ok(())
    }

    #[test]
    fn a_proposal_is_shown_apart_from_the_actual_status() -> TestResult {
        let page = context(true).topic(&topic("active")?);
        let text = page.text.join("\n");
        assert!(text.contains("Status: Weakened"));
        assert!(text.contains("Proposal of the assistant, not decided: Supported"));
        assert!(text.contains("Open · 2025-12-01T00:00:00Z · You · Initial status"));
        // Accepting it starts with an empty reason, so nothing is ready yet.
        let accept = page.options.iter().find_map(|row| match &row.command {
            Command::Domain(Domain::Topics(Action::Form { form, check, .. })) => match &**form {
                Form::Review(review) => Some((review, form, *check)),
                Form::Topic(_) => None,
            },
            _ => None,
        });
        let (review, form, check) = accept.ok_or("no proposal")?;
        assert!(review.status == Status::Supported && review.reason.is_empty() && !check);
        assert!(change(form)?.is_none());
        Ok(())
    }

    #[test]
    fn the_confirmation_names_removed_hypotheses_and_applies_the_preview() -> TestResult {
        let topic = topic("active")?;
        let form = TopicForm::edit(&topic).without(1).ok_or("removable")?;
        let change = change(&Form::Topic(form.clone()))?.ok_or("complete")?;
        let context = context(true);
        let about = context.about(&change, &form.name, &form.original);
        let until = Timestamp::from_second(5_000)?;
        let page = context.confirm(&change, about, None, "approval".into(), until);
        let row = page.options.first().ok_or("no option")?;
        let exact = row.confirmation.as_deref().ok_or("no confirmation")?;
        assert!(exact.contains("Removes these hypotheses from the topic:\n  1. South is faster"));
        assert!(exact.contains("Compare both routes"));
        assert!(matches!(
            &row.command,
            Command::Domain(Domain::Topics(Action::Apply {
                change: applied, approval, until: end, review, ..
            })) if **applied == change && approval == "approval" && *end == until && review == REVIEW
        ));
        // Every other row only reads.
        assert_eq!(
            page.options
                .iter()
                .filter(|row| row.confirmation.is_some())
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn a_refused_change_leads_back_to_its_draft() -> TestResult {
        let form = Form::Topic(TopicForm::edit(&topic("active")?));
        let change = change(&form)?.ok_or("complete")?;
        let context = context(true);
        let until = Timestamp::from_second(5_000)?;
        let kept = Some(Box::new(form.clone()));
        let confirm = context.confirm(&change, String::new(), kept, "approval".into(), until);
        let mut pages = vec![confirm];
        for refused in [
            Outcome::Protected {
                id: "topic-1".into(),
            },
            Outcome::Conflict {
                id: "topic-1".into(),
                current_revision: Some(5),
            },
            Outcome::Conflict {
                id: "topic-1".into(),
                current_revision: None,
            },
        ] {
            let page = context.saved(&change, None, Some(&form), &refused);
            pages.push(page.ok_or("no page")?);
        }
        for page in pages {
            let drafts = page.options.iter().filter(|row| {
                matches!(
                    &row.command,
                    Command::Domain(Domain::Topics(Action::Form { form, check: false, .. }))
                        if matches!(&**form, Form::Topic(form) if form.expected == 4)
                )
            });
            assert_eq!(drafts.count(), 1);
            // Every row that only reads drops the draft and has to say so.
            for row in &page.options {
                if matches!(
                    row.command,
                    Command::Domain(Domain::Topics(Action::Read { .. } | Action::Open))
                ) {
                    assert_eq!(row.label, "Discard this draft");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_new_hypothesis_never_takes_a_known_id() -> TestResult {
        let mut form = TopicForm::edit(&topic("active")?)
            .without(1)
            .ok_or("removable")?;
        for _ in 0..2 {
            form.hypotheses.push(HypothesisDraft {
                id: None,
                statement: "South is faster".into(),
            });
        }
        let ids = |form: &TopicForm| -> TestResult<Vec<String>> {
            let change = change(&Form::Topic(form.clone()))?.ok_or("complete")?;
            let Edit::Save { content } = change.edit else {
                return Err("other change".into());
            };
            Ok(content.hypotheses.into_iter().map(|row| row.id).collect())
        };
        let first = ids(&form)?;
        assert_eq!(first[0], "h1");
        assert!(first[1] != first[2] && !first.contains(&"h2".to_owned()));
        assert_eq!(first, ids(&form)?);
        // Even an equal ID in the loaded topic leads to another one.
        let taken = hypothesis_id(&form, "topic-1", "South is faster", 1, &[])?;
        assert_ne!(
            taken,
            hypothesis_id(&form, "topic-1", "South is faster", 1, &[taken.clone()])?
        );
        Ok(())
    }

    #[test]
    fn only_available_measurements_become_evidence() -> TestResult {
        let run = |work: &str, evidence: &str| {
            json!({
                "work": work, "due_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:00:02Z",
                "outcome": {
                    "kind": "measured", "url": "https://example.org/",
                    "observed_at": "2026-01-01T00:00:01Z", "change": "baseline",
                    "digest": "ab".repeat(32), "evidence": evidence
                }
            })
        };
        let rows: Vec<AssistantRunRow> = serde_json::from_value(json!([
            run("work:1", "available"),
            run("work:2", "withdrawn"),
            {"work": "work:3", "due_at": "2026-01-01T00:00:00Z",
             "completed_at": "2026-01-01T00:00:02Z", "outcome": {"kind": "delivered"}}
        ]))?;
        let topic = topic("active")?;
        let page = context(true).runs(Some(&topic), "check-1", &rows, None, "3.checks");
        let used: Vec<_> = page
            .options
            .iter()
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::Topics(Action::Attach { run, .. })) => Some(run.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(used, ["work:1"]);
        // An empty filtered page still leads to the next one.
        let after = WorkId::try_from_str("work:3")?;
        let page =
            context(true).runs(Some(&topic), "check-1", &rows[1..], Some(&after), "3.checks");
        assert!(page.options.iter().any(|row| matches!(
            &row.command,
            Command::Domain(Domain::Topics(Action::Runs {
                after: Some(_),
                checks: Some(checks),
                ..
            })) if checks == "3.checks"
        )));
        // Each hypothesis has both sides, and the topic alone is possible.
        let page = context(true).attach(&topic, "check-1", &after, "https://example.org/");
        assert_eq!(previews(&page.options).len(), 5);
        Ok(())
    }

    #[test]
    fn a_shown_command_repeats_exactly_the_previewed_change() -> TestResult {
        let until = Timestamp::from_second(5_000)?;
        for edit in [
            Edit::ReviewHypothesis {
                hypothesis: "h1".into(),
                status: Status::Rejected,
                reason: "-It's; $(not) \"true\"".into(),
            },
            Edit::AddEvidence {
                hypothesis: Some("h1".into()),
                stance: Some(Stance::Against),
                schedule: "check-1".into(),
                run: WorkId::try_from_str("work:1")?,
            },
            Edit::SetState {
                state: TopicState::Paused,
            },
        ] {
            let change = Change {
                id: "topic-1".into(),
                expected: 4,
                edit,
            };
            assert!(matches!(
                parsed(&command(&change, REVIEW))?,
                Action::Preview { change: shown, about: None, review }
                    if *shown == change && review == REVIEW
            ));
            let page = context(true).confirm(
                &change,
                String::new(),
                None,
                "approval".into(),
                until,
            );
            assert!(matches!(
                parsed(&page.commands[0])?,
                Action::Apply { change: shown, approval, until: end, .. }
                    if *shown == change && approval == "approval" && end == until
            ));
        }
        for wrong in [
            "topics state --id topic-1 --expected 4 --state paused --review 7.a --confirm x",
            "topics add-evidence --id t --expected 4 --schedule s --run w --stance for --review 7.a",
            "topics save --id topic-1 --review 7.a",
        ] {
            assert!(parsed(wrong).is_err(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn the_whole_text_comes_from_bounded_json() -> TestResult {
        let text = json!({"title": "Routes", "objective": "Compare"}).to_string();
        let first = content(text.as_bytes())?;
        assert!(first.baseline.is_none() && first.next_review_at.is_none());
        // The same new text names the same topic.
        assert_eq!(topic_id(&first)?, topic_id(&content(text.as_bytes())?)?);
        assert!(content(" ".repeat(CONTENT_BYTES + 1).as_bytes()).is_err());
        let settled = json!({"title": "Routes", "objective": "x", "status": "open"}).to_string();
        assert!(content(settled.as_bytes()).is_err());
        Ok(())
    }
}
