//! Suggestions for the owner to decide on. Only an unchanged preview can send
//! a decision, and it is sent once. After a missing answer only its state is
//! read with the same request ID.

use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_REVIEW_SECS, AssistantHistoryRole, AssistantInstanceKey, AssistantIntentBody as Body,
    AssistantIntentDecision as Decision, AssistantIntentRow as Row, AssistantIntentState as Phase,
    AssistantIntentTargetKind as TargetKind, AssistantIntentWish as Wish,
    AssistantIntentsAction as Wire, AssistantIntentsReply as Reply,
    AssistantIntentsRequest as Request, AssistantIntentsResult as Outcome, AssistantThreadId,
    is_personal_interaction_item_id,
};
use harw_tui::{
    hosted::personal::slots::{
        learning_control, persona_editor,
        proposals::{self as tui, Action, Confirmed},
        watches, work_control,
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::{ItemId, ThreadId};
use harwness_sdk::{
    AssistantHistoryMessage, RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage,
    RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, optional,
    projection_deadline, selection_review,
};
use super::{Domain, Handled, Slot, place};

/// The optional read beside a view must not hold it up for long.
const LIMIT: Duration = Duration::from_secs(10);
/// The host reads a message for suggestions only after its reply.
const LATER: Duration = Duration::from_secs(2);
/// The host accepts a decision for this long after its preview.
const LEASE: Duration = Duration::from_secs(ASSISTANT_REVIEW_SECS.unsigned_abs());
/// Growing pauses after a missing answer. A later look is up to the owner.
const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// Pages of one list. What is beyond them is announced as missing.
const PAGES: usize = 8;
/// Decisions without an answer. With more of them nothing is sent.
const OPEN: usize = 32;

/// Shown only after the host has answered, and never in the conversation of a
/// project.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| {
        chat.require(Capability::ReadConversation).is_ok()
            && conversation(chat.thread().as_ref()).is_ok()
            && chat.proposals.offered == Some(true)
    },
    menu: true,
    message: message_rows,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.proposals(action))
}

/// The conversation whose suggestions belong on display. `None` is the main
/// one. A project has none, and an unreadable ID never means the main one.
fn conversation(thread: Option<&ThreadId>) -> Result<Option<AssistantThreadId>, String> {
    let Some(thread) = thread else {
        return Ok(None);
    };
    AssistantThreadId::parse(thread.as_str())
        .ok()
        .filter(|thread| thread.project_part().is_none())
        .map(Some)
        .ok_or_else(|| UNAVAILABLE.into())
}

/// What this session knows about the suggestions of its selection.
#[derive(Default)]
pub(in super::super) struct State {
    /// `None` until the host has answered.
    offered: Option<bool>,
    writable: bool,
    /// The host has more open suggestions than were read.
    partial: bool,
    /// This host refused the list with every kind.
    older: bool,
    /// The conversation of `rows`. `None` is the main one.
    thread: Option<AssistantThreadId>,
    rows: Vec<Row>,
    /// Sent decisions without an answer.
    open: Vec<Open>,
}

struct Open {
    instance: AssistantInstanceKey,
    thread: Option<AssistantThreadId>,
    request_id: String,
    id: String,
    /// The host accepts this decision no longer. Before that an unknown
    /// request may still arrive.
    final_after: Instant,
}

impl State {
    /// Everything but the open decisions ends with the selection.
    pub(in super::super) fn retire(&mut self) {
        let open = std::mem::take(&mut self.open);
        *self = Self {
            open,
            ..Self::default()
        };
    }

    /// The rows of one conversation are never shown in another one.
    fn enter(&mut self, thread: Option<AssistantThreadId>) {
        if self.thread != thread {
            self.thread = thread;
            self.rows.clear();
            self.partial = false;
        }
    }

    /// The host has no such function.
    fn withdraw(&mut self) {
        self.retire();
        self.offered = Some(false);
    }

    /// Open decisions of the conversation on display.
    fn open_here(&self, instance: &AssistantInstanceKey) -> impl Iterator<Item = &Open> {
        self.open
            .iter()
            .filter(move |open| open.instance == *instance && open.thread == self.thread)
    }

    fn find_open(&self, instance: &AssistantInstanceKey, id: &str) -> Option<&Open> {
        self.open_here(instance).find(|open| open.id == id)
    }

    fn settle(&mut self, request_id: &str) {
        self.open.retain(|open| open.request_id != request_id);
    }

    /// The next look at this suggestion reads the list again.
    fn forget(&mut self, id: &str) {
        self.rows.retain(|row| row.id != id);
    }
}

/// Zeigt Vorschläge aus dem Hauptgespräch und entscheidet nach Vorschau darüber.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Step,
}

#[derive(Debug, Subcommand)]
enum Step {
    /// Listet offene Vorschläge.
    List,
    /// Zeigt einen Vorschlag mit seiner genauen Wirkung.
    Show {
        #[arg(long, value_name = "ID")]
        id: String,
    },
    /// Bestätigt einen Vorschlag. Ohne --confirm wird nur die Vorschau gezeigt.
    Confirm(Selected),
    /// Verwirft einen Vorschlag. Ohne --confirm wird nur die Vorschau gezeigt.
    Dismiss(Selected),
    /// Zieht einen bestätigten Vorschlag zurück, solange er nicht begonnen hat.
    Withdraw(Selected),
    /// Liest, was aus einer gesendeten Entscheidung wurde. Sendet nichts erneut.
    Status {
        #[arg(long, value_name = "ID")]
        request: String,
    },
}

#[derive(Debug, Args)]
struct Selected {
    #[arg(long, value_name = "ID")]
    id: String,
    /// Revision des gezeigten Vorschlags.
    #[arg(long)]
    expected: u64,
    /// Prüfwert der gezeigten Seite.
    #[arg(long)]
    review: String,
    #[command(flatten)]
    confirmation: Confirmation,
}

// Only all three values of the unchanged preview send the decision. A doc
// comment here would replace the help of the commands that use it.
#[derive(Debug, Args)]
struct Confirmation {
    /// Freigabe aus der unveränderten Vorschau.
    #[arg(long, requires_all = ["until", "request"])]
    confirm: Option<String>,
    /// Ende dieser Freigabe.
    #[arg(long, requires = "confirm")]
    until: Option<Timestamp>,
    /// Kennung der Anfrage aus der Vorschau.
    #[arg(long, requires = "confirm")]
    request: Option<String>,
}

impl Selected {
    fn action(self, decision: Decision) -> Action {
        let Self {
            id,
            expected,
            review,
            confirmation,
        } = self;
        match (
            confirmation.confirm,
            confirmation.until,
            confirmation.request,
        ) {
            (Some(approval), Some(until), Some(request_id)) => Action::Apply(Box::new(Confirmed {
                request_id,
                id,
                expected,
                decision,
                approval,
                until,
                review,
            })),
            _ => Action::Preview {
                id,
                expected,
                decision,
                review,
            },
        }
    }
}

