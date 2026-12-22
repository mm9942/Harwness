//! What the background work of the assistant waits for. The host decides about
//! every right and every question. An answer is sent once. After a missing
//! reply only its state or a new list is read. These are not the approvals of
//! an ordinary session.

use std::{
    cell::Cell,
    num::NonZeroU64,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_APPROVALS_PAGE, AssistantApprovalDecision as Decision, AssistantApprovalRow as Row,
    AssistantApprovalState as State, AssistantApprovalsAction as Wire,
    AssistantApprovalsReply as Reply, AssistantApprovalsRequest as Request,
    AssistantApprovalsResult as Outcome,
};
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            approvals::{Action, Input, answer, facts, meaning, reason, state, takes_note, title},
        },
    },
    i18n::{tr_args_for, tr_for},
};
use jiff::Timestamp;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, optional,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// Only a candidate. The host reports the answer right with the list, and a
/// host without the function is noticed on the first read.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| {
        chat.permissions.is_some()
            && [Capability::ReadConversation, Capability::ObserveActivity]
                .into_iter()
                .all(|right| chat.require(right).is_ok())
    },
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.approvals(action))
}

/// Zeigt, worauf eigene Aufträge des Assistenten warten, und beantwortet es.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Step,
}

#[derive(Debug, Subcommand)]
enum Step {
    /// Listet offene Fragen und Freigaben.
    List {
        /// Fortsetzung aus der Seite davor.
        #[arg(long, value_name = "ID", requires = "review")]
        after: Option<String>,
        /// Prüfwert der gezeigten Seite.
        #[arg(long, value_name = "TOKEN", requires = "after")]
        review: Option<String>,
    },
    /// Liest, was aus einer gesendeten Antwort wurde. Sendet nichts erneut.
    State {
        #[arg(long, value_name = "ID")]
        id: String,
    },
    /// Gibt genau diesen einen Schritt des Auftrags frei.
    Approve {
        #[command(flatten)]
        selected: Selected,
        /// Höchstens 4096 Bytes. Kann an das freigegebene Modell gehen.
        #[arg(long)]
        note: Option<String>,
    },
    /// Lehnt ab und beendet den Auftrag endgültig.
    Deny(Selected),
}

#[derive(Debug, Args)]
struct Selected {
    /// Freigabe-ID der gezeigten Frage.
    #[arg(long, value_name = "ID")]
    id: String,
    /// Prüfwert der gezeigten Seite.
    #[arg(long, value_name = "TOKEN")]
    review: String,
}

impl Selected {
    fn action(self, decision: Decision, note: Option<String>) -> Action {
        Action::Answer {
            approval_id: self.id,
            decision,
            note: note.map(Zeroizing::new),
            review: self.review,
        }
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Step::List {
                after: Some(after),
                review: Some(review),
            } => Action::Page { after, review },
            Step::List {
                after: None,
                review: None,
            } => Action::Open,
            Step::List { .. } => return Err(CHANGED.into()),
            Step::State { id } => Action::Inspect { approval_id: id },
            Step::Approve { selected, note } => selected.action(Decision::Approve, note),
            Step::Deny(selected) => selected.action(Decision::Deny, None),
        })
    }
}

/// Binds a page and its answers to the exact selection and grant.
fn token(binding: &str, selection: &str, grant: NonZeroU64) -> Result<String, String> {
    digest(&("harw.cli.personal.approvals.v1", binding, selection, grant))
}

/// One reply and the moment before its request.
struct Answered {
    reply: Reply,
    start: Instant,
}

