//! Decisions on finished results. The host verifies the result, stores the
//! decision and decides whether this device may decide at all. A decision
//! starts nothing, and a question about a result is only offered as a chat
//! message that the owner sends. Results from another server are always shown
//! with it and as unverified evidence, and no decision changes that server.

use std::{num::NonZeroU64, time::Instant};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_protocol::uia::AssistantJobStatusRequest;
use harw_tui::{
    hosted::personal::{
        NoteEditor,
        slots::{
            Domain,
            result_decision::{Action, NoteInput, title},
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::{ContentDigest, NodeId, WorkId};
use harwness_sdk::{
    AssistantCheckOutcome as Check, AssistantComparedResult as Compared,
    AssistantContributionKind as WorkKind, AssistantContributionResult,
    AssistantDecidableResult as Row, AssistantDecisionRecord as Record,
    AssistantResultContent as Content, AssistantResultDecision as Decision,
    AssistantResultDecisionAction as Wire, AssistantResultDecisionChange as Change,
    AssistantResultDecisionReply as Reply, AssistantResultDecisionRequest as Request,
    AssistantResultDecisionResult as Outcome, AssistantResultGap as Gap,
    AssistantResultReference as Reference, AssistantResultTarget as Target, AssistantWorkState,
    RemoteCallErrorKind, SdkError,
};
use jiff::Timestamp;
use serde_json::json;
use zeroize::Zeroizing;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the access.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.result_decision(action))
}

/// Liest geprüfte Ergebnisse und entscheidet nach Vorschau darüber.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Listet geprüfte Ergebnisse, offene Entscheidungen zuerst. Ergebnisse
    /// von anderen Servern stehen mit ihrem Server dabei.
    List,
    /// Zeigt Inhalt, Prüfungen und Entscheidungen zu einem Ergebnis, mit
    /// --peer zu einem von einem anderen Server.
    Show(Selected),
    /// Zeigt die Antworten auf dieselbe Aufgabe nebeneinander.
    Compare(Answered),
    /// Zeigt eine Vorschau. Erst --confirm speichert genau diese Entscheidung.
    Decide {
        #[command(flatten)]
        selected: Selected,
        #[arg(long, value_enum)]
        decision: Choice,
        /// Höchstens 1024 Bytes, für eine Rückfrage erforderlich.
        #[arg(long)]
        note: Option<String>,
        /// Prüfsumme des gezeigten Ergebnisses.
        #[arg(long)]
        digest: ContentDigest,
        /// Revision des gezeigten Ergebnisses.
        #[arg(long)]
        revision: NonZeroU64,
        /// Revision der bisherigen Entscheidung, 0 ohne Entscheidung.
        #[arg(long)]
        expected: u64,
        /// Prüfwert der gezeigten Seite.
        #[arg(long)]
        review: String,
        /// Freigabe aus der unveränderten Vorschau.
        #[arg(long, requires = "until")]
        confirm: Option<String>,
        /// Ende dieser Freigabe.
        #[arg(long, requires = "confirm")]
        until: Option<Timestamp>,
    },
}

#[derive(Debug, Args)]
struct Selected {
    /// Trigger eines eigenen Auftrags. Ohne Angabe ist es ein Beitrag einer
    /// anderen eigenen Assistenz.
    // clap drops `requires` if `work` conflicts with a present argument.
    #[arg(long, requires = "work", conflicts_with = "peer")]
    trigger: Option<String>,
    #[command(flatten)]
    answered: Answered,
}

/// Exactly one answer to a task, named by its own flag.
#[derive(Debug, Args)]
struct Answered {
    /// Arbeit auf diesem Server.
    #[arg(long, required_unless_present = "peer", conflicts_with = "peer")]
    work: Option<String>,
    /// Arbeit einer Assistenz auf einem anderen Server.
    #[arg(long, value_name = "WORK")]
    peer: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Choice {
    Accepted,
    Rejected,
    ClarificationRequested,
}

impl From<Choice> for Decision {
    fn from(choice: Choice) -> Self {
        match choice {
            Choice::Accepted => Self::Accepted,
            Choice::Rejected => Self::Rejected,
            Choice::ClarificationRequested => Self::ClarificationRequested,
        }
    }
}

impl Selected {
    fn target(self) -> Result<Target, String> {
        let Some(trigger) = self.trigger else {
            return self.answered.target();
        };
        match self.answered.target()? {
            Target::Contribution { work } => Ok(Target::Cycle {
                trigger: WorkId::try_from_str(trigger).map_err(|_| CHANGED)?,
                work,
            }),
            _ => Err(CHANGED.into()),
        }
    }
}

impl Answered {
    fn target(self) -> Result<Target, String> {
        let id = |id: String| WorkId::try_from_str(id).map_err(|_| CHANGED);
        match (self.work, self.peer) {
            (Some(work), None) => Ok(Target::Contribution { work: id(work)? }),
            (None, Some(work)) => Ok(Target::Peer { work: id(work)? }),
            _ => Err(CHANGED.into()),
        }
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Operation::List => Action::Open,
            Operation::Show(selected) => Action::Inspect {
                target: selected.target()?,
            },
            Operation::Compare(answered) => Action::Compare {
                target: answered.target()?,
            },
            Operation::Decide {
                selected,
                decision,
                note,
                digest,
                revision,
                expected,
                review,
                confirm,
                until,
            } => {
                let change = Change {
                    target: selected.target()?,
                    result: Reference { digest, revision },
                    expected,
                    decision: decision.into(),
                    note,
                };
                match (confirm, until) {
                    (Some(approval), Some(until)) => Action::Apply {
                        change,
                        approval,
                        until,
                        review,
                    },
                    _ => Action::Preview { change, review },
                }
            }
        })
    }
}

/// Binds a page and its options to the exact selection, grant and release.
fn token(
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(
        "harw.cli.personal.result-decision.v1",
        binding,
        selection,
        grant,
        sharing,
    ))?;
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

/// Whether an older host refuses this step as unknown. A decision is never
/// one of them, so a lost answer to it stays unconfirmed.
fn extended(action: &Wire) -> bool {
    match action {
        Wire::ListAll {} | Wire::Compare { .. } => true,
        Wire::Inspect { target } => matches!(target, Target::Peer { .. }),
        Wire::List {} | Wire::Preview { .. } | Wire::Apply { .. } => false,
    }
}

/// Whether a list covers results from other servers. The shorter list is only
/// read from a host that refused the longer one.
fn other_servers(action: &Wire, writable: bool) -> Option<&'static str> {
    match action {
        Wire::ListAll {} if writable => Some("included"),
        Wire::ListAll {} => Some("hidden"),
        Wire::List {} => Some("not_offered"),
        _ => None,
    }
}

/// One checked answer with the token of its page.
struct Exchange {
    action: Wire,
    reply: Reply,
    review: String,
}

/// Why one answer is missing.
enum Missing {
    /// An older host refuses an extended step.
    Refused,
    Failed(String),
}

impl From<String> for Missing {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<&str> for Missing {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_owned())
    }
}

