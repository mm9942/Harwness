//! Starting, stopping, pausing, resuming and instructing a job. The host
//! decides about every right and every job. A change is sent once. After a
//! missing answer only its receipt is read.

use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_WORK_PAGE, AssistantHistoryMessage, AssistantHistoryRole, AssistantInstanceKey,
    AssistantThreadId, AssistantWorkChange as Change, AssistantWorkControlAction as Wire,
    AssistantWorkControlReply as Reply, AssistantWorkControlRequest as Request,
    AssistantWorkControlResult as Outcome, AssistantWorkControlTarget as Target,
    AssistantWorkFilter as Filter, AssistantWorkKind as Kind,
    AssistantWorkListAction as ListAction, AssistantWorkListResult as Listed,
    AssistantWorkOperation as Operation, AssistantWorkOutcome as Done,
    AssistantWorkReceipt as Receipt, AssistantWorkRights as Rights, AssistantWorkRow as Row,
};
use harw_tui::{
    hosted::personal::{
        NoteEditor,
        slots::{
            Domain,
            work_control::{Action, TextInput, title},
            work_list as jobs,
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::{ContentDigest, ItemId};
use harwness_sdk::{RemoteCallErrorKind, SdkError, ThreadId};
use jiff::Timestamp;
use serde_json::json;
use zeroize::Zeroizing;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, history::page_size,
    optional, projection_deadline, selection_review,
};
use super::{Handled, Slot, learning_control::shortened};

/// Growing pauses while a stop or pause is only requested. A later look is
/// up to the owner.
const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// The probe precedes other commands, so it must not hold them up for long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_INTERVAL: Duration = Duration::from_secs(300);
/// Pages of a named conversation that are searched for one message at most.
const MAX_PAGES: usize = 64;

/// Hidden as soon as the host has refused every right. Before that the menu
/// entry is only a candidate.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| {
        chat.enrolled_owner_candidate() && chat.work_control.rights != Some(Rights::default())
    },
    menu: true,
    message: start_row,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.work_control(action))
}

/// What this session knows about the control of work.
#[derive(Default)]
pub(in super::super) struct State {
    /// Rights from the last answer to the current selection.
    rights: Option<Rights>,
    /// Last probe, answered or not.
    asked: Option<Instant>,
    /// The last sent change without a final answer.
    open: Option<Open>,
}

struct Open {
    instance: AssistantInstanceKey,
    request_id: String,
}

impl State {
    /// The rights end with the selection. An open request stays readable.
    pub(in super::super) fn retire(&mut self) {
        self.rights = None;
        self.asked = None;
    }

    fn settle(&mut self, request_id: &str) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.request_id == request_id)
        {
            self.open = None;
        }
    }
}

/// Startet, beendet, pausiert und steuert Aufträge nach Vorschau.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Step,
}

#[derive(Debug, Subcommand)]
enum Step {
    /// Listet laufende und wartende Aufträge.
    List,
    /// Zeigt einen Auftrag und was dieses Gerät mit ihm tun darf.
    Show {
        #[arg(long, value_name = "HANDLE")]
        work: String,
    },
    /// Startet einen Auftrag aus einer eigenen Nachricht. Ohne --objective
    /// werden nur Nachricht und Arbeitsbereiche gezeigt.
    Start {
        /// Kennung der eigenen Nachricht aus „history“.
        #[arg(long, value_name = "MESSAGE")]
        item: String,
        /// Prüfsumme der gezeigten Nachricht.
        #[arg(long, requires = "objective")]
        digest: Option<ContentDigest>,
        /// Höchstens 4096 Bytes.
        #[arg(long, requires_all = ["digest", "review"])]
        objective: Option<String>,
        /// Vom Host angebotener Arbeitsbereich.
        #[arg(long, requires = "objective")]
        workspace: Option<String>,
        /// Prüfwert der gezeigten Seite.
        #[arg(long, requires = "objective")]
        review: Option<String>,
        #[command(flatten)]
        confirmation: Confirmation,
    },
    /// Beendet einen Auftrag endgültig.
    Stop(Selected),
    /// Hält einen Auftrag am nächsten sicheren Punkt an.
    Pause(Selected),
    /// Setzt einen selbst pausierten Auftrag fort.
    Resume(Selected),
    /// Gibt einem Auftrag eine Anweisung für den nächsten Schritt.
    Tell {
        #[command(flatten)]
        selected: Selected,
        /// Höchstens 4096 Bytes.
        #[arg(long)]
        text: String,
    },
    /// Liest, was aus einer gesendeten Änderung wurde. Sendet nichts erneut.
    Receipt {
        #[arg(long, value_name = "ID")]
        request: String,
    },
}

#[derive(Debug, Args)]
struct Selected {
    #[arg(long, value_name = "HANDLE")]
    work: String,
    /// Revision des gezeigten Auftrags.
    #[arg(long)]
    expected: u64,
    /// Versuch des gezeigten Auftrags, 0 vor dem ersten.
    #[arg(long)]
    lease: u64,
    /// Prüfwert der gezeigten Seite.
    #[arg(long)]
    review: String,
    #[command(flatten)]
    confirmation: Confirmation,
}

// Only all three values of the unchanged preview send the change. A doc comment
// here would replace the help of the commands that use it.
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

impl Confirmation {
    fn action(self, change: Change, review: String) -> Action {
        match (self.confirm, self.until, self.request) {
            (Some(approval), Some(until), Some(request_id)) => Action::Apply {
                request_id,
                change,
                approval,
                until,
                review,
            },
            _ => Action::Preview { change, review },
        }
    }
}

impl Selected {
    fn action(self, change: impl FnOnce(String, u64, u64) -> Change) -> Action {
        self.confirmation
            .action(change(self.work, self.expected, self.lease), self.review)
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Step::List => Action::Open,
            Step::Show { work } => Action::Inspect { work },
            Step::Start {
                item,
                digest: Some(source_digest),
                objective: Some(objective),
                workspace,
                review: Some(review),
                confirmation,
            } => {
                let source = ItemId::try_from_str(item).map_err(|_| CHANGED)?;
                confirmation.action(
                    Change::Admit {
                        source,
                        source_digest,
                        thread: None,
                        objective,
                        workspace,
                    },
                    review,
                )
            }
            // A confirmation without the reviewed task is never dropped.
            Step::Start { confirmation, .. } if confirmation.confirm.is_some() => {
                return Err(CHANGED.into());
            }
            Step::Start { item, .. } => Action::Start { item },
            Step::Stop(selected) => selected.action(|work, expected, lease_epoch| Change::Cancel {
                work,
                expected,
                lease_epoch,
            }),
            Step::Pause(selected) => selected.action(|work, expected, lease_epoch| Change::Pause {
                work,
                expected,
                lease_epoch,
            }),
            Step::Resume(selected) => {
                selected.action(|work, expected, lease_epoch| Change::Resume {
                    work,
                    expected,
                    lease_epoch,
                })
            }
            Step::Tell { selected, text } => {
                selected.action(|work, expected, lease_epoch| Change::Steer {
                    work,
                    expected,
                    lease_epoch,
                    text,
                })
            }
            Step::Receipt { request } => Action::Receipt {
                request_id: request,
            },
        })
    }
}