impl Arguments {
    fn action(self) -> Action {
        match self.operation {
            Step::List => Action::Open,
            Step::Show { id } => Action::Show { id },
            Step::Confirm(selected) => selected.action(Decision::Confirm),
            Step::Dismiss(selected) => selected.action(Decision::Dismiss),
            Step::Withdraw(selected) => selected.action(Decision::Retract),
            Step::Status { request } => Action::Status {
                request_id: request,
            },
        }
    }
}

/// A new name for one decision. It is shown before the decision is sent, so a
/// missing answer never loses it.
fn request_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| CHANGED)?;
    Ok(format!("intent-{:032x}", u128::from_be_bytes(bytes)))
}

/// Why one answer is missing. After a sent decision each of them but `Unsent`
/// is uncertain.
enum Missing {
    /// The host has no such function.
    Function,
    Busy,
    /// This device refused the request itself, so nothing was sent.
    Unsent,
    /// An older host refuses the list with every kind.
    Refused,
    Unavailable,
    /// The selection or its grant no longer holds.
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

/// Only the refusal of the session itself means a missing function.
fn no_function(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                )
    )
}

/// One page of the open suggestions. Only the first form names every kind.
fn listing(
    all: bool,
    thread: Option<AssistantThreadId>,
    offset: u16,
    expected: Option<u64>,
) -> Wire {
    if all {
        Wire::ListAll {
            thread,
            include_closed: false,
            offset,
            expected,
        }
    } else {
        Wire::List {
            thread,
            include_closed: false,
            offset,
            expected,
        }
    }
}