impl Chat {
    fn approvals_token(&self) -> Result<String, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        token(
            self.store.binding(),
            &selection_review(self.selected()?)?,
            grant,
        )
    }

    /// One request. `sent` tells whether it has left this process. None if the
    /// host does not offer the function right now.
    async fn ask_approvals(
        &mut self,
        action: Wire,
        sent: &Cell<bool>,
    ) -> Result<Option<Answered>, String> {
        let selected = self.selected()?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = Request {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        // The check runs immediately before the only request.
        let call = self.client.approvals_if_current(
            &self.selection,
            grant,
            request.action.clone(),
            || {
                let current = self.store.check().is_ok() && Instant::now() < deadline;
                sent.set(current);
                current
            },
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let Some(reply) = optional(reply)? else {
            return Ok(None);
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| CHANGED)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(deadline.min(until));
        Ok(Some(Answered { reply, start }))
    }

    async fn approvals(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        self.require(Capability::ObserveActivity)?;
        match action {
            Action::Open => self.list_approvals(None).await,
            Action::Page { after, review } => {
                if self.approvals_token()? != review {
                    return Err(CHANGED.into());
                }
                self.list_approvals(Some(after)).await
            }
            Action::Inspect { approval_id } => self.approval_state(approval_id).await,
            Action::Answer {
                approval_id,
                decision,
                note,
                review,
            } => {
                if self.approvals_token()? != review {
                    return Err(CHANGED.into());
                }
                self.answer_approval(approval_id, decision, note).await
            }
        }
    }

    async fn list_approvals(&mut self, after: Option<String>) -> Result<Report, String> {
        let action = Wire::Page {
            after,
            limit: ASSISTANT_APPROVALS_PAGE,
        };
        let Some(Answered { reply, start }) = self.ask_approvals(action, &Cell::new(false)).await?
        else {
            return self.approvals_missing(false);
        };
        let Outcome::Page {
            rows,
            next,
            pending,
        } = &reply.result
        else {
            return Err(CHANGED.into());
        };
        let review = self.approvals_token()?;
        let list = List {
            rows,
            next: next.as_deref(),
            pending: *pending,
            can_answer: reply.can_answer,
        };
        let page = list_page(self.language, &list, &review);
        let mut report = self.approvals_page(page, &reply, json!({"review": review}))?;
        // No offered answer outlives its question on this page.
        if reply.can_answer
            && let Some(ends) = first_end(rows, reply.checked_at)
            && let Some(ends) = start.checked_add(ends)
        {
            let until = report.view.valid_until;
            report.view.valid_until = Some(until.map_or(ends, |until| until.min(ends)));
        }
        Ok(report)
    }

    async fn approval_state(&mut self, approval_id: String) -> Result<Report, String> {
        let action = Wire::Inspect {
            approval_id: approval_id.clone(),
        };
        let Some(Answered { reply, .. }) = self.ask_approvals(action, &Cell::new(false)).await?
        else {
            let mut report = self.approvals_missing(false)?;
            look_up(self.language, &approval_id).add_to(&mut report);
            return Ok(report);
        };
        let Outcome::State {
            state, decided_at, ..
        } = &reply.result
        else {
            return Err(CHANGED.into());
        };
        let page = state_page(self.language, &approval_id, *state, *decided_at);
        self.approvals_page(page, &reply, json!({}))
    }

    /// Sends the answer exactly once. As soon as it has left, only a clear reply
    /// says more than unknown.
    async fn answer_approval(
        &mut self,
        approval_id: String,
        decision: Decision,
        note: Option<Zeroizing<String>>,
    ) -> Result<Report, String> {
        let action = Wire::Answer {
            approval_id: approval_id.clone(),
            decision,
            note: note.map(|note| note.as_str().to_owned()),
        };
        let sent = Cell::new(false);
        let reply = match self.ask_approvals(action, &sent).await {
            Ok(Some(Answered { reply, .. })) => reply,
            _ if sent.get() => return self.approval_unknown(&approval_id),
            Ok(None) => return self.approvals_missing(true),
            Err(reason) => return Err(reason),
        };
        match outcome_page(self.language, &reply.result) {
            Some(page) => self
                .approvals_page(page, &reply, json!({"approval_id": approval_id}))
                // The outcome is known, so it is never lost with the selection.
                .map_err(|reason| {
                    outcome_text(self.language, &reply.result)
                        .map_or(reason, |text| text.to_owned())
                }),
            None => self.approval_unknown(&approval_id),
        }
    }

    /// The only ways on after a missing reply are the state and a new list.
    fn approval_unknown(&self, approval_id: &str) -> Result<Report, String> {
        let language = self.language;
        let lost = uncertain(language);
        // A lost selection still names the uncertain answer.
        let mut report = self
            .report(
                title(language),
                json!({"approval_id": approval_id, "answered": Value::Null}),
            )
            .map_err(|_| format!("{lost} {}", state_command(approval_id)))?;
        report.view.rows.push(lost.into());
        look_up(language, approval_id).add_to(&mut report);
        report.view.options.push(reload(language));
        Ok(report)
    }

    /// Never looks like an empty list.
    fn approvals_missing(&self, answering: bool) -> Result<Report, String> {
        let language = self.language;
        let mut report = self.report(title(language), json!({"available": false}))?;
        if answering {
            report.view.rows.push(
                tr_for(
                    language,
                    "uia_approvals.not_sent",
                    "Your answer was not sent.",
                )
                .into(),
            );
        }
        report.view.rows.push(
            tr_for(
                language,
                "uia_approvals.unavailable",
                "This host does not offer approvals right now, or does not support them.",
            )
            .into(),
        );
        report.view.options.push(reload(language));
        Ok(report)
    }

    fn approvals_page(&self, page: Page, reply: &Reply, mut data: Value) -> Result<Report, String> {
        data["grant_revision"] = json!(reply.grant_revision);
        data["checked_at"] = json!(reply.checked_at);
        data["expires_at"] = json!(reply.expires_at);
        data["can_answer"] = json!(reply.can_answer);
        data["result"] = json!(reply.result);
        let mut report = self.report(title(self.language), data)?;
        page.add_to(&mut report);
        report.view.options.push(reload(self.language));
        Ok(report)
    }
}

/// One reply as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

impl Page {
    fn add_to(self, report: &mut Report) {
        report.view.rows.extend(self.text);
        report.view.options.extend(self.options);
        report.cli_notes.extend(self.commands);
    }
}

struct List<'a> {
    rows: &'a [Row],
    next: Option<&'a str>,
    pending: Option<u32>,
    can_answer: bool,
}

