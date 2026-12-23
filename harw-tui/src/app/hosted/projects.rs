//! `/project` in the hosted chat: the connection behind the project dialog,
//! its background work and the memory mark of the selected chat.
//!
//! A change is written to the local journal, handed to the host exactly once
//! and never aborted, whatever happens to the dialog, the chat or the worker.
//! Only a definite answer clears its receipt. Keys, names, IDs and
//! confirmations reach neither a log nor a notice.

pub(crate) mod panel;

use std::sync::PoisonError;

use harw_config::UiLanguage;
use harw_protocol::project_memory::{
    ProjectCreateParams, ProjectCreateResult, ProjectMemoryBadge, ProjectMemoryChange,
    ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySourcesResult,
    ProjectMemoryTarget, ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{NO_PROJECT_KEY, PageParams, ProjectsParams, ProjectsResult};
use harw_protocol::uia::AssistantInstanceId;
use harw_protocol::{PortError, PortFuture, SessionPort};

use super::*;
use crate::project_memory_view::{
    Answer, NotDone, ProjectDialog, ProjectSource, ReadFault, Sent, SourceFuture, Step,
};
use crate::status_line::MemoryMark;
use panel::{Board, Job, Polled, Request};

const CALL_TIMEOUT: Duration = Duration::from_secs(12);
/// Projects or chats of one page.
const PAGE_ROWS: u32 = 100;
/// Most pages searched for the selected chat.
const MAX_CHAT_PAGES: usize = 5;

/// The projects of one source. Every call goes through the connection that is
/// open at that moment.
pub(crate) struct ProjectPort {
    source: Arc<dyn HostedConnector>,
    /// Set only while a connection is open that offers the feature.
    port: Mutex<Option<Arc<dyn SessionPort>>>,
    /// Whose memory is read and changed. `None` is the assistant of the
    /// connection itself.
    assistant: Option<AssistantInstanceId>,
}

impl ProjectPort {
    pub(crate) fn new(source: Arc<dyn HostedConnector>) -> Arc<Self> {
        Arc::new(Self {
            source,
            port: Mutex::new(None),
            assistant: None,
        })
    }

    /// The projects of one personal assistant behind an open connection that
    /// offers the feature. The connection ends with this source.
    pub(crate) fn for_assistant(
        source: Arc<dyn HostedConnector>,
        port: Arc<dyn SessionPort>,
        assistant: AssistantInstanceId,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            port: Mutex::new(Some(port)),
            assistant: Some(assistant),
        })
    }

    fn target(&self, project_key: String) -> ProjectMemoryTarget {
        ProjectMemoryTarget {
            project_key,
            instance_id: self.assistant.clone(),
        }
    }

    /// A change for another assistant is refused before it is sent.
    fn own(&self, assistant: Option<&AssistantInstanceId>) -> Result<(), NotDone> {
        if assistant == self.assistant.as_ref() {
            Ok(())
        } else {
            Err(NotDone::Invalid)
        }
    }

    pub(crate) fn set(&self, port: Option<Arc<dyn SessionPort>>) {
        *self.port.lock().unwrap_or_else(PoisonError::into_inner) = port;
    }

    /// Whether the open connection offers projects with a memory of their own.
    pub(crate) fn offered(&self) -> bool {
        self.port().is_some()
    }

    fn port(&self) -> Option<Arc<dyn SessionPort>> {
        self.port
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn read<T: Send + 'static>(
        &self,
        call: impl for<'a> FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send,
    ) -> Result<T, ReadFault> {
        self.source.verify().map_err(|error| read_fault(&error))?;
        let port = self.port().ok_or(ReadFault::NoConnection)?;
        let value = tokio::time::timeout(CALL_TIMEOUT, call(&*port))
            .await
            .map_err(|_| ReadFault::Failed)?
            .map_err(|error| read_fault(&error))?;
        self.source.verify().map_err(|error| read_fault(&error))?;
        Ok(value)
    }

    /// Sends one change once. `unknown` is the answer for everything that
    /// leaves open whether it took effect; its receipt then stays.
    async fn change<T: PartialEq + Send + 'static>(
        &self,
        id: &str,
        operation: &'static str,
        unknown: T,
        call: impl for<'a> FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send,
    ) -> Result<Answer<T>, NotDone> {
        tokio::time::timeout(CALL_TIMEOUT, self.source.verify_caller())
            .await
            .map_err(|_| NotDone::Enrolment)?
            .map_err(|_| NotDone::Enrolment)?;
        self.source.verify().map_err(|_| NotDone::Enrolment)?;
        let port = self.port().ok_or(NotDone::NoConnection)?;
        let receipt =
            self.source
                .begin_mutation(id, operation, None)
                .map_err(|error| match error {
                    PortError::Busy(_) => NotDone::OpenReceipt,
                    _ => NotDone::Enrolment,
                })?;
        let refused = match tokio::time::timeout(CALL_TIMEOUT, call(&*port)).await {
            Ok(Ok(value)) if value != unknown => {
                return Ok(Answer {
                    value,
                    receipt_open: receipt.settled().is_err(),
                });
            }
            Ok(Err(PortError::Denied(_))) => NotDone::Denied,
            Ok(Err(PortError::NotFound)) => NotDone::Missing,
            Ok(Err(PortError::Busy(_))) => NotDone::Busy,
            Ok(Err(PortError::Protocol(_))) => NotDone::Invalid,
            // Unknown, a lost connection, a revocation or no answer in time.
            Ok(Ok(_) | Err(_)) | Err(_) => {
                drop(receipt);
                return Ok(Answer {
                    value: unknown,
                    receipt_open: true,
                });
            }
        };
        // A receipt that stays blocks the next change, which then names it.
        let _ = receipt.settled();
        Err(refused)
    }

    /// What the host states about one chat. `None` when it is not among the
    /// most recent ones or cannot be read.
    async fn chat(&self, session: SessionId) -> Option<ChatMemory> {
        let mut cursor = None;
        for _ in 0..MAX_CHAT_PAGES {
            let params = PageParams {
                limit: Some(PAGE_ROWS),
                cursor: cursor.clone(),
                ..Default::default()
            };
            let page = self.read(move |port| port.page(params)).await.ok()?;
            let row = page
                .sessions
                .into_iter()
                .find(|row| row.session_id == session);
            if let Some(row) = row {
                return Some(ChatMemory {
                    key: row.project_key.filter(|key| key != NO_PROJECT_KEY),
                    badge: row.memory,
                });
            }
            if page.next_cursor.is_none() || page.next_cursor == cursor {
                return None;
            }
            cursor = page.next_cursor;
        }
        None
    }
}