impl Chat {
    /// One exchange. It is never repeated here and leaves the validity of the
    /// view alone. The returned time is the end of the answer.
    async fn proposal_exchange(
        &self,
        action: Wire,
        limit: Option<Instant>,
    ) -> Result<(Reply, Instant), Missing> {
        let first = matches!(action, Wire::ListAll { offset: 0, .. });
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
        let valid = self.valid_until.ok_or(CHANGED)?;
        let deadline = limit.map_or(valid, |limit| limit.min(valid));
        let call =
            self.client
                .intents_if_current(&self.selection, grant, request.action.clone(), || {
                    self.store.check().is_ok() && Instant::now() < deadline
                });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Err(_) => return Err(Missing::Unavailable),
            Ok(Err(SdkError::InvalidInput { .. })) => return Err(Missing::Unsent),
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Busy))) => {
                return Err(Missing::Busy);
            }
            // Any other refusal of this kind ends the selection below.
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))) if first => {
                return Err(Missing::Refused);
            }
            Ok(Err(error)) if no_function(&error) => return Err(Missing::Function),
            Ok(reply) => optional(reply)?.ok_or(Missing::Unavailable)?,
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| CHANGED)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        Ok((reply, until))
    }

    /// One exchange for an explicit step of the owner. Its page ends with the
    /// answer.
    async fn proposal_step(&mut self, action: Wire) -> Result<Reply, Missing> {
        let (reply, until) = self.proposal_exchange(action, None).await?;
        self.limit_proposal_view(until);
        self.proposals.writable = reply.writable;
        Ok(reply)
    }

    fn limit_proposal_view(&mut self, until: Instant) {
        self.valid_until = Some(self.valid_until.map_or(until, |valid| valid.min(until)));
    }

    /// Reads the open suggestions, one page after the other. Only a complete
    /// walk replaces the former rows.
    async fn read_proposals(&mut self, limit: Option<Instant>) -> Result<Instant, Missing> {
        let mut rows: Vec<Row> = Vec::new();
        let (mut offset, mut expected, mut pages, mut again) = (0, None, 0, true);
        let mut ends = self.valid_until.ok_or(CHANGED)?;
        let thread = self.proposals.thread.clone();
        let mut all = !self.proposals.older;
        let (writable, partial) = loop {
            let call = listing(all, thread.clone(), offset, expected);
            let (reply, until) = match self.proposal_exchange(call, limit).await {
                // Nothing is read yet, and the shorter form is asked for once.
                Err(Missing::Refused) if all => {
                    all = false;
                    continue;
                }
                answer => answer?,
            };
            ends = ends.min(until);
            match reply.result {
                Outcome::Proposals {
                    rows: page,
                    next_offset,
                } => {
                    for row in page {
                        if rows.iter().any(|known| known.id == row.id) {
                            return Err(Missing::Unavailable);
                        }
                        rows.push(row);
                    }
                    pages += 1;
                    match next_offset {
                        Some(next) if pages < PAGES => {
                            expected = Some(reply.revision);
                            offset = next;
                        }
                        next => break (reply.writable, next.is_some()),
                    }
                }
                // The list changed between two pages. It is read once more.
                Outcome::Conflict {} if again => {
                    again = false;
                    rows.clear();
                    (offset, expected, pages) = (0, None, 0);
                }
                _ => return Err(Missing::Unavailable),
            }
        };
        self.proposals.offered = Some(true);
        self.proposals.older = !all;
        self.proposals.writable = writable;
        self.proposals.partial = partial;
        self.proposals.rows = rows;
        Ok(ends)
    }

    async fn reload_proposals(&mut self) -> Result<(), Missing> {
        let until = self.read_proposals(None).await?;
        self.limit_proposal_view(until);
        Ok(())
    }

    /// Adds the suggestions of the messages on display. Best effort with one
    /// time limit: no failure leaves this function, and the validity of the
    /// view stays as it is. After a sent message one later read follows.
    pub(in super::super) async fn load_proposals(&mut self, report: &mut Report, sent: bool) {
        let Ok(thread) = conversation(self.thread().as_ref()) else {
            return;
        };
        let named = thread.is_some();
        self.proposals.enter(thread);
        if self.permissions.is_none()
            || self.require(Capability::ReadConversation).is_err()
            || self.proposals.offered == Some(false)
        {
            return;
        }
        let Some(messages) = report.json["data"]["messages"].as_array() else {
            return;
        };
        let newest: Option<String> = messages
            .iter()
            .rev()
            .find(|message| message["origin"].as_str() == Some("user"))
            .and_then(|message| message["id"].as_str().map(str::to_owned));
        let shown: Vec<String> = messages
            .iter()
            .map(|message| message["id"].as_str().unwrap_or_default().to_owned())
            .collect();
        // An unknown list is never shown as the former one.
        self.proposals.rows.clear();
        let limit = Instant::now() + LIMIT;
        let _ = tokio::time::timeout(LIMIT, async {
            match self.read_proposals(Some(limit)).await {
                Ok(_) => {}
                Err(Missing::Function) => return self.proposals.withdraw(),
                Err(_) => return,
            }
            let late = newest.is_some_and(|id| {
                let mut rows = self.proposals.rows.iter();
                !rows.any(|row| row.source.message.as_str() == id)
            });
            if sent && late {
                tokio::time::sleep(LATER).await;
                let _ = self.read_proposals(Some(limit)).await;
            }
        })
        .await;
        if named {
            // The other functions add no rows there, so these come from here.
            // The commands are left out, because one command alone always
            // means the main conversation.
            if self.offers(&SLOT) {
                place(report, |id| message_rows(self, id));
            }
            return;
        }
        let language = self.language;
        for (index, id) in shown.iter().enumerate() {
            for row in below(&self.proposals.rows, self.proposal_messages(), None, id) {
                let note = tr_args_for(
                    language,
                    "uia_proposals.message",
                    "Message {message} · {suggestion}",
                    &[
                        ("message", &(index + 1).to_string()),
                        ("suggestion", &label(language, row)),
                    ],
                );
                report
                    .cli_notes
                    .push(format!("{note} · {}", show_command(&row.id)));
            }
        }
    }

    fn proposal_messages(&self) -> &[AssistantHistoryMessage] {
        if self.thread().is_some() {
            let page = self.threads.page.as_ref();
            return page.map_or(&[], |page| page.messages.as_slice());
        }
        self.history.as_ref().map_or(&[], |visit| visit.latest())
    }

    /// Binds a page and its options to the exact selection, grant and
    /// conversation.
    fn proposal_token(&self) -> Result<String, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let token = (
            "harw.cli.personal.proposals.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            grant,
        );
        match self.thread() {
            // The digest of the main conversation stays as it is.
            None => digest(&token),
            Some(thread) => digest(&(token, thread)),
        }
    }

    /// The commands without a screen. The slot is offered only after the host
    /// has answered, so this asks first.
    pub(in super::super) async fn proposals_cli(
        &mut self,
        arguments: Arguments,
    ) -> Result<Report, String> {
        self.require(Capability::Discover)?;
        self.require(Capability::ReadConversation)?;
        let Ok(thread) = conversation(self.thread().as_ref()) else {
            let text = tr_for(
                self.language,
                "uia_proposals.main_only",
                "Conversations of a project have no suggestions.",
            );
            return self.proposals_page(Page::saying(text), json!({}));
        };
        self.proposals.enter(thread);
        let action = arguments.action();
        // The list is read by its own step, and the look at a sent decision
        // must not depend on it.
        if !matches!(action, Action::Open | Action::Status { .. })
            && let Err(missing) = self.reload_proposals().await
        {
            return self.missing_proposal(missing, None);
        }
        self.proposals(action).await
    }

    async fn proposals(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let thread = conversation(self.thread().as_ref())?;
        self.proposals.enter(thread);
        // A decision is never offered for a repetition.
        let again = action.clone();
        let done = match action {
            Action::Open => self.list_proposals().await,
            Action::Show { id } => self.show_proposal(&id, None).await,
            Action::Preview {
                id,
                expected,
                decision,
                review,
            } => self.review_proposal(id, expected, decision, review).await,
            Action::Apply(confirmed) => return self.send_proposal(*confirmed).await,
            Action::Status { request_id } => self.proposal_status(request_id).await,
        };
        done.or_else(|missing| self.missing_proposal(missing, Some(again)))
    }

    /// A missing answer to a step that only reads. Only a lost selection is an
    /// error, because every error retires it.
    fn missing_proposal(
        &mut self,
        missing: Missing,
        again: Option<Action>,
    ) -> Result<Report, String> {
        let language = self.language;
        let mut page = Page::saying(match missing {
            Missing::Failed(reason) => return Err(reason),
            Missing::Function => {
                self.proposals.withdraw();
                let text = tr_for(
                    language,
                    "uia_proposals.not_offered",
                    "This server does not offer suggestions.",
                );
                return self.proposals_page(Page::saying(text), json!({"offered": false}));
            }
            Missing::Busy => tr_for(
                language,
                "uia_proposals.busy",
                "The host is still busy. Try again.",
            ),
            Missing::Unsent | Missing::Refused | Missing::Unavailable => tr_for(
                language,
                "uia_proposals.unavailable",
                "The suggestions cannot be read right now.",
            ),
        });
        if let Some(Action::Status { request_id }) = &again {
            page.look_up(language, request_id);
        }
        page.options.push(list_option(language));
        self.proposals_page(page, json!({"answered": false}))
    }

    fn proposals_page(&self, page: Page, data: Value) -> Result<Report, String> {
        let mut report = self.report(tui::title(self.language), data)?;
        report.view.rows.extend(page.text);
        report.view.options.extend(page.options);
        report.cli_notes.extend(page.commands);
        Ok(report)
    }

    async fn list_proposals(&mut self) -> Result<Report, Missing> {
        self.reload_proposals().await?;
        let language = self.language;
        let instance = &self.selected()?.instance.key;
        let state = &self.proposals;
        let mut page = Page::default();
        if state.rows.is_empty() {
            page.text.push(
                tr_for(
                    language,
                    "uia_proposals.none",
                    "There are no open suggestions.",
                )
                .into(),
            );
        }
        if !state.writable {
            page.text.push(read_only(language).into());
        }
        if state.partial {
            page.text.push(
                tr_for(
                    language,
                    "uia_proposals.partial",
                    "There are more suggestions that are not shown here.",
                )
                .into(),
            );
        }
        for row in &state.rows {
            let label = label(language, row);
            page.commands
                .push(format!("{label} · {}", show_command(&row.id)));
            page.options
                .push(offer(label, Action::Show { id: row.id.clone() }));
        }
        // Also for a suggestion that the list no longer has.
        for open in state.open_here(instance) {
            page.look_up(language, &open.request_id);
        }
        let data = json!({
            "proposals": state.rows, "writable": state.writable, "partial": state.partial,
        });
        Ok(self.proposals_page(page, data)?)
    }

    /// `note` tells how the last step ended.
    async fn show_proposal(
        &mut self,
        id: &str,
        note: Option<&'static str>,
    ) -> Result<Report, Missing> {
        if !self.proposals.rows.iter().any(|row| row.id == id) {
            self.reload_proposals().await?;
        }
        let language = self.language;
        let token = self.proposal_token()?;
        let instance = &self.selected()?.instance.key;
        let state = &self.proposals;
        let mut page = Page::default();
        page.text.extend(note.map(str::to_owned));
        let found = state.rows.iter().find(|row| row.id == id);
        let open = state.find_open(instance, id);
        if let Some(row) = found {
            let access = Access {
                writable: state.writable,
                open: open.map(|open| open.request_id.as_str()),
                review: &token,
            };
            page = proposal_page(language, page, row, &access, Timestamp::now());
            if changeable(row, &access)
                && let Some((name, domain)) = self.proposal_editor(&row.body)
            {
                page.options.push(OptionRow {
                    label: format!(
                        "{} · {name}",
                        tr_for(language, "uia_proposals.change", "Change")
                    ),
                    command: Command::Domain(domain),
                    confirmation: None,
                });
            }
        } else {
            page.text.push(
                tr_for(
                    language,
                    "uia_proposals.gone",
                    "This suggestion is no longer open.",
                )
                .into(),
            );
            if let Some(open) = open {
                page.look_up(language, &open.request_id);
            }
        }
        page.options.push(list_option(language));
        let data = json!({"proposal": found, "writable": state.writable, "review": token});
        Ok(self.proposals_page(page, data)?)
    }

    /// The view that changes the same entry, if this device has it.
    fn proposal_editor(&self, body: &Body) -> Option<(&'static str, Domain)> {
        let language = self.language;
        match body {
            Body::PersonaPatch { .. } if self.offers(&super::persona_editor::SLOT) => Some((
                persona_editor::title(language),
                Domain::PersonaEditor(persona_editor::Action::Open),
            )),
            Body::Watch { .. } if self.offers(&super::watches::SLOT) => Some((
                watches::title(language),
                Domain::Watches(watches::Action::Open),
            )),
            // That view changes only the main conversation.
            Body::LearningWish {
                wish: Wish::SkipConversation {},
            } if self.thread().is_none() && self.offers(&super::learning_control::SLOT) => Some((
                learning_control::title(language),
                Domain::LearningControl(learning_control::Action::Open),
            )),
            body if is_job(body) && self.offers(&super::work_control::SLOT) => Some((
                work_control::title(language),
                Domain::WorkControl(work_control::Action::Open),
            )),
            _ => None,
        }
    }

    /// The current state below the news that nothing was decided.
    async fn changed_proposal(&mut self, id: &str) -> Result<Report, Missing> {
        self.proposals.forget(id);
        let note = tr_for(
            self.language,
            "uia_proposals.changed",
            "The suggestion has changed. Nothing was confirmed. Check its current state.",
        );
        self.show_proposal(id, Some(note)).await
    }

    async fn review_proposal(
        &mut self,
        id: String,
        expected: u64,
        decision: Decision,
        review: String,
    ) -> Result<Report, Missing> {
        let language = self.language;
        if self.proposal_token()? != review {
            return self.changed_proposal(&id).await;
        }
        if !self.proposals.rows.iter().any(|row| row.id == id) {
            self.reload_proposals().await?;
        }
        let instance = &self.selected()?.instance.key;
        let state = &self.proposals;
        // The page names the open decision and offers only a look at it.
        if state.find_open(instance, &id).is_some() || !state.writable {
            return self.show_proposal(&id, None).await;
        }
        if state.open.len() >= OPEN {
            return self.list_proposals().await;
        }
        let block = match state.rows.iter().find(|row| row.id == id) {
            Some(row) if row.revision == expected && fits(row, decision, Timestamp::now()) => {
                row.block
            }
            _ => return self.changed_proposal(&id).await,
        };
        let call = Wire::Preview {
            id: id.clone(),
            expected,
            decision,
        };
        let reply = self.proposal_step(call).await?;
        let (approval, until, mut row) = match reply.result {
            Outcome::Review {
                review,
                review_until,
                row,
            } if row.id == id => (review, review_until, *row),
            result => return self.declined_proposal(&id, result).await,
        };
        // The preview does not name what blocks a confirmation.
        row.block = row.block.or(block);
        let confirmed = Confirmed {
            request_id: request_id()?,
            id,
            expected,
            decision,
            approval,
            until,
            review,
        };
        let data = json!({
            "proposal": row, "decision": decision, "review": confirmed.review,
            "confirm": confirmed.approval, "until": until, "request_id": confirmed.request_id,
        });
        let page = preview_page(language, &row, confirmed);
        if let Some(known) = self
            .proposals
            .rows
            .iter_mut()
            .find(|known| known.id == row.id)
        {
            *known = row;
        }
        Ok(self.proposals_page(page, data)?)
    }

    /// An answer without an effect. A conflict is normal, for example after
    /// the time of a reminder has passed.
    async fn declined_proposal(&mut self, id: &str, result: Outcome) -> Result<Report, Missing> {
        let language = self.language;
        let mut page = match result {
            Outcome::Refused { reason } => {
                let mut page = Page::saying(tr_for(
                    language,
                    "uia_proposals.refused",
                    "The host did not allow this. Nothing was changed.",
                ));
                page.text.push(tui::block(language, reason).into());
                page
            }
            Outcome::Protected {} => {
                self.proposals.writable = false;
                Page::saying(tr_for(
                    language,
                    "uia_proposals.protected",
                    "This device may not decide here. Nothing was changed.",
                ))
            }
            Outcome::Conflict {} => return self.changed_proposal(id).await,
            _ => return Err(CHANGED.into()),
        };
        page.options.push(show_option(language, id));
        page.options.push(list_option(language));
        Ok(self.proposals_page(page, json!({"changed": false}))?)
    }

    /// Sends the decision exactly once. Without an answer only its state is
    /// asked for.
    async fn send_proposal(&mut self, confirmed: Confirmed) -> Result<Report, String> {
        let Confirmed {
            request_id,
            id,
            expected,
            decision,
            approval,
            until,
            review,
        } = confirmed;
        let instance = self.selected()?.instance.key.clone();
        if self.proposal_token()? != review {
            return self.proposal_after(&id, Outcome::Conflict {}).await;
        }
        // An earlier decision without an answer may still count.
        if let Some(open) = self.proposals.find_open(&instance, &id) {
            let page = check_page(self.language, unsettled(self.language), &open.request_id);
            return self.proposals_page(page, json!({"answered": false}));
        }
        if until <= Timestamp::now() {
            return self.proposal_review_over(&id);
        }
        self.verify().await?;
        // Recorded before the call, so that no failure can lose it.
        self.proposals.open.push(Open {
            instance,
            thread: self.proposals.thread.clone(),
            request_id: request_id.clone(),
            id: id.clone(),
            final_after: Instant::now() + LEASE,
        });
        let call = Wire::Apply {
            id: id.clone(),
            expected,
            decision,
            review: approval,
            review_until: until,
            request_id: request_id.clone(),
        };
        match self.proposal_step(call).await {
            Ok(reply) => match reply.result {
                Outcome::Applied { row, .. } if row.id == id => {
                    return self.proposal_settled(&request_id, &row);
                }
                result @ (Outcome::Refused { .. }
                | Outcome::Conflict {}
                | Outcome::Protected {}) => {
                    self.proposals.settle(&request_id);
                    return self.proposal_after(&id, result).await;
                }
                // An unexpected answer to a sent decision proves nothing.
                _ => {}
            },
            Err(Missing::Unsent) => {
                self.proposals.settle(&request_id);
                return self.proposal_review_over(&id);
            }
            Err(_) => {}
        }
        for wait in WAITS {
            tokio::time::sleep(wait).await;
            let call = Wire::Status {
                request_id: request_id.clone(),
            };
            match self.proposal_step(call).await {
                Ok(reply) => {
                    if let Outcome::Outcome { row: Some(row) } = reply.result
                        && row.id == id
                    {
                        return self.proposal_settled(&request_id, &row);
                    }
                }
                Err(Missing::Failed(_)) => break,
                Err(_) => {}
            }
        }
        let lost = tr_for(
            self.language,
            "uia_proposals.no_answer",
            "The answer is missing. The decision is not sent again. Check what became of it.",
        );
        // A lost selection still names the uncertain decision.
        self.proposals_page(
            check_page(self.language, lost, &request_id),
            json!({"request_id": request_id, "answered": false}),
        )
        .map_err(|_| format!("{lost} {}", status_command(&request_id)))
    }

    /// The page after an answer without an effect to a sent decision.
    async fn proposal_after(&mut self, id: &str, result: Outcome) -> Result<Report, String> {
        let done = self.declined_proposal(id, result).await;
        done.or_else(|missing| self.missing_proposal(missing, None))
    }

    fn proposal_review_over(&self, id: &str) -> Result<Report, String> {
        let language = self.language;
        let mut page = Page::saying(tr_for(
            language,
            "uia_proposals.review_over",
            "The time for this confirmation is over. Nothing was sent. Check the suggestion again.",
        ));
        page.options.push(show_option(language, id));
        page.options.push(list_option(language));
        self.proposals_page(page, json!({"changed": false}))
    }

    fn proposal_settled(&mut self, request_id: &str, row: &Row) -> Result<Report, String> {
        self.proposals.settle(request_id);
        self.proposals.forget(&row.id);
        self.proposals_page(
            result_page(self.language, row),
            json!({"request_id": request_id, "proposal": row}),
        )
    }

    /// Reads what became of a sent decision. It is never sent again.
    async fn proposal_status(&mut self, request_id: String) -> Result<Report, Missing> {
        let instance = self.selected()?.instance.key.clone();
        let sent = self
            .proposals
            .open
            .iter()
            .find(|open| open.request_id == request_id && open.instance == instance)
            .map(|open| (open.id.clone(), open.final_after));
        let asked = Instant::now();
        let call = Wire::Status {
            request_id: request_id.clone(),
        };
        let reply = self.proposal_step(call).await?;
        let Outcome::Outcome { row } = reply.result else {
            return Err(Missing::Unavailable);
        };
        if let Some(row) = row {
            return Ok(self.proposal_settled(&request_id, &row)?);
        }
        let known = Unknown::of(sent.as_ref().map(|(_, final_after)| *final_after), asked);
        if matches!(known, Unknown::Final)
            && let Some((id, _)) = &sent
        {
            self.proposals.settle(&request_id);
            self.proposals.forget(id);
        }
        Ok(self.proposals_page(
            unknown_page(self.language, &known, &request_id),
            json!({"request_id": request_id, "proposal": null}),
        )?)
    }
}

