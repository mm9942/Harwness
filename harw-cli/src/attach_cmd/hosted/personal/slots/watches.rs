//! Sources the assistant keeps an eye on. Every page is one host read. A draft
//! is plain local data, and only a host preview makes one change confirmable.
//! A watch reads only state, title and times the owner may already see.
//! Nothing is sent twice, except that a request for which another server is
//! still being asked is repeated unchanged. The handle of a job list entry is
//! never shown.

use std::{
    num::{NonZeroU16, NonZeroU64},
    time::{Duration, Instant},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            watches::{
                Action, Draft, End, Input, Limits, Target, USUAL_LIMITS, Wanted, clock, compared,
                decision, event, events, field, freshness, gap, kind, minute, missing, outcome,
                refused, status, target, title, wait,
            },
            work_list,
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::NodeId;
use harwness_sdk::{
    ASSISTANT_MAX_WATCHES, ASSISTANT_WATCHES_PAGE, ASSISTANT_WORK_PAGE,
    AssistantWatchChange as Change, AssistantWatchDecisionOutcome as Followed,
    AssistantWatchDecisionRow as DecisionRow, AssistantWatchDecisionsAction as Decide,
    AssistantWatchDecisionsChange as Switch, AssistantWatchDecisionsResult as Decided,
    AssistantWatchDecisionsStatus as DecisionsStatus, AssistantWatchDecisionsSwitch as Switched,
    AssistantWatchDecisionsTerms as Terms, AssistantWatchEvent as Event,
    AssistantWatchField as Field, AssistantWatchPredicate as Predicate, AssistantWatchRow as Row,
    AssistantWatchSource as Source, AssistantWatchStatus as Status, AssistantWatchesAction as Call,
    AssistantWatchesReply as Reply, AssistantWatchesRequest, AssistantWatchesResult as Outcome,
    AssistantWorkKind, AssistantWorkListAction, AssistantWorkListResult, AssistantWorkRow,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// Binds the pages of the watches.
const WATCHES: &str = "harw.cli.personal.watches.v1";
/// Host data is shown no longer than this, whatever the grant allows.
const PAGE_TIME: Duration = Duration::from_secs(90);
/// The list does not wait longer for the decisions beside it.
const DECISIONS_TIME: Duration = Duration::from_secs(20);
const MAX_DAYS: u16 = 365;
/// Pauses before the same request is repeated while another server is asked.
const WAITS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];
const SOURCE_ERROR: &str = "Die Angaben passen nicht zur Quelle. Jede Quelle außer approvals braucht --target, und --node gilt nur für session und job.";
const REPORT_ERROR: &str = "Diese Quelle meldet das nicht. approvals meldet nur waiting, node nur unreachable und available, und --change gilt für beide nicht. Den Titel gibt es nur bei session und project.";
const END_ERROR: &str = "Die Bestätigung braucht --expires-at aus der unveränderten Vorschau.";
const CLOCK_ERROR: &str = "Eine Uhrzeit hat die Form HH:MM, zum Beispiel 08:00.";
const QUIET_ERROR: &str = "Beginn und Ende der Ruhezeit müssen verschieden sein.";

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && !chat.watches.refused,
    menu: true,
    run,
    ..Slot::HIDDEN
};

#[derive(Default)]
pub(in super::super) struct State {
    /// The host has refused the function for this selection.
    refused: bool,
    /// Whether the host answers about the decisions after an event. None means
    /// that it never answered.
    decisions: Option<bool>,
}

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.watches(action))
}

/// Zeigt Beobachtungen, legt sie nach Vorschau an oder beendet sie. Eine
/// Beobachtung liest keine Unterhaltung und kann nichts freigeben.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Listet die Beobachtungen.
    List {
        /// Fortsetzung der vorigen Seite.
        #[arg(long, requires = "review")]
        after: Option<String>,
        /// Prüfwert der gezeigten Seite.
        #[arg(long)]
        review: Option<String>,
    },
    /// Legt eine Beobachtung nach Vorschau an.
    Add {
        #[arg(long, value_enum)]
        source: SourceChoice,
        /// Kennung der Quelle. Nur approvals hat keine.
        #[arg(long)]
        target: Option<String>,
        /// Knoten der Quelle, ohne Angabe der Koordinator. Nur für session und
        /// job.
        #[arg(long)]
        node: Option<String>,
        /// Gemeldete Ereignisse, durch Kommas getrennt.
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "change")]
        on: Vec<EventChoice>,
        /// Meldet stattdessen jede Änderung dieser Angaben.
        #[arg(long, value_enum, value_delimiter = ',')]
        change: Vec<FieldChoice>,
        /// Sekunden zwischen zwei Prüfungen, sonst 300.
        #[arg(long, requires = "change", value_parser = clap::value_parser!(u32).range(60..=86_400))]
        every: Option<u32>,
        /// Endet nach so vielen Tagen, sonst nach 7.
        #[arg(long, conflicts_with = "expires_at", value_parser = clap::value_parser!(u16).range(1..=365))]
        days: Option<u16>,
        /// Genaues Ende.
        #[arg(long)]
        expires_at: Option<Timestamp>,
        /// Meldet jedes Ereignis statt nur das erste.
        #[arg(long)]
        every_event: bool,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Beendet eine Beobachtung nach Vorschau.
    Remove {
        #[arg(long)]
        id: String,
        /// Gezeigte Revision der Beobachtung.
        #[arg(long)]
        expected: u64,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Schaltet die Entscheidungen nach einem Ereignis ein oder aus. Ihren
    /// Stand zeigt die Liste.
    Decisions {
        #[command(subcommand)]
        operation: SwitchOperation,
    },
}

