//! Separate named conversations of the selected assistant. The list and the
//! last choice of this device live on the host. A change is previewed,
//! confirmed and sent once. Only the choice itself needs no review.
//!
//! The second conversation version alone knows a conversation. Its cursors end
//! with their visit, so older pages and parts are read by walking again.

use std::time::{Duration, Instant};

use harw_config::UiLanguage;
use harw_tui::hosted::personal::{
    NoteEditor, OwnerEditor,
    slots::{
        Domain,
        threads::{
            Action, Confirmed, Input, Outcome, name, no_files, outcome, question, row, title,
        },
    },
    used_tools_text,
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::SessionId;
use harwness_sdk::{
    AssistantHistoryMessage, AssistantHistoryRole, AssistantHistoryV2Message,
    AssistantThreadChange as Change, AssistantThreadId, AssistantThreadRefusal, AssistantThreadRow,
    AssistantThreadsAction as Call, AssistantThreadsReply as Reply,
    AssistantThreadsResult as Answered, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError, ThreadId,
};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, ThreadPage, UNAVAILABLE, View,
    history::{continuity, page_size},
    projection_deadline,
};
use super::{Handled, Slot};

/// The list is optional. A slow answer must not hold back the conversation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Pages one walk reads at most, as for the main conversation.
const MAX_PAGES: usize = 64;

pub(super) const SLOT: Slot<Action> = Slot {
    // A named conversation can always be left again.
    available: |chat| {
        chat.require(Capability::ReadConversation).is_ok()
            && (chat.threads.offered == Some(true) || chat.thread().is_some())
    },
    menu: true,
    header,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.threads_run(action))
}

/// Only a named conversation is in the header.
fn header(chat: &Chat) -> Option<String> {
    let thread = chat.thread()?;
    Some(chat.thread_name(Some(thread.as_str())))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed on the host.
    Function,
    /// The host refused this device.
    Right,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Missing(Missing),
    /// No usable answer. A change may have arrived.
    Lost,
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing right.
fn missing(error: &SdkError) -> Option<Missing> {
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
            Some(Missing::Function)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Missing::Right),
        _ => None,
    }
}

/// The complete list of one revision.
struct List {
    rows: Vec<AssistantThreadRow>,
    /// Last choice of this device.
    active: Option<AssistantThreadId>,
    writable: bool,
    until: Instant,
}

enum Listed {
    Rows(List),
    Missing(Missing),
    Unavailable,
}

enum Selected {
    Remembered,
    NotRemembered,
    Refused(AssistantThreadRefusal),
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Newest,
    /// The messages directly before this one.
    Before(&'a str),
    /// One message after this many further parts.
    Part {
        item: &'a str,
        parts: u16,
    },
}

/// What one walk found.
struct Shown {
    messages: Vec<AssistantHistoryV2Message>,
    /// Whether the message at the same place has another part.
    more: Vec<bool>,
    older: bool,
    can_submit: bool,
}

enum Walked {
    Page(Shown),
    /// The host has no such conversation.
    Unknown,
    /// The host does not know conversations at all.
    NotOffered,
    /// The message is no longer within reach.
    Moved,
}

fn thread_id(thread: &AssistantThreadId) -> Result<ThreadId, String> {
    ThreadId::try_from_str(thread.as_str()).map_err(|_| CHANGED.into())
}

fn row_id(row: &AssistantThreadRow) -> Option<&str> {
    row.thread.as_ref().map(AssistantThreadId::as_str)
}

fn changed_id(change: &Change) -> Option<&str> {
    match change {
        Change::Create { .. } => None,
        Change::Rename { thread, .. } | Change::SetArchived { thread, .. } => Some(thread.as_str()),
    }
}

/// An archived conversation takes no message, so its receipt comes first.
fn blocked(change: &Change, pending: impl Fn(&str) -> bool) -> bool {
    matches!(
        change,
        Change::SetArchived { thread, archived: true, .. } if pending(thread.as_str())
    )
}

/// The conversation to reopen, if the host still lists it as open. An open
/// receipt keeps this device where it is.
fn reopened(
    rows: &[AssistantThreadRow],
    active: Option<&str>,
    stored: Option<&str>,
    pending: bool,
) -> Option<AssistantThreadId> {
    let wanted = if pending { stored? } else { active.or(stored)? };
    rows.iter()
        .find(|row| !row.archived && row_id(row) == Some(wanted))?
        .thread
        .clone()
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::Threads(action)),
        confirmation: None,
    }
}

fn edit(label: String, input: Input) -> OptionRow {
    OptionRow {
        label,
        command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Threads(input))),
        confirmation: None,
    }
}