/// A new name for one change. It is shown before the change is sent, so a
/// missing answer never loses it.
fn request_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| CHANGED)?;
    Ok(format!("work-{:032x}", u128::from_be_bytes(bytes)))
}

/// Why one answer is missing. Only a busy host has certainly done nothing,
/// and that only for a request that writes nothing.
enum Missing {
    Busy,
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

/// One own message, read again in full, and its checksum.
struct Message {
    id: ItemId,
    text: Zeroizing<String>,
    digest: ContentDigest,
    /// The conversation it was read from. `None` is the main one.
    thread: Option<AssistantThreadId>,
}

/// The conversation on display. `None` is the main one. An unreadable ID is an
/// error and never means the main one.
pub(super) fn conversation(chat: &Chat) -> Result<Option<AssistantThreadId>, String> {
    let slot = chat.store.state().current()?;
    slot.thread
        .as_ref()
        .map(|thread| AssistantThreadId::parse(thread.as_str()).map_err(|_| CHANGED.to_owned()))
        .transpose()
}

/// A project keeps its own memory. Nothing starts or is learned from there.
pub(super) fn in_project(thread: Option<&AssistantThreadId>) -> bool {
    thread.is_some_and(|thread| thread.project_part().is_some())
}

/// New work starts only from the conversation on display. Every other change
/// concerns a job of the assistant.
fn starts_from(change: &Change, shown: Option<&AssistantThreadId>) -> bool {
    match change {
        Change::Admit { thread, .. } => {
            !in_project(shown) && thread.as_deref() == shown.map(AssistantThreadId::as_str)
        }
        _ => true,
    }
}

/// A single command always means the main conversation.
const fn has_command(change: &Change) -> bool {
    !matches!(
        change,
        Change::Admit {
            thread: Some(_),
            ..
        }
    )
}

fn displayed(chat: &Chat) -> &[AssistantHistoryMessage] {
    if chat.thread().is_some() {
        let page = chat.threads.page.as_ref();
        return page.map_or(&[], |page| page.messages.as_slice());
    }
    chat.history.as_ref().map_or(&[], |visit| visit.latest())
}

/// The own and completely visible messages, newest first.
fn startable(
    messages: &[AssistantHistoryMessage],
) -> impl Iterator<Item = &AssistantHistoryMessage> {
    messages
        .iter()
        .rev()
        .filter(|message| message.role == AssistantHistoryRole::User && !message.truncated)
}

impl Chat {
    /// Learns the rights of the current selection, at most once per interval. A
    /// host without this function only keeps it hidden.
    pub(in super::super) async fn probe_work_control(&mut self) -> Result<(), String> {
        if !self.enrolled_owner_candidate()
            || self
                .work_control
                .asked
                .is_some_and(|asked| asked.elapsed() < PROBE_INTERVAL)
        {
            return Ok(());
        }
        self.work_control.asked = Some(Instant::now());
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?.min(start + PROBE_TIMEOUT);
        let call = self.client.work_control_if_current(
            &self.selection,
            grant,
            Wire::Inspect { work: None },
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(reply) => optional(reply)?,
            Err(_) => None,
        };
        self.verify().await?;
        self.work_control.rights = Some(match reply {
            Some(reply) => {
                self.require_grant(reply.grant_revision)?;
                reply.rights
            }
            None => Rights::default(),
        });
        Ok(())
    }

