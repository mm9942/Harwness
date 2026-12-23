//! Rules the assistant works under in the background. A stop applies at once.
//! Every other change is a local draft until a host preview makes exactly one
//! change confirmable. One that allows more also needs the code of the shown
//! server text. Nothing is sent twice, and a lost answer stays unconfirmed.

use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_protocol::session_wire::{StepUpChallenge, StepUpConfirmParams};
use harw_session_host::stepup::stepup_hash;
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            policy::{
                Action, Draft, Edit, Field, Input, KINDS, Keep, List, Page as Place, RESOURCES,
                dollars, keep, kind, limit, list, mode, research, resource, source, title,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harwness_sdk::{
    AssistantBackgroundMode as Mode, AssistantBudgetResource as Resource,
    AssistantNoticeKind as Kind, AssistantPolicyAction as Call, AssistantPolicyChange as Change,
    AssistantPolicyDeletion as Deletion, AssistantPolicyReply as Reply, AssistantPolicyRequest,
    AssistantPolicyResult as Outcome, AssistantPolicySettings as Settings, AssistantPolicyStatus,
    AssistantPolicyUsage as Usage, AssistantPolicyView as Rules, AssistantResearchMode as Research,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};
use crate::{personal_uia_budget::micro_usd, session_listener::decode_hex};

/// Binds the pages of the rules.
const POLICY: &str = "harw.cli.personal.policy.v1";
/// The action that a step-up for these rules has to name.
const STEP_UP_ACTION: &str = "assistant.policy";
/// Host data is shown no longer than this, whatever the grant allows.
const PAGE_TIME: Duration = Duration::from_secs(90);
const RESTRICT: &str = "share --access restrict";
const MANAGE: &str = "share --access manage";

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| {
        chat.enrolled_owner_candidate()
            && !chat.policy.refused
            && chat
                .permissions
                .as_ref()
                .is_some_and(|grant| grant.capabilities.contains(&Capability::Configure))
    },
    menu: true,
    run,
    ..Slot::HIDDEN
};

#[derive(Default)]
pub(in super::super) struct State {
    /// The host has refused the function for this selection.
    refused: bool,
    pending: Option<Pending>,
}

/// The one change that the last preview made confirmable.
struct Pending {
    approval: String,
    until: Instant,
    call: Call,
}

impl State {
    /// Hands the change out once, and only within its time.
    fn take(&mut self, approval: &str, now: Instant) -> Option<Call> {
        self.pending
            .take()
            .filter(|pending| pending.approval == approval && now < pending.until)
            .map(|pending| pending.call)
    }
}

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.policy(action))
}

/// Zeigt die Regeln für Hintergrundarbeit, pausiert sie oder schränkt sie nach
/// Vorschau ein. Deine eigenen Gespräche zählen nicht zu ihren Grenzen.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Zeigt Regeln, Grenzen und Verbrauch.
    Show,
    /// Hält jede Hintergrundarbeit sofort an. Es geht keine Arbeit verloren.
    Pause {
        /// Prüfwert der gezeigten Seite.
        #[arg(long)]
        review: String,
    },
    /// Schränkt die Regeln nach Vorschau ein. Was mehr erlaubt, bestätigst du nur
    /// in der interaktiven Ansicht.
    Set(Box<SetArgs>),
    /// Zeigt die Vorschau zum Fortsetzen. Bestätigen kannst du es nur in der
    /// interaktiven Ansicht.
    Resume {
        /// Prüfwert der gezeigten Seite.
        #[arg(long)]
        review: String,
    },
}

#[derive(Debug, Args)]
struct SetArgs {
    /// Prüfwert der gezeigten Seite.
    #[arg(long)]
    review: String,
    /// Freigabe aus der unveränderten Vorschau.
    #[arg(long, requires = "until")]
    confirm: Option<String>,
    /// Ende dieser Freigabe.
    #[arg(long, requires = "confirm")]
    until: Option<Timestamp>,

    /// Hintergrundarbeit: aus, nur Prüfungen und Gesprächsanstöße, oder auch
    /// freigegebene Aufträge.
    #[arg(long, value_enum)]
    background: Option<Background>,
    /// Ob Nachrichten im Gespräch neue Vorlieben speichern dürfen.
    #[arg(long, value_enum)]
    memory_capture: Option<Switch>,
    /// Ob wiederkehrende Recherchen laufen dürfen.
    #[arg(long, value_enum)]
    research: Option<ResearchChoice>,

    /// Erlaubtes Thema. Mehrfach möglich, ersetzt die Liste.
    #[arg(long, value_name = "THEMA", conflicts_with_all = ["any_topic", "no_topic"])]
    topic: Vec<String>,
    /// Hebt die Einschränkung auf Themen auf.
    #[arg(long, conflicts_with = "no_topic")]
    any_topic: bool,
    /// Erlaubt kein Thema.
    #[arg(long)]
    no_topic: bool,

    /// Erlaubter Rechnername. Mehrfach möglich, ersetzt die Liste.
    #[arg(long, value_name = "HOST", conflicts_with_all = ["any_source", "no_source"])]
    source: Vec<String>,
    /// Hebt die Einschränkung auf Quellen auf.
    #[arg(long, conflicts_with = "no_source")]
    any_source: bool,
    /// Erlaubt keine Quelle.
    #[arg(long)]
    no_source: bool,

    /// ID eines erlaubten Projekts. Mehrfach möglich, ersetzt die Liste.
    #[arg(long, value_name = "ID", conflicts_with_all = ["any_project", "no_project"])]
    project: Vec<String>,
    /// Hebt die Einschränkung auf Projekte auf.
    #[arg(long, conflicts_with = "no_project")]
    any_project: bool,
    /// Erlaubt Aufträge in keinem Projekt.
    #[arg(long)]
    no_project: bool,

    /// Sitzung, aus der Aufträge starten dürfen. Mehrfach möglich, ersetzt die Liste.
    #[arg(long, value_name = "ID", conflicts_with_all = ["any_session", "no_session"])]
    session: Vec<String>,
    /// Hebt die Einschränkung auf Sitzungen auf.
    #[arg(long, conflicts_with = "no_session")]
    any_session: bool,
    /// Erlaubt Aufträge aus keiner Sitzung.
    #[arg(long)]
    no_session: bool,

    /// Höchstzahl der Modellaufrufe pro Tag, none hebt sie auf.
    #[arg(long, value_name = "N|none", value_parser = number)]
    model_calls: Option<Limit>,
    /// Höchstzahl der Tokens pro Tag.
    #[arg(long, value_name = "N|none", value_parser = number)]
    tokens: Option<Limit>,
    /// Höchste Kosten pro Tag in US-Dollar.
    #[arg(long, value_name = "USD|none", value_parser = cost)]
    cost_usd: Option<Limit>,
    /// Höchste Laufzeit pro Tag in Sekunden.
    #[arg(long, value_name = "N|none", value_parser = number)]
    wall_secs: Option<Limit>,
    /// Höchstzahl der Webabrufe pro Tag.
    #[arg(long, value_name = "N|none", value_parser = number)]
    web_requests: Option<Limit>,
    /// Höchstzahl der Hintergrundstarts pro Tag.
    #[arg(long, value_name = "N|none", value_parser = number)]
    wakes: Option<Limit>,
    /// Höchstzahl gleichzeitig laufender Hintergrundarbeiten.
    #[arg(long, value_name = "N|none", value_parser = number)]
    concurrent: Option<Limit>,