fn read_fault(error: &PortError) -> ReadFault {
    match error {
        PortError::Denied(_) | PortError::Revoked | PortError::ToolRefused { .. } => {
            ReadFault::Denied
        }
        PortError::NotFound => ReadFault::Missing,
        PortError::Busy(_) => ReadFault::Busy,
        PortError::Transport(_) => ReadFault::NoConnection,
        PortError::Protocol(_) => ReadFault::Failed,
    }
}

/// The first chat of a project that was just created, by exactly the key the
/// host returned.
fn first_chat(key: String, session: Option<SessionId>) -> Action {
    Action::ProjectChat(key, session)
}

fn receipt_id() -> String {
    SessionId::new().as_str().to_owned()
}

impl ProjectSource for ProjectPort {
    fn projects(
        &self,
        cursor: Option<String>,
    ) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>> {
        let params = ProjectsParams {
            limit: Some(PAGE_ROWS),
            cursor,
            ..Default::default()
        };
        Box::pin(self.read(move |port| port.projects(params)))
    }

    fn view(&self, key: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>> {
        let target = self.target(key);
        Box::pin(self.read(move |port| port.project_memory(target)))
    }

    fn sources(
        &self,
        key: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
        let target = self.target(key);
        Box::pin(self.read(move |port| port.project_memory_sources(target)))
    }

    fn create(
        &self,
        params: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            self.own(params.instance_id.as_ref())?;
            let id = params.request_id.clone();
            self.change(
                &id,
                "Project create",
                ProjectCreateResult::Unknown,
                move |port| port.project_create(params),
            )
            .await
        })
    }

    fn update(
        &self,
        params: ProjectMemoryUpdateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            self.own(params.target.instance_id.as_ref())?;
            self.change(
                &receipt_id(),
                "Project memory update",
                ProjectMemoryChange::Unknown,
                move |port| port.project_memory_update(params),
            )
            .await
        })
    }

    fn relink(
        &self,
        params: ProjectMemoryRelinkParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            self.change(
                &receipt_id(),
                "Project relink",
                ProjectMemoryChange::Unknown,
                move |port| port.project_memory_relink(params),
            )
            .await
        })
    }

    fn delete(
        &self,
        params: ProjectMemoryDeleteParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            self.own(params.target.instance_id.as_ref())?;
            self.change(
                &receipt_id(),
                "Project memory delete",
                ProjectMemoryChange::Unknown,
                move |port| port.project_memory_delete(params),
            )
            .await
        })
    }
}

