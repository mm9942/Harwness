//! Projects of the selected assistant that have a memory of their own. The
//! list, every state and the conversation behind a project live on the host.
//! Opening is safe to repeat by hand. An empty memory is started exactly once.
//!
//! Creating and changing a project is a matter of the pane, which gets a
//! connection of its own for it. No key, name or ID reaches a log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_config::UiLanguage;
use harw_protocol::project_memory::{ProjectId, ProjectMemoryState, negotiated};
use harw_protocol::session_wire::ProjectSummary;
use harw_tui::hosted::personal::slots::{
    Domain,
    projects::{self as text, Action, Manager, Outcome, Start},
    threads,
};
use harwness_sdk::{
    AssistantInstanceKey, AssistantProjectAction as Call, AssistantProjectRefusal as Refusal,
    AssistantProjectReply as Reply, AssistantProjectResult as Answered, AssistantProjectRow as Row,
    AssistantThreadId, AssistantThreadRefusal, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError, ThreadId,
};
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, View, projection_deadline,
};
use super::{Handled, Slot};

/// The list is optional. A slow answer must not hold back the conversation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Limit for the connection and the search before the dialog opens.
const MANAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// A page of a project reads the list again after this time.
const STALE: Duration = Duration::from_secs(60);
/// Most pages of projects searched for the settings of one.
const MAX_PAGES: usize = 5;

pub(super) const SLOT: Slot<Action> = Slot {
    // The conversation of a project can always be left again.
    available: |chat| {
        chat.require(Capability::ReadConversation).is_ok()
            && (chat.projects.offered == Some(true) || chat.assistant_projects_shown().is_some())
    },
    menu: true,
    header,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.assistant_projects_run(action))
}

/// Only in the conversation of a project.
fn header(chat: &Chat) -> Option<String> {
    let thread = chat.assistant_projects_shown()?;
    let known = chat.projects.row(&thread);
    Some(text::header(
        chat.language,
        known.map(|row| (row.state, row.settings)),
    ))
}

/// What is known about the projects of the selected assistant.
#[derive(Default)]
pub(in super::super) struct State {
    /// `None` while the host has not answered.
    offered: Option<bool>,
    /// The host was asked once for this selection.
    asked: bool,
    /// Whether this device may send.
    writable: bool,
    rows: Vec<Row>,
    /// When the host last listed `rows`.
    checked: Option<Instant>,
    /// Whether a connection offers the management. `None` while unknown.
    manage: Option<bool>,
    /// When a connection was last asked for that.
    manage_tried: Option<Instant>,
    /// The conversation before the project, for this one assistant.
    left: Option<(AssistantInstanceKey, Option<ThreadId>)>,
}

impl State {
    /// Everything else belongs to the grant that ended.
    pub(in super::super) fn retire(&mut self) {
        *self = Self {
            left: self.left.take(),
            ..Self::default()
        };
    }

    fn row(&self, thread: &ThreadId) -> Option<&Row> {
        self.rows
            .iter()
            .find(|row| row.thread.as_str() == thread.as_str())
    }

    fn state_of(&self, project: &ProjectId) -> Option<ProjectMemoryState> {
        let row = self.rows.iter().find(|row| row.project_id == *project)?;
        Some(row.state)
    }

    /// Whether a connection should be asked for the management now. After one
    /// without an answer the list does not wait again for a while.
    fn asks_manage(&self) -> bool {
        self.manage.is_none()
            && self
                .manage_tried
                .is_none_or(|tried| tried.elapsed() >= STALE)
    }

    /// Why nothing can be written in this project. `None` also while the host
    /// has not listed it, because the host decides about every message.
    fn blocked(&self, thread: &ThreadId) -> Option<Outcome> {
        self.checked?;
        match self.row(thread) {
            Some(row) => Outcome::blocking(row.state),
            None => Some(Outcome::Gone),
        }
    }

