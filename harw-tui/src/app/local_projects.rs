//! `/project` in a chat that was started in the terminal: the projects on this
//! machine and their memory.
//!
//! The dialog and its background work are those of the hosted chat. This owner
//! outlives a change of the session, so a change that is running is still
//! reported once after `/new` or `/resume`. A change is handed to the source
//! exactly once; it is never aborted and never repeated. Nothing here is
//! logged.
//!
//! The running chat never moves into another project: its memory, tools and
//! folder were bound at the start. For a new project it shows the command that
//! starts the first chat.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_config::UiLanguage;

use super::hosted::projects::panel::{Board, Job, Polled, Request};
use super::{ChatApp, Role, decision_active};
use crate::frame_requester::FrameRequester;
use crate::i18n::tr_for;
use crate::project_memory_view::{ProjectDialog, ProjectSource, Step};
use crate::sanitize::sanitize_inline;
use crate::tui_event::TuiEvent;

/// A question is over a little after its last moment, not just before it.
const AFTER_EXPIRY: Duration = Duration::from_millis(20);

/// The projects of one local chat loop.
#[derive(Default)]
pub(crate) struct LocalProjects {
    /// `None` where projects are not offered, as in a run with a fixed agent.
    source: Option<Arc<dyn ProjectSource>>,
    board: Board,
    /// Wakes the loop when the time to confirm is over.
    closing: Option<Job<()>>,
    /// The command that starts a chat in the new project.
    command: Option<Job<Option<String>>>,
}

impl LocalProjects {
    pub(crate) fn new(source: Option<Arc<dyn ProjectSource>>) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    /// The loop has no tick of its own: finished work has to wake it.
    pub(crate) fn set_waker(&mut self, waker: FrameRequester) {
        self.board.waker = Some(waker);
    }

    pub(crate) fn is_open(&self) -> bool {
        self.board.visible()
    }