    /// Löscht beendete Recherchen nach so vielen Tagen.
    #[arg(long, value_name = "N|none", value_parser = number)]
    research_days: Option<Limit>,
    /// Löscht Hinweise nach so vielen Tagen.
    #[arg(long, value_name = "N|none", value_parser = number)]
    notice_days: Option<Limit>,
    /// Hinweisart, die nur still im Posteingang liegt. Mehrfach möglich, ersetzt
    /// die Liste, none leert sie.
    #[arg(long, value_name = "ART|none", value_parser = quiet)]
    quiet: Vec<Quiet>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Background {
    Off,
    Observe,
    ApprovedWork,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ResearchChoice {
    SuggestOnly,
    Authorized,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Switch {
    On,
    Off,
}

/// A number, or `none` for no limit.
#[derive(Clone, Copy, Debug)]
struct Limit(Option<u64>);

/// A kind of notice, or `none` for an empty list.
#[derive(Clone, Copy, Debug)]
struct Quiet(Option<Kind>);

fn number(value: &str) -> Result<Limit, String> {
    if value == "none" {
        return Ok(Limit(None));
    }
    value
        .parse()
        .map(|value| Limit(Some(value)))
        .map_err(|_| "Gib eine ganze Zahl oder none an.".into())
}

fn cost(value: &str) -> Result<Limit, String> {
    if value == "none" {
        return Ok(Limit(None));
    }
    micro_usd(value).map(|micro| Limit(Some(micro)))
}

fn quiet(value: &str) -> Result<Quiet, String> {
    if value == "none" {
        return Ok(Quiet(None));
    }
    serde_json::from_value(json!(value))
        .map(|kind| Quiet(Some(kind)))
        .map_err(|_| "Unbekannte Hinweisart.".into())
}

/// Without any of the three options the list stays as it is.
fn rows(list: List, named: Vec<String>, any: bool, none: bool) -> Option<Edit> {
    if any {
        return Some(Edit::Rows(list, None));
    }
    (none || !named.is_empty()).then_some(Edit::Rows(list, Some(named)))
}

impl SetArgs {
    fn action(self) -> Result<Action, String> {
        let mut edits = Vec::new();
        edits.extend(self.background.map(|mode| {
            Edit::Background(match mode {
                Background::Off => Mode::Off,
                Background::Observe => Mode::Observe,
                Background::ApprovedWork => Mode::ApprovedWork,
            })
        }));
        edits.extend(
            self.memory_capture
                .map(|on| Edit::MemoryCapture(matches!(on, Switch::On))),
        );
        edits.extend(self.research.map(|mode| {
            Edit::Research(match mode {
                ResearchChoice::SuggestOnly => Research::SuggestOnly,
                ResearchChoice::Authorized => Research::Authorized,
            })
        }));
        edits.extend(rows(
            List::Topics,
            self.topic,
            self.any_topic,
            self.no_topic,
        ));
        edits.extend(rows(
            List::Sources,
            self.source,
            self.any_source,
            self.no_source,
        ));
        edits.extend(rows(
            List::Projects,
            self.project,
            self.any_project,
            self.no_project,
        ));
        edits.extend(rows(
            List::Sessions,
            self.session,
            self.any_session,
            self.no_session,
        ));
        for (resource, value) in [
            (Resource::ModelCalls, self.model_calls),
            (Resource::Tokens, self.tokens),
            (Resource::CostMicroUsd, self.cost_usd),
            (Resource::WallSeconds, self.wall_secs),
            (Resource::WebRequests, self.web_requests),
            (Resource::Wakes, self.wakes),
            (Resource::Concurrent, self.concurrent),
        ] {
            edits.extend(value.map(|Limit(value)| Edit::Limit(resource, value)));
        }
        for (keep, value) in [
            (Keep::Research, self.research_days),
            (Keep::Notices, self.notice_days),
        ] {
            edits.extend(value.map(|Limit(days)| Edit::Keep(keep, days)));
        }
        if !self.quiet.is_empty() {
            let kinds: Vec<_> = self.quiet.iter().filter_map(|Quiet(kind)| *kind).collect();
            if !kinds.is_empty() && kinds.len() != self.quiet.len() {
                return Err("none steht bei --quiet allein.".into());
            }
            edits.push(Edit::Quiet(kinds));
        }
        if edits.is_empty() {
            return Err("Gib mindestens eine Änderung an.".into());
        }
        Ok(Action::Set {
            edits,
            confirm: self.confirm.zip(self.until),
            review: self.review,
        })
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Operation::Show => Action::Open,
            Operation::Pause { review } => Action::Pause {
                draft: None,
                review,
            },
            Operation::Set(args) => return args.action(),
            Operation::Resume { review } => Action::Resume {
                draft: None,
                review,
            },
        })
    }
}

/// The options of the command line that repeat exactly these edits.
fn flags(edits: &[Edit]) -> String {
    let mut words = Vec::new();
    for edit in edits {
        match edit {
            Edit::Background(mode) => words.push(format!("--background {}", choice(mode))),
            Edit::MemoryCapture(on) => {
                words.push(format!(
                    "--memory-capture {}",
                    if *on { "on" } else { "off" }
                ));
            }
            Edit::Research(mode) => words.push(format!("--research {}", choice(mode))),
            Edit::Rows(list, rows) => {
                let name = match list {
                    List::Topics => "topic",
                    List::Sources => "source",
                    List::Projects => "project",
                    List::Sessions => "session",
                };
                match rows.as_deref() {
                    None => words.push(format!("--any-{name}")),
                    Some([]) => words.push(format!("--no-{name}")),
                    // The equals sign allows a value that starts with a hyphen.
                    Some(rows) => {
                        words.extend(rows.iter().map(|row| format!("--{name}={}", quoted(row))));
                    }
                }
            }
            Edit::Limit(resource, value) => {
                let name = match resource {
                    Resource::ModelCalls => "model-calls",
                    Resource::Tokens => "tokens",
                    Resource::CostMicroUsd => "cost-usd",
                    Resource::WallSeconds => "wall-secs",
                    Resource::WebRequests => "web-requests",
                    Resource::Wakes => "wakes",
                    Resource::Concurrent => "concurrent",
                };
                let value = match value {
                    None => "none".to_owned(),
                    Some(micro) if *resource == Resource::CostMicroUsd => dollars(*micro),
                    Some(value) => value.to_string(),
                };
                words.push(format!("--{name} {value}"));
            }
            Edit::Keep(keep, days) => {
                let name = match keep {
                    Keep::Research => "research-days",
                    Keep::Notices => "notice-days",
                };
                let days = days.map_or_else(|| "none".to_owned(), |days| days.to_string());
                words.push(format!("--{name} {days}"));
            }
            Edit::Quiet(kinds) if kinds.is_empty() => words.push("--quiet none".into()),
            Edit::Quiet(kinds) => {
                words.extend(kinds.iter().map(|kind| format!("--quiet {}", word(kind))));
            }
        }
    }
    words.join(" ")
}

/// One shell word that keeps the exact text.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The wire word of a plain value.
fn word(value: impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        _ => String::new(),
    }
}

/// The same word as the command line spells it.
fn choice(value: impl Serialize) -> String {
    word(value).replace('_', "-")
}

#[derive(Debug, Eq, PartialEq)]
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
    /// A change was sent and its effect is unknown.
    Lost,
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

/// Binds a page to the exact selection, grant and release.
fn token(
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(POLICY, binding, selection, grant, sharing))?;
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

/// The answer to a challenge which names exactly this action and assistant and
/// whose hash commits to the shown text.
fn confirmation(challenge: &StepUpChallenge, instance: &str) -> Option<StepUpConfirmParams> {
    let nonce: [u8; 32] = decode_hex(&challenge.nonce)?.try_into().ok()?;
    (challenge.action == STEP_UP_ACTION
        && challenge.target == instance
        && stepup_hash(&nonce, &challenge.text) == challenge.hash)
        .then(|| StepUpConfirmParams {
            stepup_id: challenge.stepup_id.clone(),
            hash: challenge.hash.clone(),
        })
}

/// A rest of unknown parts would be a guess.
fn remaining(row: &Usage) -> Option<u64> {
    Some(
        row.limit?
            .saturating_sub(row.used?.saturating_add(row.reserved?)),
    )
}

/// Null is an unknown value, no restriction or no own limit. It never becomes
/// zero.
fn settings_json(rules: &Settings) -> Value {
    let (budget, retention) = (&rules.budget, &rules.retention);
    json!({
        "background": rules.background, "memory_capture": rules.memory_capture,
        "research": rules.research, "topics": rules.topics, "sources": rules.sources,
        "projects": rules.projects, "sessions": rules.sessions,
        "budget": {
            "model_calls": budget.model_calls, "tokens": budget.tokens,
            "cost_micro_usd": budget.cost_micro_usd, "wall_seconds": budget.wall_seconds,
            "web_requests": budget.web_requests, "wakes": budget.wakes,
            "concurrent": budget.concurrent,
        },
        "retention": {
            "memory_days": retention.memory_days, "research_days": retention.research_days,
            "notice_days": retention.notice_days,
        },
        "quiet_notices": rules.quiet_notices,
    })
}