    async fn control(&mut self, action: Wire) -> Result<Reply, Missing> {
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
        let call = self.client.work_control_if_current(
            &self.selection,
            grant,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Busy))) => {
                return Err(Missing::Busy);
            }
            _ => return Err(UNAVAILABLE.into()),
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| CHANGED)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(deadline.min(until));
        self.work_control.rights = Some(reply.rights);
        Ok(reply)
    }

    /// Binds a page and its options to the exact selection, grant and
    /// conversation.
    fn work_token(&self) -> Result<String, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let token = (
            "harw.cli.personal.work-control.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            grant,
        );
        match conversation(self)? {
            // The digest of the main conversation stays as it is.
            None => digest(&token),
            Some(thread) => digest(&(token, thread)),
        }
    }

    fn starts_here(&self, change: &Change) -> Result<(), String> {
        if starts_from(change, conversation(self)?.as_ref()) {
            Ok(())
        } else {
            Err(CHANGED.into())
        }
    }

    async fn work_control(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let again = action.clone();
        let done = match action {
            Action::Open => self.choose_work(None).await,
            Action::Page { state, after } => self.choose_work(Some((state, after))).await,
            Action::Inspect { work } => self.show_work(work).await,
            Action::Start { item } => self.prepare_work(&item).await,
            Action::Preview { change, review } => self.review_work(change, &review).await,
            Action::Apply {
                request_id,
                change,
                approval,
                until,
                review,
            } => {
                if self.work_token()? != review {
                    return Err(CHANGED.into());
                }
                self.starts_here(&change)?;
                let wire = Wire::Apply {
                    request_id: request_id.clone(),
                    change,
                    review: approval,
                    review_until: until,
                };
                return self.send_work(request_id, wire).await;
            }
            Action::Receipt { request_id } => {
                let reply = self.follow_request(&request_id, None, false).await;
                return self.request_report(&request_id, reply);
            }
        };
        match done {
            Ok(report) => Ok(report),
            // Every action that gets here only reads, so it may be repeated.
            Err(Missing::Busy) => {
                let language = self.language;
                let mut report = self.report(title(language), json!({"busy": true}))?;
                report.view.rows.push(
                    tr_for(
                        language,
                        "uia_work_control.busy",
                        "The host is still busy. Nothing was changed. Try again.",
                    )
                    .into(),
                );
                report.view.options.push(offer(
                    tr_for(language, "uia_work_control.try_again", "Try again").into(),
                    again,
                ));
                report.view.options.push(list_option(language));
                Ok(report)
            }
            Err(Missing::Failed(reason)) => Err(reason),
        }
    }

    /// Running and waiting jobs to choose from. The list may be missing while
    /// the rights are known.
    async fn choose_work(&mut self, from: Option<(Filter, String)>) -> Result<Report, Missing> {
        let reply = self.control(Wire::Inspect { work: None }).await?;
        let language = self.language;
        let mut page = Page::default();
        if let Some(open) = &self.work_control.open
            && open.instance == self.selected()?.instance.key
        {
            page.text.push(
                tr_for(
                    language,
                    "uia_work_control.open_request",
                    "Your last request is not confirmed yet.",
                )
                .into(),
            );
            page.look_up(language, &open.request_id);
        }
        let rights = reply.rights;
        if rights.admit {
            let thread = conversation(self)?;
            page.starts(language, thread.as_ref(), displayed(self));
        }
        if rights == Rights::default() {
            page.text.push(refused(language).into());
        }
        let mut found = Vec::new();
        if rights.cancel || rights.steer {
            let pages = match from {
                Some((state, after)) => vec![(state, Some(after))],
                None => vec![(Filter::Running, None), (Filter::Waiting, None)],
            };
            for (state, after) in pages {
                match self.jobs_page(state, after).await? {
                    Some(listed) => {
                        page.jobs(language, state, &listed);
                        found.push(listed);
                    }
                    None => {
                        page.text.push(
                            tr_for(
                                language,
                                "uia_work_list.unavailable",
                                "The job list is not available right now.",
                            )
                            .into(),
                        );
                        break;
                    }
                }
            }
        }
        page.options.push(list_option(language));
        Ok(self.work_page(page, &reply, json!({"jobs": found}))?)
    }

    async fn jobs_page(
        &self,
        state: Filter,
        after: Option<String>,
    ) -> Result<Option<Listed>, String> {
        if self.require(Capability::ObserveActivity).is_err() {
            return Ok(None);
        }
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        self.verify().await?;
        let action = ListAction::Page {
            state: Some(state),
            after,
            limit: ASSISTANT_WORK_PAGE,
        };
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.work_list(&self.selection, grant, action);
        let Ok(reply) = tokio::time::timeout_at(deadline.into(), call).await else {
            return Ok(None);
        };
        let Some(reply) = optional(reply)? else {
            return Ok(None);
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        Ok(Some(reply.result))
    }

    async fn show_work(&mut self, work: String) -> Result<Report, Missing> {
        let reply = self.control(Wire::Inspect { work: Some(work) }).await?;
        let review = self.work_token()?;
        let page = match &reply.result {
            Outcome::View {
                target: Some(target),
                ..
            } => target_page(self.language, target, reply.rights, &review),
            Outcome::Protected => Page {
                text: vec![refused(self.language).into()],
                ..Page::default()
            },
            _ => return Err(CHANGED.into()),
        };
        Ok(self.work_page(page.back(self.language), &reply, json!({"review": review}))?)
    }

    /// Re-open this exact message under a fresh history carrier. A part, a
    /// shortened text or a text of the assistant never starts work.
    async fn own_message(&mut self, item: &str) -> Result<Message, String> {
        if item.is_empty() || item.len() > 128 {
            return Err(CHANGED.into());
        }
        match conversation(self)? {
            Some(thread) if in_project(Some(&thread)) => return Err(CHANGED.into()),
            Some(thread) => return self.own_thread_message(thread, item).await,
            None => {}
        }
        drop(self.history(None, Some(item), None).await?);
        let visit = self.history.take().ok_or(CHANGED)?;
        let [message] = visit.latest() else {
            return Err(CHANGED.into());
        };
        if message.id.as_str() != item
            || message.role != AssistantHistoryRole::User
            || message.truncated
            || !visit.complete_item()
        {
            return Err(CHANGED.into());
        }
        Ok(Message {
            id: message.id.clone(),
            text: Zeroizing::new(message.text.clone()),
            digest: ContentDigest::of(message.text.as_bytes()),
            thread: None,
        })
    }

    /// The same in a named conversation. It is searched only there, on one
    /// fresh visit from the newest page on.
    async fn own_thread_message(
        &self,
        thread: AssistantThreadId,
        item: &str,
    ) -> Result<Message, String> {
        let id = ThreadId::try_from_str(thread.as_str()).map_err(|_| CHANGED)?;
        let limit = page_size()?;
        self.verify().await?;
        let mut visit = self
            .client
            .open_conversation_v2(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            self.verify().await?;
            let mut page = visit
                .page(Some(&id), cursor.as_ref(), limit)
                .await
                .map_err(|_| UNAVAILABLE)?;
            self.verify().await?;
            if page.messages.len() != page.continuations.len() {
                return Err(CHANGED.into());
            }
            let found = page
                .messages
                .iter()
                .position(|message| message.id.as_str() == item);
            if let Some(at) = found {
                let message = page.messages.swap_remove(at);
                if message.role != AssistantHistoryRole::User
                    || message.truncated
                    || page.continuations[at].is_some()
                {
                    return Err(CHANGED.into());
                }
                return Ok(Message {
                    id: message.id,
                    digest: ContentDigest::of(message.text.as_bytes()),
                    text: Zeroizing::new(message.text),
                    thread: Some(thread),
                });
            }
            cursor = Some(page.next.ok_or(CHANGED)?);
        }
        Err(CHANGED.into())
    }

    async fn prepare_work(&mut self, item: &str) -> Result<Report, Missing> {
        if in_project(conversation(self)?.as_ref()) {
            let reply = self.control(Wire::Inspect { work: None }).await?;
            let page = Page {
                text: vec![project(self.language).into()],
                ..Page::default()
            };
            return Ok(self.work_page(page.back(self.language), &reply, json!({}))?);
        }
        let message = self.own_message(item).await?;
        let reply = self.control(Wire::Inspect { work: None }).await?;
        let Outcome::View { workspaces, .. } = &reply.result else {
            return Err(CHANGED.into());
        };
        let review = self.work_token()?;
        let page = start_page(self.language, &message, reply.rights, workspaces, &review);
        let data = json!({
            "review": review, "source": message.id, "source_digest": message.digest,
        });
        Ok(self.work_page(page.back(self.language), &reply, data)?)
    }

    async fn review_work(&mut self, change: Change, review: &str) -> Result<Report, Missing> {
        if self.work_token()? != review {
            return Err(CHANGED.into());
        }
        self.starts_here(&change)?;
        if let Change::Admit {
            source,
            source_digest,
            ..
        } = &change
        {
            let message = self.own_message(source.as_str()).await?;
            if message.digest != *source_digest {
                return Err(CHANGED.into());
            }
        }
        let reply = self
            .control(Wire::Preview {
                change: change.clone(),
            })
            .await?;
        let mut data = json!({"review": review});
        let page = match &reply.result {
            Outcome::Review {
                review: approval,
                review_until,
                target,
                workspace,
            } => {
                let request_id = request_id()?;
                data["request_id"] = json!(request_id);
                let subject = Subject {
                    target: target.as_deref(),
                    workspace: workspace.as_deref(),
                };
                preview_page(
                    self.language,
                    &subject,
                    Action::Apply {
                        request_id,
                        change,
                        approval: approval.clone(),
                        until: *review_until,
                        review: review.to_owned(),
                    },
                )
                .ok_or(CHANGED)?
            }
            Outcome::Conflict => unchanged_page(self.language, true, &change),
            Outcome::Protected => unchanged_page(self.language, false, &change),
            _ => return Err(CHANGED.into()),
        };
        Ok(self.work_page(page.back(self.language), &reply, data)?)
    }

    /// Sends the change exactly once. Without an answer only the receipt is
    /// asked for.
    async fn send_work(&mut self, request_id: String, wire: Wire) -> Result<Report, String> {
        let Wire::Apply { change, .. } = &wire else {
            return Err(CHANGED.into());
        };
        let change = change.clone();
        self.work_control.open = Some(Open {
            instance: self.selected()?.instance.key.clone(),
            request_id: request_id.clone(),
        });
        let first = self.control(wire).await.ok();
        if let Some(reply) = &first
            && matches!(reply.result, Outcome::Conflict | Outcome::Protected)
        {
            self.work_control.settle(&request_id);
            let conflict = matches!(reply.result, Outcome::Conflict);
            let page = unchanged_page(self.language, conflict, &change).back(self.language);
            return self.work_page(page, reply, json!({"request_id": request_id}));
        }
        let reply = self.follow_request(&request_id, first, true).await;
        self.request_report(&request_id, reply)
    }

    /// Reads the receipt until the outcome is known or the short waiting time
    /// is over. A host that is still at work answers that it is busy. Right
    /// after sending, a missing receipt may only be a late one.
    async fn follow_request(
        &mut self,
        request_id: &str,
        first: Option<Reply>,
        sent: bool,
    ) -> Option<Reply> {
        let mut last = first;
        for wait in std::iter::once(None).chain(WAITS.map(Some)) {
            match last.as_ref().map(|reply| &reply.result) {
                Some(Outcome::Receipt { receipt }) if receipt.outcome != Done::Requested => break,
                Some(Outcome::NoReceipt) if !sent => break,
                // An answer that the job was only asked needs a pause first.
                Some(_) if wait.is_none() => continue,
                _ => {}
            }
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
            match self
                .control(Wire::Receipt {
                    request_id: request_id.to_owned(),
                })
                .await
            {
                Ok(reply) => last = Some(reply),
                Err(Missing::Busy) => {}
                Err(Missing::Failed(_)) => break,
            }
        }
        last
    }

    fn request_report(&mut self, request_id: &str, reply: Option<Reply>) -> Result<Report, String> {
        let language = self.language;
        let Some(reply) = reply else {
            // A lost selection still names the uncertain change.
            let lost = tr_for(
                language,
                "uia_work_control.lost",
                "The answer is missing. The change is not sent again. Check what became of it.",
            );
            let mut report = self
                .report(
                    title(language),
                    json!({"request_id": request_id, "answered": false}),
                )
                .map_err(|_| format!("{lost} work receipt --request {}", quoted(request_id)))?;
            report.view.rows.push(lost.into());
            let mut page = Page::default();
            page.look_up(language, request_id);
            page = page.back(language);
            report.view.options.extend(page.options);
            report.cli_notes.extend(page.commands);
            return Ok(report);
        };
        let page = match &reply.result {
            Outcome::Receipt { receipt } => {
                if receipt.outcome != Done::Requested {
                    self.work_control.settle(request_id);
                }
                receipt_page(language, receipt)
            }
            Outcome::NoReceipt => {
                self.work_control.settle(request_id);
                Page {
                    text: vec![
                        tr_for(
                            language,
                            "uia_work_control.no_receipt",
                            "The host has no record of this request. Nothing was done.",
                        )
                        .into(),
                    ],
                    ..Page::default()
                }
            }
            _ => return Err(CHANGED.into()),
        };
        self.work_page(
            page.back(language),
            &reply,
            json!({"request_id": request_id}),
        )
    }

    fn work_page(
        &self,
        page: Page,
        reply: &Reply,
        mut data: serde_json::Value,
    ) -> Result<Report, String> {
        data["rights"] = json!(reply.rights);
        data["grant_revision"] = json!(reply.grant_revision);
        data["checked_at"] = json!(reply.checked_at);
        data["expires_at"] = json!(reply.expires_at);
        data["result"] = json!(reply.result);
        let mut report = self.report(title(self.language), data)?;
        report.view.rows.extend(page.text);
        report.view.options.extend(page.options);
        report.cli_notes.extend(page.commands);
        Ok(report)
    }
}