fn list_page(language: UiLanguage, list: &List<'_>, review: &str) -> Page {
    let mut page = Page::default();
    if list.rows.is_empty() {
        let more = list.next.is_some() || list.pending.is_some_and(|count| count > 0);
        page.text.push(
            if more {
                tr_for(
                    language,
                    "uia_approvals.page_empty",
                    "This page shows no open question.",
                )
            } else {
                tr_for(
                    language,
                    "uia_approvals.empty",
                    "Nothing is waiting for your answer.",
                )
            }
            .into(),
        );
    }
    match list.pending {
        // An unknown number is never shown as zero.
        None => page.text.push(
            tr_for(
                language,
                "uia_approvals.count_unknown",
                "The coordinator does not know how many questions are open.",
            )
            .into(),
        ),
        Some(0) => {}
        Some(count) => page.text.push(tr_args_for(
            language,
            "uia_approvals.pending",
            "Open questions: {count}",
            &[("count", &count.to_string())],
        )),
    }
    if !list.can_answer {
        page.text.push(
            tr_for(
                language,
                "uia_approvals.read_only",
                "This device may read these questions but not answer them.",
            )
            .into(),
        );
    }
    for (index, row) in list.rows.iter().enumerate() {
        let number = index + 1;
        page.text
            .push(format!("{number} · {}", facts(language, row, None)));
        if let Some(local) = row.local_only {
            page.text.push(format!(
                "{} {}",
                reason(language, local),
                tr_for(
                    language,
                    "uia_approvals.local_answer",
                    "Answer this question on the coordinator.",
                )
            ));
        } else if let Some(id) = row.approval_id.as_deref().filter(|_| list.can_answer) {
            page.options
                .extend(answers(language, number, row, id, review));
            for (word, decision) in [("approve", Decision::Approve), ("deny", Decision::Deny)] {
                // The command is the confirmation, so its effect comes first.
                page.commands.push(meaning(language, decision).into());
                page.commands.push(format!(
                    "approvals {word} --id {} --review {review}",
                    quoted(id)
                ));
            }
        }
    }
    if let Some(next) = list.next {
        page.options.push(offer(
            tr_for(language, "uia_approvals.next", "Next page"),
            Action::Page {
                after: next.to_owned(),
                review: review.to_owned(),
            },
        ));
        page.commands.push(format!(
            "approvals list --after {} --review {review}",
            quoted(next)
        ));
    }
    page
}