impl Chat {
    /// Failure after dispatch never schedules a retry. A lost decision is
    /// reported as unconfirmed. Only a refused longer list is followed by the
    /// shorter one, once.
    async fn result_decision(&mut self, action: Action) -> Result<Report, String> {
        if let Action::Ask { text } = action {
            return self.ask_about_result(text).await;
        }
        let (action, review) = match action {
            Action::Open => (Wire::ListAll {}, None),
            Action::Inspect { target } => (Wire::Inspect { target }, None),
            Action::Compare { target } => (Wire::Compare { target }, None),
            Action::Preview { change, review } => (Wire::Preview { change }, Some(review)),
            Action::Apply {
                change,
                approval,
                until,
                review,
            } => (
                Wire::Apply {
                    change,
                    review: approval,
                    review_until: until,
                },
                Some(review),
            ),
            Action::Ask { .. } => return Err(CHANGED.into()),
        };
        let answer = match self.decision_exchange(action.clone(), review).await {
            Err(Missing::Refused) if matches!(action, Wire::ListAll {}) => {
                self.decision_exchange(Wire::List {}, None).await
            }
            answer => answer,
        };
        match answer {
            Ok(exchange) => self
                .decision_report(&exchange.action, &exchange.reply, &exchange.review)
                .map_err(|_| self.decision_failure(&exchange.action).to_owned()),
            Err(Missing::Refused) => self.decision_not_offered(&action),
            Err(Missing::Failed(reason)) => Err(reason),
        }
    }

    fn decision_failure(&self, action: &Wire) -> &'static str {
        if action.writes() {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        }
    }

    /// One exchange. It is never repeated here.
    async fn decision_exchange(
        &mut self,
        action: Wire,
        review: Option<String>,
    ) -> Result<Exchange, Missing> {
        let selected = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let selection = selection_review(selected)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let sharing_revision = review
            .map(|review| reviewed(&review, self.store.binding(), &selection, grant))
            .transpose()?;
        let request = Request {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        let failure = self.decision_failure(&request.action);
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.result_decision_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)))
                if extended(&request.action) =>
            {
                return Err(Missing::Refused);
            }
            _ => return Err(failure.into()),
        };
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(reply.grant_revision)
            .map_err(|_| failure)?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        self.valid_until = Some(deadline.min(until));
        let review = token(
            self.store.binding(),
            &selection,
            grant,
            reply.sharing_revision,
        )
        .map_err(|_| failure)?;
        Ok(Exchange {
            action: request.action,
            reply,
            review,
        })
    }

    /// The host is older than this step. Nothing was read or changed there.
    fn decision_not_offered(&self, action: &Wire) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json!({"status": "not_offered"}))?;
        report
            .view
            .rows
            .push(not_offered(self.language, action).into());
        report.view.options.push(offer(
            self.label("uia_result_decision.back", "Back to the list")
                .into(),
            Action::Open,
        ));
        Ok(report)
    }

    fn decision_report(
        &self,
        action: &Wire,
        reply: &Reply,
        review: &str,
    ) -> Result<Report, String> {
        let mut report = self.report(
            title(self.language),
            json!({
                "sharing_revision": reply.sharing_revision,
                "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "writable": reply.writable,
                "review": review, "result": reply.result,
            }),
        )?;
        let page = page(self.language, action, reply, review).ok_or(CHANGED)?;
        if let Some(draft) = page.draft {
            report.json["data"]["message_draft"] = json!(draft);
        }
        if let Some(state) = other_servers(action, reply.writable) {
            report.json["data"]["other_servers"] = json!(state);
        }
        report.view.rows.extend(page.text);
        report.view.options.extend(page.options);
        report.cli_notes.extend(page.commands);
        Ok(report)
    }

    /// The conversation with one more option that sends exactly this text.
    /// Without a proof of the newest page the text is only shown.
    async fn ask_about_result(&mut self, text: Zeroizing<String>) -> Result<Report, String> {
        let mut report = self.history(None, None, None).await?;
        // A background refresh would silently remove the prepared message.
        report.view.latest = false;
        let sending = report.view.submit_review.clone();
        let hint = if sending.is_some() {
            self.label(
                "uia_result_decision.message_ready",
                "Nothing was sent. Choose the option to send this message.",
            )
        } else {
            self.label(
                "uia_result_decision.message_blocked",
                "Nothing was sent. This chat cannot send a message now.",
            )
        };
        report.view.rows.push(format!("{hint}\n{}", text.as_str()));
        if let Some(review) = sending {
            report.view.options.push(OptionRow {
                label: self
                    .label("uia_result_decision.send", "Send this message")
                    .into(),
                confirmation: Some(text.as_str().to_owned()),
                command: Command::Submit { text, review },
            });
        }
        Ok(report)
    }

    /// Leads from the watched job to its result. None for another assistant
    /// and for a job that has no personal result.
    pub(in super::super) fn decision_row(&self) -> Option<OptionRow> {
        if !self.enrolled_owner_candidate() {
            return None;
        }
        let selected = self.selected().ok()?;
        let watch = self.store.state().current().ok()?.watch.as_ref()?;
        if watch.driver {
            return None;
        }
        let request: AssistantJobStatusRequest = serde_json::from_str(&watch.document).ok()?;
        if request.instance.key != selected.instance.key {
            return None;
        }
        Some(offer(
            self.label(
                "uia_result_decision.show_result",
                "Open the result and decide",
            )
            .to_owned(),
            Action::Inspect {
                target: Target::Cycle {
                    trigger: request.trigger_id,
                    work: request.work_id,
                },
            },
        ))
    }
}

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::ResultDecision(action)),
        confirmation: None,
    }
}

/// One answer as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
    draft: Option<String>,
}