/// Only an own and completely visible message can start work, and only after
/// the host has reported that right.
fn start_row(chat: &Chat, id: &str) -> Vec<OptionRow> {
    if !chat.work_control.rights.is_some_and(|rights| rights.admit) {
        return Vec::new();
    }
    let possible = conversation(chat).is_ok_and(|thread| !in_project(thread.as_ref()));
    if !possible || !startable(displayed(chat)).any(|message| message.id.as_str() == id) {
        return Vec::new();
    }
    vec![offer(
        tr_for(
            chat.language,
            "uia_work_control.start_message",
            "Start a job from this message",
        )
        .into(),
        Action::Start {
            item: id.to_owned(),
        },
    )]
}

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::WorkControl(action)),
        confirmation: None,
    }
}

fn list_option(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(
            language,
            "uia_work_control.list",
            "Running and waiting jobs",
        )
        .into(),
        Action::Open,
    )
}

fn refused(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_work_control.refused",
        "This device may not start, stop or steer jobs.",
    )
}

fn project(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_work_control.project",
        "No job can be started from the conversation of a project with its own memory. Open another conversation for that.",
    )
}

/// One answer as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

impl Page {
    fn back(mut self, language: UiLanguage) -> Self {
        self.options.push(list_option(language));
        self
    }

    /// How new work starts in this conversation. The messages of a named one
    /// carry no option of their own in the chat, so they are offered here.
    fn starts(
        &mut self,
        language: UiLanguage,
        thread: Option<&AssistantThreadId>,
        messages: &[AssistantHistoryMessage],
    ) {
        if in_project(thread) {
            self.text.push(project(language).into());
            return;
        }
        if thread.is_none() {
            self.text.push(
                tr_for(
                    language,
                    "uia_work_control.start_hint",
                    "To start a job, use the option on one of your messages in the chat.",
                )
                .into(),
            );
            return;
        }
        self.text.push(
            tr_for(
                language,
                "uia_work_control.start_hint_thread",
                "To start a job from this conversation, choose one of your messages here. Only complete messages of the page you opened last are listed.",
            )
            .into(),
        );
        self.options.extend(startable(messages).map(|message| {
            let words: Vec<_> = message.text.split_whitespace().collect();
            offer(
                tr_args_for(
                    language,
                    "uia_work_control.start_from",
                    "Start a job from: {message}",
                    &[("message", &shortened(&words.join(" ")))],
                ),
                Action::Start {
                    item: message.id.as_str().to_owned(),
                },
            )
        }));
    }

    fn look_up(&mut self, language: UiLanguage, request_id: &str) {
        self.options.push(offer(
            tr_for(
                language,
                "uia_work_control.check",
                "Check what became of the request",
            )
            .into(),
            Action::Receipt {
                request_id: request_id.to_owned(),
            },
        ));
        self.commands
            .push(format!("work receipt --request {}", quoted(request_id)));
    }

    fn show_job(&mut self, language: UiLanguage, work: &str) {
        self.options.push(offer(
            tr_for(language, "uia_work_control.show_job", "Show this job").into(),
            Action::Inspect {
                work: work.to_owned(),
            },
        ));
        self.commands
            .push(format!("work show --work {}", quoted(work)));
    }