    /// Where leaving leads. Another assistant never sees this one's.
    fn back(&self, instance: &AssistantInstanceKey) -> Option<ThreadId> {
        let (owner, thread) = self.left.as_ref()?;
        thread.clone().filter(|_| owner == instance)
    }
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

struct List {
    rows: Vec<Row>,
    writable: bool,
    until: Instant,
}

impl List {
    fn find(&self, project: &ProjectId) -> Option<&Row> {
        self.rows.iter().find(|row| row.project_id == *project)
    }
}

enum Listed {
    Rows(List),
    Refused(Refusal),
    Missing(Missing),
    Unavailable,
}

fn thread_id(thread: &AssistantThreadId) -> Result<ThreadId, String> {
    ThreadId::try_from_str(thread.as_str()).map_err(|_| CHANGED.into())
}

/// Whether a stored conversation belongs to a project. A named one never does.
fn is_project(thread: &ThreadId) -> bool {
    AssistantThreadId::parse(thread.as_str()).is_ok_and(|thread| thread.project_part().is_some())
}

/// How the chosen project is entered.
#[derive(Debug, Eq, PartialEq)]
enum Entry {
    /// The host prepares its conversation first.
    Open,
    Read,
    Refuse(Outcome),
}

fn entry(state: ProjectMemoryState, writable: bool) -> Entry {
    match (state, Outcome::blocking(state)) {
        (_, None) if writable => Entry::Open,
        (_, None) | (ProjectMemoryState::Deleted, _) => Entry::Read,
        (_, Some(outcome)) => Entry::Refuse(outcome),
    }
}

/// The opened project, or how the attempt ended. `None`: no usable answer.
fn opened(result: Option<Answered>, project: &ProjectId) -> Result<Row, Outcome> {
    match result {
        Some(Answered::Opened { row }) if row.project_id == *project => Ok(row),
        Some(Answered::Refused { reason }) => Err(Outcome::Refused(reason)),
        Some(Answered::Protected {}) => Err(Outcome::Protected),
        _ => Err(Outcome::Unopened),
    }
}

/// The project with its new memory, or how the only attempt ended.
fn started(result: Option<Answered>, project: &ProjectId) -> Result<Row, Outcome> {
    match result {
        Some(Answered::Started { row }) if row.project_id == *project => Ok(row),
        Some(Answered::Conflict { .. }) => Err(Outcome::Changed),
        Some(Answered::Refused { reason }) => Err(Outcome::Refused(reason)),
        Some(Answered::Protected {}) => Err(Outcome::Protected),
        _ => Err(Outcome::Unconfirmed),
    }
}

/// The key of a project as the host lists it. It is never derived. With
/// several folders the one that has the memory comes first. A locked project
/// is decided at the folder that waits for it, which has no memory.
fn project_key(
    listed: &[ProjectSummary],
    project: &ProjectId,
    state: Option<ProjectMemoryState>,
) -> Option<String> {
    let found: Vec<_> = listed
        .iter()
        .filter_map(|row| {
            let memory = row.memory.as_ref()?;
            (memory.project_id.as_ref() == Some(project) && !row.project_key.is_empty())
                .then_some((row, memory))
        })
        .collect();
    let locked = ProjectMemoryState::Locked;
    let waiting = found.iter().find(|(_, memory)| {
        state == Some(locked) && memory.state == locked && memory.part_id.is_none()
    });
    let (row, _) = waiting
        .or_else(|| found.iter().find(|(_, memory)| memory.part_id.is_some()))
        .or_else(|| found.first())?;
    Some(row.project_key.clone())
}

/// Why the host has no page of a project it lists. A deleted memory alone is
/// no reason, because its chat stays readable.
fn no_page(state: ProjectMemoryState) -> Outcome {
    match Outcome::blocking(state) {
        Some(why) if state != ProjectMemoryState::Deleted => why,
        _ => Outcome::NoConversation,
    }
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::Projects(action)),
        confirmation: None,
    }
}

fn offer_start(language: UiLanguage, row: &Row) -> OptionRow {
    let (label, question) = text::start_empty(language, &row.label);
    OptionRow {
        confirmation: Some(question),
        ..offer(
            label,
            Action::StartEmpty {
                project: row.project_id.clone(),
                expected: row.revision,
            },
        )
    }
}

type Lines = (Vec<String>, Vec<OptionRow>);

/// What the list shows besides its rows.
struct Around<'a> {
    /// Conversation on display.
    shown: Option<&'a str>,
    /// Name of the conversation to return to from a project.
    back: Option<String>,
    writable: bool,
    manage: Option<bool>,
}

/// One row for each project. Only a readable one can be chosen.
fn list_page(
    language: UiLanguage,
    list: &[Row],
    around: Around<'_>,
    pending: impl Fn(&str) -> bool,
) -> Lines {
    let above = if list.is_empty() {
        text::empty(language)
    } else {
        text::hint(language)
    };
    let mut rows = vec![above.to_owned()];
    if !around.writable {
        rows.push(text::read_only(language).to_owned());
    }
    let mut options = Vec::new();
    if let Some(name) = &around.back {
        options.push(offer(text::back(language, name), Action::Leave));
    }
    for item in list {
        let id = item.thread.as_str();
        let label = text::row(
            language,
            &item.label,
            item.state,
            around.shown == Some(id),
            pending(id),
        );
        if matches!(entry(item.state, around.writable), Entry::Refuse(_)) {
            rows.push(label);
            continue;
        }
        let project = item.project_id.clone();
        options.push(offer(label, Action::Enter { project }));
        if item.state == ProjectMemoryState::Deleted && around.writable {
            options.push(offer_start(language, item));
        }
    }
    if around.writable && around.manage == Some(true) {
        options.push(offer(text::new_project(language), Action::New));
        let changeable = list.iter().filter(|item| {
            matches!(
                item.state,
                ProjectMemoryState::Isolated | ProjectMemoryState::Locked
            )
        });
        options.extend(changeable.map(|item| {
            let project = item.project_id.clone();
            offer(
                text::settings(language, &item.label),
                Action::Settings { project },
            )
        }));
    }
    (rows, options)
}

/// Takes the composer and the live reply away from a page that cannot be
/// written in, and says why.
fn close_page(language: UiLanguage, view: &mut View, why: Outcome, row: Option<&Row>) {
    view.submit_review = None;
    view.live = None;
    view.rows.push(text::outcome(language, why).to_owned());
    if let Some(row) = row.filter(|row| row.state == ProjectMemoryState::Deleted) {
        view.options.push(offer_start(language, row));
    }
    view.options.push(offer(text::all(language), Action::Open));
}