fn page(language: UiLanguage, action: &Wire, reply: &Reply, review: &str) -> Option<Page> {
    let mut page = match (&reply.result, action) {
        (Outcome::List { rows, partial }, _) => {
            let mut page = list_page(language, rows, *partial, reply.writable);
            match other_servers(action, reply.writable) {
                Some("hidden") => page.text.push(
                    tr_for(
                        language,
                        "uia_result_decision.peers_hidden",
                        "Only a device that may decide sees results from other servers.",
                    )
                    .into(),
                ),
                Some("not_offered") => page.text.push(not_offered(language, action).into()),
                _ => {}
            }
            page
        }
        (
            Outcome::View {
                target,
                result,
                current,
                history,
                content,
                ..
            },
            _,
        ) => {
            let decisions = (current.as_ref(), history.as_slice());
            let mut page = result_page(language, target, result, content.as_ref(), decisions);
            let (options, commands) = if reply.writable {
                let expected = current
                    .iter()
                    .chain(history)
                    .map(|record| record.revision.get())
                    .max()
                    .unwrap_or(0);
                let (mut options, mut commands) =
                    choices(language, target, result, expected, review);
                if comparable(target, content.as_ref()) {
                    options.push(offer(
                        tr_for(
                            language,
                            "uia_result_decision.compare",
                            "Compare with the other answers",
                        )
                        .into(),
                        Action::Compare {
                            target: target.clone(),
                        },
                    ));
                    commands.push(format!("results compare{}", selection(target)));
                }
                (options, commands)
            } else {
                page.text.push(
                    tr_for(
                        language,
                        "uia_result_decision.read_only",
                        "This device can only view results.",
                    )
                    .into(),
                );
                (Vec::new(), Vec::new())
            };
            page.options = options;
            page.commands = commands;
            page
        }
        (
            Outcome::Compared {
                criteria,
                rows,
                partial,
                ..
            },
            _,
        ) => compared_page(language, criteria, rows, *partial, reply.writable),
        (
            Outcome::Review {
                review: approval,
                review_until,
            },
            Wire::Preview { change },
        ) => preview_page(language, change, approval, *review_until, review),
        (Outcome::Applied { record, replay, .. }, Wire::Apply { change, .. }) => {
            saved_page(language, record, *replay, &change.target)
        }
        (
            Outcome::Conflict { result, .. },
            Wire::Preview { change } | Wire::Apply { change, .. },
        ) => {
            let text = if result.is_none() {
                tr_for(
                    language,
                    "uia_result_decision.gone",
                    "Nothing was saved. This result is no longer available.",
                )
            } else {
                tr_for(
                    language,
                    "uia_result_decision.conflict",
                    "Nothing was saved. The result or its decision changed.",
                )
            };
            refused_page(language, text, &change.target)
        }
        (Outcome::Protected {}, Wire::Preview { change } | Wire::Apply { change, .. }) => {
            let text = tr_for(
                language,
                "uia_result_decision.protected",
                "Nothing was saved. The review is no longer valid.",
            );
            refused_page(language, text, &change.target)
        }
        (Outcome::Unavailable { reason, .. }, _) => {
            let text = match (reason, action) {
                (Some(gap), _) => gap_text(language, *gap),
                (None, Wire::Compare { .. }) => tr_for(
                    language,
                    "uia_result_decision.no_comparison",
                    "This result has no task whose answers could be compared, or it no longer exists.",
                ),
                (None, _) => tr_for(
                    language,
                    "uia_result_decision.missing",
                    "There is no verified result for this work.",
                ),
            };
            Page {
                text: vec![text.into()],
                ..Page::default()
            }
        }
        _ => return None,
    };
    let list = match action {
        Wire::List {} | Wire::ListAll {} => {
            tr_for(language, "uia_result_decision.reload", "Reload the list")
        }
        _ => tr_for(language, "uia_result_decision.back", "Back to the list"),
    };
    page.options.push(offer(list.into(), Action::Open));
    Some(page)
}

fn decision_name(language: UiLanguage, decision: Decision) -> &'static str {
    let (key, english) = match decision {
        Decision::Accepted => ("uia_result_decision.accepted", "Accepted"),
        Decision::Rejected => ("uia_result_decision.rejected", "Rejected"),
        Decision::ClarificationRequested => (
            "uia_result_decision.clarification",
            "Clarification requested",
        ),
    };
    tr_for(language, key, english)
}

/// What a decision on this result does and does not do.
fn effect(language: UiLanguage, target: &Target) -> String {
    let mut text = tr_for(
        language,
        "uia_result_decision.effect",
        "A decision starts, publishes and approves nothing.",
    )
    .to_owned();
    if let Target::Peer { .. } = target {
        text.push('\n');
        text.push_str(peer_effect(language));
    }
    text
}

fn peer_effect(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_result_decision.peer_effect",
        "The decision stays on your server and changes nothing on the other one. Your assistant can use an accepted result in its chat.",
    )
}

/// The host is too old for this step.
fn not_offered(language: UiLanguage, action: &Wire) -> &'static str {
    match action {
        Wire::Compare { .. } => tr_for(
            language,
            "uia_result_decision.compare_unsupported",
            "This server cannot compare results yet. It needs a newer harw version.",
        ),
        _ => tr_for(
            language,
            "uia_result_decision.peers_unsupported",
            "Results from other servers are not available on this server. It needs a newer harw version.",
        ),
    }
}

/// Why work has no readable result. A comparison also names it for work on
/// this server.
fn gap_text(language: UiLanguage, gap: Gap) -> &'static str {
    let (key, english) = match gap {
        Gap::Missing => (
            "uia_result_decision.gap_missing",
            "Your server has no stored text for this work.",
        ),
        Gap::Damaged => (
            "uia_result_decision.gap_damaged",
            "The stored text does not match its receipt. It is not shown.",
        ),
        Gap::Unconfirmed => (
            "uia_result_decision.gap_unconfirmed",
            "The outcome of this work is not confirmed. There may be a result.",
        ),
        Gap::Open => (
            "uia_result_decision.gap_open",
            "This work is not finished yet.",
        ),
        Gap::Failed => (
            "uia_result_decision.gap_failed",
            "This work failed. There is no result.",
        ),
        Gap::Cancelled => (
            "uia_result_decision.gap_cancelled",
            "This work was declined or cancelled. There is no result.",
        ),
    };
    tr_for(language, key, english)
}

fn work(target: &Target) -> &str {
    match target {
        Target::Cycle { work, .. } | Target::Contribution { work } | Target::Peer { work } => {
            work.as_str()
        }
    }
}

/// Only answers to a task can be compared, not an own cycle or a checked file.
fn comparable(target: &Target, content: Option<&Content>) -> bool {
    !matches!(target, Target::Cycle { .. })
        && !matches!(content, Some(Content::Contribution { output: None, .. }))
}

/// Assistants on two servers can have the same ID, so the server is never
/// left out.
fn with_server(language: UiLanguage, mut name: String, server: Option<&NodeId>) -> String {
    if let Some(server) = server {
        name.push_str(" · ");
        name.push_str(&tr_args_for(
            language,
            "uia_result_decision.server",
            "Server {server}",
            &[("server", server.as_str())],
        ));
    }
    name
}

fn sender(language: UiLanguage, from: &str, server: Option<&NodeId>) -> String {
    let name = tr_args_for(
        language,
        "uia_result_decision.from",
        "Contribution from {assistant}",
        &[("assistant", from)],
    );
    with_server(language, name, server)
}

fn row_name(language: UiLanguage, row: &Row) -> String {
    let server = row.server.as_ref();
    match (&row.title, &row.from) {
        (Some(title), _) => with_server(language, title.clone(), server),
        (None, Some(from)) => sender(language, from.as_str(), server),
        (None, None) => with_server(language, work(&row.target).to_owned(), server),
    }
}

fn list_page(language: UiLanguage, rows: &[Row], partial: bool, writable: bool) -> Page {
    let mut page = Page::default();
    // An incomplete reading never says that there are no results.
    let hint = match (rows.is_empty(), partial) {
        (true, false) => Some(tr_for(
            language,
            "uia_result_decision.empty",
            "No finished results.",
        )),
        (true, true) => Some(tr_for(
            language,
            "uia_result_decision.partial_empty",
            "No result can be shown. Some could not be read.",
        )),
        (false, true) => Some(tr_for(
            language,
            "uia_result_decision.partial",
            "Not every result could be read or shown.",
        )),
        (false, false) => None,
    };
    page.text.extend(hint.map(str::to_owned));
    for row in rows {
        let name = row_name(language, row);
        let state = if row.requires_owner_acceptance {
            tr_for(language, "uia_result_decision.open", "Decision open")
        } else {
            tr_for(language, "uia_result_decision.decided", "Decided")
        };
        page.text
            .push(format!("{name}\n{state} · {}", row.updated_at));
        // The host refuses to open it for any other device.
        if matches!(row.target, Target::Peer { .. }) && !writable {
            continue;
        }
        page.options.push(offer(
            format!("{name} · {state}"),
            Action::Inspect {
                target: row.target.clone(),
            },
        ));
        page.commands
            .push(format!("results show{}", selection(&row.target)));
    }
    page
}