/// What it means that the host does not know a request.
enum Unknown {
    /// The decision may still arrive.
    Early,
    /// It arrives no more.
    Final,
    /// Another process sent it, so its time is not known here.
    Foreign,
}

impl Unknown {
    fn of(final_after: Option<Instant>, asked: Instant) -> Self {
        match final_after {
            Some(end) if asked >= end => Self::Final,
            Some(_) => Self::Early,
            None => Self::Foreign,
        }
    }
}

/// The message below which a suggestion stands: the reply to its source, or
/// the source itself. `None` means that the source is not on display.
fn anchor<'a>(messages: &'a [AssistantHistoryMessage], source: &ItemId) -> Option<&'a str> {
    let at = messages.iter().position(|message| message.id == *source)?;
    let reply = messages.get(at + 1).filter(|message| {
        message.role == AssistantHistoryRole::Assistant
            && !is_personal_interaction_item_id(&message.id)
    });
    reply
        .or_else(|| messages.get(at))
        .map(|message| message.id.as_str())
}

/// The ID of a message can repeat in another conversation.
fn below<'a>(
    rows: &'a [Row],
    messages: &'a [AssistantHistoryMessage],
    thread: Option<&'a AssistantThreadId>,
    id: &'a str,
) -> impl Iterator<Item = &'a Row> {
    rows.iter().filter(move |row| {
        row.source.thread.as_ref() == thread && anchor(messages, &row.source.message) == Some(id)
    })
}

