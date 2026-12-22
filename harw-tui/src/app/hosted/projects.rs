//! `/project` in the hosted chat: the connection behind the project dialog,
//! its background work and the memory mark of the selected chat.
//!
//! A change is written to the local journal, handed to the host exactly once
//! and never aborted, whatever happens to the dialog, the chat or the worker.
//! Only a definite answer clears its receipt. Keys, names, IDs and
//! confirmations reach neither a log nor a notice.

use std::sync::PoisonError;

use harw_config::UiLanguage;
use harw_protocol::project_memory::{
    ProjectCreateParams, ProjectCreateResult, ProjectMemoryBadge, ProjectMemoryChange,
    ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySourcesResult,
    ProjectMemoryTarget, ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{NO_PROJECT_KEY, PageParams, ProjectsParams, ProjectsResult};
use harw_protocol::{PortError, PortFuture, SessionPort};
use ratatui::buffer::Buffer;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::*;
use crate::overlay_view::{OverlayOutcome, OverlayView};
use crate::project_memory_view::{
    self as memory_view, Answer, Loaded, NotDone, ProjectDialog, ProjectSource, Read, ReadFault,
    Sent, SourceFuture, Step,
};
use crate::status_line::MemoryMark;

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
}

impl ProjectPort {
    pub(crate) fn new(source: Arc<dyn HostedConnector>) -> Arc<Self> {
        Arc::new(Self {
            source,
            port: Mutex::new(None),
        })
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

/// Always the assistant of the connection itself.
fn own_target(project_key: String) -> ProjectMemoryTarget {
    ProjectMemoryTarget {
        project_key,
        instance_id: None,
    }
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
        Box::pin(self.read(move |port| port.project_memory(own_target(key))))
    }

    fn sources(
        &self,
        key: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
        Box::pin(self.read(move |port| port.project_memory_sources(own_target(key))))
    }

    fn create(
        &self,
        params: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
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

/// One background task and its answer.
struct Job<T> {
    /// Set for a read, which may be dropped halfway.
    stop: Option<AbortHandle>,
    answer: oneshot::Receiver<T>,
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.abort();
        }
    }
}

enum Polled<T> {
    Pending,
    Done(T),
    /// The work ended without an answer.
    Lost,
}

impl<T: Send + 'static> Job<T> {
    fn read(work: impl Future<Output = T> + Send + 'static) -> Self {
        Self::spawn(true, work)
    }

    /// Work that runs to its end even when nobody waits for it any more.
    fn change(work: impl Future<Output = T> + Send + 'static) -> Self {
        Self::spawn(false, work)
    }

    fn spawn(stoppable: bool, work: impl Future<Output = T> + Send + 'static) -> Self {
        let (done, answer) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = done.send(work.await);
        });
        Self {
            stop: stoppable.then(|| task.abort_handle()),
            answer,
        }
    }

    fn poll(&mut self) -> Polled<T> {
        match self.answer.try_recv() {
            Ok(value) => Polled::Done(value),
            Err(oneshot::error::TryRecvError::Empty) => Polled::Pending,
            Err(oneshot::error::TryRecvError::Closed) => Polled::Lost,
        }
    }
}

/// The dialog on the screen. The overlay holds a second reference to it.
pub(super) struct Panel(RefCell<ProjectDialog>);

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ProjectMemory")
    }
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        self.0.borrow().render(area, buf, theme);
    }

    /// The loop takes the keys before any shared routing.
    fn on_key(&mut self, _: KeyEvent) -> OverlayOutcome {
        OverlayOutcome::Stay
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
    panel: Option<Rc<Panel>>,
    reading: Option<(Read, Job<Loaded>)>,
    change: Option<Job<Sent>>,
    chat: Chat,
}