#[derive(Debug, Subcommand)]
enum SwitchOperation {
    /// Schaltet sie nach Vorschau ein oder ändert ihre Grenzen.
    On {
        /// Höchstens so viele Entscheidungen am Tag.
        #[arg(long, default_value_t = USUAL_LIMITS.per_day, value_parser = clap::value_parser!(u8).range(1..=24))]
        per_day: u8,
        /// Beginn der Ruhezeit als HH:MM.
        #[arg(long, default_value = "22:00", value_parser = time_of_day)]
        quiet_from: u16,
        /// Ende der Ruhezeit als HH:MM.
        #[arg(long, default_value = "08:00", value_parser = time_of_day)]
        quiet_until: u16,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Schaltet sie nach Vorschau aus.
    Off {
        #[command(flatten)]
        confirmation: Confirmation,
    },
}

fn time_of_day(text: &str) -> Result<u16, String> {
    minute(text).ok_or_else(|| CLOCK_ERROR.into())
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
enum SourceChoice {
    Session,
    Project,
    Job,
    Goal,
    Node,
    Approvals,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum EventChoice {
    Waiting,
    Completed,
    Failed,
    Blocked,
    Stale,
    Unreachable,
    Available,
}

impl From<EventChoice> for Event {
    fn from(choice: EventChoice) -> Self {
        match choice {
            EventChoice::Waiting => Self::Waiting,
            EventChoice::Completed => Self::Completed,
            EventChoice::Failed => Self::Failed,
            EventChoice::Blocked => Self::Blocked,
            EventChoice::Stale => Self::Stale,
            EventChoice::Unreachable => Self::Unreachable,
            EventChoice::Available => Self::Available,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum FieldChoice {
    State,
    Title,
}

impl From<FieldChoice> for Field {
    fn from(choice: FieldChoice) -> Self {
        match choice {
            FieldChoice::State => Self::State,
            FieldChoice::Title => Self::Title,
        }
    }
}

impl SourceChoice {
    fn source(self, id: Option<&str>, node: Option<String>) -> Option<Source> {
        let node = node.map(NodeId::try_from).transpose().ok()?;
        let target = match self {
            Self::Approvals => {
                return (id.is_none() && node.is_none()).then_some(Source::Approvals);
            }
            Self::Session => Target::Session,
            Self::Project => Target::Project,
            Self::Job => Target::Job,
            Self::Goal => Target::Goal,
            Self::Node => Target::Node,
        };
        target.source(node, id?)
    }
}

/// Every named item once, in the order of the command line.
fn once<T: PartialEq>(items: impl IntoIterator<Item = impl Into<T>>) -> Vec<T> {
    let mut found: Vec<T> = Vec::new();
    for item in items {
        let item = item.into();
        if !found.contains(&item) {
            found.push(item);
        }
    }
    found
}

/// What the owner asked for, or None if this source does not report it.
fn predicate(
    source: &Source,
    on: Vec<EventChoice>,
    change: Vec<FieldChoice>,
    every: Option<u32>,
) -> Option<Predicate> {
    if !change.is_empty() {
        let fields: Vec<Field> = once(change);
        return fields
            .iter()
            .all(|item| compared(source).contains(item))
            .then(|| Predicate::Change {
                fields,
                poll_seconds: every.unwrap_or(300),
            });
    }
    if on.is_empty() {
        return Some(Draft::new(source.clone(), None).predicate);
    }
    let on: Vec<Event> = once(on);
    on.iter()
        .all(|item| events(source).contains(item))
        .then_some(Predicate::Events { on })
}

impl Confirmation {
    fn action(self, wanted: Wanted) -> Result<Action, String> {
        let (Some(approval), Some(until)) = (self.confirm, self.until) else {
            return Ok(Action::Preview {
                wanted: Box::new(wanted),
                about: None,
                draft: None,
                review: self.review,
            });
        };
        Ok(Action::Apply {
            // Only a preview may count the days, else the end would move.
            change: Box::new(exact(wanted, None)?),
            draft: None,
            approval,
            until,
            review: self.review,
        })
    }

    fn switch(self, change: Switch) -> Action {
        let review = self.review;
        match (self.confirm, self.until) {
            (Some(approval), Some(until)) => Action::ApplySwitch {
                change,
                approval,
                until,
                review,
            },
            _ => Action::PreviewSwitch { change, review },
        }
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        match self.operation {
            Operation::List { after, review } => Ok(match (after, review) {
                (None, None) => Action::Open,
                (after, review) => Action::Page {
                    after,
                    review: review.unwrap_or_default(),
                },
            }),
            Operation::Add {
                source,
                target,
                node,
                on,
                change,
                every,
                days,
                expires_at,
                every_event,
                confirmation,
            } => {
                let source = source.source(target.as_deref(), node).ok_or(SOURCE_ERROR)?;
                let predicate = predicate(&source, on, change, every).ok_or(REPORT_ERROR)?;
                confirmation.action(Wanted::Create {
                    source,
                    predicate,
                    end: expires_at.map_or(End::Days(days.unwrap_or(7)), End::At),
                    max_events: (!every_event).then_some(NonZeroU16::MIN),
                })
            }
            Operation::Remove {
                id,
                expected,
                confirmation,
            } => confirmation.action(Wanted::Remove { id, expected }),
            Operation::Decisions { operation } => match operation {
                SwitchOperation::On {
                    per_day,
                    quiet_from,
                    quiet_until,
                    confirmation,
                } => {
                    let limits = Limits {
                        per_day,
                        quiet_from_minute: quiet_from,
                        quiet_until_minute: quiet_until,
                    };
                    if !limits.valid() {
                        return Err(QUIET_ERROR.into());
                    }
                    Ok(confirmation.switch(Switch::On { limits }))
                }
                SwitchOperation::Off { confirmation } => Ok(confirmation.switch(Switch::Off {})),
            },
        }
    }
}

/// Whole seconds from the clock of the host.
fn ends_at(clock: Timestamp, days: u16) -> Result<Timestamp, String> {
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(CHANGED.into());
    }
    Timestamp::from_second(clock.as_second())
        .and_then(|clock| clock.checked_add(SignedDuration::from_hours(i64::from(days) * 24)))
        .map_err(|_| CHANGED.into())
}

/// The change with its name and its exact end. The same watch always gets the
/// same name, so the host can tell a repeated request from another one.
fn exact(wanted: Wanted, clock: Option<Timestamp>) -> Result<Change, String> {
    Ok(match wanted {
        Wanted::Create {
            source,
            predicate,
            end,
            max_events,
        } => {
            let expires_at = match end {
                End::At(time) => time,
                End::Days(days) => ends_at(clock.ok_or(END_ERROR)?, days)?,
            };
            let digest = digest(&(
                "harw.cli.personal.watches.watch.v1",
                &source,
                &predicate,
                expires_at,
                max_events,
            ))?;
            Change::Create {
                id: format!("watch-{}", &digest[..32]),
                source,
                predicate,
                expires_at: Some(expires_at),
                max_events,
            }
        }
        Wanted::Remove { id, expected } => Change::Remove { id, expected },
    })
}

#[derive(Debug, Eq, PartialEq)]
enum Refusal {
    /// The function is not installed for this device.
    NotOffered,
    /// The owner has not released it.
    NotShared,
    /// The release of the shown page is no longer the current one.
    Changed,
    /// The host does not know the decisions, or their answer cannot be read.
    /// The watches themselves are not affected.
    Unknown,
}

enum Answer {
    /// The reply, the end of its page and the token of the next page.
    Reply(Box<Reply>, Instant, String),
    Refused(Refusal),
    /// A change was sent and its effect is unknown.
    Lost,
    /// The other server is being asked. Nothing was changed.
    Busy,
}

/// Whether Busy for this request means that another server is being asked. The
/// host answers so before any write, so the identical request may follow.
fn asks_elsewhere(action: &Call) -> bool {
    let (Call::Preview { change } | Call::Apply { change, .. }) = action else {
        return false;
    };
    matches!(
        change,
        Change::Create { source, .. }
            if source.node().is_some() && !matches!(source, Source::Node { .. })
    )
}

/// The decisions after an event as the list shows them. A failed read is never
/// shown as switched off.
enum Decisions {
    /// This host never answered about them.
    Hidden,
    /// They were shown before, but cannot be read now.
    Unread,
    /// The status, whether it may be changed here and the end of its page.
    Shown(Box<DecisionsStatus>, bool, Instant),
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

/// Binds a page and its rows to the exact selection, grant and release.
fn token(
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(WATCHES, binding, selection, grant, sharing))?;
    Ok(format!("{sharing}.{digest}"))
}

/// The release of the page that this token came from.
fn reviewed(
    review: &str,
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
) -> Result<NonZeroU64, String> {
    let sharing = review
        .split_once('.')
        .and_then(|(sharing, _)| sharing.parse().ok())
        .ok_or(CHANGED)?;
    if token(binding, selection, grant, sharing)? != review {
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
        command: Command::Domain(Domain::Watches(action)),
        confirmation: None,
    }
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

fn joined<T: Serialize>(items: &[T]) -> String {
    items.iter().map(word).collect::<Vec<_>>().join(",")
}

/// The CLI call that previews this change. None for an entry of the job list,
/// because its handle is never shown.
fn command(change: &Change, review: &str) -> Option<String> {
    let rest = match change {
        Change::Create {
            source,
            predicate,
            expires_at,
            max_events,
            ..
        } => {
            let source = match source {
                Source::Approvals => "approvals".to_owned(),
                Source::Node { node } => format!("node --target={}", quoted(node.as_str())),
                source => {
                    let (choice, node, id) = Target::split(source)?;
                    let choice = match choice {
                        Target::Session => "session",
                        Target::Project => "project",
                        Target::Job => "job",
                        Target::Goal => "goal",
                        Target::Node => return None,
                    };
                    // The equals sign allows an ID that starts with a hyphen.
                    let node = node.map_or_else(String::new, |node| {
                        format!(" --node={}", quoted(node.as_str()))
                    });
                    format!("{choice} --target={}{node}", quoted(id))
                }
            };
            let report = match predicate {
                Predicate::Events { on } => format!("--on {}", joined(on)),
                Predicate::Change {
                    fields,
                    poll_seconds,
                } => format!("--change {} --every {poll_seconds}", joined(fields)),
            };
            let end = (*expires_at)?;
            let every = if max_events.is_none() {
                " --every-event"
            } else {
                ""
            };
            format!("add --source {source} {report} --expires-at {end}{every}")
        }
        Change::Remove { id, expected } => {
            format!("remove --id {} --expected {expected}", quoted(id))
        }
    };
    Some(format!("watches {rest} --review {review}"))
}

/// The CLI call that previews this switch.
fn switch_command(change: &Switch, review: &str) -> String {
    match change {
        Switch::On { limits } => format!(
            "watches decisions on --per-day {} --quiet-from {} --quiet-until {} --review {review}",
            limits.per_day,
            clock(limits.quiet_from_minute),
            clock(limits.quiet_until_minute)
        ),
        Switch::Off {} => format!("watches decisions off --review {review}"),
    }
}

/// The handle of a job list entry stays out of the JSON output, too.
fn without_handle(mut value: Value) -> Value {
    fn clean(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(clean),
            Value::Object(fields) => {
                if fields.get("kind").and_then(Value::as_str) == Some("work") {
                    fields.remove("work");
                }
                fields.values_mut().for_each(clean);
            }
            _ => {}
        }
    }
    clean(&mut value);
    value
}

impl Context<'_> {
    fn text(&self, key: &str, english: &'static str) -> &'static str {
        tr_for(self.language, key, english)
    }

    fn with(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.language, key, english, args)
    }

    fn at(&self, key: &str, english: &str, time: Timestamp) -> String {
        self.with(key, english, &[("time", &time.to_string())])
    }

    fn form_row(&self, label: String, draft: Draft) -> OptionRow {
        let action = Action::Form {
            draft: Box::new(draft),
            review: self.review.to_owned(),
        };
        offer(label, action)
    }

    fn input(&self, label: &str, input: Input) -> OptionRow {
        OptionRow {
            label: label.to_owned(),
            command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Watches(input))),
            confirmation: None,
        }
    }

    fn to_list(&self) -> OptionRow {
        let label = self.text("uia_watches.to_list", "Back to the list");
        offer(label.into(), Action::Open)
    }

    fn to_new(&self) -> OptionRow {
        let label = self.text("uia_watches.new", "New watch");
        let review = self.review.to_owned();
        offer(label.into(), Action::New { review })
    }

    fn effect(&self) -> String {
        self.text(
            "uia_watches.effect",
            "A watch reads only state, title and times you may already see. It reads no conversation, sends nothing to the source and cannot approve anything.",
        )
        .into()
    }

    /// Kind, ID and node. The handle of a job list entry is never shown.
    fn source(&self, source: &Source) -> String {
        let name = kind(self.language, source);
        match (source, Target::split(source)) {
            (Source::Node { node }, _) => format!("{name}: {}", node.as_str()),
            (_, Some((_, Some(node), id))) => format!(
                "{name}: {id} · {}: {}",
                target(self.language, Target::Node),
                node.as_str()
            ),
            (_, Some((_, None, id))) => format!("{name}: {id}"),
            (_, None) => name.to_owned(),
        }
    }

    /// Never a single hour or minute, so that no language needs a singular.
    fn pause(&self, seconds: u32) -> String {
        let (key, english, count) = if seconds > 3_600 && seconds.is_multiple_of(3_600) {
            ("uia_watches.hours", "{count} hours", seconds / 3_600)
        } else if seconds > 60 && seconds.is_multiple_of(60) {
            ("uia_watches.minutes", "{count} minutes", seconds / 60)
        } else {
            ("uia_watches.seconds", "{count} seconds", seconds)
        };
        self.with(key, english, &[("count", &count.to_string())])
    }

    fn reports(&self, predicate: &Predicate) -> String {
        match predicate {
            Predicate::Events { on } => {
                let names: Vec<_> = on.iter().map(|item| event(self.language, *item)).collect();
                self.with(
                    "uia_watches.reports",
                    "Reports: {events}",
                    &[("events", &names.join(", "))],
                )
            }
            Predicate::Change {
                fields,
                poll_seconds,
            } => {
                let names: Vec<_> = fields
                    .iter()
                    .map(|item| field(self.language, *item))
                    .collect();
                self.with(
                    "uia_watches.reports_change",
                    "Reports a change of: {fields}. Checked every {pause}.",
                    &[
                        ("fields", &names.join(", ")),
                        ("pause", &self.pause(*poll_seconds)),
                    ],
                )
            }
        }
    }

    fn once(&self) -> &'static str {
        self.text("uia_watches.once", "Reports once, then stops")
    }

    fn end(&self, expires_at: Option<Timestamp>, max_events: Option<NonZeroU16>) -> Vec<String> {
        let mut rows = Vec::new();
        if expires_at.is_none() && max_events.is_none() {
            let text = self.text("uia_watches.endless", "No end. It runs until you end it.");
            rows.push(text.into());
        }
        if let Some(time) = expires_at {
            rows.push(self.at("uia_watches.ends", "Ends: {time}", time));
        }
        match max_events.map(NonZeroU16::get) {
            Some(1) => rows.push(self.once().into()),
            Some(count) => rows.push(self.with(
                "uia_watches.max_events",
                "Stops after this many events: {count}",
                &[("count", &count.to_string())],
            )),
            None => {}
        }
        rows
    }

    /// Title or, without one, the kind of the source.
    fn name(&self, row: &Row) -> String {
        row.label
            .clone()
            .unwrap_or_else(|| self.source(&row.source))
    }

    fn row(&self, row: &Row) -> Vec<String> {
        let mut facts = Vec::new();
        if row.label.is_some() {
            facts.push(self.source(&row.source));
        }
        facts.push(self.reports(&row.predicate));
        let state = status(self.language, row.status);
        facts.push(if row.status == Status::AccessLost {
            state.into()
        } else {
            self.with(
                "uia_watches.status",
                "Status: {status}",
                &[("status", state)],
            )
        });
        facts.push(self.with(
            "uia_watches.freshness",
            "Data: {freshness}",
            &[("freshness", freshness(self.language, row.freshness))],
        ));
        facts.push(row.last_verified_at.map_or_else(
            || {
                self.text("uia_watches.never_checked", "Never checked")
                    .into()
            },
            |time| self.at("uia_watches.last_check", "Last check: {time}", time),
        ));
        if let Some(found) = row.gap {
            facts.push(self.with(
                "uia_watches.gap",
                "{reason} since {time}. Events since then may be missing.",
                &[
                    ("reason", gap(self.language, found.reason)),
                    ("time", &found.since.to_string()),
                ],
            ));
        }
        facts.push(self.with(
            "uia_watches.events",
            "Reported events: {count}",
            &[("count", &row.events.to_string())],
        ));
        if let Some(time) = row.last_event_at {
            facts.push(self.at("uia_watches.last_event", "Last event: {time}", time));
        }
        facts.extend(self.end(row.expires_at, row.max_events));
        std::iter::once(self.name(row))
            .chain(facts.into_iter().map(|fact| format!("  {fact}")))
            .collect()
    }

    fn list(&self, rows: &[Row], next: Option<&str>, total: Option<u32>) -> Page {
        let mut page = Page {
            text: vec![self.effect()],
            ..Page::default()
        };
        // An unknown total is left out. It is not zero.
        if let Some(total) = total {
            page.text.push(self.with(
                "uia_watches.total",
                "Watches in total: {count}",
                &[("count", &total.to_string())],
            ));
        }
        if rows.is_empty() {
            page.text
                .push(self.text("uia_watches.empty", "No watches to show.").into());
        }
        for row in rows {
            let words = self.row(row);
            page.text.extend(words.iter().cloned());
            if self.writable {
                let label = self.with(
                    "uia_watches.end_watch",
                    "End watch: {title}",
                    &[("title", &self.name(row))],
                );
                let change = Change::Remove {
                    id: row.id.clone(),
                    expected: row.revision,
                };
                page.commands.extend(command(&change, self.review));
                page.options.push(offer(
                    label,
                    Action::Preview {
                        wanted: Box::new(Wanted::Remove {
                            id: row.id.clone(),
                            expected: row.revision,
                        }),
                        about: Some(words.join("\n")),
                        draft: None,
                        review: self.review.to_owned(),
                    },
                ));
            }
        }
        if let Some(after) = next {
            let label = self.text("uia_watches.next_page", "Next page");
            page.options.push(offer(
                label.into(),
                Action::Page {
                    after: Some(after.to_owned()),
                    review: self.review.to_owned(),
                },
            ));
            page.commands.push(format!(
                "watches list --after={} --review {}",
                quoted(after),
                self.review
            ));
        }
        if self.writable {
            page.options.push(self.to_new());
            page.commands.push(format!(
                "watches add --source SOURCE --review {}",
                self.review
            ));
        } else {
            page.text.push(
                self.text(
                    "uia_watches.read_only",
                    "This device may only read the watches.",
                )
                .into(),
            );
        }
        let label = self.text("uia_watches.reload", "Read the watches again");
        page.options.push(offer(label.into(), Action::Open));
        page
    }

    fn choose(&self, jobs: bool) -> Page {
        let mut page = Page {
            text: vec![
                self.text("uia_watches.choose_source", "What should be watched?")
                    .into(),
                self.effect(),
            ],
            ..Page::default()
        };
        page.options.push(self.form_row(
            kind(self.language, &Source::Approvals).into(),
            Draft::new(Source::Approvals, None),
        ));
        if jobs {
            page.options.push(offer(
                self.text(
                    "uia_watches.choose_job",
                    "Choose an entry from the job list",
                )
                .into(),
                Action::Jobs {
                    after: None,
                    review: self.review.to_owned(),
                },
            ));
        }
        for choice in [
            Target::Session,
            Target::Project,
            Target::Job,
            Target::Goal,
            Target::Node,
        ] {
            let label = self.with(
                "uia_watches.enter_id",
                "Enter an ID: {kind}",
                &[("kind", target(self.language, choice))],
            );
            let input = Input::source(choice, self.review.to_owned());
            page.options.push(self.input(&label, input));
        }
        page.options.push(self.to_list());
        page
    }

    /// The host watches only jobs and cycles of the work list.
    fn jobs(&self, rows: &[AssistantWorkRow], next: Option<&str>) -> Page {
        let rows = rows
            .iter()
            .filter(|row| matches!(row.kind, AssistantWorkKind::Job | AssistantWorkKind::Cycle))
            .collect::<Vec<_>>();
        let mut page = Page {
            text: vec![
                self.text(
                    "uia_watches.choose_job",
                    "Choose an entry from the job list",
                )
                .into(),
            ],
            ..Page::default()
        };
        if rows.is_empty() {
            page.text.push(
                self.text("uia_watches.no_jobs", "No entries to choose from.")
                    .into(),
            );
        }
        for row in rows {
            let name = work_list::kind(self.language, row.kind);
            let label = match &row.title {
                Some(title) => format!(
                    "{name}: {title} · {}",
                    work_list::state(self.language, row.state)
                ),
                None => format!("{name} · {}", work_list::state(self.language, row.state)),
            };
            let source = Source::Work {
                work: row.work.clone(),
            };
            page.options
                .push(self.form_row(label, Draft::new(source, row.title.clone())));
        }
        if let Some(after) = next {
            let label = self.text("uia_watches.next_page", "Next page");
            page.options.push(offer(
                label.into(),
                Action::Jobs {
                    after: Some(after.to_owned()),
                    review: self.review.to_owned(),
                },
            ));
        }
        page.options.push(self.to_new());
        page.options.push(self.to_list());
        page
    }

    fn after_days(&self, days: u16) -> String {
        if days == 1 {
            return self
                .text("uia_watches.after_day", "Ends after 1 day")
                .into();
        }
        self.with(
            "uia_watches.after_days",
            "Ends after {days} days",
            &[("days", &days.to_string())],
        )
    }

    fn form(&self, draft: &Draft) -> Page {
        let mut page = Page {
            text: vec![
                self.text("uia_watches.draft", "Draft. Nothing is created yet.")
                    .into(),
            ],
            ..Page::default()
        };
        page.text.extend(draft.about.clone());
        page.text.push(self.source(&draft.source));
        page.text.push(self.reports(&draft.predicate));
        page.text.push(self.after_days(draft.days));
        page.text.push(if draft.once {
            self.once().into()
        } else {
            self.every_event().into()
        });
        if matches!(
            draft.source,
            Source::Session { node: Some(_), .. } | Source::Job { node: Some(_), .. }
        ) {
            let text = self.text(
                "uia_watches.elsewhere_wait",
                "The other server is asked first. This can take a moment, and the same request is repeated a few times.",
            );
            page.text.push(text.into());
        }
        page.text.push(self.effect());
        page.options.push(offer(
            self.text("uia_watches.check", "Check this watch").into(),
            Action::Preview {
                wanted: Box::new(draft.wanted()),
                about: draft.about.clone(),
                draft: Some(Box::new(draft.clone())),
                review: self.review.to_owned(),
            },
        ));
        if draft.source.elsewhere() && Target::split(&draft.source).is_some() {
            let label = self.text("uia_watches.set_node", "Set the node of the source");
            let input = Input::node(draft.clone(), self.review.to_owned());
            page.options.push(self.input(label, input));
        }
        self.form_reports(&mut page, draft);
        for days in [1, 7, 30, 90] {
            if days != draft.days {
                let next = Draft {
                    days,
                    ..draft.clone()
                };
                page.options
                    .push(self.form_row(self.after_days(days), next));
            }
        }
        let next = Draft {
            once: !draft.once,
            ..draft.clone()
        };
        let label = if draft.once {
            self.every_event()
        } else {
            self.once()
        };
        page.options.push(self.form_row(label.into(), next));
        let label = self.text("uia_watches.discard", "Discard this draft");
        page.options.push(offer(label.into(), Action::Open));
        page
    }

    fn every_event(&self) -> &'static str {
        self.text("uia_watches.every_event", "Reports every event")
    }