    fn jobs(&mut self, language: UiLanguage, state: Filter, listed: &Listed) {
        let Listed::Page { rows, next, gaps } = listed else {
            return;
        };
        let name = jobs::filter(language, Some(state));
        if !gaps.is_empty() {
            let incomplete = tr_for(
                language,
                "uia_work_list.incomplete",
                "This list is incomplete.",
            );
            self.text.push(format!("{name} · {incomplete}"));
            let gaps = gaps.iter().map(|gap| jobs::gap(language, *gap).to_owned());
            self.text.extend(gaps);
        }
        let rows: Vec<&Row> = rows.iter().filter(|row| controllable(row.kind)).collect();
        if rows.is_empty() && gaps.is_empty() && next.is_none() {
            let empty = tr_for(language, "uia_work_list.empty", "No jobs.");
            self.text.push(format!("{name} · {empty}"));
        }
        for row in rows {
            let mut parts = vec![jobs::kind(language, row.kind).to_owned()];
            parts.extend(row.title.clone());
            parts.push(jobs::state(language, row.state).into());
            parts.extend(
                row.waiting
                    .map(|waiting| jobs::waiting(language, waiting).to_owned()),
            );
            self.options.push(offer(
                parts.join(" · "),
                Action::Inspect {
                    work: row.work.clone(),
                },
            ));
            self.commands
                .push(format!("work show --work {}", quoted(&row.work)));
        }
        if let Some(after) = next {
            let more = tr_for(language, "uia_work_list.next", "Next page");
            self.options.push(offer(
                format!("{name} · {more}"),
                Action::Page {
                    state,
                    after: after.clone(),
                },
            ));
        }
    }
}

/// Other rows are shown in the job list but controlled elsewhere.
const fn controllable(kind: Kind) -> bool {
    matches!(kind, Kind::Job | Kind::Cycle)
}

fn job_line(language: UiLanguage, target: &Target) -> String {
    let mut parts = vec![jobs::kind(language, target.kind).to_owned()];
    parts.extend(target.title.clone());
    parts.push(jobs::state(language, target.state).into());
    parts.join(" · ")
}

fn operation_name(language: UiLanguage, operation: Operation) -> &'static str {
    let (key, english) = match operation {
        Operation::Admit => ("uia_work_control.start", "Start a job"),
        Operation::Cancel => ("uia_work_control.stop", "Stop"),
        Operation::Pause => ("uia_work_control.pause", "Pause"),
        Operation::Resume => ("uia_work_control.resume", "Resume"),
        Operation::Steer => ("uia_work_control.tell", "Give an instruction"),
    };
    tr_for(language, key, english)
}

fn confirm_name(language: UiLanguage, operation: Operation) -> &'static str {
    let (key, english) = match operation {
        Operation::Admit => ("uia_work_control.confirm_start", "Start this job now"),
        Operation::Cancel => ("uia_work_control.confirm_stop", "Stop this job now"),
        Operation::Pause => ("uia_work_control.confirm_pause", "Pause this job now"),
        Operation::Resume => ("uia_work_control.confirm_resume", "Resume this job now"),
        Operation::Steer => ("uia_work_control.confirm_tell", "Send this instruction now"),
    };
    tr_for(language, key, english)
}

/// What a confirmed change does and does not do.
fn effect(language: UiLanguage, operation: Operation) -> &'static str {
    let (key, english) = match operation {
        Operation::Admit => (
            "uia_work_control.effect_start",
            "The job works only in this workspace and within the limits of the host.",
        ),
        Operation::Cancel => (
            "uia_work_control.effect_stop",
            "A stopped job cannot continue. What it already did stays.",
        ),
        Operation::Pause => (
            "uia_work_control.effect_pause",
            "The job stops at its next safe point. Its time budget keeps running during the pause.",
        ),
        Operation::Resume => (
            "uia_work_control.effect_resume",
            "The job continues from its pause. This answers no question of the job.",
        ),
        Operation::Steer => (
            "uia_work_control.effect_tell",
            "The next step of the job gets the instruction. It adds no rights and no budget.",
        ),
    };
    tr_for(language, key, english)
}

fn target_page(language: UiLanguage, target: &Target, rights: Rights, review: &str) -> Page {
    let mut page = Page {
        text: vec![
            job_line(language, target),
            format!(
                "{} {}",
                tr_for(language, "personal.job_revision", "Revision"),
                target.revision
            ),
        ],
        ..Page::default()
    };
    let (work, expected, lease_epoch) = (&target.work, target.revision, target.lease_epoch);
    let changes = [
        (
            target.can_pause,
            Change::Pause {
                work: work.clone(),
                expected,
                lease_epoch,
            },
        ),
        (
            target.can_resume,
            Change::Resume {
                work: work.clone(),
                expected,
                lease_epoch,
            },
        ),
        (
            target.can_steer,
            Change::Steer {
                work: work.clone(),
                expected,
                lease_epoch,
                text: String::new(),
            },
        ),
        (
            target.can_cancel,
            Change::Cancel {
                work: work.clone(),
                expected,
                lease_epoch,
            },
        ),
    ];
    for (possible, change) in changes {
        let operation = change.operation();
        if !possible || !rights.permits(operation) {
            continue;
        }
        if operation == Operation::Pause {
            page.text.push(effect(language, operation).into());
        }
        page.commands.push(command(&change, review));
        let review = review.to_owned();
        page.options.push(OptionRow {
            label: operation_name(language, operation).into(),
            command: if operation == Operation::Steer {
                Command::EditNote(NoteEditor::Work(TextInput { change, review }))
            } else {
                Command::Domain(Domain::WorkControl(Action::Preview { change, review }))
            },
            confirmation: None,
        });
    }
    if page.options.is_empty() {
        page.text.push(
            tr_for(
                language,
                "uia_work_control.nothing",
                "This device cannot change anything about this job right now.",
            )
            .into(),
        );
    }
    page
}

fn start_page(
    language: UiLanguage,
    message: &Message,
    rights: Rights,
    workspaces: &[String],
    review: &str,
) -> Page {
    let mut page = Page {
        text: vec![format!(
            "{}\n{}",
            tr_for(language, "uia_work_control.message", "Your message"),
            message.text.as_str()
        )],
        ..Page::default()
    };
    if !rights.admit {
        page.text.push(refused(language).into());
        return page;
    }
    if workspaces.is_empty() {
        page.text.push(
            tr_for(
                language,
                "uia_work_control.no_workspace",
                "The host has released no workspace for new jobs.",
            )
            .into(),
        );
        return page;
    }
    page.text
        .push(effect(language, Operation::Admit).to_owned());
    for name in workspaces {
        let task = |objective: String| Change::Admit {
            source: message.id.clone(),
            source_digest: message.digest,
            thread: message
                .thread
                .as_ref()
                .map(|thread| thread.as_str().to_owned()),
            objective,
            workspace: Some(name.clone()),
        };
        let filled = task(message.text.as_str().to_owned());
        // A message that is too long for a task leaves the input empty.
        let change = if filled.validate().is_ok() {
            filled
        } else {
            task(String::new())
        };
        if has_command(&change) {
            page.commands.push(command(&change, review));
        }
        page.options.push(OptionRow {
            label: tr_args_for(
                language,
                "uia_work_control.write_task",
                "Write the task for {name}",
                &[("name", name)],
            ),
            command: Command::EditNote(NoteEditor::Work(TextInput {
                change,
                review: review.to_owned(),
            })),
            confirmation: None,
        });
    }
    page
}