/// What the host states about the selected chat.
struct ChatMemory {
    key: Option<String>,
    badge: Option<ProjectMemoryBadge>,
}

#[derive(Default)]
struct Chat {
    attachment: Option<AttachmentRef>,
    /// The statement has to be read (again).
    outdated: bool,
    reading: Option<Job<Option<ChatMemory>>>,
    memory: Option<ChatMemory>,
}

#[derive(Default)]
pub(super) struct Projects {
    /// `None` while the connection does not offer the feature.
    port: Option<Arc<ProjectPort>>,
    board: Board,
    chat: Chat,
}

impl Projects {
    /// Takes the projects of the current connection. Without them the dialog
    /// closes, unless it waits for the end of a change.
    pub(super) fn mount(&mut self, app: &mut ChatApp, port: Option<Arc<ProjectPort>>) {
        self.port = port;
        if self.port.is_none() {
            self.chat = Chat::default();
            if self.board.change.is_none() {
                self.board.close(app);
            }
        }
    }

    pub(super) fn offered(&self) -> bool {
        self.port.as_ref().is_some_and(|port| port.offered())
    }

    /// The memory mark of the selected chat for the title; empty without one.
    pub(super) fn title(&self, language: UiLanguage) -> String {
        self.chat
            .memory
            .as_ref()
            .and_then(|memory| memory.badge.as_ref())
            .and_then(MemoryMark::from_badge)
            .map_or_else(String::new, |mark| format!(" · {}", mark.text(language)))
    }

    /// The line for `/help`, only where the command exists.
    pub(super) fn help(&self, language: UiLanguage) -> Option<&'static str> {
        self.offered().then(|| {
            tr_for(
                language,
                "project_memory.help",
                "/project [new [name]|memory]: projects and their memory",
            )
        })
    }

    /// What survives a change of the worker: only a change that is running,
    /// so that its end is still reported.
    pub(super) fn in_flight(self) -> Self {
        Self {
            board: Board {
                change: self.board.change,
                ..Board::default()
            },
            ..Self::default()
        }
    }

    /// The connection as the source of the dialog.
    fn source(&self) -> Option<Arc<dyn ProjectSource>> {
        self.port.clone().map(|port| port as Arc<dyn ProjectSource>)
    }

    /// Reads the statement about the selected chat once per attachment and
    /// after a change. An answer for another chat is dropped with its job.
    fn follow_chat(&mut self, target: Option<&AttachmentRef>) {
        let offered = self.port.clone().filter(|port| port.offered());
        let (Some(port), Some(target)) = (offered, target) else {
            self.chat = Chat::default();
            return;
        };
        let chat = &mut self.chat;
        let known = chat.attachment.as_ref();
        if known.is_none_or(|known| !known.same(target)) {
            if known.is_none_or(|known| known.session != target.session) {
                chat.memory = None;
            }
            chat.attachment = Some(target.clone());
            chat.outdated = true;
        }
        if chat.outdated {
            chat.outdated = false;
            let session = target.session.id.clone();
            chat.reading = Some(Job::read(None, async move { port.chat(session).await }));
        }
        if let Some(job) = &mut chat.reading {
            chat.memory = match job.poll() {
                Polled::Pending => return,
                Polled::Done(memory) => memory,
                Polled::Lost => None,
            };
            chat.reading = None;
        }
    }
}