impl Chat {
    async fn assistant_projects_run(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        match action {
            Action::Open => self.assistant_projects_list(None).await,
            Action::Enter { project } => self.assistant_projects_enter(&project).await,
            Action::Leave => self.assistant_projects_leave().await,
            Action::StartEmpty { project, expected } => {
                self.assistant_projects_start_empty(project, expected).await
            }
            Action::New => self.assistant_projects_manage(None).await,
            Action::Settings { project } => self.assistant_projects_manage(Some(&project)).await,
        }
    }

    /// The conversation on display if it belongs to a project.
    pub(in super::super) fn assistant_projects_shown(&self) -> Option<ThreadId> {
        self.thread().filter(is_project)
    }

    /// Whether the project on display is known to take no message.
    pub(in super::super) fn assistant_projects_blocked(&self) -> bool {
        self.assistant_projects_shown()
            .is_some_and(|thread| self.projects.blocked(&thread).is_some())
    }

    /// Finds out whether the host has the function and keeps a project on
    /// display. The last named conversation opens only without a project.
    pub(in super::super) async fn assistant_projects_reopen(&mut self) -> Result<(), String> {
        self.assistant_projects_probe().await;
        let Some(project) = self.assistant_projects_shown() else {
            return self.open_threads().await;
        };
        if self.permissions.is_none() || self.projects.offered == Some(false) {
            return self.enter_thread(None);
        }
        // Otherwise the last named conversation would replace the project.
        self.threads.opened = Some(self.selected()?.instance.key.clone());
        self.open_threads().await?;
        self.enter_thread(Some(project))
    }

    /// Best effort, once for each selection.
    async fn assistant_projects_probe(&mut self) {
        if self.projects.asked
            || self.permissions.is_none()
            || self.require(Capability::ReadConversation).is_err()
        {
            return;
        }
        self.projects.asked = true;
        self.assistant_projects_check().await;
    }

    /// Reads the list for a page that does not depend on it. Without an answer
    /// everything stays as it was.
    async fn assistant_projects_check(&mut self) {
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let read = self.assistant_projects_read();
        let listed = tokio::time::timeout_at(deadline.into(), read).await;
        match listed {
            Ok(Ok(Listed::Rows(list))) => self.assistant_projects_known(&list),
            // The function exists even if it has no list now.
            Ok(Ok(Listed::Refused(_))) => self.projects.offered = Some(true),
            Ok(Ok(Listed::Missing(Missing::Function))) => self.projects.offered = Some(false),
            _ => {}
        }
    }