fn show_open(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_threads.show_open", "Show open conversations"),
        Action::Open,
    )
}

type Lines = (Vec<String>, Vec<OptionRow>);

/// One row to open each conversation, and the changes for the one on display.
fn open_page(
    language: UiLanguage,
    list: &[AssistantThreadRow],
    current: Option<&str>,
    writable: bool,
    pending: impl Fn(Option<&str>) -> bool,
) -> Lines {
    let mut rows = vec![
        tr_for(
            language,
            "uia_threads.list_hint",
            "Choose the conversation you want to continue.",
        )
        .to_owned(),
    ];
    let mut options = Vec::new();
    for item in list.iter().filter(|item| !item.archived) {
        let id = row_id(item);
        options.push(offer(
            row(language, item.name.as_deref(), id == current, pending(id)),
            Action::Switch {
                thread: item.thread.clone(),
            },
        ));
    }
    if writable {
        options.push(edit(
            tr_for(language, "uia_threads.create", "New conversation").to_owned(),
            Input::create(),
        ));
        let shown = list
            .iter()
            .find(|item| !item.archived && current.is_some() && row_id(item) == current);
        if let Some(item) = shown
            && let (Some(thread), Some(name)) = (&item.thread, &item.name)
        {
            options.push(edit(
                tr_args_for(
                    language,
                    "uia_threads.rename",
                    "Rename “{name}”",
                    &[("name", name)],
                ),
                Input::rename(thread.clone(), item.revision, name.clone()),
            ));
            options.push(offer(
                tr_args_for(
                    language,
                    "uia_threads.archive",
                    "Archive “{name}”",
                    &[("name", name)],
                ),
                Action::Preview {
                    change: Change::SetArchived {
                        thread: thread.clone(),
                        expected: item.revision,
                        archived: true,
                    },
                },
            ));
        }
    } else {
        rows.push(read_only(language).to_owned());
    }
    options.push(offer(
        tr_for(
            language,
            "uia_threads.show_archived",
            "Show archived conversations",
        ),
        Action::Archived,
    ));
    (rows, options)
}

fn archived_page(language: UiLanguage, list: &[AssistantThreadRow], writable: bool) -> Lines {
    let mut rows = Vec::new();
    let mut options = Vec::new();
    for item in list.iter().filter(|item| item.archived) {
        let (Some(thread), Some(name)) = (&item.thread, &item.name) else {
            continue;
        };
        rows.push(name.clone());
        if writable {
            options.push(offer(
                tr_args_for(
                    language,
                    "uia_threads.restore",
                    "Restore “{name}”",
                    &[("name", name)],
                ),
                Action::Preview {
                    change: Change::SetArchived {
                        thread: thread.clone(),
                        expected: item.revision,
                        archived: false,
                    },
                },
            ));
        }
    }
    if rows.is_empty() {
        rows.push(
            tr_for(
                language,
                "uia_threads.archive_empty",
                "No archived conversations.",
            )
            .to_owned(),
        );
    } else if !writable {
        rows.push(read_only(language).to_owned());
    }
    options.push(show_open(language));
    (rows, options)
}

fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_threads.read_only",
        "This device can only switch between conversations. It cannot create or change them.",
    )
}

/// The content without its record times and tools.
fn plain(messages: &[AssistantHistoryV2Message]) -> Vec<AssistantHistoryMessage> {
    let rows = messages.iter();
    rows.map(|message| AssistantHistoryMessage {
        id: message.id.clone(),
        role: message.role,
        text: message.text.clone(),
        truncated: message.truncated,
    })
    .collect()
}

impl Chat {
    async fn threads_run(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        match action {
            Action::Open => self.threads_list(false, None).await,
            Action::Archived => self.threads_list(true, None).await,
            Action::Switch { thread } => self.threads_switch(thread).await,
            Action::Preview { change } => self.threads_preview(change).await,
            Action::Apply(ready) => self.threads_apply(*ready).await,
        }
    }

    /// Best effort, once for each selection. It finds out whether the host has
    /// the function and reopens the last conversation of this device.
    pub(in super::super) async fn open_threads(&mut self) -> Result<(), String> {
        if self.permissions.is_none() {
            // Such a host is older than every named conversation.
            return self.enter_thread(None);
        }
        if self.threads.asked || self.require(Capability::ReadConversation).is_err() {
            return Ok(());
        }
        self.threads.asked = true;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let listed = tokio::time::timeout_at(deadline.into(), self.threads_read(false)).await;
        let list = match listed {
            Ok(Ok(Listed::Rows(list))) => list,
            Ok(Ok(Listed::Missing(Missing::Function))) => {
                self.threads.offered = Some(false);
                return self.enter_thread(None);
            }
            // Without an answer the stored conversation stays.
            _ => return Ok(()),
        };
        self.threads_known(&list);
        let instance = self.selected()?.instance.key.clone();
        if self.threads.opened.as_ref() != Some(&instance) {
            let stored = self.thread();
            let next = reopened(
                &list.rows,
                list.active.as_ref().map(AssistantThreadId::as_str),
                stored.as_ref().map(ThreadId::as_str),
                self.store.state().current()?.pending.is_some(),
            );
            self.enter_thread(next.as_ref().map(thread_id).transpose()?)?;
            self.threads.opened = Some(instance);
        }
        Ok(())
    }