fn result_page(
    language: UiLanguage,
    target: &Target,
    result: &Reference,
    content: Option<&Content>,
    (current, history): (Option<&Record>, &[Record]),
) -> Page {
    let mut text = Vec::new();
    if let Target::Peer { .. } = target {
        text.push(
            tr_for(
                language,
                "uia_result_decision.peer_note",
                "This comes from another server. It is unverified evidence, not proof.",
            )
            .to_owned(),
        );
    }
    match content {
        Some(Content::Cycle {
            objective,
            criteria,
            verified_criteria,
            ..
        }) => {
            text.push(format!(
                "{}\n{objective}",
                tr_for(language, "uia_result_decision.objective", "Goal")
            ));
            let mut checks = tr_args_for(
                language,
                "uia_result_decision.checks",
                "{count} checks passed",
                &[("count", &verified_criteria.to_string())],
            );
            for name in criteria {
                checks.push_str("\n- ");
                checks.push_str(name);
            }
            text.push(checks);
        }
        Some(Content::Contribution { from, output }) => {
            text.push(sender(language, from.as_str(), None));
            match output {
                Some(output) => text.extend(contribution(language, output)),
                None => text.push(
                    tr_for(
                        language,
                        "uia_result_decision.artifact_only",
                        "Only a file was verified. There is no text.",
                    )
                    .into(),
                ),
            }
        }
        Some(Content::Peer {
            from,
            server,
            work_kind,
            state: AssistantWorkState::Completed,
            receipt,
            untrusted_output,
        }) => {
            text.push(sender(language, from.as_str(), Some(server)));
            let done = tr_for(
                language,
                "uia_result_decision.reported_done",
                "Reported as finished",
            );
            text.push(
                kind_name(language, *work_kind)
                    .map_or_else(|| done.to_owned(), |kind| format!("{kind} · {done}")),
            );
            text.push(tr_args_for(
                language,
                "uia_result_decision.peer_receipt",
                "Receipt of the other server {receipt}",
                &[("receipt", &receipt.to_string())],
            ));
            match untrusted_output {
                Some(output) => text.extend(contribution(language, output)),
                None => text.push(content_missing(language).into()),
            }
        }
        Some(Content::Peer { .. }) | None => text.push(content_missing(language).into()),
    }
    text.push(tr_args_for(
        language,
        "uia_result_decision.reference",
        "Result {digest} · Revision {revision}",
        &[
            ("digest", &result.digest.to_string()),
            ("revision", &result.revision.to_string()),
        ],
    ));
    text.push(current.map_or_else(
        || tr_for(language, "uia_result_decision.open", "Decision open").to_owned(),
        |record| {
            format!(
                "{}\n{}",
                tr_for(language, "uia_result_decision.current", "Current decision"),
                record_text(language, record)
            )
        },
    ));
    if !history.is_empty() {
        let earlier = tr_for(language, "uia_result_decision.history", "Earlier decisions");
        let rows: Vec<_> = history
            .iter()
            .map(|record| record_text(language, record))
            .collect();
        text.push(format!("{earlier}\n{}", rows.join("\n")));
    }
    text.push(effect(language, target));
    Page {
        text,
        ..Page::default()
    }
}

fn content_missing(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_result_decision.content_missing",
        "The content cannot be shown here.",
    )
}

/// None for a kind that no other server returns.
fn kind_name(language: UiLanguage, kind: WorkKind) -> Option<&'static str> {
    let (key, english) = match kind {
        WorkKind::Analysis => ("uia_result_decision.kind_analysis", "Analysis"),
        WorkKind::Review => ("uia_result_decision.kind_review", "Review"),
        WorkKind::VerifyArtifact => return None,
    };
    Some(tr_for(language, key, english))
}

/// The answers to one task next to each other. It judges nothing and offers no
/// decision, because each one needs its opened result.
fn compared_page(
    language: UiLanguage,
    criteria: &[String],
    rows: &[Compared],
    partial: bool,
    writable: bool,
) -> Page {
    let mut page = Page::default();
    page.text.push(
        tr_for(
            language,
            "uia_result_decision.compare_hint",
            "Every answer is an unverified statement of its assistant. Nothing here decides which one is right.",
        )
        .into(),
    );
    if partial {
        page.text.push(
            tr_for(
                language,
                "uia_result_decision.compare_partial",
                "There are more answers, or some could not be read.",
            )
            .into(),
        );
    } else if rows.len() == 1 {
        page.text.push(
            tr_for(
                language,
                "uia_result_decision.compare_single",
                "There is no other answer to this task yet.",
            )
            .into(),
        );
    }
    let name = |row: &Compared| sender(language, row.from.as_str(), row.server.as_ref());
    for (index, criterion) in criteria.iter().enumerate() {
        let says = |outcome: Check| {
            rows.iter()
                .any(|row| row.outcomes.get(index) == Some(&outcome))
        };
        let mut text = criterion.clone();
        if says(Check::Met) && says(Check::NotMet) {
            text.push_str(" · ");
            text.push_str(tr_for(
                language,
                "uia_result_decision.mark_disagreement",
                "disagreement",
            ));
        }
        for row in rows {
            let outcome = row.outcomes.get(index).map_or_else(
                || tr_for(language, "uia_result_decision.mark_no_result", "no result"),
                |outcome| check_name(language, *outcome),
            );
            text.push_str(&format!("\n- {}: {outcome}", name(row)));
        }
        page.text.push(text);
    }
    for (index, row) in rows.iter().enumerate() {
        let (number, name) = ((index + 1).to_string(), name(row));
        let heading = format!("{number} · {name}");
        if let Some(gap) = row.gap {
            page.text
                .push(format!("{heading}\n{}", gap_text(language, gap)));
            continue;
        }
        match &row.untrusted_output {
            Some(output) => {
                page.text.push(heading);
                page.text.extend(contribution(language, output));
            }
            None => page.text.push(format!(
                "{heading}\n{}",
                tr_for(
                    language,
                    "uia_result_decision.compare_omitted",
                    "This text is too long for the comparison. Open the result to read it.",
                )
            )),
        }
        if writable {
            let open = tr_args_for(
                language,
                "uia_result_decision.compare_open",
                "Open result {number}",
                &[("number", number.as_str())],
            );
            page.options.push(offer(
                format!("{open} · {name}"),
                Action::Inspect {
                    target: row.target.clone(),
                },
            ));
            page.commands
                .push(format!("results show{}", selection(&row.target)));
        }
    }
    page
}