fn message_rows(chat: &Chat, id: &str) -> Vec<OptionRow> {
    let state = &chat.proposals;
    let messages = chat.proposal_messages();
    below(&state.rows, messages, state.thread.as_ref(), id)
        .map(|row| {
            offer(
                label(chat.language, row),
                Action::Show { id: row.id.clone() },
            )
        })
        .collect()
}

fn label(language: UiLanguage, row: &Row) -> String {
    let summary = tui::summary(language, row);
    if row.state == Phase::Pending {
        return summary;
    }
    format!("{summary} · {}", tui::state(language, row.state))
}

fn is_job(body: &Body) -> bool {
    match body {
        Body::Execute { .. } => true,
        Body::Cancel {
            target: Some(target),
        } => target.kind == TargetKind::Work,
        _ => false,
    }
}

fn waits(row: &Row) -> bool {
    matches!(row.state, Phase::Pending | Phase::NeedsAnswer)
}

/// Whether the state of a suggestion allows this decision. The host decides
/// again.
fn fits(row: &Row, decision: Decision, now: Timestamp) -> bool {
    match decision {
        Decision::Confirm => row.confirmable(now),
        Decision::Dismiss => waits(row),
        Decision::Retract => row.state == Phase::Confirmed,
    }
}

/// What this device may do with one suggestion.
struct Access<'a> {
    writable: bool,
    /// Request ID of a decision without an answer.
    open: Option<&'a str>,
    /// Token of the page on display.
    review: &'a str,
}

fn changeable(row: &Row, access: &Access<'_>) -> bool {
    access.writable && access.open.is_none() && waits(row)
}

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::Proposals(action)),
        confirmation: None,
    }
}

fn list_option(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_proposals.all", "All open suggestions").into(),
        Action::Open,
    )
}

fn show_option(language: UiLanguage, id: &str) -> OptionRow {
    offer(
        tr_for(language, "uia_proposals.show", "Show this suggestion").into(),
        Action::Show { id: id.to_owned() },
    )
}

fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_proposals.read_only",
        "This device can only read suggestions.",
    )
}

fn unsettled(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_proposals.unsettled",
        "A decision on this suggestion has no final answer yet. Check it first.",
    )
}

#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

impl Page {
    fn saying(text: &str) -> Self {
        Self {
            text: vec![text.to_owned()],
            ..Self::default()
        }
    }

    fn look_up(&mut self, language: UiLanguage, request_id: &str) {
        self.options.push(offer(
            tr_for(language, "uia_proposals.check", "Check status").into(),
            Action::Status {
                request_id: request_id.to_owned(),
            },
        ));
        self.commands.push(status_command(request_id));
    }
}