fn rules_json(rules: &Rules) -> Value {
    let usage: Vec<_> = rules
        .usage
        .iter()
        .map(|row| {
            json!({
                "resource": row.resource, "limit": row.limit, "limit_source": row.limit_source,
                "used": row.used, "reserved": row.reserved, "remaining": remaining(row),
            })
        })
        .collect();
    json!({
        "status": rules.status, "paused": rules.paused, "work_paused": rules.work_paused,
        "settings": rules.settings.as_ref().map(settings_json), "background": rules.background,
        "background_source": rules.background_source, "usage": usage,
        "time_zone": rules.time_zone, "resets_at": rules.resets_at,
    })
}

/// The members of every answer. The caller adds its own part.
fn envelope(status: &str, reply: &Reply, review: &str, part: (&str, Value)) -> Value {
    let mut value = json!({
        "status": status, "sharing_revision": reply.sharing_revision,
        "grant_revision": reply.grant_revision, "policy_revision": reply.policy_revision,
        "checked_at": reply.checked_at, "expires_at": reply.expires_at,
        "writable": reply.writable, "review": review,
    });
    value[part.0] = part.1;
    value
}

/// One answer as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

/// What became of the step before a new read.
struct Said {
    status: &'static str,
    text: String,
}

/// One change on its way to a preview.
struct Wish {
    expected: u64,
    change: Change,
    /// One line for every changed field.
    lines: Vec<String>,
    draft: Option<Box<Draft>>,
    /// The options that repeat it on the command line.
    flags: Option<String>,
}

/// What every row of one page needs.
struct Context<'a> {
    language: UiLanguage,
    review: &'a str,
    /// The command of the owner on the server, without its operation.
    server: String,
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::Policy(action)),
        confirmation: None,
    }
}

fn input(label: String, input: Input) -> OptionRow {
    OptionRow {
        label,
        command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Policy(input))),
        confirmation: None,
    }
}

/// JSON quotes each name, so none can look like two or like another line.
fn names(rows: &[String]) -> String {
    serde_json::to_string(rows).unwrap_or_default()
}