/// Text of another model. The heading always says so.
fn contribution(language: UiLanguage, output: &AssistantContributionResult) -> Vec<String> {
    let mut text = vec![
        tr_for(
            language,
            "uia_result_decision.foreign",
            "Unverified text of the other assistant",
        )
        .to_owned(),
    ];
    for (heading, rows) in [
        (
            tr_for(language, "uia_result_decision.findings", "Findings"),
            &output.findings,
        ),
        (
            tr_for(language, "uia_result_decision.limitations", "Limitations"),
            &output.limitations,
        ),
        (
            tr_for(language, "uia_result_decision.questions", "Open questions"),
            &output.open_questions,
        ),
    ] {
        if !rows.is_empty() {
            text.push(format!("{heading}\n- {}", rows.join("\n- ")));
        }
    }
    if !output.checks.is_empty() {
        let mut checks = tr_for(
            language,
            "uia_result_decision.assessment",
            "Its own assessment",
        )
        .to_owned();
        for check in &output.checks {
            checks.push_str(&format!(
                "\n- {}: {}",
                check.criterion,
                check_name(language, check.outcome)
            ));
            if let Some(note) = &check.note {
                checks.push_str(&format!(" · {note}"));
            }
        }
        text.push(checks);
    }
    text
}

fn check_name(language: UiLanguage, outcome: Check) -> &'static str {
    let (key, english) = match outcome {
        Check::Met => ("uia_result_decision.check_met", "Met"),
        Check::NotMet => ("uia_result_decision.check_not_met", "Not met"),
        Check::Unresolved => ("uia_result_decision.check_unresolved", "Unresolved"),
    };
    tr_for(language, key, english)
}

fn record_text(language: UiLanguage, record: &Record) -> String {
    let mut line = format!(
        "{} · {} · {}",
        record.revision,
        decision_name(language, record.decision),
        record.decided_at
    );
    if let Some(note) = &record.note {
        line.push('\n');
        line.push_str(note);
    }
    line.push('\n');
    line.push_str(&tr_args_for(
        language,
        "uia_result_decision.receipt",
        "Receipt {receipt}",
        &[("receipt", &record.receipt.to_string())],
    ));
    line
}

fn choices(
    language: UiLanguage,
    target: &Target,
    result: &Reference,
    expected: u64,
    review: &str,
) -> (Vec<OptionRow>, Vec<String>) {
    let change = |decision| Change {
        target: target.clone(),
        result: result.clone(),
        expected,
        decision,
        note: None,
    };
    let noted = |label: &str, decision| OptionRow {
        label: label.to_owned(),
        command: Command::EditNote(NoteEditor::Decision(NoteInput {
            change: change(decision),
            review: review.to_owned(),
        })),
        confirmation: None,
    };
    let options = vec![
        offer(
            tr_for(language, "uia_result_decision.accept", "Accept").into(),
            Action::Preview {
                change: change(Decision::Accepted),
                review: review.to_owned(),
            },
        ),
        noted(
            tr_for(language, "uia_result_decision.reject", "Reject"),
            Decision::Rejected,
        ),
        noted(
            tr_for(language, "uia_result_decision.ask", "Ask for clarification"),
            Decision::ClarificationRequested,
        ),
    ];
    let commands = [
        Decision::Accepted,
        Decision::Rejected,
        Decision::ClarificationRequested,
    ]
    .into_iter()
    .map(|decision| {
        let mut line = command(&change(decision), review);
        if decision == Decision::ClarificationRequested {
            line.push_str(" --note TEXT");
        }
        line
    })
    .collect();
    (options, commands)
}

fn preview_page(
    language: UiLanguage,
    change: &Change,
    approval: &str,
    until: Timestamp,
    review: &str,
) -> Page {
    let mut exact = format!(
        "{}\n{}",
        decision_name(language, change.decision),
        change.note.as_deref().unwrap_or_else(|| tr_for(
            language,
            "uia_result_decision.no_note",
            "No note"
        ))
    );
    exact.push('\n');
    exact.push_str(&tr_args_for(
        language,
        "uia_result_decision.reference",
        "Result {digest} · Revision {revision}",
        &[
            ("digest", &change.result.digest.to_string()),
            ("revision", &change.result.revision.to_string()),
        ],
    ));
    exact.push_str("\n\n");
    exact.push_str(&effect(language, &change.target));
    Page {
        text: vec![exact.clone()],
        options: vec![OptionRow {
            label: tr_for(language, "uia_result_decision.save", "Save this decision").into(),
            command: Command::Domain(Domain::ResultDecision(Action::Apply {
                change: change.clone(),
                approval: approval.to_owned(),
                until,
                review: review.to_owned(),
            })),
            confirmation: Some(exact),
        }],
        commands: vec![format!(
            "{} --confirm {approval} --until {until}",
            command(change, review)
        )],
        draft: None,
    }
}

fn saved_page(language: UiLanguage, record: &Record, replay: bool, target: &Target) -> Page {
    let saved = if replay {
        tr_for(
            language,
            "uia_result_decision.replayed",
            "This decision was already saved.",
        )
    } else {
        tr_for(language, "uia_result_decision.saved", "Decision saved.")
    };
    let mut page = Page {
        text: vec![saved.into(), record_text(language, record)],
        ..Page::default()
    };
    let peer = matches!(target, Target::Peer { .. });
    if peer {
        page.text.push(peer_effect(language).into());
    }
    if let (Decision::ClarificationRequested, Some(note)) = (record.decision, &record.note) {
        let (key, english) = if peer {
            (
                "uia_result_decision.message_peer",
                "A question about a result from another server:\n{note}",
            )
        } else {
            (
                "uia_result_decision.message",
                "A question about one of your results:\n{note}",
            )
        };
        let draft = tr_args_for(language, key, english, &[("note", note)]);
        page.options.push(offer(
            tr_for(
                language,
                "uia_result_decision.prepare",
                "Prepare the message for the chat",
            )
            .into(),
            Action::Ask {
                text: Zeroizing::new(draft.clone()),
            },
        ));
        page.text.push(draft.clone());
        page.draft = Some(draft);
    }
    page.options.push(again(language, target));
    page
}

fn refused_page(language: UiLanguage, text: &str, target: &Target) -> Page {
    Page {
        text: vec![text.to_owned()],
        options: vec![again(language, target)],
        commands: vec![format!("results show{}", selection(target))],
        draft: None,
    }
}

fn again(language: UiLanguage, target: &Target) -> OptionRow {
    let label = tr_for(
        language,
        "uia_result_decision.again",
        "Open the result again",
    );
    offer(
        label.into(),
        Action::Inspect {
            target: target.clone(),
        },
    )
}

/// One shell word that keeps the exact text.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn selection(target: &Target) -> String {
    match target {
        Target::Cycle { trigger, work } => format!(
            " --trigger {} --work {}",
            quoted(trigger.as_str()),
            quoted(work.as_str())
        ),
        Target::Contribution { work } => format!(" --work {}", quoted(work.as_str())),
        Target::Peer { work } => format!(" --peer {}", quoted(work.as_str())),
    }
}