/// What the host reported about the subject of one reviewed change.
struct Subject<'a> {
    target: Option<&'a Target>,
    workspace: Option<&'a str>,
}

fn preview_page(language: UiLanguage, subject: &Subject<'_>, apply: Action) -> Option<Page> {
    let Action::Apply {
        request_id,
        change,
        approval,
        until,
        review,
    } = &apply
    else {
        return None;
    };
    let operation = change.operation();
    let mut exact = operation_name(language, operation).to_owned();
    if let Some(target) = subject.target {
        exact.push('\n');
        exact.push_str(&job_line(language, target));
    }
    if let Some(name) = subject.workspace {
        exact.push('\n');
        exact.push_str(&tr_args_for(
            language,
            "uia_work_control.workspace",
            "Workspace {name}",
            &[("name", name)],
        ));
    }
    if let Change::Admit {
        objective: text, ..
    }
    | Change::Steer { text, .. } = change
    {
        exact.push_str("\n\n");
        exact.push_str(text);
    }
    exact.push_str("\n\n");
    exact.push_str(effect(language, operation));
    let mut commands = Vec::new();
    if has_command(change) {
        commands.push(format!(
            "{} --confirm {approval} --until {until} --request {request_id}",
            command(change, review)
        ));
    }
    Some(Page {
        text: vec![exact.clone()],
        options: vec![OptionRow {
            label: confirm_name(language, operation).into(),
            command: Command::Domain(Domain::WorkControl(apply)),
            confirmation: Some(exact),
        }],
        commands,
    })
}

fn unchanged_page(language: UiLanguage, conflict: bool, change: &Change) -> Page {
    let text = if conflict {
        tr_for(
            language,
            "uia_work_control.conflict",
            "Nothing was changed. The job is no longer as shown.",
        )
    } else if matches!(
        change,
        Change::Admit {
            thread: Some(_),
            ..
        }
    ) {
        // An older host refuses every named conversation in the same way.
        tr_for(
            language,
            "uia_work_control.thread_refused",
            "Nothing was started, not in the main conversation either. The host did not accept a job from this conversation. The host may be too old for that, or the conversation, the workspace or the review may have changed.",
        )
    } else {
        tr_for(
            language,
            "uia_work_control.protected",
            "Nothing was changed. The host did not accept this review.",
        )
    };
    let mut page = Page {
        text: vec![text.into()],
        ..Page::default()
    };
    match change {
        Change::Admit { .. } => {}
        Change::Cancel { work, .. }
        | Change::Steer { work, .. }
        | Change::Pause { work, .. }
        | Change::Resume { work, .. } => page.show_job(language, work),
    }
    page
}

fn outcome_text(language: UiLanguage, operation: Operation, outcome: Done) -> &'static str {
    let (key, english) = match (outcome, operation) {
        (Done::Admitted, _) => ("uia_work_control.started", "The job was started."),
        (Done::Requested, Operation::Cancel) => (
            "uia_work_control.stop_requested",
            "Stop requested. It is not confirmed yet that the job has ended.",
        ),
        (Done::Requested, Operation::Pause) => (
            "uia_work_control.pause_requested",
            "Pause requested. The job runs until its next safe point.",
        ),
        (Done::Requested, Operation::Steer) => (
            "uia_work_control.tell_requested",
            "The instruction waits for the next step of the job.",
        ),
        (Done::Requested, _) => (
            "uia_work_control.requested",
            "Requested. The effect is not confirmed yet.",
        ),
        (Done::Delivered, _) => (
            "uia_work_control.delivered",
            "The next step has the instruction. This does not show that the job followed it.",
        ),
        (Done::Cancelled, _) => (
            "uia_work_control.stopped",
            "Stopped. The host has confirmed the end of the job.",
        ),
        (Done::Paused, _) => (
            "uia_work_control.paused",
            "Paused. The time budget keeps running.",
        ),
        (Done::Resumed, _) => ("uia_work_control.resumed", "The job continues."),
        (Done::AlreadyTerminal, _) => (
            "uia_work_control.ended",
            "The job had already ended. Nothing was changed.",
        ),
        (Done::Unconfirmed, _) => (
            "uia_work_control.unknown",
            "The outcome is unknown. The change is not repeated. Check the state of the job.",
        ),
    };
    tr_for(language, key, english)
}