impl Context<'_> {
    fn text(&self, key: &str, english: &'static str) -> &'static str {
        tr_for(self.language, key, english)
    }

    fn with(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.language, key, english, args)
    }

    fn row(&self, name: &str, value: &str) -> String {
        self.with(
            "uia_policy.row",
            "{name}: {value}",
            &[("name", name), ("value", value)],
        )
    }

    fn command(&self, rest: &str) -> String {
        format!("{} {rest}", self.server)
    }

    fn unknown(&self) -> String {
        self.text("uia_policy.unknown", "unknown").into()
    }

    fn switch(&self, on: bool) -> &'static str {
        if on {
            self.text("uia_policy.on", "on")
        } else {
            self.text("uia_policy.off", "off")
        }
    }

    fn amount(&self, resource: Resource, value: u64) -> String {
        match resource {
            Resource::CostMicroUsd => self.with(
                "uia_policy.usd",
                "{amount} US dollars",
                &[("amount", &dollars(value))],
            ),
            Resource::WallSeconds => self.with(
                "uia_policy.seconds",
                "{count} s",
                &[("count", &value.to_string())],
            ),
            _ => value.to_string(),
        }
    }

    fn own_limit(&self, resource: Resource, value: Option<u64>) -> String {
        value.map_or_else(
            || self.text("uia_policy.no_own_limit", "no own limit").into(),
            |value| self.amount(resource, value),
        )
    }

    fn days(&self, days: Option<u16>) -> String {
        days.map_or_else(
            || {
                self.text("uia_policy.until_deleted", "until deleted")
                    .into()
            },
            |days| {
                self.with(
                    "uia_policy.age",
                    "age limit in days: {count}",
                    &[("count", &days.to_string())],
                )
            },
        )
    }

    /// None and an empty list are opposites and never share their words.
    fn listed(&self, rows: Option<&[String]>) -> String {
        match rows {
            None => self
                .text("uia_policy.unrestricted", "no restriction")
                .into(),
            Some([]) => self.text("uia_policy.nothing", "nothing allowed").into(),
            Some(rows) => self.with("uia_policy.only", "only {rows}", &[("rows", &names(rows))]),
        }
    }

    fn quiet(&self, kinds: &[Kind]) -> String {
        if kinds.is_empty() {
            return self.text("uia_policy.quiet_none", "none").into();
        }
        let kinds: Vec<_> = kinds
            .iter()
            .map(|item| kind(self.language, *item))
            .collect();
        kinds.join(", ")
    }

    /// Every field as its name and its value in words, in one fixed order.
    fn fields(&self, rules: &Settings) -> Vec<(&'static str, String)> {
        let mut fields = vec![
            (
                self.text("uia_policy.background", "Background work"),
                mode(self.language, rules.background).to_owned(),
            ),
            (
                self.text("uia_policy.research", "Recurring research"),
                research(self.language, rules.research).to_owned(),
            ),
            (
                self.text("uia_policy.capture", "Learn preferences from conversations"),
                self.switch(rules.memory_capture).to_owned(),
            ),
        ];
        fields.extend(List::ALL.map(|item| {
            let rows = item.rows(rules);
            (list(self.language, item), self.listed(rows.as_deref()))
        }));
        fields.extend(RESOURCES.map(|item| {
            let value = self.own_limit(item, limit(rules, item));
            (resource(self.language, item), value)
        }));
        fields
            .extend(Keep::ALL.map(|item| (keep(self.language, item), self.days(item.days(rules)))));
        fields.push((
            self.text("uia_policy.quiet", "Notices without an alert"),
            self.quiet(&rules.quiet_notices),
        ));
        fields
    }

    /// One line for every changed field, also for the ones that allow less. The
    /// host names only the others in its own text.
    fn differences(&self, base: &Settings, next: &Settings) -> Vec<String> {
        let mut lines: Vec<_> = self
            .fields(base)
            .into_iter()
            .zip(self.fields(next))
            .filter(|((_, old), (_, new))| old != new)
            .map(|((name, old), (_, new))| self.row(name, &format!("{old} → {new}")))
            .collect();
        for item in List::ALL {
            let (old, new) = (item.rows(base), item.rows(next));
            let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
            let only = |rows: &[String], other: &[String]| -> Vec<String> {
                rows.iter()
                    .filter(|row| !other.contains(row))
                    .cloned()
                    .collect()
            };
            let name = list(self.language, item);
            let (added, removed) = (only(&new, &old), only(&old, &new));
            if !added.is_empty() {
                lines.push(self.with(
                    "uia_policy.added",
                    "{name}, new: {rows}",
                    &[("name", name), ("rows", &names(&added))],
                ));
            }
            if !removed.is_empty() {
                lines.push(self.with(
                    "uia_policy.removed",
                    "{name}, removed: {rows}",
                    &[("name", name), ("rows", &names(&removed))],
                ));
            }
        }
        lines
    }

    fn usage(&self, row: &Usage) -> String {
        let value = |value: Option<u64>| {
            value.map_or_else(|| self.unknown(), |value| self.amount(row.resource, value))
        };
        let name = resource(self.language, row.resource);
        let (used, reserved) = (value(row.used), value(row.reserved));
        let Some(limit) = row.limit else {
            return self.with(
                "uia_policy.usage_unlimited",
                "{name}: no limit · used {used} · reserved {reserved}",
                &[("name", name), ("used", &used), ("reserved", &reserved)],
            );
        };
        let from = row
            .limit_source
            .map_or_else(|| self.unknown(), |from| source(self.language, from).into());
        self.with(
            "uia_policy.usage",
            "{name}: limit {limit} ({source}) · used {used} · reserved {reserved} · left {left}",
            &[
                ("name", name),
                ("limit", &self.amount(row.resource, limit)),
                ("source", &from),
                ("used", &used),
                ("reserved", &reserved),
                ("left", &value(remaining(row))),
            ],
        )
    }

    /// What the host confirms now, without the stored rules.
    fn facts(&self, rules: &Rules) -> Vec<String> {
        let mut text = Vec::new();
        if rules.status == AssistantPolicyStatus::Unreadable {
            text.push(
                self.text(
                    "uia_policy.unreadable",
                    "The stored rules cannot be read. Background work stands still. The owner resets them on the server:",
                )
                .to_owned(),
            );
            text.push(self.command("set --reset-unreadable"));
        } else if rules.paused {
            text.push(
                self.text("uia_policy.paused", "Everything is paused")
                    .into(),
            );
        } else {
            text.push(
                self.text("uia_policy.running", "Background work is running")
                    .into(),
            );
        }
        text.push(
            match rules.work_paused {
                Some(true) => self.text(
                    "uia_policy.work_paused",
                    "New work is also paused on its own.",
                ),
                Some(false) => self.text(
                    "uia_policy.work_running",
                    "New work is not paused on its own.",
                ),
                None => self.text(
                    "uia_policy.work_unknown",
                    "Not known: whether new work is also paused on its own.",
                ),
            }
            .into(),
        );
        text.push(
            self.text(
                "uia_policy.work_note",
                "You change that in the operating state, not here.",
            )
            .into(),
        );
        let effective = mode(self.language, rules.background);
        text.push(match rules.background_source {
            Some(from) => self.with(
                "uia_policy.effective_from",
                "In effect: {mode} (set by: {source})",
                &[("mode", effective), ("source", source(self.language, from))],
            ),
            None => self.with(
                "uia_policy.effective",
                "In effect: {mode}",
                &[("mode", effective)],
            ),
        });
        if let Some(stored) = &rules.settings
            && stored.background != rules.background
        {
            text.push(self.with(
                "uia_policy.stored",
                "Stored in these rules: {mode}",
                &[("mode", mode(self.language, stored.background))],
            ));
        }
        if rules.status == AssistantPolicyStatus::Default {
            text.push(
                self.text(
                    "uia_policy.never_set",
                    "Never set. The existing behaviour continues.",
                )
                .into(),
            );
        }
        text.extend(rules.usage.iter().map(|row| self.usage(row)));
        let zone = rules.time_zone.clone().unwrap_or_else(|| self.unknown());
        text.push(self.with(
            "uia_policy.zone",
            "The day follows this time zone: {zone}",
            &[("zone", &zone)],
        ));
        let next = rules
            .resets_at
            .map_or_else(|| self.unknown(), |time| time.to_string());
        text.push(self.with(
            "uia_policy.reset",
            "The next day starts: {time}",
            &[("time", &next)],
        ));
        text
    }

    fn notes(&self) -> [String; 7] {
        [
            self.text(
                "uia_policy.note_chat",
                "Your own conversations do not count towards these limits.",
            ),
            self.text(
                "uia_policy.note_pause",
                "Pausing loses no work. It also holds back reminders.",
            ),
            self.text(
                "uia_policy.note_topics",
                "Topics limit research and conversation openings, not jobs.",
            ),
            self.text("uia_policy.note_projects", "Projects and sessions limit jobs."),
            self.text(
                "uia_policy.note_quiet",
                "Notices without an alert stay in the inbox. Security alerts always arrive.",
            ),
            self.text("uia_policy.note_lasting", "These rules stay until you change them."),
            self.text(
                "uia_policy.note_memories",
                "An age limit for memories covers only the assistant's own memory spaces. Set it on the host.",
            ),
        ]
        .map(str::to_owned)
    }

    fn reload(&self, draft: Option<Box<Draft>>) -> OptionRow {
        let label = self.text("uia_policy.reload", "Read the rules again");
        offer(label, Action::Reload { draft })
    }

    /// Stopping is offered on every live page, also next to a draft.
    fn pause(&self, draft: Option<Box<Draft>>) -> OptionRow {
        let label = self.text("uia_policy.pause", "Pause everything");
        let review = self.review.to_owned();
        offer(label, Action::Pause { draft, review })
    }

    fn form_row(&self, label: impl Into<String>, draft: Draft, page: Place) -> OptionRow {
        let action = Action::Form {
            draft: Box::new(draft),
            page,
            review: self.review.to_owned(),
        };
        offer(label, action)
    }

    /// Whether there are unsent edits, and what can be done with them.
    fn unsent(&self, draft: &Draft, page: &mut Page) {
        if !draft.changed() {
            return;
        }
        page.text.push(
            self.text(
                "uia_policy.unsent",
                "You have changes that were not sent. They apply only after a review.",
            )
            .into(),
        );
        page.options.push(offer(
            self.text("uia_policy.review_changes", "Review changes"),
            Action::Preview {
                draft: Box::new(draft.clone()),
                review: self.review.to_owned(),
            },
        ));
        page.options.push(offer(
            self.text("uia_policy.discard", "Discard changes"),
            Action::Reload { draft: None },
        ));
    }

    /// `draft` is None exactly if this device cannot change these rules now.
    fn main(&self, rules: &Rules, draft: Option<&Draft>) -> Page {
        let mut page = Page {
            text: self.facts(rules),
            ..Page::default()
        };
        if let Some(settings) = &rules.settings {
            let shown = draft.map_or(settings, |draft| &draft.wanted);
            page.text
                .push(self.text("uia_policy.rules", "Rules").to_owned());
            page.text.extend(
                self.fields(shown)
                    .iter()
                    .map(|(name, value)| format!("  {}", self.row(name, value))),
            );
            if let Some(days) = settings.retention.memory_days {
                page.text.push(self.with(
                    "uia_policy.memory_days",
                    "Stored age limit for entries in the assistant's own memory spaces, in days: {count}. It cannot be changed here.",
                    &[("count", &days.to_string())],
                ));
            }
        }
        if let Some(draft) = draft {
            let review = self.review;
            if rules.paused {
                page.options.push(offer(
                    self.text("uia_policy.resume", "Continue"),
                    Action::Resume {
                        draft: Some(Box::new(draft.clone())),
                        review: review.to_owned(),
                    },
                ));
                page.commands
                    .push(format!("policy resume --review {review}"));
            } else {
                page.options.push(self.pause(Some(Box::new(draft.clone()))));
                page.commands
                    .push(format!("policy pause --review {review}"));
            }
            self.unsent(draft, &mut page);
            for (place, key, english) in [
                (
                    Place::Mode,
                    "uia_policy.to_mode",
                    "Change mode, research and learning",
                ),
                (
                    Place::Lists,
                    "uia_policy.to_lists",
                    "Change topics, web sources, projects and sessions",
                ),
                (Place::Budget, "uia_policy.to_budget", "Change own limits"),
                (
                    Place::Retention,
                    "uia_policy.to_retention",
                    "Change how long records are kept",
                ),
                (
                    Place::Quiet,
                    "uia_policy.to_quiet",
                    "Choose notices without an alert",
                ),
            ] {
                page.options
                    .push(self.form_row(self.text(key, english), draft.clone(), place));
            }
            page.commands
                .push(format!("policy set --background MODE --review {review}"));
        } else if rules.settings.is_some() {
            page.text.push(
                self.text(
                    "uia_policy.read_only",
                    "This device may only read the rules. To pause and narrow here, the owner releases it on the server:",
                )
                .into(),
            );
            page.text.push(self.command(RESTRICT));
            page.text.push(
                self.text(
                    "uia_policy.read_only_manage",
                    "To also relax and continue here:",
                )
                .into(),
            );
            page.text.push(self.command(MANAGE));
        }
        page.text.extend(self.notes());
        page.options
            .push(self.reload(draft.map(|draft| Box::new(draft.clone()))));
        page
    }

    /// One local page of the draft. Edits that change nothing are left out.
    fn form(&self, draft: &Draft, place: Place) -> Page {
        let mut page = Page::default();
        let rules = &draft.wanted;
        match place {
            Place::Mode => self.mode_form(draft, &mut page),
            Place::Lists => {
                for item in List::ALL {
                    let value = self.listed(item.rows(rules).as_deref());
                    let label = self.row(list(self.language, item), &value);
                    page.options
                        .push(self.form_row(label, draft.clone(), Place::List(item)));
                }
            }
            Place::List(item) => self.list_form(draft, item, &mut page),
            Place::Budget => {
                for item in RESOURCES {
                    let value = self.own_limit(item, limit(rules, item));
                    let label = self.row(resource(self.language, item), &value);
                    page.options
                        .push(self.edit_row(label, draft, Field::Limit(item)));
                }
            }
            Place::Retention => {
                for item in Keep::ALL {
                    let label = self.row(keep(self.language, item), &self.days(item.days(rules)));
                    page.options
                        .push(self.edit_row(label, draft, Field::Days(item)));
                }
            }
            Place::Quiet => {
                for item in KINDS {
                    let quiet = rules.quiet_notices.contains(&item);
                    let mut kinds = rules.quiet_notices.clone();
                    if quiet {
                        kinds.retain(|other| *other != item);
                    } else {
                        kinds.push(item);
                    }
                    let mark = if quiet { "[x]" } else { "[ ]" };
                    let label = format!("{mark} {}", kind(self.language, item));
                    self.change_row(label, draft, &Edit::Quiet(kinds), place, &mut page);
                }
            }
        }
        page.text.extend(
            self.fields(rules)
                .iter()
                .map(|(name, value)| self.row(name, value)),
        );
        self.unsent(draft, &mut page);
        if matches!(place, Place::List(_)) {
            let label = self.text("uia_policy.to_all_lists", "Back to the lists");
            page.options
                .push(self.form_row(label, draft.clone(), Place::Lists));
        }
        if !draft.paused {
            page.options.push(self.pause(Some(Box::new(draft.clone()))));
        }
        page.options.push(self.back(Some(Box::new(draft.clone()))));
        page
    }

    fn edit_row(&self, label: String, draft: &Draft, field: Field) -> OptionRow {
        input(
            label,
            Input::edit(field, draft.clone(), self.review.to_owned()),
        )
    }

    fn change_row(&self, label: String, draft: &Draft, edit: &Edit, at: Place, page: &mut Page) {
        if let Some(next) = draft.with(edit)
            && next != *draft
        {
            page.options.push(self.form_row(label, next, at));
        }
    }

    fn mode_form(&self, draft: &Draft, page: &mut Page) {
        let background = self.text("uia_policy.background", "Background work");
        for item in [Mode::Off, Mode::Observe, Mode::ApprovedWork] {
            let label = self.row(background, mode(self.language, item));
            self.change_row(label, draft, &Edit::Background(item), Place::Mode, page);
        }
        let name = self.text("uia_policy.research", "Recurring research");
        for item in [Research::SuggestOnly, Research::Authorized] {
            let label = self.row(name, research(self.language, item));
            self.change_row(label, draft, &Edit::Research(item), Place::Mode, page);
        }
        let on = !draft.wanted.memory_capture;
        let name = self.text("uia_policy.capture", "Learn preferences from conversations");
        let label = self.row(name, self.switch(on));
        self.change_row(label, draft, &Edit::MemoryCapture(on), Place::Mode, page);
    }

    fn list_form(&self, draft: &Draft, item: List, page: &mut Page) {
        let place = Place::List(item);
        let rows = item.rows(&draft.wanted);
        match rows.as_deref() {
            None => page.text.push(
                self.text(
                    "uia_policy.first_entry",
                    "Not restricted so far. With one entry only the named ones are allowed.",
                )
                .into(),
            ),
            Some([_]) => page.text.push(
                self.text(
                    "uia_policy.last_entry",
                    "If you remove the last entry, nothing is allowed any more.",
                )
                .into(),
            ),
            Some(_) => {}
        }
        for row in rows.iter().flatten() {
            let label = self.with("uia_policy.remove", "Remove: {entry}", &[("entry", row)]);
            let rest = rows.iter().flatten().filter(|other| *other != row).cloned();
            let edit = Edit::Rows(item, Some(rest.collect()));
            self.change_row(label, draft, &edit, place, page);
        }
        if rows.as_ref().map_or(0, Vec::len) < item.max() {
            let label = self.text("uia_policy.add", "Add an entry").to_owned();
            page.options
                .push(self.edit_row(label, draft, Field::Row(item)));
        }
        let label = self.text("uia_policy.set_unrestricted", "Lift the restriction");
        self.change_row(label.into(), draft, &Edit::Rows(item, None), place, page);
        let label = self.text("uia_policy.set_nothing", "Allow nothing");
        let edit = Edit::Rows(item, Some(Vec::new()));
        self.change_row(label.into(), draft, &edit, place, page);
    }

    fn back(&self, draft: Option<Box<Draft>>) -> OptionRow {
        let label = self.text("uia_policy.to_main", "Back to the overview");
        offer(label, Action::Reload { draft })
    }

    /// A count that was not made is no zero.
    fn deletion(&self, deletes: &Deletion) -> String {
        let count = |rows: Option<u32>| {
            rows.map_or_else(
                || {
                    self.text("uia_policy.not_counted", "not counted")
                        .to_owned()
                },
                |rows| rows.to_string(),
            )
        };
        self.with(
            "uia_policy.deletes",
            "The next cleanup deletes: research {research}, notices {notices}, memories {memories}",
            &[
                ("research", &count(deletes.research)),
                ("notices", &count(deletes.notices)),
                ("memories", &count(deletes.memories)),
            ],
        )
    }

    /// `lines` is the whole effect. `step_up` is the ID and the checked text of
    /// the server for a change that allows more.
    fn confirm(
        &self,
        mut lines: Vec<String>,
        step_up: Option<(&str, &str)>,
        approval: &str,
        until: Timestamp,
        draft: Option<Box<Draft>>,
        flags: Option<&str>,
    ) -> Page {
        let mut page = Page::default();
        let label = self.text("uia_policy.apply", "Confirm this change");
        if let Some((stepup_id, text)) = step_up {
            lines.push(
                self.text(
                    "uia_policy.relaxes",
                    "This change allows more than before. You confirm exactly this text of the server:",
                )
                .into(),
            );
            lines.push(text.to_owned());
            page.options.push(input(
                label.into(),
                Input::confirm(
                    lines.join("\n"),
                    stepup_id,
                    approval.to_owned(),
                    draft.clone(),
                    self.review.to_owned(),
                ),
            ));
            // Fail closed: the command line has no place to show and ask.
            page.commands.push(
                self.text(
                    "uia_policy.interactive",
                    "Only the interactive view can confirm this. Start harw uia chat without a subcommand.",
                )
                .into(),
            );
        } else {
            page.options.push(OptionRow {
                confirmation: Some(lines.join("\n")),
                ..offer(
                    label,
                    Action::Apply {
                        approval: approval.to_owned(),
                        draft: draft.clone(),
                        review: self.review.to_owned(),
                    },
                )
            });
            page.commands.extend(flags.map(|flags| {
                let review = self.review;
                format!("policy set {flags} --review {review} --confirm {approval} --until {until}")
            }));
        }
        page.text = lines;
        if draft.as_ref().is_some_and(|draft| !draft.paused) {
            page.options.push(self.pause(draft.clone()));
        }
        page.options.push(self.back(draft));
        page
    }
}