    fn toggle(&self, chosen: bool, name: &str) -> String {
        let args = [("name", name)];
        if chosen {
            self.with("uia_watches.leave_out", "Do not report: {name}", &args)
        } else {
            self.with("uia_watches.add", "Also report: {name}", &args)
        }
    }

    /// Only what this source accepts. The last entry cannot be left out.
    fn form_reports(&self, page: &mut Page, draft: &Draft) {
        let switch = match &draft.predicate {
            Predicate::Events { on } => {
                for item in events(&draft.source) {
                    if let Some(next) = draft.with_event(*item) {
                        let label = self.toggle(on.contains(item), event(self.language, *item));
                        page.options.push(self.form_row(label, next));
                    }
                }
                self.text(
                    "uia_watches.to_changes",
                    "Check regularly for any change instead",
                )
            }
            Predicate::Change {
                fields,
                poll_seconds,
            } => {
                for item in compared(&draft.source) {
                    if let Some(next) = draft.with_field(*item) {
                        let label = self.toggle(fields.contains(item), field(self.language, *item));
                        page.options.push(self.form_row(label, next));
                    }
                }
                for seconds in [60, 300, 3_600, 86_400] {
                    if seconds != *poll_seconds {
                        let label = self.with(
                            "uia_watches.check_every",
                            "Check every {pause}",
                            &[("pause", &self.pause(seconds))],
                        );
                        let next = draft.with(Predicate::Change {
                            fields: fields.clone(),
                            poll_seconds: seconds,
                        });
                        page.options.push(self.form_row(label, next));
                    }
                }
                self.text("uia_watches.to_events", "Report certain events instead")
            }
        };
        if let Some(next) = draft.switched() {
            page.options.push(self.form_row(switch.into(), next));
        }
    }

    /// The whole change as the owner confirms it.
    fn whole(&self, change: &Change, about: Option<&str>) -> String {
        let mut rows = Vec::new();
        match change {
            Change::Create {
                source,
                predicate,
                expires_at,
                max_events,
                ..
            } => {
                rows.push(
                    self.text("uia_watches.creates", "Creates this watch:")
                        .to_owned(),
                );
                rows.extend(about.map(str::to_owned));
                rows.push(self.source(source));
                rows.push(self.reports(predicate));
                rows.extend(self.end(*expires_at, *max_events));
            }
            Change::Remove { .. } => {
                rows.push(
                    self.text("uia_watches.removes", "Ends this watch:")
                        .to_owned(),
                );
                rows.extend(about.map(str::to_owned));
            }
        }
        rows.push(self.effect());
        rows.join("\n")
    }