/// An unknown outcome offers only a look at the job, never a new attempt.
fn receipt_page(language: UiLanguage, receipt: &Receipt) -> Page {
    let mut page = Page {
        text: vec![
            outcome_text(language, receipt.operation, receipt.outcome).into(),
            format!(
                "{} · {} · {}",
                operation_name(language, receipt.operation),
                receipt.recorded_at,
                receipt.request_id
            ),
        ],
        ..Page::default()
    };
    if receipt.outcome == Done::Requested {
        page.look_up(language, &receipt.request_id);
    }
    page.show_job(language, &receipt.work);
    page
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn command(change: &Change, review: &str) -> String {
    let (name, work, expected, lease, text) = match change {
        Change::Admit {
            source,
            source_digest,
            objective,
            workspace,
            ..
        } => {
            let mut line = format!(
                "work start --item {} --digest {source_digest} --objective {}",
                quoted(source.as_str()),
                if objective.is_empty() {
                    "TEXT".to_owned()
                } else {
                    quoted(objective)
                }
            );
            if let Some(name) = workspace {
                line.push_str(&format!(" --workspace {}", quoted(name)));
            }
            line.push_str(&format!(" --review {review}"));
            return line;
        }
        Change::Cancel {
            work,
            expected,
            lease_epoch,
        } => ("stop", work, expected, lease_epoch, None),
        Change::Pause {
            work,
            expected,
            lease_epoch,
        } => ("pause", work, expected, lease_epoch, None),
        Change::Resume {
            work,
            expected,
            lease_epoch,
        } => ("resume", work, expected, lease_epoch, None),
        Change::Steer {
            work,
            expected,
            lease_epoch,
            text,
        } => ("tell", work, expected, lease_epoch, Some(text)),
    };
    let mut line = format!(
        "work {name} --work {} --expected {expected} --lease {lease} --review {review}",
        quoted(work)
    );
    match text {
        Some(text) if text.is_empty() => line.push_str(" --text TEXT"),
        Some(text) => line.push_str(&format!(" --text {}", quoted(text))),
        None => {}
    }
    line
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;
    const ALL: Rights = Rights {
        admit: true,
        cancel: true,
        steer: true,
    };

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn parsed(line: &str) -> TestResult<Action> {
        // The texts contain no quoted quotes here, so this split is exact.
        let line = line.strip_prefix("work ").ok_or("command")?;
        let mut words = vec!["work".to_owned()];
        for (index, part) in line.split('\'').enumerate() {
            if index % 2 == 1 {
                words.push(part.to_owned());
            } else {
                words.extend(part.split_whitespace().map(str::to_owned));
            }
        }
        Ok(Shell::try_parse_from(words)?.arguments.action()?)
    }

    fn target() -> Target {
        Target {
            work: "w-1".into(),
            kind: Kind::Job,
            title: Some("Compare offers".into()),
            state: harw_protocol::uia::AssistantWorkState::Running,
            revision: 4,
            lease_epoch: 2,
            can_cancel: true,
            can_steer: false,
            can_pause: true,
            can_resume: false,
        }
    }

    fn message() -> Message {
        Message {
            id: ItemId("personal-1".into()),
            text: Zeroizing::new("Compare the offers".into()),
            digest: ContentDigest::of(b"Compare the offers"),
            thread: None,
        }
    }

    fn house() -> TestResult<AssistantThreadId> {
        Ok(AssistantThreadId::parse("house")?)
    }

    fn project_thread() -> TestResult<AssistantThreadId> {
        Ok(AssistantThreadId::parse(&format!(
            "project-{}",
            "ab".repeat(32)
        ))?)
    }

    fn admit(thread: Option<&str>) -> Change {
        Change::Admit {
            source: ItemId("personal-1".into()),
            source_digest: ContentDigest::of(b"Compare the offers"),
            thread: thread.map(str::to_owned),
            objective: "Compare the offers".into(),
            workspace: Some("notes".into()),
        }
    }

    fn row(id: &str, role: AssistantHistoryRole, truncated: bool) -> AssistantHistoryMessage {
        AssistantHistoryMessage {
            id: ItemId(id.into()),
            role,
            text: format!("Text\n  of {id}"),
            truncated,
        }
    }

    fn receipt(operation: Operation, outcome: Done) -> Receipt {
        Receipt {
            request_id: "work-1".into(),
            operation,
            work: "w-1".into(),
            outcome,
            revision: None,
            recorded_at: Timestamp::UNIX_EPOCH,
            replay: false,
        }
    }

    fn shown_operations(page: &Page) -> Vec<Operation> {
        page.options
            .iter()
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::WorkControl(Action::Preview { change, .. })) => {
                    Some(change.operation())
                }
                Command::EditNote(NoteEditor::Work(input)) => Some(input.change.operation()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_possible_and_permitted_changes_are_offered() {
        let page = target_page(LANGUAGE, &target(), ALL, "page");
        assert_eq!(
            shown_operations(&page),
            [Operation::Pause, Operation::Cancel]
        );
        assert!(page.text.iter().any(|row| row.contains("budget keeps")));

        let cancel = Rights {
            cancel: true,
            ..Rights::default()
        };
        let page = target_page(LANGUAGE, &target(), cancel, "page");
        assert_eq!(shown_operations(&page), [Operation::Cancel]);

        let page = target_page(LANGUAGE, &target(), Rights::default(), "page");
        assert!(page.options.is_empty() && page.commands.is_empty());
        assert!(page.text.iter().any(|row| row.contains("cannot change")));

        let mut waiting = target();
        waiting.can_steer = true;
        waiting.can_resume = true;
        let page = target_page(LANGUAGE, &waiting, ALL, "page");
        assert_eq!(
            shown_operations(&page),
            [
                Operation::Pause,
                Operation::Resume,
                Operation::Steer,
                Operation::Cancel
            ]
        );
    }

    #[test]
    fn an_unknown_outcome_offers_no_new_attempt() {
        for operation in [
            Operation::Admit,
            Operation::Cancel,
            Operation::Steer,
            Operation::Pause,
            Operation::Resume,
        ] {
            let page = receipt_page(LANGUAGE, &receipt(operation, Done::Unconfirmed));
            assert!(page.text[0].contains("unknown") && page.text[0].contains("not repeated"));
            assert_eq!(page.options.len(), 1);
            assert!(matches!(
                &page.options[0].command,
                Command::Domain(Domain::WorkControl(Action::Inspect { work })) if work == "w-1"
            ));
        }
    }

    #[test]
    fn a_requested_stop_is_not_shown_as_a_stop() {
        let requested = receipt_page(LANGUAGE, &receipt(Operation::Cancel, Done::Requested));
        assert!(requested.text[0].contains("not confirmed"));
        assert!(matches!(
            &requested.options[0].command,
            Command::Domain(Domain::WorkControl(Action::Receipt { request_id }))
                if request_id == "work-1"
        ));
        let stopped = receipt_page(LANGUAGE, &receipt(Operation::Cancel, Done::Cancelled));
        assert!(stopped.text[0].contains("confirmed the end"));
        assert_eq!(stopped.options.len(), 1);
        let told = receipt_page(LANGUAGE, &receipt(Operation::Steer, Done::Delivered));
        assert!(told.text[0].contains("does not show"));
    }

    #[test]
    fn a_change_is_sent_only_after_its_exact_confirmation() -> TestResult {
        let change = Change::Cancel {
            work: "w-1".into(),
            expected: 4,
            lease_epoch: 2,
        };
        let end = Timestamp::from_second(100)?;
        let target = target();
        let subject = Subject {
            target: Some(&target),
            workspace: None,
        };
        let apply = Action::Apply {
            request_id: "work-1".into(),
            change: change.clone(),
            approval: "cd".repeat(32),
            until: end,
            review: "page".into(),
        };
        let page = preview_page(LANGUAGE, &subject, apply).ok_or("page")?;
        let question = page.options[0].confirmation.as_deref().ok_or("question")?;
        assert!(question.contains("Compare offers") && question.contains("cannot continue"));
        for command in [
            page.options[0].command.clone(),
            Command::Domain(Domain::WorkControl(parsed(&page.commands[0])?)),
        ] {
            assert!(matches!(
                command,
                Command::Domain(Domain::WorkControl(Action::Apply {
                    request_id, change: sent, approval, until, review,
                })) if request_id == "work-1" && sent == change
                    && approval == "cd".repeat(32) && until == end && review == "page"
            ));
        }
        let (unnamed, _) = page.commands[0].split_once(" --request").ok_or("request")?;
        assert!(parsed(unnamed).is_err());
        assert!(preview_page(LANGUAGE, &subject, Action::Open).is_none());
        Ok(())
    }

    #[test]
    fn new_work_needs_a_right_and_a_workspace_of_the_host() -> TestResult {
        let names = ["notes".to_owned()];
        let page = start_page(LANGUAGE, &message(), ALL, &names, "page");
        assert!(matches!(
            &page.options[0].command,
            Command::EditNote(NoteEditor::Work(TextInput {
                change: Change::Admit { source, source_digest, thread: None, objective, workspace },
                review,
            })) if source.as_str() == "personal-1"
                && *source_digest == ContentDigest::of(b"Compare the offers")
                && objective == "Compare the offers"
                && workspace.as_deref() == Some("notes")
                && review == "page"
        ));
        assert!(matches!(
            parsed(&page.commands[0])?,
            Action::Preview { change: Change::Admit { objective, .. }, .. }
                if objective == "Compare the offers"
        ));

        let none = start_page(LANGUAGE, &message(), ALL, &[], "page");
        assert!(none.options.is_empty() && none.text[1].contains("no workspace"));
        let refused = start_page(LANGUAGE, &message(), Rights::default(), &names, "page");
        assert!(refused.options.is_empty());

        let mut long = message();
        long.text = Zeroizing::new("a".repeat(5_000));
        let page = start_page(LANGUAGE, &long, ALL, &names, "page");
        assert!(matches!(
            &page.options[0].command,
            Command::EditNote(NoteEditor::Work(TextInput {
                change: Change::Admit { objective, .. },
                ..
            })) if objective.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn work_of_a_named_conversation_names_it_and_has_no_command() -> TestResult {
        let names = ["notes".to_owned()];
        let mut own = message();
        own.thread = Some(house()?);
        let page = start_page(LANGUAGE, &own, ALL, &names, "page");
        assert!(matches!(
            &page.options[0].command,
            Command::EditNote(NoteEditor::Work(TextInput {
                change: Change::Admit { thread: Some(thread), .. },
                ..
            })) if thread == "house"
        ));
        assert!(page.commands.is_empty());

        let subject = Subject {
            target: None,
            workspace: Some("notes"),
        };
        let apply = |change| Action::Apply {
            request_id: "work-1".into(),
            change,
            approval: "cd".repeat(32),
            until: Timestamp::UNIX_EPOCH,
            review: "page".into(),
        };
        let named = preview_page(LANGUAGE, &subject, apply(admit(Some("house")))).ok_or("named")?;
        assert_eq!((named.options.len(), named.commands.len()), (1, 0));
        let main = preview_page(LANGUAGE, &subject, apply(admit(None))).ok_or("main")?;
        assert_eq!((main.options.len(), main.commands.len()), (1, 1));
        Ok(())
    }

    #[test]
    fn a_refusal_of_a_named_conversation_is_no_start_in_the_main_one() {
        let named = unchanged_page(LANGUAGE, false, &admit(Some("house")));
        assert!(named.text[0].contains("not in the main conversation either"));
        let main = unchanged_page(LANGUAGE, false, &admit(None));
        assert!(main.text[0].contains("did not accept this review"));
        assert!(named.options.is_empty() && main.options.is_empty());
    }

    #[test]
    fn work_starts_only_from_the_conversation_on_display() -> TestResult {
        let (house, project) = (house()?, project_thread()?);
        assert!(starts_from(&admit(None), None));
        assert!(starts_from(&admit(Some("house")), Some(&house)));
        for (change, shown) in [
            (admit(None), Some(&house)),
            (admit(Some("house")), None),
            (admit(Some("other")), Some(&house)),
            (admit(Some(project.as_str())), Some(&project)),
        ] {
            assert!(!starts_from(&change, shown));
        }
        // A job can be stopped from everywhere.
        let stop = Change::Cancel {
            work: "w-1".into(),
            expected: 4,
            lease_epoch: 2,
        };
        for shown in [None, Some(&house), Some(&project)] {
            assert!(starts_from(&stop, shown));
        }
        Ok(())
    }

    #[test]
    fn only_complete_own_messages_are_offered() -> TestResult {
        let messages = [
            row("first", AssistantHistoryRole::User, false),
            row("reply", AssistantHistoryRole::Assistant, false),
            row("long", AssistantHistoryRole::User, true),
            row("last", AssistantHistoryRole::User, false),
        ];
        let offered = |thread: Option<&AssistantThreadId>| {
            let mut page = Page::default();
            page.starts(LANGUAGE, thread, &messages);
            page
        };
        let page = offered(Some(&house()?));
        let items: Vec<_> = page
            .options
            .iter()
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::WorkControl(Action::Start { item })) => Some(item.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(items, ["last", "first"]);
        assert_eq!(page.options[0].label, "Start a job from: Text of last");
        // The main conversation offers this on the message itself.
        assert!(offered(None).options.is_empty());
        let page = offered(Some(&project_thread()?));
        assert!(page.options.is_empty() && page.text == [project(LANGUAGE)]);
        Ok(())
    }

    #[test]
    fn only_the_exact_form_is_a_project() -> TestResult {
        assert!(in_project(Some(&project_thread()?)));
        for id in ["house", "project-1"] {
            assert!(!in_project(Some(&AssistantThreadId::parse(id)?)), "{id}");
        }
        assert!(!in_project(None));
        Ok(())
    }

    #[test]
    fn a_message_alone_starts_nothing() -> TestResult {
        assert!(matches!(
            parsed("work start --item personal-1")?,
            Action::Start { item } if item == "personal-1"
        ));
        // A confirmation without the reviewed task is refused.
        assert!(
            parsed(
                "work start --item personal-1 --confirm ab --until 1970-01-01T00:01:40Z --request work-1"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn the_rights_end_with_the_selection_and_an_open_request_stays() -> TestResult {
        let instance = serde_json::from_value(json!({
            "scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                "tenant": "t", "user_id": "owner"}, "instance_id": "one",
        }))?;
        let mut state = State {
            rights: Some(ALL),
            asked: Some(Instant::now()),
            open: Some(Open {
                instance,
                request_id: "work-1".into(),
            }),
        };
        state.retire();
        assert!(state.rights.is_none() && state.asked.is_none());
        state.settle("work-2");
        assert!(state.open.is_some());
        state.settle("work-1");
        assert!(state.open.is_none());
        Ok(())
    }

    #[test]
    fn every_request_has_its_own_valid_name() -> Result<(), String> {
        let (first, second) = (request_id()?, request_id()?);
        assert_ne!(first, second);
        assert!(first.len() <= 96 && !first.contains(' '));
        Ok(())
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_change_and_outcome_is_translated() {
        let german = UiLanguage::German;
        for operation in [
            Operation::Admit,
            Operation::Cancel,
            Operation::Steer,
            Operation::Pause,
            Operation::Resume,
        ] {
            assert_ne!(
                operation_name(german, operation),
                operation_name(LANGUAGE, operation)
            );
            assert_ne!(
                confirm_name(german, operation),
                confirm_name(LANGUAGE, operation)
            );
            assert_ne!(effect(german, operation), effect(LANGUAGE, operation));
            for outcome in [
                Done::Admitted,
                Done::Requested,
                Done::Delivered,
                Done::Cancelled,
                Done::Paused,
                Done::Resumed,
                Done::AlreadyTerminal,
                Done::Unconfirmed,
            ] {
                assert_ne!(
                    outcome_text(german, operation, outcome),
                    outcome_text(LANGUAGE, operation, outcome)
                );
            }
        }
        assert_ne!(refused(german), refused(LANGUAGE));
        assert_ne!(project(german), project(LANGUAGE));
        let refused = |language| unchanged_page(language, false, &admit(Some("house"))).text;
        assert_ne!(refused(german), refused(LANGUAGE));
        let house = AssistantThreadId::parse("house").ok();
        let messages = [row("own", AssistantHistoryRole::User, false)];
        let offered = |language| {
            let mut page = Page::default();
            page.starts(language, house.as_ref(), &messages);
            let labels: Vec<_> = page.options.into_iter().map(|row| row.label).collect();
            (page.text, labels)
        };
        let (german, english) = (offered(german), offered(LANGUAGE));
        assert_ne!(german.0, english.0);
        assert_ne!(german.1, english.1);
    }
}