impl View {
    /// `/project`. Only called while [`Projects::offered`] says so.
    pub(super) fn project_command(&mut self, app: &mut ChatApp, arg: &str) {
        let language = app.language;
        let Some(request) = Request::parse(arg) else {
            let usage = tr_for(
                language,
                "project_memory.usage",
                "Usage: /project, /project new [name] or /project memory",
            );
            Self::notice(app, usage);
            return;
        };
        if self.approvals.front().is_some()
            || self.approvals.has_conflicts()
            || self.deciding.is_some()
            || self.question.is_some()
            || self.stepup.is_some()
            || app.approval.pending_approval_dialog.is_some()
        {
            let wait = tr_for(
                language,
                "project_memory.answer_first",
                "Please answer the open question of this chat first.",
            );
            Self::notice(app, wait);
            return;
        }
        if self.projects.board.change.is_some() {
            let running = tr_for(
                language,
                "project_memory.still_running",
                "A project change is still running. Its result is reported here.",
            );
            Self::notice(app, running);
            return;
        }
        self.access.step_aside(app);
        let current = self.projects.chat.memory.as_ref();
        let (dialog, read) = match (request, current.and_then(|memory| memory.key.clone())) {
            (Request::New(name), _) => (ProjectDialog::new_project(language, name), None),
            (Request::Memory, Some(key)) => {
                let (dialog, read) = ProjectDialog::project(language, key);
                (dialog, Some(read))
            }
            (Request::List | Request::Memory, _) => {
                let (dialog, read) = ProjectDialog::list(language);
                (dialog, Some(read))
            }
        };
        self.projects.board.open(app, dialog);
        if let Some(read) = read {
            let source = self.projects.source();
            self.projects.board.read(source, read);
        }
    }

    /// Takes every key, paste and mouse event while the dialog is visible.
    /// `None`: the event is not for the dialog.
    pub(super) fn projects_event(
        &mut self,
        app: &mut ChatApp,
        event: &TuiEvent,
        input_time: Option<Instant>,
        driver: &Driver,
    ) -> Option<bool> {
        if !self.projects.board.visible() || matches!(event, TuiEvent::Resize(..) | TuiEvent::Draw)
        {
            return None;
        }
        let Some(at) = input_time.filter(|_| self.accepts_input(input_time)) else {
            return Some(false);
        };
        match self.projects.board.input(event, at)? {
            Step::Ignored => return Some(false),
            Step::Redraw => {}
            Step::Close => {
                app.session_ui.pending_quit = None;
                self.projects.board.close(app);
            }
            Step::Read(read) => {
                let source = self.projects.source();
                self.projects.board.read(source, read);
            }
            Step::Send(change) => {
                let source = self.projects.source();
                self.projects.board.send(source, change);
            }
            Step::OpenChat { key, session, .. } => {
                // An action that was not queued leaves the dialog open.
                if self.send(app, driver, first_chat(key, session)) {
                    self.projects.board.close(app);
                }
            }
        }
        Some(true)
    }

    pub(super) fn projects_tick(&mut self, app: &mut ChatApp) -> bool {
        // An approval or another attachment took the place of the dialog. Its
        // drafts were not sent, so nothing has to be said.
        if self.projects.board.panel.is_some() && !self.projects.board.visible() {
            self.projects.board.close(app);
        }
        let mut redraw = self.projects.board.poll_reading();
        redraw |= self.poll_project_change(app);
        if let Some(panel) = &self.projects.board.panel {
            redraw |= panel.0.borrow_mut().tick(jiff::Timestamp::now());
        }
        let before = self.projects.title(app.language);
        self.projects.follow_chat(self.target.as_ref());
        if self.projects.title(app.language) != before {
            self.refresh_title(app);
            redraw = true;
        }
        redraw
    }

    /// Reports the end of a change once: in the dialog that waits for it, or
    /// as a notice.
    fn poll_project_change(&mut self, app: &mut ChatApp) -> bool {
        let Some(ended) = self.projects.board.poll_change() else {
            return false;
        };
        if ended.as_ref().is_none_or(Sent::may_have_changed) {
            self.projects.chat.outdated = true;
        }
        if let Some(notice) = self.projects.board.finish(ended, app.language, false) {
            Self::notice(app, &notice);
        }
        true
    }

    /// The dialog was on the last frame, or it has to be read again.
    pub(super) fn projects_drawn(&self) {
        self.projects.board.did_draw();
    }

    /// The size changed, so the dialog counts as unread.
    pub(super) fn projects_resized(&self) {
        self.projects.board.resized();
    }
}

#[cfg(test)]
mod tests;