    fn confirm(
        &self,
        change: Change,
        about: Option<&str>,
        draft: Option<Box<Draft>>,
        approval: String,
        until: Timestamp,
    ) -> Page {
        let whole = self.whole(&change, about);
        let back = self.back(draft.as_deref());
        let commands = command(&change, self.review)
            .map(|command| format!("{command} --confirm {approval} --until {until}"));
        let label = match &change {
            Change::Create { .. } => self.text("uia_watches.create", "Create this watch"),
            Change::Remove { .. } => self.text("uia_watches.remove", "End this watch"),
        };
        let apply = OptionRow {
            label: label.into(),
            command: Command::Domain(Domain::Watches(Action::Apply {
                change: Box::new(change),
                draft,
                approval,
                until,
                review: self.review.to_owned(),
            })),
            confirmation: Some(whole.clone()),
        };
        let mut options = vec![apply];
        options.extend(back);
        Page {
            text: vec![whole],
            options,
            commands: commands.into_iter().collect(),
        }
    }

    /// A draft stays reachable until its watch exists.
    fn back(&self, draft: Option<&Draft>) -> Vec<OptionRow> {
        let mut rows = Vec::new();
        if let Some(draft) = draft {
            let label = self.text("uia_watches.to_draft", "Back to the draft");
            rows.push(self.form_row(label.into(), draft.clone()));
        }
        rows.push(self.to_list());
        rows
    }

    /// A final answer. None if this is not one.
    fn done(&self, draft: Option<&Draft>, result: &Outcome) -> Option<Page> {
        let text = match result {
            Outcome::Applied { row } => {
                let mut text = vec![
                    self.text("uia_watches.created", "The watch was created.")
                        .to_owned(),
                ];
                text.extend(self.row(row));
                return Some(Page {
                    text,
                    options: vec![self.to_list()],
                    commands: Vec::new(),
                });
            }
            Outcome::Removed { .. } => {
                return Some(Page {
                    text: vec![
                        self.text("uia_watches.removed", "The watch was ended.")
                            .into(),
                    ],
                    options: vec![self.to_list()],
                    commands: Vec::new(),
                });
            }
            Outcome::LimitReached => self.text(
                "uia_watches.limit",
                "32 watches are the maximum. End one first.",
            ),
            Outcome::Conflict => self.changed(),
            Outcome::Protected { reason: Some(why) } => refused(self.language, *why),
            Outcome::Protected { reason: None } => self.text(
                "uia_watches.protected",
                "This is not allowed for this device. Nothing was changed.",
            ),
            Outcome::Page { .. } | Outcome::Review { .. } | Outcome::Decisions { .. } => {
                return None;
            }
        };
        Some(Page {
            text: vec![text.into()],
            options: self.back(draft),
            commands: Vec::new(),
        })
    }

    /// The other server has not answered yet. Only the identical request is
    /// offered again, and a confirmation only until its review ends.
    fn asking(&self, request: &Call, about: Option<&str>, draft: Option<&Draft>) -> Page {
        let text = self.text(
            "uia_watches.still_asking",
            "The other server is still being asked. Nothing was changed.",
        );
        let again = self.text("uia_watches.ask_again", "Ask again");
        let mut page = Page {
            text: vec![text.into()],
            ..Page::default()
        };
        match request {
            Call::Preview { change } => {
                // The exact end, so that the change and its name stay the same.
                if let Change::Create {
                    source,
                    predicate,
                    expires_at: Some(end),
                    max_events,
                    ..
                } = change
                {
                    let wanted = Wanted::Create {
                        source: source.clone(),
                        predicate: predicate.clone(),
                        end: End::At(*end),
                        max_events: *max_events,
                    };
                    page.options.push(offer(
                        again.into(),
                        Action::Preview {
                            wanted: Box::new(wanted),
                            about: about.map(str::to_owned),
                            draft: draft.cloned().map(Box::new),
                            review: self.review.to_owned(),
                        },
                    ));
                    page.commands.extend(command(change, self.review));
                }
            }
            Call::Apply {
                change,
                review: approval,
                review_until,
            } if Timestamp::now() < *review_until => {
                page.options.push(OptionRow {
                    label: again.into(),
                    command: Command::Domain(Domain::Watches(Action::Apply {
                        change: Box::new(change.clone()),
                        draft: draft.cloned().map(Box::new),
                        approval: approval.clone(),
                        until: *review_until,
                        review: self.review.to_owned(),
                    })),
                    confirmation: Some(self.whole(change, about)),
                });
                page.commands
                    .extend(command(change, self.review).map(|command| {
                        format!("{command} --confirm {approval} --until {review_until}")
                    }));
            }
            _ => {}
        }
        page.options.extend(self.back(draft));
        page
    }

    fn changed(&self) -> &'static str {
        self.text(
            "uia_watches.changed",
            "The watch or its release has changed in the meantime. Nothing was changed. Read the watches again.",
        )
    }

    /// What the decisions do and do not do, in one place.
    fn decides(&self) -> String {
        self.text(
            "uia_watches.decisions_effect",
            "After an event of a watch, the assistant makes at most one short decision. It uses no tools and starts nothing. Suggestions wait for you.",
        )
        .into()
    }

    fn per_day(&self, limits: Limits) -> String {
        self.with(
            "uia_watches.decisions_per_day",
            "At most per day: {limit}",
            &[("limit", &limits.per_day.to_string())],
        )
    }

    fn quiet(&self, limits: Limits) -> String {
        self.with(
            "uia_watches.decisions_quiet",
            "Quiet time: {from} to {until}",
            &[
                ("from", &clock(limits.quiet_from_minute)),
                ("until", &clock(limits.quiet_until_minute)),
            ],
        )
    }

    fn zone(&self, zone: &str) -> String {
        self.with(
            "uia_watches.decisions_zone",
            "Time zone: {zone}",
            &[("zone", zone)],
        )
    }

    /// Off has no numbers. An unknown use is said in words and is never zero.
    fn switch(&self, switch: Option<&Switched>) -> Vec<String> {
        let Some(switch) = switch else {
            return vec![
                self.text("uia_watches.decisions_off", "Switched off")
                    .into(),
            ];
        };
        let limit = switch.limits.per_day.to_string();
        let mut rows = vec![
            self.text("uia_watches.decisions_on", "Switched on").into(),
            switch.used_today.map_or_else(
                || {
                    self.with(
                        "uia_watches.decisions_used_unknown",
                        "Today: unknown, at most {limit}",
                        &[("limit", &limit)],
                    )
                },
                |used| {
                    self.with(
                        "uia_watches.decisions_used",
                        "Today: {used} of {limit}",
                        &[("used", &used.to_string()), ("limit", &limit)],
                    )
                },
            ),
            self.quiet(switch.limits),
            self.zone(&switch.time_zone),
        ];
        if let Some(reason) = switch.waits_for {
            rows.push(self.with(
                "uia_watches.decisions_waits",
                "Waiting: {reason}",
                &[("reason", wait(self.language, reason))],
            ));
        }
        rows
    }

    /// The reason is text of a model and only ever shown as text.
    fn decision(&self, row: &DecisionRow) -> Vec<String> {
        let mut rows = vec![match row.kind {
            Some(kind) => format!("{} · {}", row.at, decision(self.language, kind)),
            None => row.at.to_string(),
        }];
        if !matches!(row.outcome, Followed::Asking | Followed::Interrupted) {
            let why = match (row.missing, &row.reason) {
                (Some(found), _) => missing(self.language, found).to_owned(),
                (None, Some(reason)) => self.with(
                    "uia_watches.decision_reason",
                    "Why: {reason}",
                    &[("reason", reason)],
                ),
                (None, None) => self
                    .text("uia_watches.decision_hidden", "The reason cannot be shown.")
                    .to_owned(),
            };
            rows.push(format!("  {why}"));
        }
        let outcome = self.with(
            "uia_watches.decision_outcome",
            "Outcome: {outcome}",
            &[("outcome", outcome(self.language, row.outcome))],
        );
        rows.push(format!("  {outcome}"));
        rows
    }

    fn preview_switch(&self, label: &str, change: Switch) -> OptionRow {
        offer(
            label.to_owned(),
            Action::PreviewSwitch {
                change,
                review: self.review.to_owned(),
            },
        )
    }

    fn limits_row(&self, label: String, limits: Limits) -> OptionRow {
        let review = self.review.to_owned();
        offer(label, Action::Limits { limits, review })
    }

    /// The block below the watches. The last decisions are shown while the
    /// switch is off, too.
    fn decisions(&self, page: &mut Page, status: &DecisionsStatus) {
        page.text.push(
            self.text("uia_watches.decisions", "Decisions after an event")
                .into(),
        );
        page.text.push(self.decides());
        page.text.extend(self.switch(status.switch.as_ref()));
        if status.recent.is_empty() {
            page.text.push(
                self.text("uia_watches.decisions_none", "No decisions yet.")
                    .into(),
            );
        } else {
            page.text.push(
                self.text("uia_watches.decisions_recent", "Last decisions")
                    .into(),
            );
            for row in &status.recent {
                page.text.extend(self.decision(row));
            }
        }
        if !self.writable {
            return;
        }
        let limits = status
            .switch
            .as_ref()
            .map_or(USUAL_LIMITS, |switch| switch.limits);
        let label = if status.switch.is_some() {
            self.text("uia_watches.decisions_change", "Change limits")
        } else {
            self.text("uia_watches.decisions_switch_on", "Switch decisions on")
        };
        page.options.push(self.limits_row(label.into(), limits));
        page.commands
            .push(switch_command(&Switch::On { limits }, self.review));
        if status.switch.is_some() {
            let label = self.text("uia_watches.decisions_switch_off", "Switch decisions off");
            page.options
                .push(self.preview_switch(label, Switch::Off {}));
            page.commands
                .push(switch_command(&Switch::Off {}, self.review));
        }
    }

    /// The local form. Only the host names the time zone and the model.
    fn limits(&self, limits: Limits) -> Page {
        let mut page = Page {
            text: vec![
                self.text(
                    "uia_watches.decisions_draft",
                    "Draft. Nothing is switched yet.",
                )
                .into(),
                self.per_day(limits),
                self.quiet(limits),
                self.decides(),
            ],
            ..Page::default()
        };
        let label = self.text("uia_watches.decisions_check", "Check these limits");
        page.options
            .push(self.preview_switch(label, Switch::On { limits }));
        let label = self.text("uia_watches.decisions_set_quiet", "Set the quiet time");
        let input = Input::quiet(limits, self.review.to_owned());
        page.options.push(self.input(label, input));
        for per_day in [1, 2, 4, 8, 12, 24] {
            if per_day != limits.per_day {
                let next = Limits { per_day, ..limits };
                page.options.push(self.limits_row(self.per_day(next), next));
            }
        }
        page.options.push(self.to_list());
        page
    }

    /// Everything the owner confirms with this switch.
    fn whole_switch(&self, change: &Switch, terms: Option<&Terms>) -> String {
        let Switch::On { limits } = change else {
            return self
                .text(
                    "uia_watches.decisions_turns_off",
                    "Switches the decisions off. What is still open is dropped.",
                )
                .into();
        };
        let mut rows = vec![
            self.text(
                "uia_watches.decisions_turns_on",
                "Switches the decisions on with these limits:",
            )
            .to_owned(),
            self.per_day(*limits),
            self.quiet(*limits),
        ];
        if let Some(terms) = terms {
            rows.push(self.zone(&terms.time_zone));
            let mut model = self.with(
                "uia_watches.decisions_model",
                "Model: {provider}, {model}",
                &[
                    ("provider", &terms.model.provider),
                    ("model", &terms.model.model),
                ],
            );
            if let Some(effort) = &terms.model.effort {
                model.push_str(" · ");
                model.push_str(effort);
            }
            rows.push(model);
        }
        rows.push(
            self.text(
                "uia_watches.decisions_data",
                "State and times of the watch, recent notebook results and research topics go to this model. Memories do not.",
            )
            .into(),
        );
        rows.push(
            self.text(
                "uia_watches.decisions_lasting",
                "They stay on until you switch them off.",
            )
            .into(),
        );
        rows.push(self.decides());
        rows.join("\n")
    }

    fn confirm_switch(
        &self,
        change: Switch,
        terms: Option<&Terms>,
        approval: String,
        until: Timestamp,
    ) -> Page {
        let whole = self.whole_switch(&change, terms);
        let command = format!(
            "{} --confirm {approval} --until {until}",
            switch_command(&change, self.review)
        );
        let (label, back) = match &change {
            Switch::On { limits } => (
                self.text(
                    "uia_watches.decisions_confirm_on",
                    "Switch on with these limits",
                ),
                Some(
                    self.limits_row(
                        self.text("uia_watches.to_draft", "Back to the draft")
                            .into(),
                        *limits,
                    ),
                ),
            ),
            Switch::Off {} => (
                self.text("uia_watches.decisions_confirm_off", "Switch off now"),
                None,
            ),
        };
        let mut options = vec![OptionRow {
            label: label.into(),
            command: Command::Domain(Domain::Watches(Action::ApplySwitch {
                change,
                approval,
                until,
                review: self.review.to_owned(),
            })),
            confirmation: Some(whole.clone()),
        }];
        options.extend(back);
        options.push(self.to_list());
        Page {
            text: vec![whole],
            options,
            commands: vec![command],
        }
    }

    /// A final answer about the switch. None if this is not one.
    fn switched(&self, result: &Decided) -> Option<Page> {
        let text = match result {
            Decided::Applied { status } => {
                let text = if status.switch.is_some() {
                    self.text(
                        "uia_watches.decisions_switched_on",
                        "The decisions are switched on.",
                    )
                } else {
                    self.text(
                        "uia_watches.decisions_switched_off",
                        "The decisions are switched off.",
                    )
                };
                let mut rows = vec![text.to_owned()];
                if status.switch.is_some() {
                    rows.extend(self.switch(status.switch.as_ref()).into_iter().skip(1));
                }
                rows
            }
            Decided::Conflict {} => vec![
                self.text(
                    "uia_watches.decisions_conflict",
                    "The decisions or their terms have changed in the meantime. Nothing was changed. Read the watches again.",
                )
                .into(),
            ],
            Decided::Protected {} => vec![
                self.text(
                    "uia_watches.decisions_protected",
                    "This is not allowed for this device, or the assistant has no usable model. Nothing was changed.",
                )
                .into(),
            ],
            Decided::Status { .. } | Decided::Review { .. } => return None,
        };
        Some(Page {
            text,
            options: vec![self.to_list()],
            commands: Vec::new(),
        })
    }

    fn unread(&self) -> &'static str {
        self.text(
            "uia_watches.decisions_unread",
            "The decisions after an event cannot be read right now.",
        )
    }
}