    fn threads_known(&mut self, list: &List) {
        self.threads.offered = Some(true);
        self.threads.writable = list.writable;
        for item in &list.rows {
            if let (Some(id), Some(name)) = (row_id(item), &item.name) {
                self.threads.names.retain(|(known, _)| known != id);
                self.threads.names.push((id.to_owned(), name.clone()));
            }
        }
    }

    /// A name that is not known yet is never invented.
    fn thread_name(&self, thread: Option<&str>) -> String {
        let Some(id) = thread else {
            return name(self.language, None);
        };
        let known = self.threads.names.iter().find(|(known, _)| known == id);
        known.map_or_else(|| title(self.language).to_owned(), |(_, name)| name.clone())
    }

    fn thread_pending(&self, thread: Option<&str>) -> bool {
        let Ok(slot) = self.store.state().current() else {
            return false;
        };
        if slot.thread.as_ref().map(ThreadId::as_str) == thread {
            return slot.pending.is_some();
        }
        slot.resting.iter().any(|rest| {
            rest.pending.is_some() && rest.thread.as_ref().map(ThreadId::as_str) == thread
        })
    }

    /// One exchange. It is never repeated here.
    async fn threads_call(&self, action: Call) -> Result<Answer, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let writes = action.writes();
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self
            .client
            .threads_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < deadline
            });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                return Ok(missing(&error).map_or(Answer::Lost, Answer::Missing));
            }
            _ => return Ok(Answer::Lost),
        };
        // The change is stored. No later check can make that uncertain again.
        let stored = matches!(
            reply.result,
            Answered::Applied { .. } | Answered::Selected { .. }
        );
        let current = stored
            || (self.verify().await.is_ok()
                && self.require_grant(reply.grant_revision).is_ok()
                && projection_deadline(start, reply.checked_at, reply.expires_at).is_ok());
        if current {
            Ok(Answer::Reply(Box::new(reply), start))
        } else if writes {
            Ok(Answer::Lost)
        } else {
            Err(CHANGED.into())
        }
    }

    /// Reads every page of one revision. A change in between starts it over
    /// once. `archived` lists the archived ones too.
    async fn threads_read(&self, archived: bool) -> Result<Listed, String> {
        let mut again = true;
        'list: loop {
            let mut rows = Vec::new();
            let mut expected = None;
            let mut offset = 0;
            let mut lease: Option<Instant> = None;
            loop {
                let call = Call::List {
                    archived,
                    offset,
                    expected,
                };
                let (reply, start) = match self.threads_call(call).await? {
                    Answer::Reply(reply, start) => (*reply, start),
                    Answer::Missing(missing) => return Ok(Listed::Missing(missing)),
                    Answer::Lost => return Ok(Listed::Unavailable),
                };
                let until = projection_deadline(start, reply.checked_at, reply.expires_at)
                    .map_err(|_| CHANGED)?;
                let until = lease.map_or(until, |lease| lease.min(until));
                lease = Some(until);
                let (page, next, active) = match reply.result {
                    Answered::View {
                        rows,
                        next_offset,
                        active,
                    } => (rows, next_offset, active),
                    Answered::Conflict {} if again => {
                        again = false;
                        continue 'list;
                    }
                    _ => return Ok(Listed::Unavailable),
                };
                rows.extend(page);
                match next {
                    None => {
                        return Ok(Listed::Rows(List {
                            rows,
                            active,
                            writable: reply.writable,
                            until,
                        }));
                    }
                    Some(next) if next > offset => {
                        offset = next;
                        expected = Some(reply.revision);
                    }
                    Some(_) => return Ok(Listed::Unavailable),
                }
            }
        }
    }

    fn threads_report(&self, status: &str) -> Result<Report, String> {
        self.report(title(self.language), json!({ "status": status }))
    }

    /// The current list, with how the last step ended before it.
    async fn threads_list(
        &mut self,
        archived: bool,
        notice: Option<Outcome>,
    ) -> Result<Report, String> {
        let language = self.language;
        let list = match self.threads_read(archived).await? {
            Listed::Rows(list) => list,
            Listed::Missing(Missing::Function) => {
                let mut report = self.thread_left(Walked::NotOffered).await?;
                if let Some(notice) = notice {
                    let text = outcome(language, notice);
                    report.view.rows.insert(0, text.to_owned());
                }
                return Ok(report);
            }
            other => {
                // A withdrawn device grant looks the same, so the permissions
                // are read first.
                if matches!(other, Listed::Missing(Missing::Right)) {
                    self.refresh(None).await?;
                    self.require(Capability::ReadConversation)?;
                }
                let status = notice.unwrap_or(Outcome::Unavailable).status();
                let mut report = self.threads_report(status)?;
                let notice = notice.filter(|notice| *notice != Outcome::Unavailable);
                let notices = notice.into_iter().chain([Outcome::Unavailable]);
                let texts = notices.map(|notice| outcome(language, notice).to_owned());
                report.view.rows.extend(texts);
                report.view.options.push(show_open(language));
                return Ok(report);
            }
        };
        self.threads_known(&list);
        let until = list.until;
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let current = self.thread();
        let (rows, options) = if archived {
            archived_page(language, &list.rows, list.writable)
        } else {
            open_page(
                language,
                &list.rows,
                current.as_ref().map(ThreadId::as_str),
                list.writable,
                |thread| self.thread_pending(thread),
            )
        };
        let status = json!({ "status": notice.map_or("view", Outcome::status) });
        let label = if archived {
            tr_for(
                language,
                "uia_threads.archive_title",
                "Archived conversations",
            )
        } else {
            title(language)
        };
        let mut report = self.report(label, status)?;
        let notice = notice.map(|notice| outcome(language, notice).to_owned());
        report.view.rows.extend(notice);
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        Ok(report)
    }

    /// The outcome of a change is shown even if the selection ended meanwhile.
    fn threads_ended(&self, notice: Outcome) -> Report {
        Report {
            view: View {
                title: title(self.language).into(),
                rows: vec![outcome(self.language, notice).to_owned()],
                ..View::default()
            },
            json: json!({"version": 1, "data": {"status": notice.status()}}),
            cli_notes: Vec::new(),
        }
    }

    /// Asks the host to keep this choice for the next start. It is idempotent
    /// and changes no conversation.
    async fn threads_select(&self, thread: Option<AssistantThreadId>) -> Result<Selected, String> {
        if !self.threads.writable {
            return Ok(Selected::NotRemembered);
        }
        let reply = match self.threads_call(Call::Select { thread }).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(_) | Answer::Lost => return Ok(Selected::NotRemembered),
        };
        Ok(match reply.result {
            Answered::Selected { .. } => Selected::Remembered,
            Answered::Refused { reason } => Selected::Refused(reason),
            _ => Selected::NotRemembered,
        })
    }

    async fn threads_switch(
        &mut self,
        thread: Option<AssistantThreadId>,
    ) -> Result<Report, String> {
        let next = thread.as_ref().map(thread_id).transpose()?;
        let remembered = match self.threads_select(thread).await? {
            Selected::Remembered => true,
            Selected::NotRemembered => false,
            Selected::Refused(reason) => {
                return self
                    .threads_list(false, Some(Outcome::Refused(reason)))
                    .await;
            }
        };
        self.enter_thread(next)?;
        let mut report = self.thread_shown().await?;
        if !remembered {
            let text = outcome(self.language, Outcome::NotRemembered);
            report.view.rows.push(text.to_owned());
        }
        Ok(report)
    }

    /// The newest page of the conversation on display.
    fn thread_shown(&mut self) -> Handled<'_> {
        if self.thread().is_some() {
            Box::pin(self.thread_latest())
        } else {
            Box::pin(self.history(None, None, None))
        }
    }

    async fn threads_preview(&mut self, change: Change) -> Result<Report, String> {
        let language = self.language;
        if blocked(&change, |thread| self.thread_pending(Some(thread))) {
            return self.threads_list(false, Some(Outcome::Pending)).await;
        }
        let call = Call::Preview {
            change: change.clone(),
        };
        let (reply, start) = match self.threads_call(call).await? {
            Answer::Reply(reply, start) => (*reply, start),
            // The list finds out what is missing. Nothing was changed.
            Answer::Missing(_) => return self.threads_list(false, None).await,
            Answer::Lost => {
                return self.threads_list(false, Some(Outcome::Unanswered)).await;
            }
        };
        let (review, review_until) = match reply.result {
            Answered::Review {
                review,
                review_until,
            } => (review, review_until),
            other => return self.threads_refused(&other).await,
        };
        let Ok(until) =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))
        else {
            return self.threads_list(false, Some(Outcome::Expired)).await;
        };
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let current = self.thread_name(changed_id(&change));
        let asked = question(language, &change, &current);
        let ready = Confirmed {
            change,
            review,
            review_until,
            // Made once for this preview and never again.
            request_id: SessionId::new().as_str().to_owned(),
            grant: reply.grant_revision,
        };
        let mut report = self.report(
            tr_for(
                language,
                "uia_threads.review_title",
                "Review conversation change",
            ),
            json!({"status": "review"}),
        )?;
        report.view.options.push(OptionRow {
            confirmation: Some(asked.clone()),
            ..offer(
                tr_for(language, "uia_threads.confirm", "Save this change"),
                Action::Apply(Box::new(ready)),
            )
        });
        report.view.options.push(show_open(language));
        report.view.rows.push(asked);
        report.view.status = tr_for(
            language,
            "uia_threads.review_hint",
            "Enter Review · Then Y Confirm · F5 Return",
        )
        .into();
        Ok(report)
    }

    async fn threads_apply(&mut self, ready: Confirmed) -> Result<Report, String> {
        if Timestamp::now() >= ready.review_until || self.require_grant(ready.grant).is_err() {
            return self.threads_list(false, Some(Outcome::Expired)).await;
        }
        if blocked(&ready.change, |thread| self.thread_pending(Some(thread))) {
            return self.threads_list(false, Some(Outcome::Pending)).await;
        }
        let call = Call::Apply {
            change: ready.change.clone(),
            review: ready.review,
            review_until: ready.review_until,
            request_id: ready.request_id,
        };
        let reply = match self.threads_call(call).await? {
            Answer::Reply(reply, _) => *reply,
            // Only the list tells whether it arrived. It is never sent again.
            Answer::Missing(_) | Answer::Lost => {
                return self.threads_after(Outcome::Unconfirmed).await;
            }
        };
        let row = match reply.result {
            Answered::Applied { row, .. } => row,
            other => return self.threads_refused(&other).await,
        };
        match ready.change {
            Change::Create { .. } => self.threads_created(&row).await,
            Change::Rename { .. } => self.threads_after(Outcome::Renamed).await,
            Change::SetArchived {
                thread,
                archived: true,
                ..
            } => {
                let shown = self.thread();
                if shown.is_some_and(|shown| shown.as_str() == thread.as_str()) {
                    self.enter_thread(None)?;
                    // The list shows the outcome whether or not the host
                    // keeps the choice.
                    let _ = self.threads_select(None).await;
                }
                self.threads_after(Outcome::Archived).await
            }
            Change::SetArchived { .. } => self.threads_after(Outcome::Restored).await,
        }
    }

    /// The list after one attempt, which already has its outcome.
    async fn threads_after(&mut self, notice: Outcome) -> Result<Report, String> {
        let listed = self.threads_list(false, Some(notice)).await;
        Ok(listed.unwrap_or_else(|_| self.threads_ended(notice)))
    }

    /// Opens the new conversation, which has no message yet.
    async fn threads_created(&mut self, created: &AssistantThreadRow) -> Result<Report, String> {
        let (Some(thread), Some(name)) = (&created.thread, &created.name) else {
            return self.threads_after(Outcome::Created).await;
        };
        self.threads
            .names
            .push((thread.as_str().to_owned(), name.clone()));
        let chosen = self.threads_select(Some(thread.clone())).await;
        // Without an answer it still opens here. A refusal leads to the list.
        if matches!(chosen, Ok(Selected::Refused(_))) {
            return self.threads_after(Outcome::Created).await;
        }
        self.enter_thread(Some(thread_id(thread)?))?;
        let Ok(mut report) = self.thread_shown().await else {
            return Ok(self.threads_ended(Outcome::Created));
        };
        let language = self.language;
        let text = outcome(language, Outcome::Created);
        report.view.rows.push(text.to_owned());
        if !matches!(chosen, Ok(Selected::Remembered)) {
            let text = outcome(language, Outcome::NotRemembered);
            report.view.rows.push(text.to_owned());
        }
        Ok(report)
    }

    /// Exactly what the host reports. Nothing was stored in all these cases.
    async fn threads_refused(&mut self, result: &Answered) -> Result<Report, String> {
        let notice = match result {
            Answered::Conflict {} => Outcome::Changed,
            Answered::Protected {} => Outcome::Protected,
            Answered::Refused { reason } => Outcome::Refused(*reason),
            _ => return Err(CHANGED.into()),
        };
        self.threads_list(false, Some(notice)).await
    }

    /// Newest page of the named conversation on display. The first
    /// conversation version is never asked, because it knows only the main one.
    pub(in super::super) async fn thread_latest(&mut self) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let thread = self.thread().ok_or(CHANGED)?;
        self.history = None;
        self.inbox_snapshot = None;
        self.threads.page = None;
        match self.thread_walk(&thread, Target::Newest).await? {
            Walked::Page(shown) => self.thread_display(&shown, true),
            other => self.thread_left(other).await,
        }
    }

    pub(in super::super) async fn thread_older(&mut self) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let thread = self.thread().ok_or(CHANGED)?;
        let page = self.threads.page.take().ok_or(CHANGED)?;
        let first = page.messages.first().ok_or(CHANGED)?;
        match self
            .thread_walk(&thread, Target::Before(first.id.as_str()))
            .await?
        {
            Walked::Page(shown) => self.thread_display(&shown, false),
            other => self.thread_left(other).await,
        }
    }

    /// The next part of one message on display.
    pub(in super::super) async fn thread_more(&mut self, index: usize) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let thread = self.thread().ok_or(CHANGED)?;
        let mut page = self.threads.page.take().ok_or(CHANGED)?;
        let item = page.messages.get(index).ok_or(CHANGED)?.id.clone();
        let parts = *page.parts.get(index).ok_or(CHANGED)?;
        let target = Target::Part {
            item: item.as_str(),
            parts,
        };
        let shown = match self.thread_walk(&thread, target).await? {
            Walked::Page(shown) => shown,
            other => return self.thread_left(other).await,
        };
        let message = shown.messages.first().ok_or(CHANGED)?;
        let more = shown.more.first().copied().ok_or(CHANGED)?;
        page.parts[index] = parts.checked_add(1).ok_or(CHANGED)?;
        let mut report = self.thread_report()?;
        let data = self.thread_row(&mut report, index, message, page.parts[index], more)?;
        report.view.status = self.label("personal.back", "F5 Latest messages").into();
        report.json["data"] = json!({
            "messages": [data], "before": null, "review": null, "continuity": "replay",
        });
        self.threads.page = Some(page);
        Ok(report)
    }

    /// What is shown when the page itself is not there any more.
    async fn thread_left(&mut self, walked: Walked) -> Result<Report, String> {
        let notice = match walked {
            Walked::Moved => Outcome::Moved,
            Walked::NotOffered => {
                self.threads.offered = Some(false);
                Outcome::NotOffered
            }
            Walked::Unknown => {
                if let Some(thread) = self.thread() {
                    self.drop_copy(&thread)?;
                }
                Outcome::Refused(AssistantThreadRefusal::Unknown)
            }
            Walked::Page(_) => return Err(CHANGED.into()),
        };
        if notice != Outcome::Moved {
            self.enter_thread(None)?;
        }
        let mut report = self.thread_shown().await?;
        let text = outcome(self.language, notice);
        report.view.rows.insert(0, text.to_owned());
        Ok(report)
    }

    /// Walks from the newest page on one fresh visit, which ends here.
    async fn thread_walk(&self, thread: &ThreadId, target: Target<'_>) -> Result<Walked, String> {
        let limit = page_size()?;
        self.verify().await?;
        let mut chat = match self.client.open_conversation_v2(&self.selection).await {
            Ok(chat) => chat,
            Err(error) if missing(&error) == Some(Missing::Function) => {
                return Ok(Walked::NotOffered);
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        let mut cursor = None;
        let mut passed = false;
        for _ in 0..MAX_PAGES {
            self.verify().await?;
            let page = match chat.page(Some(thread), cursor.as_ref(), limit).await {
                Ok(page) => page,
                Err(SdkError::RemoteCall(RemoteCallErrorKind::NotFound)) => {
                    return Ok(Walked::Unknown);
                }
                Err(_) => return Err(UNAVAILABLE.into()),
            };
            self.verify().await?;
            if page.messages.len() != page.continuations.len() {
                return Err(CHANGED.into());
            }
            let mut shown = Shown {
                more: page.continuations.iter().map(Option::is_some).collect(),
                messages: page.messages,
                older: page.next.is_some(),
                can_submit: page.can_submit,
            };
            let wanted = match target {
                Target::Before(item) | Target::Part { item, .. } if !passed => item,
                _ => return Ok(Walked::Page(shown)),
            };
            let found = shown
                .messages
                .iter()
                .position(|message| message.id.as_str() == wanted);
            match (target, found) {
                (Target::Part { parts, .. }, Some(at)) => {
                    let mut message = shown.messages.swap_remove(at);
                    let mut next = page.continuations.into_iter().nth(at).flatten();
                    for _ in 0..parts {
                        let Some(part) = next.take() else {
                            return Ok(Walked::Moved);
                        };
                        let read = chat
                            .history_part(Some(thread), &part)
                            .await
                            .map_err(|_| UNAVAILABLE)?;
                        self.verify().await?;
                        if read.message.id != message.id || read.message.role != message.role {
                            return Err(CHANGED.into());
                        }
                        message.text = read.message.text;
                        message.truncated = read.message.truncated;
                        next = read.next;
                    }
                    return Ok(Walked::Page(Shown {
                        messages: vec![message],
                        more: vec![next.is_some()],
                        older: false,
                        can_submit: false,
                    }));
                }
                // A new message moves the borders of the pages.
                (_, Some(at)) if at > 0 => {
                    shown.messages.truncate(at);
                    shown.more.truncate(at);
                    return Ok(Walked::Page(shown));
                }
                (_, found) => passed = found.is_some(),
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(Walked::Moved),
            }
        }
        Ok(Walked::Moved)
    }

    fn thread_report(&self) -> Result<Report, String> {
        let mut report = self.report(
            self.label("personal.conversation", "Conversation"),
            json!({}),
        )?;
        let text = no_files(self.language);
        report.view.rows.push(text.to_owned());
        Ok(report)
    }

    /// The same rows as in the main conversation, without its notes.
    fn thread_display(&mut self, shown: &Shown, latest: bool) -> Result<Report, String> {
        let messages = plain(&shown.messages);
        let slot = self.store.state().current()?;
        let position = if latest {
            continuity(&messages, slot.anchor.as_deref())
        } else {
            "replay"
        };
        let writable = latest
            && shown.can_submit
            && slot.pending.is_none()
            && self.require(Capability::SendMessage).is_ok();
        let review = if writable {
            Some(self.page_review(&messages)?)
        } else {
            None
        };
        let next = messages.first().filter(|_| shown.older);
        let next = next.map(|message| message.id.as_str().to_owned());
        let mut report = self.thread_report()?;
        report.view.latest = latest;
        report.view.older = next.is_some();
        if position == "gap" {
            report.view.rows.push(
                self.label(
                    "personal.gap",
                    "Your previous position is outside this page. F6 loads older messages.",
                )
                .into(),
            );
        }
        if messages.is_empty() {
            report.view.rows.push(
                self.label("personal.empty", "No visible messages yet.")
                    .into(),
            );
        }
        let mut data = Vec::new();
        for (index, (message, more)) in shown.messages.iter().zip(&shown.more).enumerate() {
            data.push(self.thread_row(&mut report, index, message, 1, *more)?);
        }
        if review.is_none() && report.view.status.is_empty() {
            report.view.status = if latest {
                self.label(
                    "personal.readonly",
                    "You can read this conversation on this device.",
                )
                .into()
            } else {
                self.label("personal.back", "F5 Latest messages").into()
            };
        }
        report.json["data"] = json!({
            "messages": data, "before": next, "review": review, "continuity": position,
        });
        report.view.submit_review = review;
        if latest && let Some(last) = messages.last() {
            let id = last.id.as_str().to_owned();
            self.store.edit(|state| {
                state.current_mut()?.anchor = Some(id);
                Ok(())
            })?;
        }
        self.threads.page = Some(ThreadPage {
            parts: vec![1; messages.len()],
            messages,
        });
        if latest {
            let newest = super::transcript::copied_thread(&shown.messages, &shown.more);
            self.keep_copy(&mut report, newest);
        }
        Ok(report)
    }

    fn thread_row(
        &self,
        report: &mut Report,
        index: usize,
        message: &AssistantHistoryV2Message,
        part: u16,
        more: bool,
    ) -> Result<Value, String> {
        let user = matches!(message.role, AssistantHistoryRole::User);
        let mut name = if user {
            self.label("personal.you", "You").to_owned()
        } else {
            self.selected()?.display_name.clone()
        };
        let recorded_at = message.recorded_at.map(|time| time.to_string());
        if let Some(time) = &recorded_at {
            name = format!("{name} · {time}");
        }
        if let Some(used) = &message.tools {
            name = format!("{name} · {}", used_tools_text(self.language, used));
        }
        if part > 1 {
            name = self.translated(
                "personal.part",
                "{name} · Part {part}",
                &[("name", &name), ("part", &part.to_string())],
            );
        }
        if more {
            name = format!("{name} · {}", self.label("personal.more", "More parts"));
        } else if message.truncated {
            name = format!("{name} · {}", self.label("personal.truncated", "Truncated"));
        }
        let body = if user {
            self.with_sources(&message.text)
        } else {
            message.text.clone()
        };
        let body = body.replace('\n', "\n    ");
        report.view.rows.push(format!("{name}  ·  {body}"));
        if more {
            report.view.options.push(OptionRow {
                label: self.translated(
                    "personal.open_part",
                    "Message {item} · Open part {part}",
                    &[
                        ("item", &(index + 1).to_string()),
                        ("part", &(u32::from(part) + 1).to_string()),
                    ],
                ),
                command: Command::Continue(index),
                confirmation: None,
            });
        }
        Ok(json!({
            "id": message.id.as_str(), "origin": if user { "user" } else { "assistant" },
            "text": message.text, "part": part, "truncated": message.truncated,
            "has_more": more, "recorded_at": recorded_at, "tools": message.tools,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn listed() -> serde_json::Result<Vec<AssistantThreadRow>> {
        serde_json::from_value(json!([
            {"revision":0,"archived":false},
            {"thread":"house","name":"House","revision":3,"archived":false},
            {"thread":"trip","name":"Trip","revision":2,"archived":true},
        ]))
    }

    fn commands(options: &[OptionRow]) -> Vec<&'static str> {
        let kinds = options.iter().map(|option| match &option.command {
            Command::Domain(Domain::Threads(action)) => match action {
                Action::Open => "open",
                Action::Archived => "archived",
                Action::Switch { thread: None } => "main",
                Action::Switch { .. } => "switch",
                Action::Preview {
                    change: Change::SetArchived { archived: true, .. },
                } => "archive",
                Action::Preview { .. } => "restore",
                Action::Apply(_) => "apply",
            },
            Command::EditNote(_) => "edit",
            _ => "other",
        });
        kinds.collect()
    }

    #[test]
    fn a_refused_call_is_no_missing_function() {
        let call = |kind| missing(&SdkError::RemoteCall(kind));
        assert_eq!(
            call(RemoteCallErrorKind::AuthorityDenied),
            Some(Missing::Right)
        );
        assert_eq!(
            call(RemoteCallErrorKind::AuthorityRevoked),
            Some(Missing::Right)
        );
        // No answer leaves the function unknown, and an unknown conversation
        // is neither of both.
        assert_eq!(call(RemoteCallErrorKind::Transport), None);
        assert_eq!(call(RemoteCallErrorKind::NotFound), None);
    }

    #[test]
    fn an_open_receipt_stops_only_the_archive_of_its_conversation() -> TestResult {
        let change = |thread: &str, archived| {
            AssistantThreadId::parse(thread).map(|thread| Change::SetArchived {
                thread,
                expected: 3,
                archived,
            })
        };
        let pending = |thread: &str| thread == "house";
        assert!(blocked(&change("house", true)?, pending));
        assert!(!blocked(&change("house", false)?, pending));
        assert!(!blocked(&change("trip", true)?, pending));
        let create = Change::Create {
            name: "House".into(),
        };
        assert!(!blocked(&create, |_| true));
        Ok(())
    }

    #[test]
    fn the_last_conversation_reopens_only_while_it_is_listed() -> TestResult {
        let rows = listed()?;
        let next = |active, stored, pending| {
            reopened(&rows, active, stored, pending).map(|thread| thread.as_str().to_owned())
        };
        assert_eq!(next(Some("house"), None, false).as_deref(), Some("house"));
        assert_eq!(next(None, Some("house"), false).as_deref(), Some("house"));
        // An open receipt keeps the main conversation on display.
        assert_eq!(next(Some("house"), None, true), None);
        for closed in ["trip", "unknown"] {
            assert_eq!(next(Some(closed), None, false), None);
        }
        assert_eq!(next(None, None, false), None);
        Ok(())
    }

    #[test]
    fn a_device_without_the_right_can_only_switch() -> TestResult {
        let english = UiLanguage::English;
        let rows = listed()?;
        let shown = Some("house");
        let (_, options) = open_page(english, &rows, shown, true, |thread| thread.is_none());
        assert_eq!(
            commands(&options),
            ["main", "switch", "edit", "edit", "archive", "archived"]
        );
        assert_eq!(options[0].label, "Main conversation · Receipt open");
        assert_eq!(options[1].label, "House · On display");
        // The main conversation can neither be renamed nor archived.
        let (_, options) = open_page(english, &rows, None, true, |_| false);
        assert_eq!(commands(&options), ["main", "switch", "edit", "archived"]);
        let (lines, options) = open_page(english, &rows, shown, false, |_| false);
        assert_eq!(commands(&options), ["main", "switch", "archived"]);
        assert_eq!(lines.len(), 2);
        let (lines, options) = archived_page(english, &rows, true);
        assert_eq!(commands(&options), ["restore", "open"]);
        assert_eq!(lines, ["Trip"]);
        let (_, options) = archived_page(english, &rows, false);
        assert_eq!(commands(&options), ["open"]);
        Ok(())
    }
}