    /// Takes `/project`. False: the line is for somebody else.
    pub(crate) fn command(&mut self, app: &mut ChatApp, line: &str) -> bool {
        let Some(argument) = argument(line) else {
            return false;
        };
        let language = app.language;
        let Some(source) = self.source.clone() else {
            let text = tr_for(
                language,
                "project_memory.result_unavailable",
                "Not available. Nothing was changed.",
            );
            notice(app, text);
            return true;
        };
        let Some(request) = Request::parse(argument) else {
            let text = tr_for(
                language,
                "project_memory.usage",
                "Usage: /project, /project new [name] or /project memory",
            );
            notice(app, text);
            return true;
        };
        if decision_active(app) {
            let text = tr_for(
                language,
                "project_memory.answer_first",
                "Please answer the open question of this chat first.",
            );
            notice(app, text);
            return true;
        }
        if self.board.change.is_some() {
            let text = tr_for(
                language,
                "project_memory.still_running",
                "A project change is still running. Its result is reported here.",
            );
            notice(app, text);
            return true;
        }
        let place = source.local();
        let current = place.as_ref().and_then(|place| place.current.clone());
        let (dialog, read) = match (request, current) {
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
        self.closing = None;
        self.board.open(app, dialog.at(place));
        if let Some(read) = read {
            self.board.read(Some(source), read);
        }
        true
    }

    /// Takes every key, paste and mouse event while the dialog is visible.
    /// `None`: the event is not for the dialog. A replayed event has no
    /// `captured_at` and never answers it.
    pub(crate) fn event(
        &mut self,
        app: &mut ChatApp,
        event: &TuiEvent,
        captured_at: Option<Instant>,
    ) -> Option<bool> {
        if !self.is_open()
            || matches!(event, TuiEvent::Resize(..) | TuiEvent::Draw)
            || decision_active(app)
        {
            return None;
        }
        let Some(at) = captured_at else {
            return Some(false);
        };
        match self.board.input(event, at)? {
            Step::Ignored => return Some(false),
            Step::Redraw => {}
            Step::Close => {
                app.session_ui.pending_quit = None;
                self.close(app);
            }
            Step::Read(read) => self.board.read(self.source.clone(), read),
            Step::Send(change) => self.board.send(self.source.clone(), change),
            Step::OpenChat { key, .. } => {
                if let Some(source) = self.source.clone() {
                    self.command = Some(Job::read(self.board.waker.clone(), async move {
                        source.start_command(key).await
                    }));
                }
                self.close(app);
            }
        }
        Some(true)
    }

    /// Takes in finished work. Once per pass of the loop; true asks for a new
    /// frame.
    pub(crate) fn poll(&mut self, app: &mut ChatApp) -> bool {
        let mut redraw = false;
        // Another window or a question of the chat took the place of the
        // dialog. Its drafts were not sent, so nothing has to be said.
        if self.board.panel.is_some() && (!self.board.visible() || decision_active(app)) {
            self.close(app);
            redraw = true;
        }
        redraw |= self.board.poll_reading();
        if let Some(ended) = self.board.poll_change() {
            if let Some(text) = self.board.finish(ended, app.language, true) {
                notice(app, &text);
            }
            redraw = true;
        }
        if let Some(panel) = &self.board.panel {
            redraw |= panel.0.borrow_mut().tick(jiff::Timestamp::now());
        }
        self.watch_expiry();
        redraw | self.poll_command(app)
    }

    /// After every completed frame.
    pub(crate) fn did_draw(&self) {
        self.board.did_draw();
    }

    /// The size changed, so the dialog counts as unread.
    pub(crate) fn resized(&self) {
        self.board.resized();
    }

    /// Something more important needs the screen. Drafts and reads are
    /// dropped; a change that was sent goes on and is reported later.
    pub(crate) fn step_aside(&mut self, app: &mut ChatApp) {
        self.close(app);
        self.command = None;
    }

    fn close(&mut self, app: &mut ChatApp) {
        self.board.close(app);
        self.closing = None;
    }

    /// Wakes the loop when the question on the screen is over.
    fn watch_expiry(&mut self) {
        let until = self
            .board
            .panel
            .as_ref()
            .and_then(|panel| panel.0.borrow().expires_at());
        let Some(until) = until else {
            self.closing = None;
            return;
        };
        let waiting = self
            .closing
            .as_mut()
            .is_some_and(|job| matches!(job.poll(), Polled::Pending));
        if waiting {
            return;
        }
        let left = Duration::try_from(until.duration_since(jiff::Timestamp::now()));
        self.closing = Some(Job::read(
            self.board.waker.clone(),
            tokio::time::sleep(left.unwrap_or_default() + AFTER_EXPIRY),
        ));
    }

    fn poll_command(&mut self, app: &mut ChatApp) -> bool {
        let command = match self.command.as_mut().map(Job::poll) {
            None | Some(Polled::Pending) => return false,
            Some(Polled::Done(command)) => command,
            Some(Polled::Lost) => None,
        };
        self.command = None;
        show_command(app, app.language, command);
        true
    }
}

/// What follows `/project`, for exactly this command on a line of its own.
fn argument(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.contains(['\n', '\r']) {
        return None;
    }
    let rest = line.strip_prefix("/project")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

/// A command that could only be shown changed is not shown at all.
fn show_command(app: &mut ChatApp, language: UiLanguage, command: Option<String>) {
    match command.filter(|command| sanitize_inline(command) == *command) {
        Some(command) => {
            let text = tr_for(
                language,
                "project_memory.local_command",
                "This chat stays in its project. Start the first chat of the new one in a terminal with:",
            );
            notice(app, text);
            notice(app, &command);
        }
        None => {
            let text = tr_for(
                language,
                "project_memory.local_no_command",
                "The start command could not be determined. Change to the folder of the project in a terminal and start harw there.",
            );
            notice(app, text);
        }
    }
}

fn notice(app: &mut ChatApp, text: &str) {
    for line in text.lines() {
        app.push_line(Role::System, sanitize_inline(line));
    }
}

#[cfg(test)]
mod tests;