fn envelope(reply: &Reply, review: &str, change: Option<&Change>) -> Value {
    without_handle(json!({
        "sharing_revision": reply.sharing_revision,
        "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
        "expires_at": reply.expires_at, "writable": reply.writable,
        "review": review, "result": reply.result, "change": change,
    }))
}

fn list(after: Option<String>) -> Call {
    Call::Page {
        after,
        limit: ASSISTANT_WATCHES_PAGE,
    }
}

impl Chat {
    async fn watches(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        match action {
            Action::Open => self.watches_list(None, "").await,
            Action::Page { after, review } => self.watches_list(after, &review).await,
            Action::New { review } => {
                self.watches_reviewed(&review)?;
                let page = self
                    .watches_context(&review, true)
                    .choose(self.work_offered());
                self.watches_page(json!({ "status": "choose" }), page, None)
            }
            Action::Jobs { after, review } => self.watches_jobs(after, &review).await,
            Action::Form { draft, review } => {
                self.watches_reviewed(&review)?;
                let page = self.watches_context(&review, true).form(&draft);
                // A draft is no host data and keeps the time of the grant.
                self.watches_page(json!({ "status": "draft" }), page, None)
            }
            Action::Preview {
                wanted,
                about,
                draft,
                review,
            } => self.watches_preview(*wanted, about, draft, &review).await,
            Action::Apply {
                change,
                draft,
                approval,
                until,
                review,
            } => {
                self.watches_apply(*change, draft.as_deref(), approval, until, &review)
                    .await
            }
            Action::Limits { limits, review } => {
                self.watches_reviewed(&review)?;
                let page = self.watches_context(&review, true).limits(limits);
                self.watches_page(json!({ "status": "draft" }), page, None)
            }
            Action::PreviewSwitch { change, review } => {
                self.watches_preview_switch(change, &review).await
            }
            Action::ApplySwitch {
                change,
                approval,
                until,
                review,
            } => {
                self.watches_apply_switch(change, approval, until, &review)
                    .await
            }
        }
    }