/// The kind and the whole effect as one block.
fn exact(language: UiLanguage, row: &Row) -> String {
    let mut lines = vec![tui::kind(language, &row.body).to_owned()];
    lines.extend(tui::effect(language, &row.body));
    lines.join("\n")
}

fn state_lines(language: UiLanguage, row: &Row) -> Vec<String> {
    let mut lines = vec![tui::state(language, row.state).to_owned()];
    if row.state == Phase::Applied {
        lines.push(
            tr_for(
                language,
                "uia_proposals.applied_note",
                "This confirms only that the change was recorded, not its result.",
            )
            .into(),
        );
    }
    lines.extend(row.receipt.as_ref().map(|receipt| {
        tr_args_for(
            language,
            "uia_proposals.receipt",
            "Receipt: {target} · {time}",
            &[
                ("target", &tui::target(language, &receipt.target)),
                ("time", &tui::moment(receipt.recorded_at)),
            ],
        )
    }));
    lines
}

/// Everything about one suggestion and only the decisions that are possible
/// now. While a decision has no answer nothing else can be decided.
fn proposal_page(
    language: UiLanguage,
    mut page: Page,
    row: &Row,
    access: &Access<'_>,
    now: Timestamp,
) -> Page {
    page.text.push(exact(language, row));
    page.text.extend(state_lines(language, row));
    if let Some(question) = row.question {
        page.text.push(tui::question(language, question).into());
        page.text.extend(
            row.candidates
                .iter()
                .map(|target| format!("- {}", tui::target(language, target))),
        );
        page.text.push(
            tr_for(
                language,
                "uia_proposals.answer_hint",
                "Answer with a new message in the chat.",
            )
            .into(),
        );
    }
    if waits(row) {
        page.text.extend(
            row.block
                .map(|block| tui::block(language, block).to_owned()),
        );
        page.text.push(tr_args_for(
            language,
            "uia_proposals.valid_until",
            "The suggestion is valid until {time}.",
            &[("time", &tui::moment(row.expires_at))],
        ));
    }
    if let Some(request_id) = access.open {
        page.text.push(unsettled(language).into());
        page.look_up(language, request_id);
        return page;
    }
    if !access.writable {
        page.text.push(read_only(language).into());
        return page;
    }
    // An answer to an open question replaces it, a change does not.
    if row.state == Phase::Pending {
        page.text.push(
            tr_for(
                language,
                "uia_proposals.change_hint",
                "To change it, write it in the chat the way you want it, then dismiss this suggestion.",
            )
            .into(),
        );
    }
    for decision in [Decision::Confirm, Decision::Dismiss, Decision::Retract] {
        if !fits(row, decision, now) {
            continue;
        }
        page.options.push(offer(
            tui::decision(language, decision).into(),
            Action::Preview {
                id: row.id.clone(),
                expected: row.revision,
                decision,
                review: access.review.to_owned(),
            },
        ));
        page.commands
            .push(command(decision, &row.id, row.revision, access.review));
    }
    page
}

/// The exact effect and one deliberate confirmation of it.
fn preview_page(language: UiLanguage, row: &Row, confirmed: Confirmed) -> Page {
    let decision = confirmed.decision;
    let exact = format!(
        "{}\n\n{}",
        exact(language, row),
        tui::consequence(language, decision)
    );
    let mut page = Page::saying(&exact);
    page.commands.push(confirm_command(&confirmed));
    page.options.push(OptionRow {
        label: tui::decide_now(language, decision).into(),
        command: Command::Domain(Domain::Proposals(Action::Apply(Box::new(confirmed)))),
        confirmation: Some(exact),
    });
    page.options.push(show_option(language, &row.id));
    page
}

/// The answer to a decision. It offers no further decision.
fn result_page(language: UiLanguage, row: &Row) -> Page {
    let mut page = Page::saying(&exact(language, row));
    page.text.extend(state_lines(language, row));
    if matches!(
        row.state,
        Phase::Pending | Phase::NeedsAnswer | Phase::Confirmed | Phase::Started | Phase::Uncertain
    ) {
        page.options.push(show_option(language, &row.id));
    }
    page.options.push(list_option(language));
    page
}

/// A decision without an answer. Only its state can be read here.
fn check_page(language: UiLanguage, text: &str, request_id: &str) -> Page {
    let mut page = Page::saying(text);
    page.look_up(language, request_id);
    page
}