/// Both answers to one question. Each is confirmed with its complete text.
fn answers(
    language: UiLanguage,
    number: usize,
    row: &Row,
    id: &str,
    review: &str,
) -> [OptionRow; 2] {
    let option = |decision, label: &str| {
        let exact = answer(language, row, decision);
        let label = format!("{number} · {label}");
        if takes_note(decision, row.effect) {
            // The editor adds the note and asks for the confirmation.
            return OptionRow {
                label,
                command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Approval(Input {
                    approval_id: id.to_owned(),
                    exact: Zeroizing::new(exact),
                    review: review.to_owned(),
                }))),
                confirmation: None,
            };
        }
        let no_note = tr_for(language, "uia_approvals.no_note", "No note is sent.");
        OptionRow {
            label,
            command: Command::Domain(Domain::Approvals(Action::Answer {
                approval_id: id.to_owned(),
                decision,
                note: None,
                review: review.to_owned(),
            })),
            confirmation: Some(format!("{exact}\n\n{no_note}")),
        }
    };
    [
        option(
            Decision::Approve,
            tr_for(language, "uia_approvals.approve", "Approve …"),
        ),
        option(
            Decision::Deny,
            tr_for(language, "uia_approvals.deny", "Deny …"),
        ),
    ]
}

/// The time until the first answerable question on the page ends.
fn first_end(rows: &[Row], checked_at: Timestamp) -> Option<Duration> {
    rows.iter()
        .filter(|row| row.approval_id.is_some())
        .filter_map(|row| row.expires_at)
        .filter_map(|time| Duration::try_from(time.duration_since(checked_at)).ok())
        .min()
}

fn state_page(
    language: UiLanguage,
    approval_id: &str,
    found: State,
    decided_at: Option<Timestamp>,
) -> Page {
    let mut page = if found == State::Unknown {
        // A later look can still say more.
        look_up(language, approval_id)
    } else {
        Page::default()
    };
    page.text.push(state(language, found).into());
    if matches!(found, State::Approved | State::Denied) {
        page.text.push(decided_at.map_or_else(
            || {
                tr_for(
                    language,
                    "uia_approvals.decided_unknown",
                    "The time of the decision was not reported.",
                )
                .into()
            },
            |time| {
                tr_args_for(
                    language,
                    "uia_approvals.decided_at",
                    "Decided: {time}",
                    &[("time", &time.to_string())],
                )
            },
        ));
    }
    page
}

/// None if the reply does not prove what became of the answer.
fn outcome_text(language: UiLanguage, result: &Outcome) -> Option<&'static str> {
    Some(match result {
        Outcome::Answered { decision, .. } => state(
            language,
            match decision {
                Decision::Approve => State::Approved,
                Decision::Deny => State::Denied,
            },
        ),
        Outcome::Conflict { .. } => tr_for(
            language,
            "uia_approvals.conflict",
            "Nothing was changed. The question is no longer as shown. Load the list again.",
        ),
        Outcome::Protected => tr_for(
            language,
            "uia_approvals.protected",
            "Nothing was changed. This device may not answer.",
        ),
        Outcome::Unconfirmed { .. } | Outcome::Page { .. } | Outcome::State { .. } => return None,
    })
}

fn outcome_page(language: UiLanguage, result: &Outcome) -> Option<Page> {
    outcome_text(language, result).map(|text| Page {
        text: vec![text.into()],
        ..Page::default()
    })
}

fn uncertain(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_approvals.uncertain",
        "The outcome of your answer is unknown. It is not sent again. Check what became of it.",
    )
}