    fn watches_context<'a>(&self, review: &'a str, writable: bool) -> Context<'a> {
        Context {
            language: self.language,
            review,
            writable,
        }
    }

    fn watches_grant(&self) -> Result<NonZeroU64, String> {
        Ok(self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision)
    }

    /// A page of another selection, grant or server never continues.
    fn watches_reviewed(&self, review: &str) -> Result<NonZeroU64, String> {
        let selection = selection_review(self.selected()?)?;
        reviewed(
            review,
            self.store.binding(),
            &selection,
            self.watches_grant()?,
        )
    }

    fn watches_page(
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

    /// One request. A change without a usable answer is lost and never
    /// repeated. Busy from another server being asked is not such a loss.
    async fn watches_send(
        &mut self,
        action: Call,
        sharing_revision: Option<NonZeroU64>,
    ) -> Result<Answer, String> {
        let grant = self.watches_grant()?;
        let selected = self.selected()?;
        let selection = selection_review(selected)?;
        let request = AssistantWatchesRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        let writes = request.action.writes();
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        if start >= lease {
            return Err(CHANGED.into());
        }
        let call = self.client.watches_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < lease,
        );
        let reply = match tokio::time::timeout_at(lease.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Busy)))
                if asks_elsewhere(&request.action) =>
            {
                self.verify().await?;
                return Ok(Answer::Busy);
            }
            _ if writes => return Ok(Answer::Lost),
            Ok(Err(error)) => {
                // An older host refuses only the decisions this way.
                let unknown = matches!(request.action, Call::Decisions { .. })
                    && matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
                let refused = if unknown {
                    Refusal::Unknown
                } else {
                    refusal(&error, sharing_revision.is_some()).ok_or(UNAVAILABLE)?
                };
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        match self
            .watches_accept(&request, reply, (start, lease), &selection)
            .await
        {
            Err(_) if writes => Ok(Answer::Lost),
            answer => answer,
        }
    }

    /// Repeats exactly this request a few times while another server is being
    /// asked. No pause outlasts the lease or the review. Closing the view
    /// drops this future.
    async fn watches_asking(
        &mut self,
        action: Call,
        sharing: NonZeroU64,
        until: Option<Timestamp>,
    ) -> Result<Answer, String> {
        let ended = || until.is_some_and(|until| Timestamp::now() >= until);
        for wait in std::iter::once(None).chain(WAITS.map(Some)) {
            if let Some(wait) = wait {
                if ended()
                    || self
                        .valid_until
                        .is_none_or(|lease| Instant::now() + wait >= lease)
                {
                    break;
                }
                tokio::time::sleep(wait).await;
                if ended() {
                    break;
                }
            }
            match self.watches_send(action.clone(), Some(sharing)).await? {
                Answer::Busy => {}
                answer => return Ok(answer),
            }
        }
        Ok(Answer::Busy)
    }

    async fn watches_accept(
        &mut self,
        request: &AssistantWatchesRequest,
        reply: Reply,
        (start, lease): (Instant, Instant),
        selection: &str,
    ) -> Result<Answer, String> {
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(request).map_err(|_| UNAVAILABLE)?;
        let end = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(lease.min(end));
        let mut until = end.min(start + PAGE_TIME);
        let review_until = match &reply.result {
            Outcome::Review { review_until, .. } => Some(*review_until),
            Outcome::Decisions { result } => match &**result {
                Decided::Review { review_until, .. } => Some(*review_until),
                _ => None,
            },
            _ => None,
        };
        if let Some(review_until) = review_until {
            let review = projection_deadline(start, reply.checked_at, review_until)?;
            until = until.min(review);
        }
        let review = token(
            self.store.binding(),
            selection,
            reply.grant_revision,
            reply.sharing_revision,
        )?;
        Ok(Answer::Reply(Box::new(reply), until, review))
    }

    async fn watches_list(
        &mut self,
        after: Option<String>,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = if review.is_empty() {
            if after.is_some() {
                return Err(CHANGED.into());
            }
            None
        } else {
            Some(self.watches_reviewed(review)?)
        };
        let first = after.is_none();
        let (reply, mut until, review) = match self.watches_send(list(after), sharing).await? {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.watches_refused(&refusal),
            Answer::Lost | Answer::Busy => return Err(UNAVAILABLE.into()),
        };
        let Outcome::Page { rows, next, total } = &reply.result else {
            return Err(UNAVAILABLE.into());
        };
        let mut page =
            self.watches_context(&review, reply.writable)
                .list(rows, next.as_deref(), *total);
        let mut json = envelope(&reply, &review, None);
        if first {
            match self
                .watches_decisions(reply.sharing_revision, until)
                .await?
            {
                Decisions::Hidden => {}
                Decisions::Unread => page
                    .text
                    .push(self.watches_context(&review, false).unread().into()),
                Decisions::Shown(status, writable, end) => {
                    self.watches_context(&review, reply.writable && writable)
                        .decisions(&mut page, &status);
                    json["decisions"] = json!(status);
                    until = until.min(end);
                }
            }
        }
        self.watches_page(json, page, Some(until))
    }

    /// One read beside the first page. Whatever goes wrong with it leaves the
    /// list as it is, as long as the selection itself still holds.
    async fn watches_decisions(
        &mut self,
        sharing: NonZeroU64,
        list: Instant,
    ) -> Result<Decisions, String> {
        if self.watches.decisions == Some(false) {
            return Ok(Decisions::Hidden);
        }
        let action = Call::Decisions {
            action: Decide::Status {},
        };
        // The list has to outlast this second read.
        let left = list.saturating_duration_since(Instant::now()) / 2;
        let call = self.watches_send(action, Some(sharing));
        let answer = tokio::time::timeout(DECISIONS_TIME.min(left), call).await;
        match answer {
            Ok(Ok(Answer::Reply(reply, until, _))) => {
                let writable = reply.writable;
                if let Outcome::Decisions { result } = reply.result
                    && let Decided::Status { status } = *result
                {
                    self.watches.decisions = Some(true);
                    return Ok(Decisions::Shown(Box::new(status), writable, until));
                }
            }
            Ok(Ok(Answer::Refused(Refusal::Unknown))) if self.watches.decisions.is_none() => {
                self.watches.decisions = Some(false);
                return Ok(Decisions::Hidden);
            }
            _ => {}
        }
        self.verify().await?;
        Ok(if self.watches.decisions == Some(true) {
            Decisions::Unread
        } else {
            Decisions::Hidden
        })
    }

    /// One read of the job list. It has its own rights and no release, so its
    /// answer never replaces the review of the watches.
    async fn watches_jobs(
        &mut self,
        after: Option<String>,
        review: &str,
    ) -> Result<Report, String> {
        self.watches_reviewed(review)?;
        if !self.work_offered() {
            return self.watches_no_jobs(review);
        }
        let grant = self.watches_grant()?;
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        if start >= lease {
            return Err(CHANGED.into());
        }
        let action = AssistantWorkListAction::Page {
            state: None,
            after,
            limit: ASSISTANT_WORK_PAGE,
        };
        let call = self
            .client
            .work_list_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < lease
            });
        let answer = tokio::time::timeout_at(lease.into(), call).await;
        self.verify().await?;
        let Ok(Ok(reply)) = answer else {
            return self.watches_no_jobs(review);
        };
        self.require_grant(reply.grant_revision)?;
        let end = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        let AssistantWorkListResult::Page { rows, next, .. } = &reply.result else {
            return Err(UNAVAILABLE.into());
        };
        let page = self
            .watches_context(review, true)
            .jobs(rows, next.as_deref());
        self.watches_page(
            json!({ "status": "jobs" }),
            page,
            Some(end.min(start + PAGE_TIME)),
        )
    }

    fn watches_no_jobs(&self, review: &str) -> Result<Report, String> {
        let context = self.watches_context(review, true);
        let page = Page {
            text: vec![
                context
                    .text(
                        "uia_watches.jobs_refused",
                        "The job list cannot be read right now. You can still enter an ID.",
                    )
                    .into(),
            ],
            options: vec![context.to_new(), context.to_list()],
            commands: Vec::new(),
        };
        self.watches_page(json!({ "status": "jobs_unavailable" }), page, None)
    }

    /// Words for a watch that the command line names only by its ID.
    async fn watches_find(
        &mut self,
        id: &str,
        expected: u64,
        sharing: NonZeroU64,
    ) -> Result<Result<String, Refusal>, String> {
        let mut after = None;
        for _ in 0..=ASSISTANT_MAX_WATCHES / usize::from(ASSISTANT_WATCHES_PAGE) {
            let reply = match self.watches_send(list(after), Some(sharing)).await? {
                Answer::Reply(reply, ..) => reply,
                Answer::Refused(refusal) => return Ok(Err(refusal)),
                Answer::Lost | Answer::Busy => return Err(UNAVAILABLE.into()),
            };
            let Outcome::Page { rows, next, .. } = reply.result else {
                return Err(UNAVAILABLE.into());
            };
            if let Some(row) = rows.iter().find(|row| row.id == id) {
                return Ok(if row.revision == expected {
                    Ok(self.watches_context("", false).row(row).join("\n"))
                } else {
                    Err(Refusal::Changed)
                });
            }
            if next.is_none() {
                break;
            }
            after = next;
        }
        Ok(Err(Refusal::Changed))
    }

    async fn watches_preview(
        &mut self,
        wanted: Wanted,
        about: Option<String>,
        draft: Option<Box<Draft>>,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.watches_reviewed(review)?;
        let clock = self.permissions.as_ref().map(|grant| grant.checked_at);
        let change = exact(wanted, clock)?;
        let about = match (&change, about) {
            (Change::Remove { id, expected }, None) => {
                match self.watches_find(id, *expected, sharing).await? {
                    Ok(words) => Some(words),
                    Err(refusal) => return self.watches_refused(&refusal),
                }
            }
            (_, about) => about,
        };
        let action = Call::Preview {
            change: change.clone(),
        };
        let answer = self.watches_asking(action.clone(), sharing, None).await?;
        let (reply, until, review) = match answer {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.watches_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
            Answer::Busy => {
                let page = self.watches_context(review, true).asking(
                    &action,
                    about.as_deref(),
                    draft.as_deref(),
                );
                return self.watches_page(json!({ "status": "asking" }), page, None);
            }
        };
        let json = envelope(&reply, &review, Some(&change));
        let context = self.watches_context(&review, reply.writable);
        let page = match &reply.result {
            Outcome::Review {
                review: approval,
                review_until,
                label,
            } => {
                // The host names a new source as the owner may see it now.
                let about = match &change {
                    Change::Create { .. } => label.as_deref().or(about.as_deref()),
                    Change::Remove { .. } => about.as_deref(),
                };
                context.confirm(change, about, draft, approval.clone(), *review_until)
            }
            result => context.done(draft.as_deref(), result).ok_or(UNAVAILABLE)?,
        };
        self.watches_page(json, page, Some(until))
    }

    async fn watches_apply(
        &mut self,
        change: Change,
        draft: Option<&Draft>,
        approval: String,
        review_until: Timestamp,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.watches_reviewed(review)?;
        let action = Call::Apply {
            change,
            review: approval,
            review_until,
        };
        // A later "ask again" may come after the review. Nothing is sent
        // here, so the outcome is known.
        if asks_elsewhere(&action) && Timestamp::now() >= review_until {
            return Err(CHANGED.into());
        }
        let answer = self
            .watches_asking(action.clone(), sharing, Some(review_until))
            .await?;
        if matches!(answer, Answer::Busy) {
            let page = self
                .watches_context(review, true)
                .asking(&action, None, draft);
            // An offered confirmation does not outlast its review.
            let end = Duration::try_from(review_until.duration_since(Timestamp::now()))
                .ok()
                .filter(|left| !left.is_zero())
                .map(|left| Instant::now() + left);
            return self.watches_page(json!({ "status": "asking" }), page, end);
        }
        // The change was sent. Whatever cannot be shown now is unconfirmed.
        if let Answer::Reply(reply, until, review) = answer
            && let Some(page) = self
                .watches_context(&review, reply.writable)
                .done(draft, &reply.result)
            && let Ok(report) =
                self.watches_page(envelope(&reply, &review, None), page, Some(until))
        {
            return Ok(report);
        }
        self.watches_lost()
    }

    async fn watches_preview_switch(
        &mut self,
        change: Switch,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.watches_reviewed(review)?;
        if !change.valid() {
            return Err(CHANGED.into());
        }
        let action = Call::Decisions {
            action: Decide::Preview {
                change: change.clone(),
            },
        };
        let (reply, until, review) = match self.watches_send(action, Some(sharing)).await? {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.watches_refused(&refusal),
            Answer::Lost | Answer::Busy => return Err(UNAVAILABLE.into()),
        };
        let Outcome::Decisions { result } = &reply.result else {
            return Err(UNAVAILABLE.into());
        };
        let mut json = envelope(&reply, &review, None);
        json["change"] = json!(change);
        let context = self.watches_context(&review, reply.writable);
        let page = match &**result {
            Decided::Review {
                review: approval,
                review_until,
                terms,
            } => context.confirm_switch(change, terms.as_ref(), approval.clone(), *review_until),
            result => context.switched(result).ok_or(UNAVAILABLE)?,
        };
        self.watches_page(json, page, Some(until))
    }

    async fn watches_apply_switch(
        &mut self,
        change: Switch,
        approval: String,
        review_until: Timestamp,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.watches_reviewed(review)?;
        // The client library checks this end only for a change of a watch.
        // Nothing is sent here, so the outcome is known.
        if Timestamp::now() >= review_until {
            return Err(CHANGED.into());
        }
        let action = Call::Decisions {
            action: Decide::Apply {
                change,
                review: approval,
                review_until,
            },
        };
        let answer = self.watches_send(action, Some(sharing)).await?;
        // The switch was sent. Whatever cannot be shown now is unconfirmed.
        if let Answer::Reply(reply, until, review) = answer
            && let Outcome::Decisions { result } = &reply.result
            && let Some(page) = self
                .watches_context(&review, reply.writable)
                .switched(result)
            && let Ok(report) =
                self.watches_page(envelope(&reply, &review, None), page, Some(until))
        {
            return Ok(report);
        }
        self.watches_lost()
    }

    /// Only a new read is offered, also not the draft: its watch may exist.
    fn watches_lost(&self) -> Result<Report, String> {
        let lost = self.label(
            "personal.review_lost",
            "Change unconfirmed. Reopen the current status before any retry.",
        );
        let page = Page {
            text: vec![lost.into()],
            options: vec![self.watches_again()],
            commands: Vec::new(),
        };
        self.watches_page(json!({ "status": "unconfirmed" }), page, None)
            .map_err(|_| lost.into())
    }

    fn watches_again(&self) -> OptionRow {
        let label = self.label("uia_watches.reload", "Read the watches again");
        offer(label.into(), Action::Open)
    }

    fn watches_refused(&mut self, refusal: &Refusal) -> Result<Report, String> {
        let (status, text) = match refusal {
            Refusal::NotOffered => {
                self.watches.refused = true;
                let text = self.label(
                    "uia_watches.not_offered",
                    "This server does not offer watches to this device. It needs a current harw version and a running gateway.",
                );
                ("not_offered", text)
            }
            Refusal::Changed => ("changed", self.watches_context("", false).changed()),
            Refusal::NotShared => {
                let text = self.label(
                    "uia_watches.not_shared",
                    "The watches are not released for this device. The owner decides this on the server.",
                );
                ("not_shared", text)
            }
            Refusal::Unknown => ("unsupported", self.watches_context("", false).unread()),
        };
        let options = if *refusal == Refusal::NotOffered {
            Vec::new()
        } else {
            vec![self.watches_again()]
        };
        let page = Page {
            text: vec![text.into()],
            options,
            commands: Vec::new(),
        };
        self.watches_page(json!({ "status": status }), page, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Debug, clap::Parser)]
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

    /// Reads a printed command back as a shell would split it.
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

    fn row(extra: Value) -> TestResult<Row> {
        let mut row = json!({
            "id": "watch-1", "revision": 4, "source": {"kind": "work", "work": "private-handle"},
            "predicate": {"kind": "events", "on": ["completed"]}, "status": "active",
            "freshness": "unverified", "events": 0, "max_events": 1
        });
        if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
            row.extend(extra.clone());
        }
        Ok(serde_json::from_value(row)?)
    }

    fn create(source: Source, predicate: Predicate, max: Option<NonZeroU16>) -> TestResult<Change> {
        let wanted = Wanted::Create {
            source,
            predicate,
            end: End::At("2026-05-08T10:00:00Z".parse()?),
            max_events: max,
        };
        Ok(exact(wanted, None)?)
    }

    #[test]
    fn a_token_of_another_grant_release_or_selection_is_refused() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let review = token("binding", "selection", first, first)?;
        assert_eq!(reviewed(&review, "binding", "selection", first)?, first);
        assert!(reviewed(&review, "binding", "selection", second).is_err());
        assert!(reviewed(&review, "binding", "other", first).is_err());
        assert!(reviewed(&review, "other", "selection", first).is_err());
        let digest = review.split_once('.').ok_or("no digest")?.1;
        assert!(reviewed(&format!("2.{digest}"), "binding", "selection", first).is_err());
        Ok(())
    }

    #[test]
    fn a_preview_counts_from_the_whole_second_of_the_host() -> TestResult {
        let Action::Preview { wanted, .. } = parsed(&format!(
            "watches add --source job --target nightly --review {REVIEW}"
        ))?
        else {
            return Err("no preview".into());
        };
        let clock: Timestamp = "2026-05-01T10:00:00.987654321Z".parse()?;
        let first = exact((*wanted).clone(), Some(clock))?;
        assert!(matches!(
            &first,
            Change::Create { id, expires_at: Some(end), max_events: Some(max), .. }
                if id.len() == 38 && end.to_string() == "2026-05-08T10:00:00Z" && max.get() == 1
        ));
        // The same watch keeps its name, another end gives another one.
        assert!(exact((*wanted).clone(), Some(clock))? == first);
        let later = clock.checked_add(SignedDuration::from_secs(1))?;
        assert!(exact((*wanted).clone(), Some(later))? != first);
        assert!(exact(*wanted, None).is_err());
        assert!(ends_at(clock, 0).is_err() && ends_at(clock, MAX_DAYS + 1).is_err());
        Ok(())
    }

    #[test]
    fn a_printed_confirmation_repeats_the_exact_change() -> TestResult {
        let node = || NodeId::try_from("it's here").ok();
        let session = Target::Session
            .source(node(), "-two words")
            .ok_or("session")?;
        let job = Target::Job.source(None, "nightly").ok_or("job")?;
        let once = Some(NonZeroU16::MIN);
        for change in [
            create(
                session,
                Predicate::Change {
                    fields: vec![Field::State, Field::Title],
                    poll_seconds: 60,
                },
                None,
            )?,
            create(job.clone(), Draft::new(job, None).predicate, once)?,
            create(
                Source::Approvals,
                Draft::new(Source::Approvals, None).predicate,
                once,
            )?,
            Change::Remove {
                id: "watch-1".into(),
                expected: 4,
            },
        ] {
            let until: Timestamp = "2026-05-01T10:01:00.123456789Z".parse()?;
            let approval = "ab".repeat(32);
            let page = context(true).confirm(change.clone(), None, None, approval.clone(), until);
            let command = page.commands.first().ok_or("no command")?;
            let Action::Apply {
                change: sent,
                approval: found,
                until: end,
                review,
                ..
            } = parsed(command)?
            else {
                return Err("no confirmation".into());
            };
            assert!(*sent == change, "{command}");
            assert_eq!((found, end, review.as_str()), (approval, until, REVIEW));
        }
        Ok(())
    }

    #[test]
    fn a_source_only_accepts_its_own_events() -> TestResult {
        let add = |rest: &str| parsed(&format!("watches add {rest} --review {REVIEW}"));
        for valid in [
            "--source approvals",
            "--source node --target laptop --on unreachable",
            "--source job --target j1 --node laptop --on failed,failed,blocked --days 30",
            "--source session --target s1 --change title --every 3600 --every-event",
        ] {
            assert!(add(valid).is_ok(), "{valid}");
        }
        for wrong in [
            "--source job",
            "--source project --target p1 --node laptop",
            "--source goal --target g1 --node laptop",
            "--source approvals --target x",
            "--source approvals --on failed",
            "--source node --target laptop --node other",
            "--source node --target laptop --change state",
            "--source job --target nightly --on available",
            "--source job --target nightly --change title",
            "--source job --target nightly --on failed --change state",
            "--source job --target nightly --every 300",
            "--source job --target nightly --change state --every 59",
            "--source job --target nightly --days 366",
            "--source job --target nightly --days 7 --expires-at 2026-05-08T10:00:00Z",
            // A confirmation never counts the days again.
            "--source job --target nightly --confirm code --until 2026-05-08T10:00:00Z",
        ] {
            assert!(add(wrong).is_err(), "{wrong}");
        }
        assert!(parsed("watches list --after next").is_err());
        assert!(matches!(parsed("watches list")?, Action::Open));
        Ok(())
    }

    #[test]
    fn a_page_names_gaps_and_never_shows_a_handle() -> TestResult {
        let lost = row(json!({
            "status": "access_lost", "freshness": "unreachable",
            "gap": {"reason": "cursor_lost", "since": "2026-05-01T10:00:00Z"}
        }))?;
        let page = context(true).list(&[lost.clone()], Some("next"), None);
        let text = page.text.join("\n");
        for expected in [
            "Entry from the job list",
            "You no longer have access to this source.",
            "Never checked",
            "Position lost since 2026-05-01T10:00:00Z. Events since then may be missing.",
            "Reports once, then stops",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }
        // An unknown total is not shown as zero.
        assert!(!text.contains("in total"));
        assert!(!text.contains("private-handle"));
        assert!(!page.commands.join("\n").contains("private-handle"));
        let json = without_handle(json!({ "result": { "rows": [lost] } }));
        assert!(!json.to_string().contains("private-handle"));
        assert_eq!(json["result"]["rows"][0]["source"]["kind"], "work");
        assert!(matches!(
            parsed(page.commands.first().ok_or("no command")?)?,
            Action::Preview { wanted, .. }
                if matches!(&*wanted, Wanted::Remove { id, expected: 4 } if id == "watch-1")
        ));
        Ok(())
    }

    #[test]
    fn only_jobs_and_cycles_can_be_chosen() -> TestResult {
        let work = |kind: &str| {
            serde_json::from_value::<AssistantWorkRow>(json!({
                "work": "private-handle", "kind": kind, "title": kind, "state": "running",
                "revision": 1, "updated_at": "2026-05-01T10:00:00Z"
            }))
        };
        let others = ["wake", "goal", "request", "contribution", "peer_work"]
            .into_iter()
            .map(work)
            .collect::<Result<Vec<_>, _>>()?;
        // The next page may still have an entry.
        let page = context(true).jobs(&others, Some("next"));
        assert!(page.text.join("\n").contains("No entries to choose from."));
        assert_eq!(page.options.len(), 3);
        let page = context(true).jobs(&[work("job")?, work("cycle")?, work("wake")?], None);
        assert!(!page.text.join("\n").contains("No entries"));
        assert_eq!(page.options.len(), 4);
        Ok(())
    }

    #[test]
    fn a_work_entry_has_no_printed_command() -> TestResult {
        let source = Source::Work {
            work: "private-handle".into(),
        };
        let change = create(source.clone(), Draft::new(source, None).predicate, None)?;
        let page = context(true).confirm(
            change,
            Some("Nightly build"),
            None,
            "code".into(),
            Timestamp::UNIX_EPOCH,
        );
        assert!(page.commands.is_empty());
        assert!(page.text[0].contains("Nightly build"));
        assert!(!page.text[0].contains("private-handle"));
        Ok(())
    }

    #[test]
    fn a_read_only_page_offers_no_change() -> TestResult {
        let page = context(false).list(&[row(json!({}))?], None, Some(1));
        assert!(page.commands.is_empty());
        assert!(page.options.iter().all(|option| matches!(
            option.command,
            Command::Domain(Domain::Watches(Action::Open | Action::Page { .. }))
        )));
        assert!(
            page.text
                .contains(&"This device may only read the watches.".to_owned())
        );
        Ok(())
    }

    #[test]
    fn a_refused_change_keeps_its_draft_and_a_final_one_does_not() -> TestResult {
        let draft = Draft::new(Source::Approvals, None);
        for result in [
            Outcome::LimitReached,
            Outcome::Conflict,
            Outcome::Protected { reason: None },
        ] {
            let page = context(true).done(Some(&draft), &result).ok_or("no page")?;
            assert!(matches!(
                page.options.first().map(|option| &option.command),
                Some(Command::Domain(Domain::Watches(Action::Form { .. })))
            ));
        }
        let created = Outcome::Applied {
            row: Box::new(row(json!({}))?),
        };
        let page = context(true)
            .done(Some(&draft), &created)
            .ok_or("no page")?;
        assert!(matches!(
            page.options.as_slice(),
            [OptionRow {
                command: Command::Domain(Domain::Watches(Action::Open)),
                ..
            }]
        ));
        Ok(())
    }

    #[test]
    fn a_refusal_names_its_reason_and_keeps_the_draft() -> TestResult {
        use harwness_sdk::AssistantWatchRefusal as Why;

        let draft = Draft::new(Source::Approvals, None);
        let said = |reason| -> TestResult<String> {
            let page = context(true)
                .done(Some(&draft), &Outcome::Protected { reason })
                .ok_or("no page")?;
            assert!(matches!(
                page.options.first().map(|option| &option.command),
                Some(Command::Domain(Domain::Watches(Action::Form { .. })))
            ));
            Ok(page.text.join("\n"))
        };
        let plain = said(None)?;
        assert_eq!(
            plain,
            "This is not allowed for this device. Nothing was changed."
        );
        let mut found = vec![plain];
        for why in [
            Why::NotConnected,
            Why::NotReachable,
            Why::NoRight,
            Why::NotOffered,
            Why::Unknown,
        ] {
            let text = said(Some(why))?;
            assert_eq!(text, refused(UiLanguage::English, why));
            assert!(!found.contains(&text), "{text}");
            found.push(text);
        }
        Ok(())
    }

    fn elsewhere() -> TestResult<Change> {
        let source = Target::Job
            .source(NodeId::try_from("laptop").ok(), "nightly")
            .ok_or("job")?;
        create(source.clone(), Draft::new(source, None).predicate, None)
    }

    #[test]
    fn only_a_new_chat_or_job_elsewhere_is_asked_again() -> TestResult {
        let calls = |change: Change| {
            [
                Call::Preview {
                    change: change.clone(),
                },
                Call::Apply {
                    change,
                    review: "ab".repeat(32),
                    review_until: Timestamp::UNIX_EPOCH,
                },
            ]
        };
        let session = Target::Session
            .source(NodeId::try_from("laptop").ok(), "s1")
            .ok_or("session")?;
        let session = create(session.clone(), Draft::new(session, None).predicate, None)?;
        for change in [session, elsewhere()?] {
            assert!(calls(change).iter().all(asks_elsewhere));
        }
        let local = Target::Job.source(None, "nightly").ok_or("job")?;
        let node = Target::Node.source(None, "laptop").ok_or("node")?;
        let remove = Change::Remove {
            id: "watch-1".into(),
            expected: 4,
        };
        for change in [
            create(local.clone(), Draft::new(local, None).predicate, None)?,
            create(node.clone(), Draft::new(node, None).predicate, None)?,
            remove,
        ] {
            assert!(!calls(change).iter().any(asks_elsewhere));
        }
        assert!(!asks_elsewhere(&list(None)));
        assert!(!asks_elsewhere(&Call::Decisions {
            action: Decide::Status {}
        }));
        Ok(())
    }

    #[test]
    fn a_waiting_page_repeats_the_identical_change() -> TestResult {
        let change = elsewhere()?;
        let preview = Call::Preview {
            change: change.clone(),
        };
        let page = context(true).asking(&preview, None, None);
        assert!(page.text.join("\n").contains("still being asked"));
        let Action::Preview { wanted, .. } = parsed(page.commands.first().ok_or("no command")?)?
        else {
            return Err("no preview".into());
        };
        assert!(exact(*wanted, None)? == change);
        let approval = "ab".repeat(32);
        let later = Timestamp::now().checked_add(SignedDuration::from_secs(3_600))?;
        for (until, open) in [(later, true), (Timestamp::UNIX_EPOCH, false)] {
            let apply = Call::Apply {
                change: change.clone(),
                review: approval.clone(),
                review_until: until,
            };
            let page = context(true).asking(&apply, None, None);
            let offered = page.options.iter().any(|option| {
                matches!(
                    option.command,
                    Command::Domain(Domain::Watches(Action::Apply { .. }))
                )
            });
            assert_eq!(offered, open);
            assert_eq!(page.commands.len(), usize::from(open));
            if let Some(command) = page.commands.first() {
                let Action::Apply {
                    change: sent,
                    until: end,
                    ..
                } = parsed(command)?
                else {
                    return Err("no confirmation".into());
                };
                assert!(*sent == change && end == until);
            }
        }
        Ok(())
    }

    fn on() -> TestResult<DecisionsStatus> {
        Ok(serde_json::from_value(json!({
            "switch": {
                "limits": {"per_day": 6, "quiet_from_minute": 1290, "quiet_until_minute": 425},
                "time_zone": "Europe/Berlin", "since": "2026-05-01T10:00:00Z"
            },
            "recent": []
        }))?)
    }

    fn shown(writable: bool, status: &DecisionsStatus) -> Page {
        let mut page = Page::default();
        context(writable).decisions(&mut page, status);
        page
    }

    #[test]
    fn a_printed_switch_repeats_the_exact_change() -> TestResult {
        let until: Timestamp = "2026-05-01T10:01:00.123456789Z".parse()?;
        let approval = "ab".repeat(32);
        let limits = Limits {
            per_day: 6,
            quiet_from_minute: 1290,
            quiet_until_minute: 425,
        };
        for change in [Switch::On { limits }, Switch::Off {}] {
            let command = switch_command(&change, REVIEW);
            assert!(matches!(
                parsed(&command)?,
                Action::PreviewSwitch { change: sent, review } if sent == change && review == REVIEW
            ));
            let page = context(true).confirm_switch(change.clone(), None, approval.clone(), until);
            let command = page.commands.first().ok_or("no command")?;
            let Action::ApplySwitch {
                change: sent,
                approval: found,
                until: end,
                review,
            } = parsed(command)?
            else {
                return Err("no confirmation".into());
            };
            assert!(sent == change, "{command}");
            assert_eq!((&found, end, review.as_str()), (&approval, until, REVIEW));
        }
        let on = |rest: &str| parsed(&format!("watches decisions on {rest} --review {REVIEW}"));
        assert!(matches!(
            on("--per-day 4")?,
            Action::PreviewSwitch { change: Switch::On { limits }, .. } if limits == USUAL_LIMITS
        ));
        for wrong in [
            "--per-day 0",
            "--per-day 25",
            "--quiet-from 24:00",
            "--quiet-from 8:00",
            "--quiet-from 08:00",
            "--confirm code",
        ] {
            assert!(on(wrong).is_err(), "{wrong}");
        }
        assert!(parsed("watches decisions off").is_err());
        Ok(())
    }

    #[test]
    fn a_switch_that_is_off_shows_no_numbers_and_an_unknown_use_is_not_zero() -> TestResult {
        let off: DecisionsStatus = serde_json::from_value(json!({ "recent": [] }))?;
        let page = shown(true, &off);
        let text = page.text.join("\n");
        assert!(text.contains("Switched off") && text.contains("No decisions yet."));
        assert!(!text.chars().any(|ch| ch.is_ascii_digit()), "{text}");
        assert_eq!(page.options.len(), 1);
        assert!(matches!(
            &page.options[0].command,
            Command::Domain(Domain::Watches(Action::Limits { limits, .. }))
                if *limits == USUAL_LIMITS
        ));

        let mut on = on()?;
        let text = shown(true, &on).text.join("\n");
        assert!(text.contains("Today: unknown, at most 6"), "{text}");
        assert!(text.contains("Quiet time: 21:30 to 07:05"), "{text}");
        assert!(text.contains("Europe/Berlin") && !text.contains("Waiting"));
        // A lowered limit may already be exceeded.
        if let Some(switch) = &mut on.switch {
            switch.used_today = Some(9);
            switch.waits_for = Some(harwness_sdk::AssistantWatchDecisionsWait::AnotherDevice);
        }
        let page = shown(true, &on);
        let text = page.text.join("\n");
        assert!(text.contains("Today: 9 of 6"), "{text}");
        assert!(text.contains("Waiting: switched on by another device"));
        assert!(matches!(
            page.options.as_slice(),
            [
                OptionRow {
                    command: Command::Domain(Domain::Watches(Action::Limits { .. })),
                    ..
                },
                OptionRow {
                    command: Command::Domain(Domain::Watches(Action::PreviewSwitch {
                        change: Switch::Off {},
                        ..
                    })),
                    ..
                },
            ]
        ));
        // A device that may only read sees the same words and no switch.
        let page = shown(false, &on);
        assert_eq!(page.text.join("\n"), text);
        assert!(page.options.is_empty() && page.commands.is_empty());
        Ok(())
    }

    #[test]
    fn a_decision_names_its_reason_or_why_there_is_none() -> TestResult {
        let words = |extra: Value| -> TestResult<String> {
            let mut row = json!({
                "watch": "private-watch", "at": "2026-05-01T10:00:00Z", "outcome": "nothing"
            });
            if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
                row.extend(extra.clone());
            }
            let row: DecisionRow = serde_json::from_value(row)?;
            Ok(context(true).decision(&row).join("\n"))
        };
        let told = words(json!({
            "kind": "answer", "reason": "The {outcome} is ready", "outcome": "entered"
        }))?;
        assert_eq!(
            told,
            "2026-05-01T10:00:00Z · Message to you\n  Why: The {outcome} is ready\n  Outcome: in your inbox"
        );
        let failed = words(json!({ "kind": "wait", "missing": "timeout" }))?;
        assert!(failed.contains("The model did not answer in time."));
        let hidden = words(json!({ "kind": "observe" }))?;
        assert!(hidden.contains("The reason cannot be shown."));
        for open in ["asking", "interrupted"] {
            let open = words(json!({ "outcome": open }))?;
            assert_eq!(open.lines().count(), 2, "{open}");
        }
        for text in [told, failed, hidden] {
            assert!(!text.contains("private-watch"));
        }
        Ok(())
    }

    #[test]
    fn a_review_names_everything_that_is_confirmed() -> TestResult {
        let terms: Terms = serde_json::from_value(json!({
            "time_zone": "Europe/Berlin",
            "model": {"provider": "local", "model": "small", "effort": "low"}
        }))?;
        let change = Switch::On {
            limits: USUAL_LIMITS,
        };
        let until = Timestamp::UNIX_EPOCH;
        let page = context(true).confirm_switch(change, Some(&terms), "code".into(), until);
        let text = page.text.join("\n");
        for expected in [
            "At most per day: 4",
            "Quiet time: 22:00 to 08:00",
            "Time zone: Europe/Berlin",
            "Model: local, small · low",
            "Memories do not.",
            "They stay on until you switch them off.",
            "at most one short decision",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }
        assert_eq!(page.options[0].confirmation.as_deref(), Some(text.as_str()));
        let page = context(true).confirm_switch(Switch::Off {}, None, "code".into(), until);
        assert!(page.text[0].contains("Switches the decisions off."));
        assert_eq!(page.options.len(), 2);
        Ok(())
    }

    #[test]
    fn a_final_answer_about_the_switch_offers_only_the_list() -> TestResult {
        let off: DecisionsStatus = serde_json::from_value(json!({ "recent": [] }))?;
        for (result, words) in [
            (
                Decided::Applied { status: on()? },
                "The decisions are switched on.",
            ),
            (
                Decided::Applied {
                    status: off.clone(),
                },
                "The decisions are switched off.",
            ),
            (Decided::Conflict {}, "Nothing was changed."),
            (Decided::Protected {}, "Nothing was changed."),
        ] {
            let page = context(true).switched(&result).ok_or("no page")?;
            assert!(page.text.join("\n").contains(words), "{words}");
            assert!(page.commands.is_empty());
            assert!(matches!(
                page.options.as_slice(),
                [OptionRow {
                    command: Command::Domain(Domain::Watches(Action::Open)),
                    ..
                }]
            ));
        }
        assert!(
            context(true)
                .switched(&Decided::Status { status: off })
                .is_none()
        );
        Ok(())
    }
}