fn unknown_page(language: UiLanguage, known: &Unknown, request_id: &str) -> Page {
    let text = match known {
        Unknown::Final => {
            let mut page = Page::saying(tr_for(
                language,
                "uia_proposals.not_done",
                "The decision did not reach the host. Nothing was changed.",
            ));
            page.options.push(list_option(language));
            return page;
        }
        Unknown::Early => tr_for(
            language,
            "uia_proposals.not_received",
            "The host does not know this decision yet. Check again shortly.",
        ),
        Unknown::Foreign => tr_for(
            language,
            "uia_proposals.unknown_request",
            "The host has no record of this request. If you sent it less than 90 seconds ago, check again.",
        ),
    };
    check_page(language, text, request_id)
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn show_command(id: &str) -> String {
    format!("proposals show --id {}", quoted(id))
}

fn status_command(request_id: &str) -> String {
    format!("proposals status --request {}", quoted(request_id))
}

fn command(decision: Decision, id: &str, expected: u64, review: &str) -> String {
    let name = match decision {
        Decision::Confirm => "confirm",
        Decision::Dismiss => "dismiss",
        Decision::Retract => "withdraw",
    };
    format!(
        "proposals {name} --id {} --expected {expected} --review {}",
        quoted(id),
        quoted(review)
    )
}

fn confirm_command(confirmed: &Confirmed) -> String {
    format!(
        "{} --confirm {} --until {} --request {}",
        command(
            confirmed.decision,
            &confirmed.id,
            confirmed.expected,
            &confirmed.review
        ),
        quoted(&confirmed.approval),
        confirmed.until,
        quoted(&confirmed.request_id)
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;
    const TOKEN: &str = "page";

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn parsed(line: &str) -> TestResult<Action> {
        // The values contain no quoted quotes here, so this split is exact.
        let line = line.strip_prefix("proposals ").ok_or("command")?;
        let mut words = vec!["proposals".to_owned()];
        for (index, part) in line.split('\'').enumerate() {
            if index % 2 == 1 {
                words.push(part.to_owned());
            } else {
                words.extend(part.split_whitespace().map(str::to_owned));
            }
        }
        Ok(Shell::try_parse_from(words)?.arguments.action())
    }

    fn row(id: &str, state: &str) -> TestResult<Row> {
        let target = json!({"kind":"work", "id":"private-id", "label":"Garden"});
        let mut row = json!({
            "id":id, "revision":3,
            "source":{"message":"item-1", "digest":"b2".repeat(32)},
            "body":{"kind":"remind", "text":"Water the garden", "time_zone":"Europe/Berlin",
                "due_at":"2026-01-03T08:00:00Z"},
            "state":state, "candidates":[],
            "created_at":"2026-01-02T09:00:00Z", "expires_at":"2026-01-20T09:00:00Z",
        });
        if state == "needs_answer" {
            row["question"] = json!("target");
            row["candidates"] = json!([target]);
            row["body"] = json!({"kind":"cancel"});
        }
        if state == "applied" {
            row["receipt"] = json!({"target":target, "receipt":"c3".repeat(32),
                "recorded_at":"2026-01-02T10:00:00Z"});
        }
        Ok(serde_json::from_value(row)?)
    }

    fn now() -> TestResult<Timestamp> {
        Ok("2026-01-02T12:00:00Z".parse()?)
    }

    const WRITABLE: Access<'static> = Access {
        writable: true,
        open: None,
        review: TOKEN,
    };

    fn shown(row: &Row, access: &Access<'_>) -> TestResult<Page> {
        let now = now()?;
        Ok(proposal_page(LANGUAGE, Page::default(), row, access, now))
    }

    fn decisions(page: &Page) -> Vec<Decision> {
        let options = page.options.iter();
        options
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::Proposals(Action::Preview { decision, .. })) => {
                    Some(*decision)
                }
                Command::Domain(Domain::Proposals(Action::Apply(confirmed))) => {
                    Some(confirmed.decision)
                }
                _ => None,
            })
            .collect()
    }

    fn instance() -> TestResult<AssistantInstanceKey> {
        Ok(serde_json::from_value(json!({
            "scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1_u8; 32],
                "tenant":"t", "user_id":"owner"},
            "instance_id":"personal",
        }))?)
    }

    fn open(thread: Option<AssistantThreadId>) -> TestResult<Open> {
        Ok(Open {
            instance: instance()?,
            thread,
            request_id: "intent-1".into(),
            id: "a1".into(),
            final_after: Instant::now(),
        })
    }

    fn message(id: &str, role: AssistantHistoryRole) -> AssistantHistoryMessage {
        AssistantHistoryMessage {
            id: ItemId(id.into()),
            role,
            text: "x".into(),
            truncated: false,
        }
    }

    fn confirmed() -> TestResult<Confirmed> {
        Ok(Confirmed {
            request_id: request_id()?,
            id: "a1".into(),
            expected: 3,
            decision: Decision::Confirm,
            approval: "d4".repeat(32),
            until: "2026-01-02T12:01:30Z".parse()?,
            review: TOKEN.into(),
        })
    }

    #[test]
    fn a_suggestion_stands_below_the_reply_to_its_source() {
        use AssistantHistoryRole::{Assistant, User};
        let source = ItemId("item-1".into());
        let answered = [
            message("item-1", User),
            message("reply-1", Assistant),
            message("item-2", User),
        ];
        assert_eq!(anchor(&answered, &source), Some("reply-1"));
        assert_eq!(anchor(&answered[..1], &source), Some("item-1"));
        let unanswered = [message("item-1", User), message("item-2", User)];
        assert_eq!(anchor(&unanswered, &source), Some("item-1"));
        assert_eq!(anchor(&answered[1..], &source), None);
    }

    #[test]
    fn a_suggestion_never_stands_below_an_initiative() -> TestResult {
        use AssistantHistoryRole::{Assistant, User};
        let initiative = format!("uia-opening-v1-{}", "a".repeat(64));
        let messages = [message("item-1", User), message(&initiative, Assistant)];
        assert!(is_personal_interaction_item_id(&messages[1].id));
        assert_eq!(anchor(&messages, &ItemId("item-1".into())), Some("item-1"));
        let rows = [row("a1", "pending")?];
        assert_eq!(below(&rows, &messages, None, "item-1").count(), 1);
        assert_eq!(below(&rows, &messages, None, &initiative).count(), 0);
        Ok(())
    }

    #[test]
    fn a_suggestion_stands_only_in_its_own_conversation() -> TestResult {
        let messages = [message("item-1", AssistantHistoryRole::User)];
        let (house, trip) = (
            AssistantThreadId::parse("house")?,
            AssistantThreadId::parse("trip")?,
        );
        let mut named = row("b2", "pending")?;
        named.source.thread = Some(house.clone());
        let rows = [row("a1", "pending")?, named];
        let found = |thread| -> Vec<&str> {
            below(&rows, &messages, thread, "item-1")
                .map(|row| row.id.as_str())
                .collect()
        };
        assert_eq!(found(None), ["a1"]);
        assert_eq!(found(Some(&house)), ["b2"]);
        assert!(found(Some(&trip)).is_empty());
        Ok(())
    }

    #[test]
    fn only_a_project_and_an_unreadable_id_have_no_suggestions() -> TestResult {
        let read = |id: &str| -> TestResult<Result<Option<AssistantThreadId>, String>> {
            Ok(conversation(Some(&ThreadId::try_from_str(id)?)))
        };
        assert_eq!(conversation(None), Ok(None));
        assert_eq!(read("house")?, Ok(Some(AssistantThreadId::parse("house")?)));
        // Neither of them ever means the main conversation.
        assert!(read(&format!("project-{}", "a".repeat(64)))?.is_err());
        assert!(read("two words")?.is_err());
        Ok(())
    }

    #[test]
    fn another_conversation_starts_with_no_rows() -> TestResult {
        let house = Some(AssistantThreadId::parse("house")?);
        let mut state = State {
            offered: Some(true),
            writable: true,
            partial: true,
            older: true,
            thread: None,
            rows: vec![row("a1", "pending")?],
            open: vec![open(None)?],
        };
        state.enter(None);
        assert!(state.partial && state.rows.len() == 1);
        assert!(state.find_open(&instance()?, "a1").is_some());
        state.enter(house.clone());
        assert!(state.rows.is_empty() && !state.partial && state.thread == house);
        assert!(state.offered == Some(true) && state.writable && state.older);
        // The open decision stays, but only its own conversation names it.
        assert_eq!(state.open.len(), 1);
        assert!(state.find_open(&instance()?, "a1").is_none());
        state.open.push(open(house)?);
        assert!(state.find_open(&instance()?, "a1").is_some());
        assert_eq!(state.open_here(&instance()?).count(), 1);
        state.enter(None);
        assert!(state.find_open(&instance()?, "a1").is_some());
        Ok(())
    }

    #[test]
    fn both_forms_of_the_list_ask_for_the_same_page() -> TestResult {
        let house = Some(AssistantThreadId::parse("house")?);
        assert!(matches!(
            listing(true, house.clone(), 16, Some(7)),
            Wire::ListAll { thread, include_closed: false, offset: 16, expected: Some(7) }
                if thread == house
        ));
        assert!(matches!(
            listing(false, house.clone(), 16, Some(7)),
            Wire::List { thread, include_closed: false, offset: 16, expected: Some(7) }
                if thread == house
        ));
        assert!(matches!(
            listing(true, None, 0, None),
            Wire::ListAll {
                thread: None,
                offset: 0,
                expected: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_page_offers_only_the_decisions_of_its_state() -> TestResult {
        use Decision::{Confirm, Dismiss, Retract};
        let cases: [(&str, &[Decision]); 6] = [
            ("pending", &[Confirm, Dismiss]),
            ("needs_answer", &[Dismiss]),
            ("confirmed", &[Retract]),
            ("started", &[]),
            ("applied", &[]),
            ("uncertain", &[]),
        ];
        for (state, offered) in cases {
            let row = row("a1", state)?;
            let page = shown(&row, &WRITABLE)?;
            assert_eq!(decisions(&page), offered, "{state}");
            assert_eq!(page.commands.len(), offered.len(), "{state}");
            assert!(!page.text.join("\n").contains("private-id"), "{state}");
        }
        let mut blocked = row("a1", "pending")?;
        blocked.block = Some(harw_protocol::uia::AssistantIntentBlock::NotEnrolled);
        let page = shown(&blocked, &WRITABLE)?;
        assert_eq!(decisions(&page), [Dismiss]);
        assert!(
            page.text
                .iter()
                .any(|line| line.contains("harw uia capabilities"))
        );
        Ok(())
    }

    #[test]
    fn a_reader_and_an_open_decision_get_no_decision() -> TestResult {
        let row = row("a1", "pending")?;
        let reader = shown(
            &row,
            &Access {
                writable: false,
                ..WRITABLE
            },
        )?;
        assert!(reader.options.is_empty() && reader.commands.is_empty());
        assert!(reader.text.iter().any(|line| line.contains("only read")));

        let open = shown(
            &row,
            &Access {
                open: Some("intent-1"),
                ..WRITABLE
            },
        )?;
        assert!(decisions(&open).is_empty());
        assert_eq!(open.commands, ["proposals status --request 'intent-1'"]);
        Ok(())
    }

    #[test]
    fn a_page_shows_the_time_in_its_zone_and_an_open_question() -> TestResult {
        let page = shown(&row("a1", "pending")?, &WRITABLE)?.text.join("\n");
        assert!(page.contains("2026-01-03 09:00 Europe/Berlin"));
        assert!(page.contains("then dismiss this suggestion"));
        let page = shown(&row("a1", "needs_answer")?, &WRITABLE)?;
        let text = page.text.join("\n");
        assert!(text.contains("Target: still open") && text.contains("- Job · Garden"));
        assert!(text.contains("Answer with a new message"));
        Ok(())
    }

    #[test]
    fn a_recorded_change_is_not_called_finished() -> TestResult {
        let page = result_page(LANGUAGE, &row("a1", "applied")?);
        let text = page.text.join("\n");
        assert!(text.contains("not its result") && text.contains("Receipt: Job · Garden"));
        assert!(decisions(&page).is_empty());
        Ok(())
    }

    #[test]
    fn a_missing_answer_offers_only_a_look_at_the_decision() {
        let now = Instant::now();
        let lost = check_page(LANGUAGE, "lost", "intent-1");
        let early = Unknown::of(Some(now + LEASE), now);
        let foreign = Unknown::of(None, now);
        assert!(matches!(early, Unknown::Early) && matches!(foreign, Unknown::Foreign));
        for page in [
            lost,
            unknown_page(LANGUAGE, &early, "intent-1"),
            unknown_page(LANGUAGE, &foreign, "intent-1"),
        ] {
            assert_eq!(page.options.len(), 1);
            assert!(matches!(
                &page.options[0].command,
                Command::Domain(Domain::Proposals(Action::Status { request_id }))
                    if request_id == "intent-1"
            ));
            assert_eq!(page.commands, ["proposals status --request 'intent-1'"]);
        }
        let last = Unknown::of(Some(now), now);
        assert!(matches!(last, Unknown::Final));
        let page = unknown_page(LANGUAGE, &last, "intent-1");
        assert!(page.text[0].contains("Nothing was changed") && page.commands.is_empty());
        assert!(decisions(&page).is_empty());
    }

    #[test]
    fn a_retired_selection_keeps_only_open_decisions() -> TestResult {
        let instance = instance()?;
        let mut state = State {
            offered: Some(true),
            writable: true,
            partial: true,
            older: true,
            thread: None,
            rows: vec![row("a1", "pending")?],
            open: vec![open(None)?],
        };
        state.retire();
        assert!(state.offered.is_none() && !state.writable && !state.partial && !state.older);
        assert!(state.rows.is_empty() && state.find_open(&instance, "a1").is_some());
        state.settle("intent-2");
        assert_eq!(state.open.len(), 1);
        state.settle("intent-1");
        assert!(state.open.is_empty());
        Ok(())
    }

    #[test]
    fn a_command_without_all_values_only_previews() -> TestResult {
        let line = command(Decision::Dismiss, "a1", 3, TOKEN);
        assert!(matches!(
            parsed(&line)?,
            Action::Preview { id, expected: 3, decision: Decision::Dismiss, review }
                if id == "a1" && review == TOKEN
        ));
        for part in [
            "--confirm x",
            "--until 2026-01-02T12:01:30Z",
            "--request x",
            "--confirm x --request x",
        ] {
            assert!(parsed(&format!("{line} {part}")).is_err(), "{part}");
        }
        assert!(matches!(parsed("proposals list")?, Action::Open));
        assert!(matches!(
            parsed(&show_command("a1"))?,
            Action::Show { id } if id == "a1"
        ));
        assert!(matches!(
            parsed(&status_command("intent-1"))?,
            Action::Status { request_id } if request_id == "intent-1"
        ));
        Ok(())
    }

    #[test]
    fn the_printed_command_is_exactly_the_previewed_decision() -> TestResult {
        for decision in [Decision::Confirm, Decision::Dismiss, Decision::Retract] {
            let expected = Confirmed {
                decision,
                ..confirmed()?
            };
            let page = preview_page(LANGUAGE, &row("a1", "pending")?, expected.clone());
            assert_eq!(decisions(&page), [decision]);
            let question = page.options[0].confirmation.as_deref().ok_or("question")?;
            assert!(question.contains("Water the garden"));
            assert_eq!(page.commands.len(), 1);
            let Action::Apply(found) = parsed(&page.commands[0])? else {
                return Err("not a decision".into());
            };
            assert!(
                found.request_id == expected.request_id
                    && found.id == expected.id
                    && found.expected == expected.expected
                    && found.decision == expected.decision
                    && found.approval == expected.approval
                    && found.until == expected.until
                    && found.review == expected.review
            );
        }
        Ok(())
    }
}