impl Chat {
    async fn policy(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::Configure)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        // Any other step ends an open confirmation.
        let confirmed = match &action {
            Action::Apply { approval, .. } => self.policy.take(approval, Instant::now()),
            _ => {
                self.policy.pending = None;
                None
            }
        };
        match action {
            Action::Open => self.policy_read(None, None).await,
            Action::Reload { draft } => self.policy_read(draft, None).await,
            Action::Pause { draft, review } => self.policy_pause(draft, &review).await,
            Action::Form {
                draft,
                page,
                review,
            } => {
                self.policy_reviewed(&review)?;
                let page = self.policy_context(&review)?.form(&draft, page);
                // A draft is no host data and keeps the time of the grant.
                self.policy_page(json!({ "status": "draft" }), page, None)
            }
            Action::Preview { draft, review } => {
                if !draft.changed() {
                    return self.policy_unchanged(Some(draft)).await;
                }
                let wish = Wish {
                    expected: draft.revision,
                    change: Change::Replace {
                        settings: Box::new(draft.wanted.clone()),
                    },
                    lines: self
                        .policy_context(&review)?
                        .differences(&draft.base, &draft.wanted),
                    draft: Some(draft),
                    flags: None,
                };
                self.policy_preview(wish, &review).await
            }
            Action::Resume { draft, review } => self.policy_resume(draft, &review).await,
            Action::Apply { draft, review, .. } => {
                self.policy_apply(confirmed, draft, &review).await
            }
            Action::Set {
                edits,
                confirm,
                review,
            } => self.policy_set(&edits, confirm, &review).await,
        }
    }

    fn policy_context<'a>(&self, review: &'a str) -> Result<Context<'a>, String> {
        Ok(Context {
            language: self.language,
            review,
            server: format!(
                "harw uia policy --device {} --instance {}",
                self.source.enrollment.local.node_id().as_str(),
                self.selected()?.instance.key.instance_id.as_str(),
            ),
        })
    }

    fn policy_grant(&self) -> Result<NonZeroU64, String> {
        Ok(self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision)
    }

    /// A page of another selection, grant or server never continues.
    fn policy_reviewed(&self, review: &str) -> Result<NonZeroU64, String> {
        let selection = selection_review(self.selected()?)?;
        reviewed(
            review,
            self.store.binding(),
            &selection,
            self.policy_grant()?,
        )
    }

    fn policy_page(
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
    /// repeated.
    async fn policy_send(
        &mut self,
        action: Call,
        sharing_revision: Option<NonZeroU64>,
    ) -> Result<Answer, String> {
        let grant = self.policy_grant()?;
        let selected = self.selected()?;
        let selection = selection_review(selected)?;
        let request = AssistantPolicyRequest {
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
        let call = self.client.policy_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < lease,
        );
        let reply = match tokio::time::timeout_at(lease.into(), call).await {
            Ok(Ok(reply)) => reply,
            _ if writes => return Ok(Answer::Lost),
            Ok(Err(error)) => {
                let refused = refusal(&error, sharing_revision.is_some()).ok_or(UNAVAILABLE)?;
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        match self
            .policy_accept(&request, reply, (start, lease), &selection)
            .await
        {
            Err(_) if writes => Ok(Answer::Lost),
            answer => answer,
        }
    }

    async fn policy_accept(
        &mut self,
        request: &AssistantPolicyRequest,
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
        if let Outcome::Review {
            review_until,
            step_up,
            ..
        } = &reply.result
        {
            let review = projection_deadline(start, reply.checked_at, *review_until)?;
            until = until.min(review);
            if let Some(challenge) = step_up {
                let code = projection_deadline(start, reply.checked_at, challenge.expires_at)?;
                until = until.min(code);
            }
        }
        let review = token(
            self.store.binding(),
            selection,
            reply.grant_revision,
            reply.sharing_revision,
        )?;
        Ok(Answer::Reply(Box::new(reply), until, review))
    }

    /// Reads the rules. `said` tells what became of the step before, and it is
    /// shown even if this read fails.
    async fn policy_read(
        &mut self,
        draft: Option<Box<Draft>>,
        said: Option<Said>,
    ) -> Result<Report, String> {
        let answer = self.policy_send(Call::Inspect, None).await;
        let (reply, until, review) = match (answer, said.as_ref()) {
            (Ok(Answer::Reply(reply, until, review)), _) => (reply, until, review),
            (_, Some(said)) => return self.policy_said(said.status, &said.text, draft, ""),
            (Ok(Answer::Refused(refusal)), None) => return self.policy_refused(&refusal, draft),
            (Ok(Answer::Lost), None) => return Err(UNAVAILABLE.into()),
            (Err(error), None) => return Err(error),
        };
        let Outcome::View { view } = &reply.result else {
            return Err(UNAVAILABLE.into());
        };
        let draft = match (&view.settings, reply.policy_revision) {
            (Some(settings), Some(revision)) if reply.writable => Some(draft.map_or_else(
                || Draft::new(revision, view.paused, settings),
                |draft| draft.rebased(revision, view.paused, settings),
            )),
            _ => None,
        };
        let mut page = self.policy_context(&review)?.main(view, draft.as_ref());
        let status = said.as_ref().map_or("view", |said| said.status);
        if let Some(said) = said {
            page.text.insert(0, said.text);
        }
        let json = envelope(status, &reply, &review, ("policy", rules_json(view)));
        self.policy_page(json, page, Some(until))
    }

    /// Stops all background work. It needs neither a revision nor a code.
    async fn policy_pause(
        &mut self,
        draft: Option<Box<Draft>>,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.policy_reviewed(review)?;
        let answer = self.policy_send(Call::Pause, Some(sharing)).await?;
        let result = match answer {
            Answer::Reply(reply, ..) => reply.result,
            Answer::Refused(_) | Answer::Lost => return self.policy_lost(draft, review),
        };
        let (status, text) = match result {
            Outcome::Applied { .. } => (
                "paused",
                self.label(
                    "uia_policy.now_paused",
                    "The server has paused all background work.",
                ),
            ),
            Outcome::Unchanged => (
                "already_paused",
                self.label(
                    "uia_policy.already_paused",
                    "The background work was already stopped.",
                ),
            ),
            Outcome::Protected => return self.policy_protected(draft, review, true),
            _ => return self.policy_lost(draft, review),
        };
        let said = Said {
            status,
            text: text.into(),
        };
        self.policy_read(draft, Some(said)).await
    }

    /// The command line has no revision yet, so it is read first.
    async fn policy_resume(
        &mut self,
        draft: Option<Box<Draft>>,
        review: &str,
    ) -> Result<Report, String> {
        let expected = match &draft {
            Some(draft) => draft.revision,
            None => match self.policy_base(review).await? {
                Ok(base) if base.paused => base.revision,
                Ok(_) => return self.policy_unchanged(None).await,
                Err(report) => return Ok(*report),
            },
        };
        let context = self.policy_context(review)?;
        let line = context.text(
            "uia_policy.resumes",
            "All background work continues under the stored rules.",
        );
        let wish = Wish {
            expected,
            change: Change::Resume,
            lines: vec![line.into()],
            draft,
            flags: None,
        };
        self.policy_preview(wish, review).await
    }

    /// The current rules for a step of the command line, or the page which says
    /// why there is no such step.
    async fn policy_base(&mut self, review: &str) -> Result<Result<Draft, Box<Report>>, String> {
        let sharing = self.policy_reviewed(review)?;
        let reply = match self.policy_send(Call::Inspect, Some(sharing)).await? {
            Answer::Reply(reply, ..) => reply,
            Answer::Refused(refusal) => {
                return self
                    .policy_refused(&refusal, None)
                    .map(|page| Err(Box::new(page)));
            }
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        if let Outcome::View { view } = &reply.result
            && let (Some(settings), Some(revision)) = (&view.settings, reply.policy_revision)
            && reply.writable
        {
            return Ok(Ok(Draft::new(revision, view.paused, settings)));
        }
        // The page itself tells that the rules are read-only or unreadable.
        self.policy_read(None, None)
            .await
            .map(|page| Err(Box::new(page)))
    }

    async fn policy_set(
        &mut self,
        edits: &[Edit],
        confirm: Option<(String, Timestamp)>,
        review: &str,
    ) -> Result<Report, String> {
        let base = match self.policy_base(review).await? {
            Ok(base) => base,
            Err(report) => return Ok(*report),
        };
        let Some(draft) = edits.iter().try_fold(base, |draft, edit| draft.with(edit)) else {
            let text = self.label(
                "uia_policy.invalid",
                "A value is not valid. Nothing was changed.",
            );
            return self.policy_said("invalid", text, None, review);
        };
        if !draft.changed() {
            return self.policy_unchanged(None).await;
        }
        let change = Change::Replace {
            settings: Box::new(draft.wanted.clone()),
        };
        if let Some((approval, review_until)) = confirm {
            // Without a step-up the host accepts only a change that narrows.
            let call = Call::Apply {
                expected: draft.revision,
                change,
                review: approval,
                review_until,
                step_up: None,
            };
            return self.policy_apply(Some(call), None, review).await;
        }
        let wish = Wish {
            expected: draft.revision,
            change,
            lines: self
                .policy_context(review)?
                .differences(&draft.base, &draft.wanted),
            draft: None,
            flags: Some(flags(edits)),
        };
        self.policy_preview(wish, review).await
    }

    async fn policy_preview(&mut self, wish: Wish, review: &str) -> Result<Report, String> {
        let sharing = self.policy_reviewed(review)?;
        let Wish {
            expected,
            change,
            mut lines,
            draft,
            flags,
        } = wish;
        let action = Call::Preview {
            expected,
            change: change.clone(),
        };
        let (reply, until, review) = match self.policy_send(action, Some(sharing)).await? {
            Answer::Reply(reply, until, review) => (reply, until, review),
            Answer::Refused(refusal) => return self.policy_refused(&refusal, draft),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let Outcome::Review {
            review: approval,
            review_until,
            relaxes,
            step_up,
            deletes,
        } = &reply.result
        else {
            return match reply.result {
                Outcome::Conflict => self.policy_conflict(draft).await,
                Outcome::Protected => self.policy_protected(draft, &review, false),
                _ => Err(UNAVAILABLE.into()),
            };
        };
        let instance = self.selected()?.instance.key.instance_id.as_str();
        let answer = match step_up {
            None => None,
            Some(challenge) => match confirmation(challenge, instance) {
                Some(answer) => Some(answer),
                None => {
                    let text = self.label(
                        "uia_policy.mismatch",
                        "The confirmation text of the server does not fit this change. Nothing was sent.",
                    );
                    return self.policy_said("mismatch", text, draft, &review);
                }
            },
        };
        let context = self.policy_context(&review)?;
        lines.extend(deletes.as_ref().map(|deletes| context.deletion(deletes)));
        let part = json!({
            "changes": lines, "approval": approval, "review_until": review_until,
            "relaxes": relaxes, "step_up_text": step_up.as_ref().map(|step_up| &step_up.text),
            "deletes": deletes.as_ref().map(|deletes| json!({
                "memories": deletes.memories, "research": deletes.research,
                "notices": deletes.notices,
            })),
        });
        let text = step_up
            .as_ref()
            .map(|step_up| (step_up.stepup_id.as_str(), step_up.text.as_str()));
        let page = context.confirm(
            lines,
            text,
            approval,
            *review_until,
            draft,
            flags.as_deref(),
        );
        let json = envelope("review", &reply, &review, ("preview", part));
        let report = self.policy_page(json, page, Some(until))?;
        self.policy.pending = Some(Pending {
            approval: approval.clone(),
            until,
            call: Call::Apply {
                expected,
                change,
                review: approval.clone(),
                review_until: *review_until,
                step_up: answer,
            },
        });
        Ok(report)
    }

    async fn policy_apply(
        &mut self,
        call: Option<Call>,
        draft: Option<Box<Draft>>,
        review: &str,
    ) -> Result<Report, String> {
        let sharing = self.policy_reviewed(review)?;
        let Some(call) = call else {
            let text = self.label(
                "uia_policy.expired",
                "This confirmation is used up or its time is over. Nothing was sent. Review the change again.",
            );
            return self.policy_said("expired", text, draft, review);
        };
        // The preview showed only the change. Other edits stay in the draft.
        let resumed = matches!(
            call,
            Call::Apply {
                change: Change::Resume,
                ..
            }
        );
        let result = match self.policy_send(call, Some(sharing)).await? {
            Answer::Reply(reply, ..) => reply.result,
            Answer::Refused(_) | Answer::Lost => return self.policy_lost(draft, review),
        };
        match result {
            Outcome::Applied { .. } => {
                let text = self.label("uia_policy.applied", "The server stored the change.");
                let said = Said {
                    status: "applied",
                    text: text.into(),
                };
                self.policy_read(draft.filter(|_| resumed), Some(said))
                    .await
            }
            Outcome::Conflict => self.policy_conflict(draft).await,
            Outcome::Protected => self.policy_protected(draft, review, false),
            _ => self.policy_lost(draft, review),
        }
    }

    async fn policy_conflict(&mut self, draft: Option<Box<Draft>>) -> Result<Report, String> {
        let text = self.label(
            "uia_policy.conflict",
            "The rules have changed on the server in the meantime. Nothing was stored. Changes that were not sent stay here, review them again.",
        );
        let said = Said {
            status: "conflict",
            text: text.into(),
        };
        self.policy_read(draft, Some(said)).await
    }

    async fn policy_unchanged(&mut self, draft: Option<Box<Draft>>) -> Result<Report, String> {
        let text = self.label(
            "uia_policy.unchanged",
            "That already applies. Nothing was changed.",
        );
        let said = Said {
            status: "unchanged",
            text: text.into(),
        };
        self.policy_read(draft, Some(said)).await
    }

    /// One sentence and the way back to a new read that keeps the draft.
    fn policy_said(
        &self,
        status: &str,
        text: &str,
        draft: Option<Box<Draft>>,
        review: &str,
    ) -> Result<Report, String> {
        let page = self.policy_context(review).map(|context| Page {
            text: vec![text.into()],
            options: vec![context.reload(draft)],
            commands: Vec::new(),
        });
        page.and_then(|page| self.policy_page(json!({ "status": status }), page, None))
            .map_err(|_| text.to_owned())
    }

    /// Only a new read or a new stop is offered. The change may have applied.
    fn policy_lost(&self, draft: Option<Box<Draft>>, review: &str) -> Result<Report, String> {
        let lost = self.label(
            "personal.review_lost",
            "Change unconfirmed. Reopen the current status before any retry.",
        );
        let page = self.policy_context(review).map(|context| Page {
            text: vec![lost.into()],
            options: vec![context.reload(draft.clone()), context.pause(draft)],
            commands: Vec::new(),
        });
        page.and_then(|page| self.policy_page(json!({ "status": "unconfirmed" }), page, None))
            .map_err(|_| lost.into())
    }

    fn policy_protected(
        &self,
        draft: Option<Box<Draft>>,
        review: &str,
        pause: bool,
    ) -> Result<Report, String> {
        let context = self.policy_context(review)?;
        let (text, rest) = if pause {
            let text = context.text(
                "uia_policy.protected",
                "This is not allowed for this device. Nothing was changed. The owner releases it on the server:",
            );
            (text, RESTRICT)
        } else {
            let text = context.text(
                "uia_policy.narrow_only",
                "This device may only narrow the rules. Nothing was changed. To relax them and to continue, the owner releases it on the server:",
            );
            (text, MANAGE)
        };
        let page = Page {
            text: vec![text.into(), context.command(rest)],
            options: vec![context.back(draft)],
            commands: Vec::new(),
        };
        self.policy_page(json!({ "status": "protected" }), page, None)
    }

    fn policy_refused(
        &mut self,
        refusal: &Refusal,
        draft: Option<Box<Draft>>,
    ) -> Result<Report, String> {
        let context = self.policy_context("")?;
        let mut page = Page::default();
        let status = match refusal {
            Refusal::NotOffered => {
                self.policy.refused = true;
                page.text.push(
                    context
                        .text(
                            "uia_policy.not_offered",
                            "This server does not offer these rules to this device. It needs a current harw version and a running gateway.",
                        )
                        .into(),
                );
                "not_offered"
            }
            Refusal::Changed => {
                page.text.push(
                    context
                        .text(
                            "uia_policy.changed",
                            "The release of the rules has changed in the meantime. Nothing was changed. Read the rules again.",
                        )
                        .into(),
                );
                page.options.push(context.reload(draft));
                "changed"
            }
            Refusal::NotShared => {
                page.text.push(
                    context
                        .text(
                            "uia_policy.not_shared",
                            "The rules are not released for this device. The owner releases them on the server:",
                        )
                        .into(),
                );
                page.text.push(context.command(RESTRICT));
                page.options.push(context.reload(None));
                "not_shared"
            }
        };
        self.policy_page(json!({ "status": status }), page, None)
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

    fn context() -> Context<'static> {
        Context {
            language: UiLanguage::English,
            review: REVIEW,
            server: "harw uia policy --device phone --instance one".into(),
        }
    }

    fn settings() -> TestResult<Settings> {
        Ok(serde_json::from_value(json!({
            "background": "approved_work", "memory_capture": true, "research": "authorized",
            "topics": ["one", "two"], "budget": {}, "retention": {"memory_days": 9}
        }))?)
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

    fn call() -> Call {
        Call::Apply {
            expected: 3,
            change: Change::Resume,
            review: "ab".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            step_up: None,
        }
    }

    #[test]
    fn a_confirmation_is_handed_out_once_and_in_its_time() {
        let now = Instant::now();
        let pending = |until| State {
            refused: false,
            pending: Some(Pending {
                approval: "approval".into(),
                until,
                call: call(),
            }),
        };
        let mut state = pending(now + PAGE_TIME);
        assert!(state.take("approval", now).is_some());
        assert!(state.take("approval", now).is_none());
        assert!(pending(now + PAGE_TIME).take("other", now).is_none());
        assert!(pending(now).take("approval", now).is_none());
    }

    #[test]
    fn a_token_of_another_grant_release_or_selection_is_refused() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let review = token("binding", "selection", first, first)?;
        assert_eq!(reviewed(&review, "binding", "selection", first)?, first);
        assert!(reviewed(&review, "binding", "selection", second).is_err());
        assert!(reviewed(&review, "binding", "other", first).is_err());
        assert!(reviewed(&review, "other", "selection", first).is_err());
        assert!(reviewed("", "binding", "selection", first).is_err());
        Ok(())
    }

    #[test]
    fn a_step_up_must_fit_its_text_action_and_assistant() {
        let challenge = StepUpChallenge {
            stepup_id: "ab".repeat(16),
            action: STEP_UP_ACTION.into(),
            target: "one".into(),
            text: "text".into(),
            nonce: "cd".repeat(32),
            hash: stepup_hash(&[0xcd; 32], "text"),
            expires_at: Timestamp::UNIX_EPOCH,
        };
        assert!(confirmation(&challenge, "one").is_some_and(|a| a.hash == challenge.hash));
        assert!(confirmation(&challenge, "two").is_none());
        let change = |edit: fn(&mut StepUpChallenge)| {
            let mut other = challenge.clone();
            edit(&mut other);
            confirmation(&other, "one")
        };
        assert!(change(|other| other.text.push('.')).is_none());
        assert!(change(|other| other.action.push('x')).is_none());
        assert!(change(|other| other.hash = "ab".repeat(32)).is_none());
        assert!(change(|other| other.nonce.clear()).is_none());
    }

    #[test]
    fn a_rest_needs_every_part_and_never_falls_below_zero() {
        let row = |limit, used, reserved| Usage {
            resource: Resource::Tokens,
            limit,
            limit_source: None,
            used,
            reserved,
        };
        assert_eq!(remaining(&row(Some(9), Some(4), Some(2))), Some(3));
        assert_eq!(remaining(&row(Some(9), Some(u64::MAX), Some(2))), Some(0));
        assert!(remaining(&row(None, Some(4), Some(2))).is_none());
        assert!(remaining(&row(Some(9), None, Some(2))).is_none());
        assert!(remaining(&row(Some(9), Some(4), None)).is_none());
        let text = context().usage(&row(Some(9), Some(4), None));
        assert!(text.contains("reserved unknown") && text.contains("left unknown"));
    }

    #[test]
    fn printed_options_repeat_the_exact_edits() -> TestResult {
        let typed = "policy set --background observe --memory-capture off --research suggest-only \
                     --topic='it'\\''s' --topic='-two words' --no-source --any-project \
                     --tokens 0 --cost-usd 1.50 --wakes none --notice-days 30 --quiet work \
                     --review 7.token --confirm abc --until 2026-05-01T10:00:00.5Z";
        let Action::Set {
            edits,
            confirm,
            review,
        } = parsed(typed)?
        else {
            return Err("no change".into());
        };
        assert!(review == REVIEW && confirm.is_some_and(|(approval, _)| approval == "abc"));
        let Action::Set { edits: again, .. } =
            parsed(&format!("policy set {} --review {REVIEW}", flags(&edits)))?
        else {
            return Err("no change".into());
        };
        let apply = |edits: &[Edit]| -> TestResult<Settings> {
            edits
                .iter()
                .try_fold(settings()?, |rules, edit| edit.apply(&rules))
                .ok_or_else(|| "refused".into())
        };
        let rules = apply(&edits)?;
        assert!(rules == apply(&again)?);
        assert_eq!(rules.budget.tokens, Some(0));
        assert_eq!(rules.budget.cost_micro_usd, Some(1_500_000));
        assert!(rules.sources.is_some_and(|rows| rows.is_empty()) && rules.projects.is_none());
        assert_eq!(rules.retention.memory_days, Some(9));
        for wrong in [
            "policy set --review 7.token",
            "policy set --topic a --any-topic --review 7.token",
            "policy set --memory-days 3 --review 7.token",
            "policy set --quiet none --quiet work --review 7.token",
            "policy set --tokens 1 --review 7.token --confirm abc",
            "policy pause",
        ] {
            assert!(parsed(wrong).is_err(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn every_changed_field_is_named_and_none_is_not_empty() -> TestResult {
        let base = settings()?;
        let mut next = base.clone();
        next.topics = Some(vec!["two".into(), "new".into()]);
        next.sources = Some(Vec::new());
        next.budget.tokens = Some(0);
        assert_eq!(
            context().differences(&base, &next),
            [
                r#"Topics: only ["one","two"] → only ["two","new"]"#,
                "Web sources: no restriction → nothing allowed",
                "Tokens per day: no own limit → 0",
                r#"Topics, new: ["new"]"#,
                r#"Topics, removed: ["one"]"#,
            ]
        );
        assert!(context().differences(&base, &base).is_empty());
        let deletes = Deletion {
            memories: None,
            research: Some(0),
            notices: Some(2),
        };
        assert!(
            context()
                .deletion(&deletes)
                .ends_with("research 0, notices 2, memories not counted")
        );
        Ok(())
    }

    #[test]
    fn a_change_that_allows_more_needs_the_code_and_no_command() -> TestResult {
        let draft = Draft::new(3, false, &settings()?);
        let until = Timestamp::UNIX_EPOCH;
        let page = context().confirm(
            vec!["whole".into()],
            Some(("ab12ab12", "server text")),
            "approval",
            until,
            Some(Box::new(draft)),
            Some("--any-topic"),
        );
        assert!(matches!(
            page.options.first().map(|row| &row.command),
            Some(Command::EditNote(NoteEditor::Owner(OwnerEditor::Policy(_))))
        ));
        assert!(page.text.iter().any(|line| line == "server text"));
        assert!(page.commands.iter().all(|line| !line.contains("--confirm")));
        let page = context().confirm(
            vec!["whole".into()],
            None,
            "approval",
            until,
            None,
            Some("--no-topic"),
        );
        let first = page.options.first().ok_or("no option")?;
        assert_eq!(first.confirmation.as_deref(), Some("whole"));
        assert_eq!(
            page.commands,
            [format!(
                "policy set --no-topic --review {REVIEW} --confirm approval --until {until}"
            )]
        );
        Ok(())
    }

    #[test]
    fn a_read_only_or_unreadable_page_offers_no_change() -> TestResult {
        let mut rules = Rules {
            status: AssistantPolicyStatus::Stored,
            paused: false,
            work_paused: None,
            settings: Some(settings()?),
            background: Mode::Observe,
            background_source: None,
            usage: Vec::new(),
            time_zone: None,
            resets_at: None,
        };
        let page = context().main(&rules, None);
        assert!(page.options.len() == 1 && page.commands.is_empty());
        assert!(page.text.iter().any(|line| line.ends_with(MANAGE)));
        rules.status = AssistantPolicyStatus::Unreadable;
        rules.settings = None;
        let page = context().main(&rules, None);
        assert!(page.options.len() == 1 && page.commands.is_empty());
        assert!(
            page.text
                .iter()
                .any(|line| line.ends_with("--reset-unreadable"))
        );
        assert_eq!(rules_json(&rules)["work_paused"], Value::Null);
        Ok(())
    }
}