    /// One exchange. It is never repeated here.
    async fn assistant_projects_call(&self, action: Call) -> Result<Answer, String> {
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
            .project_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < deadline
            });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                return Ok(missing(&error).map_or(Answer::Lost, Answer::Missing));
            }
            _ => return Ok(Answer::Lost),
        };
        // It is stored. No later check can make that uncertain again.
        let stored = matches!(
            reply.result,
            Answered::Opened { .. } | Answered::Started { .. }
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

    /// The result of a write. `None`: it may or may not have arrived.
    async fn assistant_projects_write(&self, action: Call) -> Result<Option<Answered>, String> {
        Ok(match self.assistant_projects_call(action).await? {
            Answer::Reply(reply, _) => Some(reply.result),
            Answer::Missing(_) | Answer::Lost => None,
        })
    }

    async fn assistant_projects_read(&self) -> Result<Listed, String> {
        let (reply, start) = match self.assistant_projects_call(Call::List {}).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => return Ok(Listed::Missing(missing)),
            Answer::Lost => return Ok(Listed::Unavailable),
        };
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        Ok(match reply.result {
            Answered::View { rows } => Listed::Rows(List {
                rows,
                writable: reply.writable,
                until,
            }),
            Answered::Refused { reason } => Listed::Refused(reason),
            _ => Listed::Unavailable,
        })
    }

    fn assistant_projects_known(&mut self, list: &List) {
        self.projects.offered = Some(true);
        self.projects.writable = list.writable;
        self.projects.checked = Some(Instant::now());
        self.projects.rows.clone_from(&list.rows);
        for row in &list.rows {
            self.assistant_projects_named(row);
        }
    }

    /// The header and the local copy name a conversation from this list.
    fn assistant_projects_named(&mut self, row: &Row) {
        let id = row.thread.as_str();
        self.threads.names.retain(|(known, _)| known != id);
        self.threads.names.push((id.to_owned(), row.label.clone()));
    }

    /// Replaces one row with what the host just answered.
    fn assistant_projects_updated(&mut self, row: &Row) {
        self.assistant_projects_named(row);
        self.projects
            .rows
            .retain(|known| known.project_id != row.project_id);
        self.projects.rows.push(row.clone());
    }

    fn assistant_projects_pending(&self, thread: &str) -> bool {
        let Ok(slot) = self.store.state().current() else {
            return false;
        };
        if slot
            .thread
            .as_ref()
            .is_some_and(|shown| shown.as_str() == thread)
        {
            return slot.pending.is_some();
        }
        slot.resting.iter().any(|rest| {
            rest.pending.is_some()
                && rest
                    .thread
                    .as_ref()
                    .is_some_and(|rest| rest.as_str() == thread)
        })
    }

    fn assistant_projects_back(&self) -> Result<Option<ThreadId>, String> {
        Ok(self.projects.back(&self.selected()?.instance.key))
    }

    /// Name of the conversation from before the project.
    fn assistant_projects_back_name(&self) -> Result<String, String> {
        let Some(thread) = self.assistant_projects_back()? else {
            return Ok(threads::name(self.language, None));
        };
        let mut names = self.threads.names.iter();
        let known = names.find(|(id, _)| id == thread.as_str());
        Ok(known.map_or_else(
            || threads::title(self.language).to_owned(),
            |(_, name)| name.clone(),
        ))
    }

    /// The current list, with how the last step ended before it.
    async fn assistant_projects_list(&mut self, notice: Option<Outcome>) -> Result<Report, String> {
        let listed = self.assistant_projects_read().await?;
        self.assistant_projects_page(listed, notice).await
    }

    async fn assistant_projects_page(
        &mut self,
        listed: Listed,
        notice: Option<Outcome>,
    ) -> Result<Report, String> {
        let language = self.language;
        let list = match listed {
            Listed::Rows(list) => list,
            Listed::Missing(Missing::Function) => {
                self.projects.offered = Some(false);
                if self.assistant_projects_shown().is_some() {
                    self.enter_thread(None)?;
                }
                let mut report = self.history(None, None, None).await?;
                let notices = notice.into_iter().chain([Outcome::NotOffered]);
                let texts = notices.map(|notice| text::outcome(language, notice).to_owned());
                report.view.rows.splice(0..0, texts);
                return Ok(report);
            }
            other => {
                // A withdrawn device grant looks the same, so the permissions
                // are read first.
                if matches!(other, Listed::Missing(Missing::Right)) {
                    self.refresh(None).await?;
                    self.require(Capability::ReadConversation)?;
                }
                let why = match other {
                    Listed::Refused(reason) => {
                        self.projects.offered = Some(true);
                        Outcome::Refused(reason)
                    }
                    _ => Outcome::Unavailable,
                };
                let notices = notice.filter(|notice| *notice != why);
                let status = notice.unwrap_or(why).status();
                let mut report = self.report(text::title(language), json!({ "status": status }))?;
                let notices = notices.into_iter().chain([why]);
                let texts = notices.map(|notice| text::outcome(language, notice).to_owned());
                report.view.rows.extend(texts);
                report
                    .view
                    .options
                    .push(offer(text::all(language), Action::Open));
                if self.assistant_projects_shown().is_some() {
                    let back = text::back(language, &self.assistant_projects_back_name()?);
                    report.view.options.push(offer(back, Action::Leave));
                }
                return Ok(report);
            }
        };
        self.assistant_projects_known(&list);
        let until = list.until;
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        if list.writable {
            self.assistant_projects_probe_manage().await;
        }
        let current = self.thread();
        let back = if self.assistant_projects_shown().is_some() {
            Some(self.assistant_projects_back_name()?)
        } else {
            None
        };
        let around = Around {
            shown: current.as_ref().map(ThreadId::as_str),
            back,
            writable: list.writable,
            manage: self.projects.manage,
        };
        let (rows, options) = list_page(language, &list.rows, around, |thread| {
            self.assistant_projects_pending(thread)
        });
        let status = json!({ "status": notice.map_or("view", Outcome::status) });
        let mut report = self.report(text::title(language), status)?;
        let notice = notice.map(|notice| text::outcome(language, notice).to_owned());
        report.view.rows.extend(notice);
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        Ok(report)
    }

    /// The list after one attempt to change something. Its outcome is shown
    /// even if the selection ended meanwhile.
    async fn assistant_projects_after(&mut self, notice: Outcome) -> Report {
        match self.assistant_projects_list(Some(notice)).await {
            Ok(report) => report,
            Err(_) => Report {
                view: View {
                    title: text::title(self.language).into(),
                    rows: vec![text::outcome(self.language, notice).to_owned()],
                    ..View::default()
                },
                json: json!({"version": 1, "data": {"status": notice.status()}}),
                cli_notes: Vec::new(),
            },
        }
    }

    async fn assistant_projects_enter(&mut self, project: &ProjectId) -> Result<Report, String> {
        let list = match self.assistant_projects_read().await? {
            Listed::Rows(list) => list,
            other => return self.assistant_projects_page(other, None).await,
        };
        self.assistant_projects_known(&list);
        let refused = match list.find(project) {
            None => Outcome::Gone,
            Some(row) => match entry(row.state, list.writable) {
                Entry::Open => {
                    let row = row.clone();
                    return self.assistant_projects_open(&row, None).await;
                }
                Entry::Read => {
                    let row = row.clone();
                    return self.assistant_projects_show(&row).await;
                }
                Entry::Refuse(outcome) => outcome,
            },
        };
        self.assistant_projects_page(Listed::Rows(list), Some(refused))
            .await
    }

    /// Asks the host once for the conversation. `before` is a step that is
    /// already done and is told instead of a failed opening.
    async fn assistant_projects_open(
        &mut self,
        row: &Row,
        before: Option<Outcome>,
    ) -> Result<Report, String> {
        let project = &row.project_id;
        let call = Call::Open {
            project_id: project.clone(),
        };
        let result = match self.assistant_projects_write(call).await {
            Ok(result) => result,
            Err(_) if before.is_some() => None,
            Err(error) => return Err(error),
        };
        match opened(result, project) {
            Ok(row) => {
                self.assistant_projects_updated(&row);
                self.assistant_projects_show(&row).await
            }
            Err(outcome) => Ok(self
                .assistant_projects_after(before.unwrap_or(outcome))
                .await),
        }
    }

    /// Shows the conversation. The host never keeps this choice.
    async fn assistant_projects_show(&mut self, row: &Row) -> Result<Report, String> {
        let next = thread_id(&row.thread)?;
        if !is_project(&next) {
            return Err(CHANGED.into());
        }
        let current = self.thread();
        if !current.as_ref().is_some_and(is_project) {
            self.projects.left = Some((self.selected()?.instance.key.clone(), current));
        }
        self.enter_thread(Some(next))?;
        self.assistant_projects_latest().await
    }

    async fn assistant_projects_leave(&mut self) -> Result<Report, String> {
        let back = self.assistant_projects_back()?;
        self.enter_thread(back)?;
        self.history(None, None, None).await
    }

    /// Sends one request with exactly the confirmed revision.
    async fn assistant_projects_start_empty(
        &mut self,
        project: ProjectId,
        expected: u64,
    ) -> Result<Report, String> {
        let call = Call::StartEmpty {
            project_id: project.clone(),
            expected_revision: expected,
        };
        let result = self.assistant_projects_write(call).await?;
        match started(result, &project) {
            Ok(row) => {
                self.assistant_projects_updated(&row);
                let shown = self
                    .assistant_projects_open(&row, Some(Outcome::Started))
                    .await;
                match shown {
                    Ok(report) => Ok(report),
                    Err(_) => Ok(self.assistant_projects_after(Outcome::Started).await),
                }
            }
            Err(outcome) => Ok(self.assistant_projects_after(outcome).await),
        }
    }

    /// The newest page of the conversation on display. A project that cannot
    /// be read leads to the list or out of it.
    pub(in super::super) async fn assistant_projects_latest(&mut self) -> Result<Report, String> {
        let Some(project) = self.assistant_projects_shown() else {
            return self.history(None, None, None).await;
        };
        if self
            .projects
            .checked
            .is_none_or(|checked| checked.elapsed() >= STALE)
        {
            self.assistant_projects_check().await;
        }
        let read = self.history(None, None, None).await;
        let stays = self.thread().as_ref() == Some(&project);
        match read {
            Ok(report) if stays => Ok(report),
            // The host has no such conversation, so the main one is on display.
            Ok(report) => {
                if self.threads.offered == Some(false) {
                    return Ok(report);
                }
                let Ok(Listed::Rows(list)) = self.assistant_projects_read().await else {
                    return Ok(report);
                };
                self.assistant_projects_known(&list);
                match self.projects.row(&project).map(|row| row.state) {
                    None => Ok(self.assistant_projects_gone(report)),
                    Some(state) => {
                        let why = no_page(state);
                        self.assistant_projects_page(Listed::Rows(list), Some(why))
                            .await
                    }
                }
            }
            Err(error) if error == UNAVAILABLE => {
                let Ok(Listed::Rows(list)) = self.assistant_projects_read().await else {
                    return Err(error);
                };
                self.assistant_projects_known(&list);
                match self.projects.row(&project).map(|row| row.state) {
                    None => {
                        self.enter_thread(None)?;
                        let report = self.history(None, None, None).await?;
                        Ok(self.assistant_projects_gone(report))
                    }
                    Some(state) => match Outcome::blocking(state) {
                        Some(why) => {
                            self.assistant_projects_page(Listed::Rows(list), Some(why))
                                .await
                        }
                        None => Err(error),
                    },
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The main conversation after its project is gone.
    fn assistant_projects_gone(&self, mut report: Report) -> Report {
        let language = self.language;
        let named = threads::refusal(language, AssistantThreadRefusal::Unknown);
        report.view.rows.retain(|row| row != named);
        let gone = text::outcome(language, Outcome::Gone);
        report.view.rows.insert(0, gone.to_owned());
        report
    }

    /// Completes one page of the conversation of a project: what it cannot do,
    /// and no composer while its memory is not in use.
    pub(in super::super) fn assistant_projects_finish(&self, view: &mut View) {
        let Some(thread) = self.assistant_projects_shown() else {
            return;
        };
        // Only a page of messages has this row.
        let named = threads::no_files(self.language);
        let Some(row) = view.rows.iter_mut().find(|row| row.as_str() == named) else {
            return;
        };
        text::limits(self.language).clone_into(row);
        let Some(why) = self.projects.blocked(&thread) else {
            return;
        };
        let row = self.projects.row(&thread);
        let row = row.filter(|_| self.projects.writable);
        close_page(self.language, view, why, row);
        if view.status.is_empty() {
            view.status = self
                .label(
                    "personal.readonly",
                    "You can read this conversation on this device.",
                )
                .into();
        }
    }

    /// [`Self::assistant_projects_finish`] with the machine-readable part.
    pub(in super::super) fn assistant_projects_complete(&self, report: &mut Report) {
        self.assistant_projects_finish(&mut report.view);
        if report.view.submit_review.is_none()
            && self.assistant_projects_blocked()
            && let Some(review) = report
                .json
                .get_mut("data")
                .and_then(|data| data.get_mut("review"))
        {
            *review = Value::Null;
        }
    }

    /// A message with facts of the general memory never goes into a project.
    /// Nothing was sent, so the typed text comes back.
    pub(in super::super) async fn assistant_projects_no_facts(&mut self) -> Result<View, String> {
        self.preview = None;
        let rows = self.refresh(None).await?;
        if self.selection.selected().is_none() {
            self.retire();
            return Ok(self.chooser(&rows)?.view);
        }
        let mut view = self.assistant_projects_latest().await?.view;
        self.assistant_projects_finish(&mut view);
        // An older notice would replace the status below.
        self.live.notice = None;
        // At the end of the page, where the newest message is on display.
        let limits = text::limits(self.language);
        view.rows.retain(|row| row != limits);
        view.rows.push(limits.to_owned());
        view.status = limits.to_owned();
        view.recall_refused = true;
        self.verify().await?;
        Ok(view)
    }

    /// Asks one short connection whether projects can be created and changed.
    /// A failed one leaves that unknown and is not repeated at once.
    async fn assistant_projects_probe_manage(&mut self) {
        if !self.projects.asks_manage() {
            return;
        }
        self.projects.manage_tried = Some(Instant::now());
        let connect = self.source.connect_hosted();
        let connected = tokio::time::timeout(PROBE_TIMEOUT, connect).await;
        if let Ok(Ok(port)) = connected {
            self.projects.manage = Some(negotiated(port.connection().hello_ack()));
        }
    }

    /// Hands the pane a connection of its own for a new project, or for the
    /// settings of one. Nothing of it stays here.
    async fn assistant_projects_manage(
        &mut self,
        project: Option<&ProjectId>,
    ) -> Result<Report, String> {
        let manager = self.assistant_projects_manager(project);
        let manager = tokio::time::timeout(MANAGE_TIMEOUT, manager).await;
        let (manager, notice) = match manager {
            Ok(Ok(manager)) => (Some(manager), None),
            Ok(Err(outcome)) => (None, Some(outcome)),
            Err(_) => (None, Some(Outcome::NoManagement)),
        };
        let mut report = self.assistant_projects_list(notice).await?;
        report.view.projects = manager;
        Ok(report)
    }

    async fn assistant_projects_manager(
        &mut self,
        project: Option<&ProjectId>,
    ) -> Result<Manager, Outcome> {
        let selected = self.selected().map_err(|_| Outcome::NoManagement)?;
        let assistant = selected.instance.key.instance_id.clone();
        let port = self.source.connect_hosted().await;
        let port = port.map_err(|_| Outcome::NoManagement)?;
        let offered = negotiated(port.connection().hello_ack());
        self.projects.manage = Some(offered);
        if !offered {
            return Err(Outcome::NoManagement);
        }
        let source = text::source(self.source.clone(), Arc::new(port), assistant.clone());
        let start = match project {
            None => Start::New,
            Some(project) => {
                let mut listed = Vec::new();
                let mut cursor = None;
                for _ in 0..MAX_PAGES {
                    let page = source.projects(cursor.clone()).await;
                    let page = page.map_err(|_| Outcome::NoManagement)?;
                    listed.extend(page.projects);
                    if page.next_cursor.is_none() || page.next_cursor == cursor {
                        break;
                    }
                    cursor = page.next_cursor;
                }
                let state = self.projects.state_of(project);
                let key = project_key(&listed, project, state);
                Start::Project(key.ok_or(Outcome::NoSettings)?)
            }
        };
        Ok(Manager {
            source,
            assistant,
            start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests as fixture;
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ENGLISH: UiLanguage = UiLanguage::English;

    fn hex(digits: &str, count: usize) -> String {
        digits.repeat(count)
    }

    fn project(digits: &str, label: &str, state: &str) -> serde_json::Result<Row> {
        let mut row = json!({
            "project_id": hex(digits, 16), "part_id": hex(digits, 32),
            "thread": format!("project-{}", hex(digits, 32)),
            "label": label, "revision": 3, "state": state,
        });
        if state == "isolated" {
            row["settings"] = json!({
                "read_general": false, "include_unknown_origin": false,
                "read_projects": false, "released": false,
            });
        }
        serde_json::from_value(row)
    }

    fn all_states() -> serde_json::Result<Vec<Row>> {
        [
            ("0a", "Own", "isolated"),
            ("0b", "Folder", "locked"),
            ("0c", "Going", "deleting"),
            ("0d", "Gone", "deleted"),
            ("0e", "Dark", "unavailable"),
            ("0f", "New state", "from_a_newer_host"),
        ]
        .into_iter()
        .map(|(digits, label, state)| project(digits, label, state))
        .collect()
    }

    fn around(writable: bool, manage: Option<bool>) -> Around<'static> {
        Around {
            shown: None,
            back: None,
            writable,
            manage,
        }
    }

    fn commands(options: &[OptionRow]) -> Vec<&'static str> {
        let kinds = options.iter().map(|option| match &option.command {
            Command::Domain(Domain::Projects(action)) => match action {
                Action::Open => "open",
                Action::Enter { .. } => "enter",
                Action::Leave => "leave",
                Action::StartEmpty { .. } => "start",
                Action::New => "new",
                Action::Settings { .. } => "settings",
            },
            _ => "other",
        });
        kinds.collect()
    }

    #[test]
    fn only_a_readable_project_can_be_chosen() -> TestResult {
        let rows = all_states()?;
        for manage in [None, Some(false), Some(true)] {
            let (lines, options) = list_page(ENGLISH, &rows, around(true, manage), |_| false);
            let kinds = commands(&options);
            assert_eq!(kinds[..3], ["enter", "enter", "start"]);
            if manage == Some(true) {
                assert_eq!(kinds[3..], ["new", "settings", "settings"]);
                assert_eq!(options[4].label, "Settings: Own");
                assert_eq!(options[5].label, "Settings: Folder");
            } else {
                assert_eq!(kinds.len(), 3);
            }
            assert_eq!(options[0].label, "Own · Own memory");
            assert_eq!(options[1].label, "Gone · Memory deleted");
            assert_eq!(
                lines[1..],
                [
                    "Folder · Locked",
                    "Going · Being deleted",
                    "Dark · Memory unavailable",
                    "New state · Memory state unknown"
                ]
            );
        }
        // A device that only reads sees no change at all.
        let (lines, options) = list_page(ENGLISH, &rows, around(false, Some(true)), |_| false);
        assert_eq!(commands(&options), ["enter", "enter"]);
        assert_eq!(lines[1], text::read_only(ENGLISH));
        // An empty list says so and is no error.
        let (lines, options) = list_page(ENGLISH, &[], around(true, Some(true)), |_| false);
        assert_eq!(lines, [text::empty(ENGLISH)]);
        assert_eq!(commands(&options), ["new"]);
        Ok(())
    }

    #[test]
    fn the_list_marks_the_project_on_display_and_an_open_receipt() -> TestResult {
        let rows = all_states()?;
        let shown = rows[0].thread.as_str();
        let page = Around {
            shown: Some(shown),
            back: Some("Main conversation".into()),
            ..around(true, None)
        };
        let (_, options) = list_page(ENGLISH, &rows, page, |thread| thread == shown);
        assert_eq!(options[0].label, "Back to Main conversation");
        assert!(matches!(
            options[0].command,
            Command::Domain(Domain::Projects(Action::Leave))
        ));
        assert_eq!(
            options[1].label,
            "Own · Own memory · On display · Receipt open"
        );
        Ok(())
    }

    #[test]
    fn an_empty_memory_starts_only_after_a_question_with_the_shown_revision() -> TestResult {
        let option = offer_start(ENGLISH, &project("0d", "Gone", "deleted")?);
        assert!(
            option
                .confirmation
                .is_some_and(|question| question.contains("Gone"))
        );
        assert!(matches!(
            option.command,
            Command::Domain(Domain::Projects(Action::StartEmpty { project, expected: 3 }))
                if project.as_str() == hex("0d", 16)
        ));
        Ok(())
    }

    #[test]
    fn only_a_refused_hello_is_a_missing_function() {
        let call = |kind| missing(&SdkError::RemoteCall(kind));
        assert_eq!(
            call(RemoteCallErrorKind::AuthorityDenied),
            Some(Missing::Right)
        );
        assert_eq!(
            call(RemoteCallErrorKind::AuthorityRevoked),
            Some(Missing::Right)
        );
        assert_eq!(call(RemoteCallErrorKind::Transport), None);
        assert_eq!(call(RemoteCallErrorKind::NotFound), None);
    }

    #[test]
    fn every_state_is_entered_in_its_own_way() {
        use ProjectMemoryState as S;
        assert_eq!(entry(S::Isolated, true), Entry::Open);
        assert_eq!(entry(S::Isolated, false), Entry::Read);
        for writable in [true, false] {
            assert_eq!(entry(S::Deleted, writable), Entry::Read);
            for state in [
                S::Locked,
                S::Deleting,
                S::Unavailable,
                S::Unknown,
                S::Ordinary,
            ] {
                assert!(matches!(entry(state, writable), Entry::Refuse(_)));
            }
        }
    }

    #[test]
    fn an_unclear_answer_is_neither_done_nor_refused() -> TestResult {
        let row = project("0a", "Own", "isolated")?;
        let own = row.project_id.clone();
        let other = project("0b", "Folder", "isolated")?;
        assert!(opened(Some(Answered::Opened { row: row.clone() }), &own).is_ok());
        assert!(started(Some(Answered::Started { row: row.clone() }), &own).is_ok());
        // Neither leads to a second request: only a started one goes on.
        let end = |result| started(result, &own).err();
        assert_eq!(end(None), Some(Outcome::Unconfirmed));
        assert_eq!(
            end(Some(Answered::Conflict { revision: 4 })),
            Some(Outcome::Changed)
        );
        assert_eq!(end(Some(Answered::Protected {})), Some(Outcome::Protected));
        assert_eq!(
            end(Some(Answered::Started { row: other.clone() })),
            Some(Outcome::Unconfirmed)
        );
        assert_eq!(opened(None, &own).err(), Some(Outcome::Unopened));
        assert_eq!(
            opened(Some(Answered::Opened { row: other }), &own).err(),
            Some(Outcome::Unopened)
        );
        assert_eq!(
            opened(
                Some(Answered::Refused {
                    reason: Refusal::Locked
                }),
                &own
            )
            .err(),
            Some(Outcome::Refused(Refusal::Locked))
        );
        Ok(())
    }

    #[test]
    fn the_key_comes_from_the_folder_that_has_the_memory() -> TestResult {
        use ProjectMemoryState as S;
        let summary = |key: &str, project: Option<(&str, &str)>, part: bool| {
            let mut row = json!({
                "project_key": key, "label": "Garden", "session_count": 0,
                "last_activity": "2030-01-01T10:00:00Z", "active_count": 0,
            });
            if let Some((digits, state)) = project {
                row["memory"] = json!({ "state": state, "project_id": hex(digits, 16) });
                if part {
                    row["memory"]["part_id"] = json!(hex(digits, 32));
                }
            }
            serde_json::from_value::<ProjectSummary>(row)
        };
        let wanted = ProjectId::parse(&hex("0a", 16)).map_err(|error| error.to_string())?;
        let rows = [
            summary("plain", None, false)?,
            summary("other", Some(("0b", "locked")), false)?,
            summary("folder", Some(("0a", "locked")), false)?,
            summary("own", Some(("0a", "isolated")), true)?,
        ];
        for state in [Some(S::Isolated), Some(S::Deleted), None] {
            let key = |rows: &[ProjectSummary]| project_key(rows, &wanted, state);
            assert_eq!(key(&rows).as_deref(), Some("own"));
            assert_eq!(key(&rows[..3]).as_deref(), Some("folder"));
            // Nothing is derived from the ID.
            assert_eq!(key(&rows[..2]), None);
        }
        // After a move the decision belongs to the new folder, wherever the
        // host lists it.
        let moved = [
            summary("own", Some(("0a", "locked")), true)?,
            summary("folder", Some(("0a", "locked")), false)?,
        ];
        let key = |rows: &[ProjectSummary], state| project_key(rows, &wanted, Some(state));
        assert_eq!(key(&moved, S::Locked).as_deref(), Some("folder"));
        assert_eq!(key(&moved, S::Isolated).as_deref(), Some("own"));
        // Without such a folder the project itself is shown.
        assert_eq!(key(&moved[..1], S::Locked).as_deref(), Some("own"));
        assert_eq!(key(&rows[..2], S::Locked), None);
        Ok(())
    }

    #[test]
    fn a_management_without_an_answer_is_not_asked_again_at_once() {
        let mut state = State::default();
        assert!(state.asks_manage());
        state.manage_tried = Some(Instant::now());
        assert!(!state.asks_manage());
        // It stays unknown and is not taken for a missing function.
        assert_eq!(state.manage, None);
        state.manage_tried = Instant::now().checked_sub(STALE);
        assert!(state.asks_manage());
        state.manage = Some(false);
        assert!(!state.asks_manage());
        state = State {
            manage_tried: Some(Instant::now()),
            ..State::default()
        };
        state.retire();
        assert!(state.asks_manage());
    }

    #[test]
    fn leaving_returns_only_the_same_assistant_to_its_conversation() -> TestResult {
        let own = fixture::row("own")?.instance.key;
        let other = fixture::row("other")?.instance.key;
        let house = ThreadId::try_from_str("house").map_err(|error| error.to_string())?;
        let mut state = State {
            offered: Some(true),
            asked: true,
            rows: all_states()?,
            checked: Some(Instant::now()),
            manage: Some(true),
            left: Some((own.clone(), Some(house.clone()))),
            ..State::default()
        };
        state.retire();
        assert!(state.offered.is_none() && !state.asked && state.rows.is_empty());
        assert!(state.checked.is_none() && state.manage.is_none());
        assert_eq!(state.back(&own), Some(house));
        assert_eq!(state.back(&other), None);
        state.left = Some((own.clone(), None));
        assert_eq!(state.back(&own), None);
        Ok(())
    }

    #[test]
    fn a_stored_project_is_told_from_a_named_conversation() -> TestResult {
        let thread =
            |value: String| ThreadId::try_from_str(value).map_err(|error| error.to_string());
        assert!(is_project(&thread(format!("project-{}", hex("0a", 32)))?));
        for named in ["house", "project-house", "project"] {
            assert!(!is_project(&thread(named.to_owned())?), "{named}");
        }
        Ok(())
    }

    #[test]
    fn a_state_is_known_only_from_the_host() -> TestResult {
        let rows = all_states()?;
        let (own, deleted) = (thread_id(&rows[0].thread)?, thread_id(&rows[3].thread)?);
        let mut state = State::default();
        assert_eq!(state.blocked(&own), None);
        assert!(state.row(&own).is_none());
        state.rows = rows;
        state.checked = Some(Instant::now());
        assert_eq!(state.blocked(&own), None);
        assert_eq!(
            state.blocked(&deleted),
            Some(Outcome::Refused(Refusal::Deleted))
        );
        state.rows.clear();
        assert_eq!(state.blocked(&own), Some(Outcome::Gone));
        // Without a page a deleted project does not promise a readable chat.
        for state in [ProjectMemoryState::Isolated, ProjectMemoryState::Deleted] {
            assert_eq!(no_page(state), Outcome::NoConversation);
        }
        assert_eq!(
            no_page(ProjectMemoryState::Locked),
            Outcome::Refused(Refusal::Locked)
        );
        Ok(())
    }

    #[test]
    fn the_page_of_a_deleted_project_has_no_composer() -> TestResult {
        let deleted = project("0d", "Gone", "deleted")?;
        let why = Outcome::Refused(Refusal::Deleted);
        for writable in [true, false] {
            let mut view = View {
                rows: vec!["Hello".into()],
                submit_review: Some("page".into()),
                latest: true,
                ..View::default()
            };
            close_page(ENGLISH, &mut view, why, writable.then_some(&deleted));
            assert!(view.submit_review.is_none() && view.live.is_none());
            assert_eq!(view.rows[0], "Hello");
            assert!(view.rows[1].contains("You can still read the chat"));
            let expected: &[&str] = if writable {
                &["start", "open"]
            } else {
                &["open"]
            };
            assert_eq!(commands(&view.options), expected);
        }
        Ok(())
    }
}