fn look_up(language: UiLanguage, approval_id: &str) -> Page {
    Page {
        text: Vec::new(),
        options: vec![offer(
            tr_for(language, "uia_approvals.check", "Check the state"),
            Action::Inspect {
                approval_id: approval_id.to_owned(),
            },
        )],
        commands: vec![state_command(approval_id)],
    }
}

fn state_command(approval_id: &str) -> String {
    format!("approvals state --id {}", quoted(approval_id))
}

fn reload(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_approvals.reload", "Load the list again"),
        Action::Open,
    )
}

fn offer(label: &str, action: Action) -> OptionRow {
    OptionRow {
        label: label.to_owned(),
        command: Command::Domain(Domain::Approvals(action)),
        confirmation: None,
    }
}

/// One word for a POSIX shell.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    const LANGUAGE: UiLanguage = UiLanguage::English;

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn id() -> String {
        format!("job@{}", "cd".repeat(32))
    }

    fn row(change: Value) -> serde_json::Result<Row> {
        let mut value = json!({
            "work":"job", "approval_id":id(), "kind":"approval",
            "question":"Continue with the draft?", "scope":"One step of this job",
            "effect":"recheck_only", "created_at":"2026-05-01T10:00:00Z",
        });
        if let (Some(value), Value::Object(change)) = (value.as_object_mut(), change) {
            value.extend(change);
            value.retain(|_, item| !item.is_null());
        }
        serde_json::from_value(value)
    }

    fn shown(rows: &[Row], pending: Option<u32>, can_answer: bool) -> Page {
        let list = List {
            rows,
            next: None,
            pending,
            can_answer,
        };
        list_page(LANGUAGE, &list, "token")
    }

    #[test]
    fn only_an_answerable_row_offers_its_two_answers() -> serde_json::Result<()> {
        let open = [row(json!({}))?];
        let page = shown(&open, Some(1), true);
        assert_eq!(page.options.len(), 2);
        let command = |word| format!("approvals {word} --id '{}' --review token", id());
        assert_eq!(
            page.commands,
            [
                meaning(LANGUAGE, Decision::Approve).to_owned(),
                command("approve"),
                meaning(LANGUAGE, Decision::Deny).to_owned(),
                command("deny"),
            ]
        );
        assert!(page.options.iter().all(|option| matches!(
            &option.command,
            Command::Domain(Domain::Approvals(Action::Answer { approval_id, note: None, review, .. }))
                if *approval_id == id() && review == "token"
        )));

        let reader = shown(&open, Some(1), false);
        assert!(reader.options.is_empty() && reader.commands.is_empty());
        assert!(reader.text.join("\n").contains("Continue with the draft?"));
        let local = [row(
            json!({"approval_id":null, "local_only":"question_too_long"}),
        )?];
        let local = shown(&local, Some(1), true);
        assert!(local.options.is_empty() && local.commands.is_empty());
        assert!(local.text.join("\n").contains("on the coordinator"));
        Ok(())
    }

    #[test]
    fn each_answer_is_confirmed_with_the_whole_question() -> serde_json::Result<()> {
        let page = shown(&[row(json!({}))?], None, true);
        for option in &page.options {
            let prompt = option.confirmation.as_deref().unwrap_or_default();
            for part in [
                "Continue with the draft?",
                "One step of this job",
                "No note",
            ] {
                assert!(prompt.contains(part), "{part}");
            }
        }
        let page = shown(&[row(json!({"effect":"note_to_workers"}))?], None, true);
        assert!(matches!(
            &page.options[0].command,
            Command::EditNote(NoteEditor::Owner(OwnerEditor::Approval(input)))
                if input.approval_id == id()
                    && input.exact.contains("Continue with the draft?")
                    && input.exact.contains("One step of this job")
        ));
        assert!(page.options[1].confirmation.is_some());
        Ok(())
    }

    #[test]
    fn an_unknown_number_is_never_zero_or_an_empty_list_alone() {
        let unknown = shown(&[], None, true).text.join("\n");
        assert!(unknown.contains("does not know how many") && !unknown.contains('0'));
        assert_eq!(shown(&[], Some(0), true).text.len(), 1);
        let hidden = shown(&[], Some(3), true).text.join("\n");
        assert!(!hidden.contains("Nothing is waiting") && hidden.contains('3'));
    }

    #[test]
    fn only_a_clear_reply_names_an_outcome() {
        let answered = |decision| Outcome::Answered {
            approval_id: id(),
            decision,
        };
        let approved = outcome_text(LANGUAGE, &answered(Decision::Approve));
        assert!(approved.is_some());
        assert_ne!(approved, outcome_text(LANGUAGE, &answered(Decision::Deny)));
        assert!(outcome_text(LANGUAGE, &Outcome::Conflict { approval_id: id() }).is_some());
        assert!(outcome_text(LANGUAGE, &Outcome::Protected).is_some());
        assert!(outcome_text(LANGUAGE, &Outcome::Unconfirmed { approval_id: id() }).is_none());

        let unknown = state_page(LANGUAGE, &id(), State::Unknown, None);
        assert_eq!(unknown.options.len(), 1);
        assert_eq!(
            unknown.commands,
            [format!("approvals state --id '{}'", id())]
        );
        let approved = state_page(LANGUAGE, &id(), State::Approved, None);
        assert!(approved.options.is_empty());
        assert!(approved.text.join("\n").contains("was not reported"));
    }

    #[test]
    fn the_view_ends_with_its_first_answerable_question() -> Result<(), Box<dyn std::error::Error>>
    {
        let rows = [
            row(json!({}))?,
            row(json!({"expires_at":"2026-05-01T10:05:00Z"}))?,
            row(json!({"expires_at":"2026-05-01T10:02:00Z"}))?,
            row(json!({
                "approval_id":null, "local_only":"expired", "expires_at":"2026-05-01T10:01:30Z",
            }))?,
        ];
        let checked_at: Timestamp = "2026-05-01T10:01:00Z".parse()?;
        assert_eq!(first_end(&rows, checked_at), Some(Duration::from_secs(60)));
        assert_eq!(first_end(&rows[..1], checked_at), None);
        Ok(())
    }

    #[test]
    fn a_token_belongs_to_one_selection_and_grant() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let exact = token("binding", "selection", first)?;
        assert_eq!(exact, token("binding", "selection", first)?);
        for other in [
            token("other", "selection", first)?,
            token("binding", "other", first)?,
            token("binding", "selection", second)?,
        ] {
            assert_ne!(exact, other);
        }
        Ok(())
    }

    #[test]
    fn arguments_lead_to_exactly_one_action() {
        let parse = |line: &[&str]| {
            let line = std::iter::once("approvals").chain(line.iter().copied());
            Shell::try_parse_from(line)
                .ok()
                .and_then(|shell| shell.arguments.action().ok())
        };
        assert!(matches!(parse(&["list"]), Some(Action::Open)));
        assert!(matches!(
            parse(&["list", "--after", "a", "--review", "r"]),
            Some(Action::Page { after, review }) if after == "a" && review == "r"
        ));
        assert!(matches!(
            parse(&["state", "--id", "a"]),
            Some(Action::Inspect { approval_id }) if approval_id == "a"
        ));
        assert!(matches!(
            parse(&["approve", "--id", "a", "--review", "r", "--note", "Go on"]),
            Some(Action::Answer { decision: Decision::Approve, note: Some(note), .. })
                if note.as_str() == "Go on"
        ));
        assert!(matches!(
            parse(&["deny", "--id", "a", "--review", "r"]),
            Some(Action::Answer {
                decision: Decision::Deny,
                note: None,
                ..
            })
        ));
        for wrong in [
            vec!["list", "--after", "a"],
            vec!["list", "--review", "r"],
            vec!["approve", "--id", "a"],
            vec!["deny", "--id", "a", "--review", "r", "--note", "why"],
        ] {
            assert!(parse(&wrong).is_none(), "{wrong:?}");
        }
    }

    #[test]
    fn a_shell_word_keeps_quotes() {
        assert_eq!(quoted("it's"), r"'it'\''s'");
    }
}