impl Projects {
    /// Takes the projects of the current connection. Without them the dialog
    /// closes, unless it waits for the end of a change.
    pub(super) fn mount(&mut self, app: &mut ChatApp, port: Option<Arc<ProjectPort>>) {
        self.port = port;
        if self.port.is_none() {
            self.chat = Chat::default();
            if self.change.is_none() {
                self.close(app);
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
            change: self.change,
            ..Self::default()
        }
    }

    /// Only the overlay holds a second reference to the dialog.
    fn visible(&self) -> bool {
        self.panel
            .as_ref()
            .is_some_and(|panel| Rc::strong_count(panel) > 1)
    }

    /// Closes the dialog. A change that was sent goes on.
    fn close(&mut self, app: &mut ChatApp) {
        if self.visible() {
            app.session_ui.overlay = None;
            app.viewport.full_redraw.set(true);
        }
        self.panel = None;
        self.reading = None;
    }

    fn open(&mut self, app: &mut ChatApp, dialog: ProjectDialog, read: Option<Read>) {
        self.close(app);
        let panel = Rc::new(Panel(RefCell::new(dialog)));
        app.open_overlay_view(Box::new(Rc::clone(&panel)));
        app.viewport.full_redraw.set(true);
        self.panel = Some(panel);
        if let Some(read) = read {
            self.read(read);
        }
    }

    fn read(&mut self, read: Read) {
        match self.port.clone() {
            Some(port) => {
                let job = Job::read(memory_view::read(port, read.clone()));
                self.reading = Some((read, job));
            }
            None => {
                self.reading = None;
                if let Some(panel) = &self.panel {
                    let failed = Loaded::failed(read, ReadFault::NoConnection);
                    panel.0.borrow_mut().loaded(failed);
                }
            }
        }
    }

    fn poll_reading(&mut self) -> bool {
        let Some((read, job)) = &mut self.reading else {
            return false;
        };
        let loaded = match job.poll() {
            Polled::Pending => return false,
            Polled::Done(loaded) => loaded,
            Polled::Lost => Loaded::failed(read.clone(), ReadFault::Failed),
        };
        self.reading = None;
        self.panel
            .as_ref()
            .is_some_and(|panel| panel.0.borrow_mut().loaded(loaded))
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
            chat.reading = Some(Job::read(async move { port.chat(session).await }));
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

/// `/project` as typed.
#[derive(Debug, PartialEq, Eq)]
enum Request<'a> {
    List,
    New(&'a str),
    Memory,
}

impl<'a> Request<'a> {
    /// `None` for a line that is none of these.
    fn parse(argument: &'a str) -> Option<Self> {
        let argument = argument.trim();
        let (word, rest) = argument
            .split_once(char::is_whitespace)
            .map_or((argument, ""), |(word, rest)| (word, rest.trim()));
        match (word, rest) {
            ("", _) => Some(Self::List),
            ("new", name) => Some(Self::New(name)),
            ("memory", "") => Some(Self::Memory),
            _ => None,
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
        if self.projects.change.is_some() {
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
        self.projects.open(app, dialog, read);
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
        if !self.projects.visible() || matches!(event, TuiEvent::Resize(..) | TuiEvent::Draw) {
            return None;
        }
        let Some(at) = input_time.filter(|_| self.accepts_input(input_time)) else {
            return Some(false);
        };
        let step = self
            .projects
            .panel
            .as_ref()?
            .0
            .borrow_mut()
            .input(event, at);
        match step {
            Step::Ignored => return Some(false),
            Step::Redraw => {}
            Step::Close => {
                app.session_ui.pending_quit = None;
                self.projects.close(app);
            }
            Step::Read(read) => self.projects.read(read),
            Step::Send(change) => match self.projects.port.clone() {
                Some(port) => {
                    self.projects.change = Some(Job::change(memory_view::send(port, change)));
                }
                None => {
                    let sent = Sent::not_done(change, NotDone::NoConnection);
                    if let Some(panel) = &self.projects.panel {
                        panel.0.borrow_mut().sent(sent);
                    }
                }
            },
            Step::OpenChat { key, session } => {
                // An action that was not queued leaves the dialog open.
                if self.send(app, driver, first_chat(key, session)) {
                    self.projects.close(app);
                }
            }
        }
        Some(true)
    }

    pub(super) fn projects_tick(&mut self, app: &mut ChatApp) -> bool {
        // An approval or another attachment took the place of the dialog. Its
        // drafts were not sent, so nothing has to be said.
        if self.projects.panel.is_some() && !self.projects.visible() {
            self.projects.close(app);
        }
        let mut redraw = self.projects.poll_reading();
        redraw |= self.poll_project_change(app);
        if let Some(panel) = &self.projects.panel {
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
        let sent = match self.projects.change.as_mut().map(Job::poll) {
            None | Some(Polled::Pending) => return false,
            Some(Polled::Done(sent)) => Some(sent),
            Some(Polled::Lost) => None,
        };
        self.projects.change = None;
        if sent.as_ref().is_none_or(Sent::may_have_changed) {
            self.projects.chat.outdated = true;
        }
        match (&self.projects.panel, sent) {
            (Some(panel), Some(sent)) => panel.0.borrow_mut().sent(sent),
            (Some(panel), None) => panel.0.borrow_mut().lost(),
            (None, Some(sent)) => Self::notice(app, &sent.notice(app.language)),
            (None, None) => Self::notice(app, &memory_view::lost_notice(app.language)),
        }
        true
    }

    /// The dialog was on the last frame, or it has to be read again.
    pub(super) fn projects_drawn(&self) {
        if let Some(panel) = &self.projects.panel {
            panel.0.borrow().did_draw(self.projects.visible());
        }
    }

    /// The size changed, so the dialog counts as unread.
    pub(super) fn projects_resized(&self) {
        if let Some(panel) = &self.projects.panel {
            panel.0.borrow().resized();
        }
    }
}

#[cfg(test)]
mod tests;
