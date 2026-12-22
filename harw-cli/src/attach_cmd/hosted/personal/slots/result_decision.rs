//! Decisions on finished results. The host verifies the result, stores the
//! decision and decides whether this device may decide at all. A decision
//! starts nothing, and a question about a result is only offered as a chat
//! message that the owner sends.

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
use harw_types::{ContentDigest, WorkId};
use harwness_sdk::{
    AssistantCheckOutcome as Check, AssistantContributionResult, AssistantDecidableResult as Row,
    AssistantDecisionRecord as Record, AssistantResultContent as Content,
    AssistantResultDecision as Decision, AssistantResultDecisionAction as Wire,
    AssistantResultDecisionChange as Change, AssistantResultDecisionReply as Reply,
    AssistantResultDecisionRequest as Request, AssistantResultDecisionResult as Outcome,
    AssistantResultReference as Reference, AssistantResultTarget as Target,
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
    /// Listet geprüfte Ergebnisse, offene Entscheidungen zuerst.
    List,
    /// Zeigt Inhalt, Prüfungen und Entscheidungen zu einem Ergebnis.
    Show(Selected),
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
    #[arg(long)]
    trigger: Option<String>,
    #[arg(long)]
    work: String,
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
        let work = WorkId::try_from_str(self.work).map_err(|_| CHANGED)?;
        Ok(match self.trigger {
            Some(trigger) => Target::Cycle {
                trigger: WorkId::try_from_str(trigger).map_err(|_| CHANGED)?,
                work,
            },
            None => Target::Contribution { work },
        })
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Operation::List => Action::Open,
            Operation::Show(selected) => Action::Inspect {
                target: selected.target()?,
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

impl Chat {
    /// Failure after dispatch never schedules a retry. A lost decision is
    /// reported as unconfirmed.
    async fn result_decision(&mut self, action: Action) -> Result<Report, String> {
        if let Action::Ask { text } = action {
            return self.ask_about_result(text).await;
        }
        let selected = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let (action, review) = match action {
            Action::Open => (Wire::List {}, None),
            Action::Inspect { target } => (Wire::Inspect { target }, None),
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
        let failure = if request.action.writes() {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        };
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
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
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
        self.decision_report(&request.action, &reply, &review)
            .map_err(|_| failure.to_owned())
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
        (Outcome::List { rows, partial }, _) => list_page(language, rows, *partial),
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
            let mut page = result_page(language, result, content.as_ref(), decisions);
            let (options, commands) = if reply.writable {
                let expected = current
                    .iter()
                    .chain(history)
                    .map(|record| record.revision.get())
                    .max()
                    .unwrap_or(0);
                choices(language, target, result, expected, review)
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
        (Outcome::Unavailable { .. }, _) => Page {
            text: vec![
                tr_for(
                    language,
                    "uia_result_decision.missing",
                    "There is no verified result for this work.",
                )
                .into(),
            ],
            ..Page::default()
        },
        _ => return None,
    };
    let list = match action {
        Wire::List {} => tr_for(language, "uia_result_decision.reload", "Reload the list"),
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

fn effect(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_result_decision.effect",
        "A decision starts, publishes and approves nothing.",
    )
}

fn work(target: &Target) -> &str {
    match target {
        Target::Cycle { work, .. } | Target::Contribution { work } => work.as_str(),
    }
}

fn list_page(language: UiLanguage, rows: &[Row], partial: bool) -> Page {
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
        let name = match (&row.title, &row.from) {
            (Some(title), _) => title.clone(),
            (None, Some(from)) => tr_args_for(
                language,
                "uia_result_decision.from",
                "Contribution from {assistant}",
                &[("assistant", from.as_str())],
            ),
            (None, None) => work(&row.target).to_owned(),
        };
        let state = if row.requires_owner_acceptance {
            tr_for(language, "uia_result_decision.open", "Decision open")
        } else {
            tr_for(language, "uia_result_decision.decided", "Decided")
        };
        page.text
            .push(format!("{name}\n{state} · {}", row.updated_at));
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
    result: &Reference,
    content: Option<&Content>,
    (current, history): (Option<&Record>, &[Record]),
) -> Page {
    let mut text = Vec::new();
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
            text.push(tr_args_for(
                language,
                "uia_result_decision.from",
                "Contribution from {assistant}",
                &[("assistant", from.as_str())],
            ));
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
        None => text.push(
            tr_for(
                language,
                "uia_result_decision.content_missing",
                "The content cannot be shown here.",
            )
            .into(),
        ),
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
    text.push(effect(language).into());
    Page {
        text,
        ..Page::default()
    }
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
    exact.push_str(effect(language));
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
    if let (Decision::ClarificationRequested, Some(note)) = (record.decision, &record.note) {
        let draft = tr_args_for(
            language,
            "uia_result_decision.message",
            "A question about one of your results:\n{note}",
            &[("note", note)],
        );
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
        let text = |rows: &[Row], partial| list_page(LANGUAGE, rows, partial).text.join("\n");
        assert_eq!(text(&[], false), "No finished results.");
        assert!(text(&[], true).contains("could not be read"));
        let row = Row {
            target: target(),
            title: None,
            from: None,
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
        assert_ne!(effect(UiLanguage::German), effect(LANGUAGE));
    }

    #[test]
    fn a_shell_word_keeps_quotes_and_lines() {
        assert_eq!(quoted("it's\nfine"), "'it'\\''s\nfine'");
    }
}