fn command(change: &Change, review: &str) -> String {
    let decision = match change.decision {
        Decision::Accepted => "accepted",
        Decision::Rejected => "rejected",
        Decision::ClarificationRequested => "clarification-requested",
    };
    let mut line = format!(
        "results decide{} --decision {decision} --digest {} --revision {} --expected {} --review {review}",
        selection(&change.target),
        change.result.digest,
        change.result.revision,
        change.expected
    );
    if let Some(note) = &change.note {
        line.push_str(" --note ");
        line.push_str(&quoted(note));
    }
    line
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn target() -> Target {
        Target::Cycle {
            trigger: WorkId("daily brief".into()),
            work: WorkId("work:1".into()),
        }
    }

    fn reply(writable: bool, result: Outcome) -> TestResult<Reply> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {"scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                    "tenant": "t", "user_id": "owner"}, "instance_id": "one"},
                "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1}
            },
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 5, "grant_revision": 2, "sharing_revision": 2,
            "checked_at": "1970-01-01T00:00:10Z", "expires_at": "1970-01-01T00:01:40Z",
            "writable": writable, "result": result,
        }))?)
    }

    fn reference() -> Reference {
        Reference {
            digest: ContentDigest::of(b"result"),
            revision: NonZeroU64::MIN,
        }
    }

    fn record(revision: u64, decision: Decision, note: Option<&str>) -> TestResult<Record> {
        Ok(Record {
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            result: reference(),
            decision,
            note: note.map(str::to_owned),
            decided_at: Timestamp::UNIX_EPOCH,
            receipt: ContentDigest::of(&revision.to_be_bytes()),
        })
    }

    fn view(current: Option<Record>, content: Option<Content>) -> Outcome {
        Outcome::View {
            target: target(),
            result: reference(),
            requires_owner_acceptance: current.is_none(),
            current,
            history: Vec::new(),
            content,
        }
    }

    fn parsed(line: &str) -> TestResult<Action> {
        // The notes contain no quoted quotes here, so this split is exact.
        let mut words = vec!["results".to_owned()];
        for (index, part) in line
            .strip_prefix("results ")
            .ok_or("command")?
            .split('\'')
            .enumerate()
        {
            if index % 2 == 1 {
                words.push(part.to_owned());
            } else {
                words.extend(part.split_whitespace().map(str::to_owned));
            }
        }
        Ok(Shell::try_parse_from(words)?.arguments.action()?)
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
        for changed in [format!("2.{digest}"), format!("+1.{digest}"), digest.into()] {
            assert!(reviewed(&changed, "binding", "selection", first).is_err());
        }
        Ok(())
    }

    #[test]
    fn an_unreadable_result_never_reads_as_no_result() {
        let text = |rows: &[Row], partial| list_page(LANGUAGE, rows, partial, true).text.join("\n");
        assert_eq!(text(&[], false), "No finished results.");
        assert!(text(&[], true).contains("could not be read"));
        let row = Row {
            target: target(),
            title: None,
            from: None,
            server: None,
            updated_at: Timestamp::UNIX_EPOCH,
            requires_owner_acceptance: true,
        };
        let shown = text(std::slice::from_ref(&row), true);
        assert!(shown.contains("work:1") && shown.contains("Not every result"));
        assert!(!text(&[row], false).contains("Not every result"));
    }

    #[test]
    fn only_a_writable_answer_offers_decisions_bound_to_the_shown_result() -> TestResult {
        let action = Wire::Inspect { target: target() };
        let shown = view(Some(record(4, Decision::Accepted, None)?), None);
        let offered = |writable| -> TestResult<Page> {
            Ok(page(LANGUAGE, &action, &reply(writable, shown.clone())?, "page").ok_or("page")?)
        };
        let read_only = offered(false)?;
        assert_eq!(read_only.options.len(), 1);
        assert!(read_only.commands.is_empty());
        assert!(read_only.text.iter().any(|row| row.contains("only view")));

        let writable = offered(true)?;
        assert_eq!(writable.options.len(), 4);
        assert!(
            writable
                .text
                .iter()
                .any(|row| row.contains("cannot be shown"))
        );
        assert!(matches!(
            &writable.options[0].command,
            Command::Domain(Domain::ResultDecision(Action::Preview { change, review }))
                if change.expected == 4 && change.result == reference() && review == "page"
        ));
        for (option, decision) in writable.options[1..3]
            .iter()
            .zip([Decision::Rejected, Decision::ClarificationRequested])
        {
            assert!(matches!(
                &option.command,
                Command::EditNote(NoteEditor::Decision(input))
                    if input.change.decision == decision && input.change.expected == 4
            ));
        }
        assert!(matches!(
            parsed(&writable.commands[0])?,
            Action::Preview { change, .. } if change.target == target() && change.expected == 4
        ));
        Ok(())
    }

    #[test]
    fn a_preview_is_saved_only_after_its_exact_confirmation() -> TestResult {
        let change = Change {
            target: target(),
            result: reference(),
            expected: 0,
            decision: Decision::ClarificationRequested,
            note: Some("Which line?".into()),
        };
        let until = Timestamp::from_second(100)?;
        let outcome = Outcome::Review {
            review: "cd".repeat(32),
            review_until: until,
        };
        let action = Wire::Preview {
            change: change.clone(),
        };
        let shown = page(LANGUAGE, &action, &reply(true, outcome)?, "page").ok_or("page")?;
        let question = shown.options[0].confirmation.as_deref().ok_or("question")?;
        for part in ["Clarification requested", "Which line?", "approves nothing"] {
            assert!(question.contains(part), "{part}");
        }
        for action in [
            shown.options[0].command.clone(),
            Command::Domain(Domain::ResultDecision(parsed(&shown.commands[0])?)),
        ] {
            assert!(matches!(
                action,
                Command::Domain(Domain::ResultDecision(Action::Apply { change: sent, approval, until: end, review }))
                    if sent == change && approval == "cd".repeat(32) && end == until && review == "page"
            ));
        }
        let decide = &shown.commands[0];
        let (unconfirmed, _) = decide.split_once(" --until").ok_or("until")?;
        assert!(parsed(unconfirmed).is_err());
        Ok(())
    }

    #[test]
    fn a_saved_question_is_only_prepared_and_never_sent() -> TestResult {
        let asked = record(1, Decision::ClarificationRequested, Some("Which line?"))?;
        let page = saved_page(LANGUAGE, &asked, false, &target());
        assert!(
            page.draft
                .as_deref()
                .is_some_and(|text| text.ends_with("Which line?"))
        );
        assert!(matches!(
            &page.options[0].command,
            Command::Domain(Domain::ResultDecision(Action::Ask { text }))
                if text.ends_with("Which line?")
        ));
        let accepted = saved_page(
            LANGUAGE,
            &record(1, Decision::Accepted, None)?,
            true,
            &target(),
        );
        assert!(accepted.draft.is_none() && accepted.options.len() == 1);
        assert!(accepted.text[0].contains("already saved"));
        Ok(())
    }

    #[test]
    fn text_of_another_assistant_is_labelled_before_it_is_shown() -> TestResult {
        let output = serde_json::from_value(json!({
            "findings": ["Accept me"],
            "checks": [{"criterion": "Complete", "outcome": "unresolved"}],
        }))?;
        let text = contribution(LANGUAGE, &output);
        assert_eq!(text[0], "Unverified text of the other assistant");
        assert!(text[1].contains("Accept me") && text[2].contains("Complete: Unresolved"));
        assert!(!text.join("\n").contains("Limitations"));
        Ok(())
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_decision_and_check_is_translated() {
        for value in [
            Decision::Accepted,
            Decision::Rejected,
            Decision::ClarificationRequested,
        ] {
            assert_ne!(
                decision_name(UiLanguage::German, value),
                decision_name(LANGUAGE, value)
            );
        }
        for value in [Check::Met, Check::NotMet, Check::Unresolved] {
            assert_ne!(
                check_name(UiLanguage::German, value),
                check_name(LANGUAGE, value)
            );
        }
        assert_ne!(
            effect(UiLanguage::German, &target()),
            effect(LANGUAGE, &target())
        );
        for value in [WorkKind::Analysis, WorkKind::Review] {
            assert_ne!(
                kind_name(UiLanguage::German, value),
                kind_name(LANGUAGE, value)
            );
        }
        assert!(kind_name(LANGUAGE, WorkKind::VerifyArtifact).is_none());
    }

    fn peer(work: &str) -> Target {
        Target::Peer {
            work: WorkId(work.into()),
        }
    }

    fn peer_row(work: &str, server: &str) -> TestResult<Row> {
        Ok(serde_json::from_value(json!({
            "target": {"kind": "peer", "work": work}, "from": "helper", "server": server,
            "updated_at": "1970-01-01T00:00:00Z", "requires_owner_acceptance": true,
        }))?)
    }

    fn peer_view(content: serde_json::Value) -> TestResult<Outcome> {
        Ok(Outcome::View {
            target: peer("far"),
            result: reference(),
            requires_owner_acceptance: true,
            current: None,
            history: Vec::new(),
            content: serde_json::from_value(content)?,
        })
    }

    fn peer_content(output: serde_json::Value) -> serde_json::Value {
        json!({
            "kind": "peer", "from": "helper", "server": "node-b", "work_kind": "analysis",
            "state": "completed", "receipt": ContentDigest::of(b"far receipt"),
            "untrusted_output": output,
        })
    }

    #[test]
    fn a_peer_result_has_its_own_flag() -> TestResult {
        let parse = |words: &[&str]| -> TestResult<Action> {
            let words = std::iter::once("results").chain(words.iter().copied());
            Ok(Shell::try_parse_from(words)?.arguments.action()?)
        };
        assert!(matches!(
            parse(&["show", "--peer", "far"])?,
            Action::Inspect { target } if target == peer("far")
        ));
        assert!(matches!(
            parse(&["compare", "--peer", "far"])?,
            Action::Compare { target } if target == peer("far")
        ));
        let near = Target::Contribution {
            work: WorkId("near".into()),
        };
        assert!(matches!(
            parse(&["compare", "--work", "near"])?,
            Action::Compare { target } if target == near
        ));
        assert!(matches!(
            parse(&["show", "--work", "near"])?,
            Action::Inspect { target } if target == near
        ));
        assert!(matches!(
            parse(&["show", "--trigger", "daily brief", "--work", "work:1"])?,
            Action::Inspect { target: found } if found == target()
        ));
        for refused in [
            &["show"][..],
            &["show", "--peer"],
            &["show", "--trigger", "daily"],
            &["show", "--work", "near", "--peer", "far"],
            &["show", "--trigger", "daily", "--peer", "far"],
            &[
                "show",
                "--trigger",
                "daily",
                "--work",
                "near",
                "--peer",
                "far",
            ],
            &["compare"],
            &["compare", "--work", "near", "--peer", "far"],
            &["compare", "--trigger", "daily", "--work", "near"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        Ok(())
    }

    #[test]
    fn a_target_is_checked_again_without_the_parser() {
        let selected = |trigger: Option<&str>, work: Option<&str>, peer: Option<&str>| {
            Selected {
                trigger: trigger.map(str::to_owned),
                answered: Answered {
                    work: work.map(str::to_owned),
                    peer: peer.map(str::to_owned),
                },
            }
            .target()
        };
        assert!(selected(None, None, Some("far")).is_ok_and(|found| found == peer("far")));
        assert!(selected(Some("daily"), None, Some("far")).is_err());
        assert!(selected(Some("daily"), None, None).is_err());
        assert!(selected(None, Some("near"), Some("far")).is_err());
        assert!(selected(None, None, None).is_err());
    }

    #[test]
    fn a_peer_row_always_names_its_server_and_opens_only_if_writable() -> TestResult {
        let rows = [peer_row("one", "node-b")?, peer_row("two", "node-c")?];
        let shown = list_page(LANGUAGE, &rows, false, true);
        assert!(shown.text[0].starts_with("Contribution from helper · Server node-b"));
        assert!(shown.text[1].starts_with("Contribution from helper · Server node-c"));
        assert_ne!(shown.options[0].label, shown.options[1].label);
        assert!(shown.options[0].label.contains("Server node-b"));
        for (line, work) in shown.commands.iter().zip(["one", "two"]) {
            assert!(matches!(
                parsed(line)?,
                Action::Inspect { target } if target == peer(work)
            ));
        }
        let read_only = list_page(LANGUAGE, &rows, true, false);
        assert!(read_only.text.join("\n").contains("Server node-b"));
        assert!(read_only.options.is_empty() && read_only.commands.is_empty());

        let mut unnamed = peer_row("one", "node-b")?;
        unnamed.from = None;
        assert_eq!(row_name(LANGUAGE, &unnamed), "one · Server node-b");
        Ok(())
    }

    #[test]
    fn a_list_says_if_results_from_other_servers_are_left_out() -> TestResult {
        assert_eq!(other_servers(&Wire::ListAll {}, true), Some("included"));
        assert_eq!(other_servers(&Wire::ListAll {}, false), Some("hidden"));
        for writable in [true, false] {
            assert_eq!(other_servers(&Wire::List {}, writable), Some("not_offered"));
        }
        let inspect = Wire::Inspect { target: target() };
        assert_eq!(other_servers(&inspect, true), None);

        let text = |action: &Wire, writable, partial| -> TestResult<String> {
            let empty = Outcome::List {
                rows: Vec::new(),
                partial,
            };
            let page = page(LANGUAGE, action, &reply(writable, empty)?, "page").ok_or("page")?;
            assert_eq!(page.options[0].label, "Reload the list");
            Ok(page.text.join("\n"))
        };
        assert_eq!(
            text(&Wire::ListAll {}, true, false)?,
            "No finished results."
        );
        let hidden = text(&Wire::ListAll {}, false, true)?;
        assert!(hidden.contains("Only a device that may decide"));
        assert!(!hidden.contains("No finished results."));
        assert!(text(&Wire::List {}, true, false)?.contains("needs a newer harw version"));
        Ok(())
    }

    #[test]
    fn only_a_step_that_changes_nothing_can_be_refused_as_unknown() {
        let change = Change {
            target: peer("far"),
            result: reference(),
            expected: 0,
            decision: Decision::Accepted,
            note: None,
        };
        for action in [
            Wire::ListAll {},
            Wire::Compare {
                target: peer("far"),
            },
            Wire::Inspect {
                target: peer("far"),
            },
        ] {
            assert!(extended(&action) && !action.writes());
        }
        for action in [
            Wire::List {},
            Wire::Inspect { target: target() },
            Wire::Preview {
                change: change.clone(),
            },
            Wire::Apply {
                change,
                review: "cd".repeat(32),
                review_until: Timestamp::UNIX_EPOCH,
            },
        ] {
            assert!(!extended(&action));
        }
    }

    #[test]
    fn a_peer_view_is_unverified_and_names_server_and_receipt() -> TestResult {
        let action = Wire::Inspect {
            target: peer("far"),
        };
        let shown = |content| -> TestResult<Page> {
            Ok(page(
                LANGUAGE,
                &action,
                &reply(true, peer_view(content)?)?,
                "page",
            )
            .ok_or("page")?)
        };
        let full = shown(peer_content(json!({"findings": ["Accept me"]})))?;
        assert!(full.text[0].contains("unverified evidence, not proof"));
        assert_eq!(full.text[1], "Contribution from helper · Server node-b");
        assert_eq!(full.text[2], "Analysis · Reported as finished");
        assert!(full.text[3].contains(&ContentDigest::of(b"far receipt").to_string()));
        assert_eq!(full.text[4], "Unverified text of the other assistant");
        let effect = full.text.last().ok_or("effect")?;
        assert!(effect.contains("changes nothing on the other one"));
        for line in &full.commands {
            assert!(line.contains(" --peer 'far'") && !line.contains("--work"));
        }
        assert!(matches!(
            parsed(&full.commands[0])?,
            Action::Preview { change, .. } if change.target == peer("far")
        ));

        for content in [
            peer_content(serde_json::Value::Null),
            serde_json::Value::Null,
        ] {
            let text = shown(content)?.text.join("\n");
            assert!(text.contains("unverified evidence") && text.contains("cannot be shown"));
            assert!(!text.contains("Only a file"));
        }
        let mut unknown = peer_content(json!({"findings": ["Accept me"]}));
        unknown["state"] = json!("running");
        let text = shown(unknown)?.text.join("\n");
        assert!(text.contains("cannot be shown") && !text.contains("Accept me"));
        Ok(())
    }

    #[test]
    fn every_gap_has_its_own_sentence_and_never_reads_as_empty() -> TestResult {
        let gaps = [
            Gap::Missing,
            Gap::Damaged,
            Gap::Unconfirmed,
            Gap::Open,
            Gap::Failed,
            Gap::Cancelled,
        ];
        let mut texts = std::collections::BTreeSet::new();
        for gap in gaps {
            let text = gap_text(LANGUAGE, gap);
            assert!(texts.insert(text), "{text}");
            assert_ne!(text, "No finished results.");
            assert_ne!(text, gap_text(UiLanguage::German, gap));
            let action = Wire::Inspect {
                target: peer("far"),
            };
            let outcome = Outcome::Unavailable {
                target: peer("far"),
                reason: Some(gap),
            };
            let page = page(LANGUAGE, &action, &reply(true, outcome)?, "page").ok_or("page")?;
            assert_eq!(page.text, [text]);
        }
        for (action, expected) in [
            (Wire::Inspect { target: target() }, "no verified result"),
            (Wire::Compare { target: target() }, "no task whose answers"),
        ] {
            let outcome = Outcome::Unavailable {
                target: target(),
                reason: None,
            };
            let page = page(LANGUAGE, &action, &reply(true, outcome)?, "page").ok_or("page")?;
            assert!(page.text[0].contains(expected));
        }
        Ok(())
    }

    #[test]
    fn a_comparison_marks_disagreement_and_opens_only_results() -> TestResult {
        let check = |outcome: &str| json!({"criterion": "Complete", "outcome": outcome});
        let rows: Vec<Compared> = serde_json::from_value(json!([
            {"target": {"kind": "contribution", "work": "near"}, "from": "helper",
                "outcomes": ["met"],
                "untrusted_output": {"findings": ["Fine"], "checks": [check("met")]}},
            {"target": {"kind": "peer", "work": "far"}, "from": "helper", "server": "node-b",
                "outcomes": ["not_met"]},
            {"target": {"kind": "peer", "work": "late"}, "from": "helper", "server": "node-c",
                "gap": "unconfirmed"},
        ]))?;
        let criteria = ["Complete".to_owned()];
        let shown = compared_page(LANGUAGE, &criteria, &rows, false, true);
        let text = shown.text.join("\n");
        assert!(shown.text[0].contains("unverified statement"));
        assert!(shown.text[1].starts_with("Complete · disagreement"));
        assert!(text.contains("Contribution from helper · Server node-b: Not met"));
        assert!(text.contains("Contribution from helper · Server node-c: no result"));
        assert!(text.contains("too long for the comparison"));
        assert!(text.contains(gap_text(LANGUAGE, Gap::Unconfirmed)));
        assert_eq!((shown.options.len(), shown.commands.len()), (2, 2));
        assert!(matches!(
            parsed(&shown.commands[1])?,
            Action::Inspect { target } if target == peer("far")
        ));
        assert!(shown.options[1].label.starts_with("Open result 2 · "));
        assert!(shown.options[1].label.ends_with("Server node-b"));

        let read_only = compared_page(LANGUAGE, &criteria, &rows, true, false);
        assert!(read_only.options.is_empty() && read_only.commands.is_empty());
        assert!(read_only.text[1].contains("There are more answers"));
        let single = compared_page(LANGUAGE, &criteria, &rows[..1], false, true);
        assert!(single.text[1].contains("no other answer"));
        assert!(!single.text.join("\n").contains("disagreement"));
        let partial = compared_page(LANGUAGE, &criteria, &rows[..1], true, true);
        assert!(!partial.text.join("\n").contains("no other answer"));
        Ok(())
    }

    #[test]
    fn a_comparison_is_offered_only_for_an_answer_on_a_deciding_device() -> TestResult {
        let action = Wire::Inspect {
            target: peer("far"),
        };
        let offered = |writable, content| -> TestResult<bool> {
            let reply = reply(writable, peer_view(content)?)?;
            let page = page(LANGUAGE, &action, &reply, "page").ok_or("page")?;
            let option = page.options.iter().any(|option| {
                matches!(
                    &option.command,
                    Command::Domain(Domain::ResultDecision(Action::Compare { target }))
                        if *target == peer("far")
                )
            });
            let line = page
                .commands
                .iter()
                .find(|line| line.starts_with("results compare"));
            assert_eq!(option, line.is_some());
            if let Some(line) = line {
                assert!(matches!(
                    parsed(line)?,
                    Action::Compare { target } if target == peer("far")
                ));
            }
            Ok(option)
        };
        assert!(offered(true, serde_json::Value::Null)?);
        assert!(!offered(false, serde_json::Value::Null)?);

        let near = Target::Contribution {
            work: WorkId("near".into()),
        };
        let file = serde_json::from_value(json!({"kind": "contribution", "from": "helper"}))?;
        assert!(comparable(&near, None) && !comparable(&near, Some(&file)));
        assert!(!comparable(&target(), None));
        Ok(())
    }

    #[test]
    fn a_saved_question_on_a_peer_result_says_where_the_decision_stays() -> TestResult {
        let asked = record(1, Decision::ClarificationRequested, Some("Which line?"))?;
        let page = saved_page(LANGUAGE, &asked, false, &peer("far"));
        assert!(page.text.iter().any(|row| row == peer_effect(LANGUAGE)));
        assert_eq!(
            page.draft.as_deref(),
            Some("A question about a result from another server:\nWhich line?")
        );
        let own = saved_page(LANGUAGE, &asked, false, &target());
        assert!(!own.text.iter().any(|row| row == peer_effect(LANGUAGE)));
        Ok(())
    }

    #[test]
    fn a_shell_word_keeps_quotes_and_lines() {
        assert_eq!(quoted("it's\nfine"), "'it'\\''s\nfine'");
    }
}
