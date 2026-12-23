//! The project dialog on the screen and its background work, for any
//! [`ProjectSource`].
//!
//! The hosted chat and the chat that was started in the terminal share this
//! part. The personal assistant uses only its background work. A read may be
//! dropped halfway. A change is handed to the source exactly once and never
//! aborted; its end is told once, in the dialog that waits for it or as a
//! notice.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::KeyEvent;
use harw_config::UiLanguage;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::app::ChatApp;
use crate::frame_requester::FrameRequester;
use crate::overlay_view::{OverlayOutcome, OverlayView};
use crate::project_memory_view::{
    self as memory_view, Change, Loaded, NotDone, ProjectDialog, ProjectSource, Read, ReadFault,
    Sent, Step,
};
use crate::style::Theme;
use crate::tui_event::TuiEvent;

/// One background task and its answer.
pub(crate) struct Job<T> {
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

pub(crate) enum Polled<T> {
    Pending,
    Done(T),
    /// The work ended without an answer.
    Lost,
}

impl<T: Send + 'static> Job<T> {
    pub(crate) fn read(
        waker: Option<FrameRequester>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        Self::spawn(waker, true, work)
    }

    /// Work that runs to its end even when nobody waits for it any more.
    pub(crate) fn change(
        waker: Option<FrameRequester>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        Self::spawn(waker, false, work)
    }

    fn spawn(
        waker: Option<FrameRequester>,
        stoppable: bool,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        let (done, answer) = oneshot::channel();
        // Wakes the loop also when the work ends without an answer.
        let wake = Wake(waker);
        let task = tokio::spawn(async move {
            let _wake = wake;
            let _ = done.send(work.await);
        });
        Self {
            stop: stoppable.then(|| task.abort_handle()),
            answer,
        }
    }

    pub(crate) fn poll(&mut self) -> Polled<T> {
        match self.answer.try_recv() {
            Ok(value) => Polled::Done(value),
            Err(oneshot::error::TryRecvError::Empty) => Polled::Pending,
            Err(oneshot::error::TryRecvError::Closed) => Polled::Lost,
        }
    }
}

struct Wake(Option<FrameRequester>);

impl Drop for Wake {
    fn drop(&mut self) {
        if let Some(waker) = &self.0 {
            waker.schedule_frame();
        }
    }
}

/// The dialog on the screen. The overlay holds a second reference to it.
pub(in crate::app) struct Panel(pub(in crate::app) RefCell<ProjectDialog>);

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ProjectMemory")
    }
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        self.0.borrow().render(area, buf, theme);
    }

    /// The loop takes the keys before any shared routing.
    fn on_key(&mut self, _: KeyEvent) -> OverlayOutcome {
        OverlayOutcome::Stay
    }
}

/// The dialog and the work behind it.
#[derive(Default)]
pub(in crate::app) struct Board {
    pub(in crate::app) panel: Option<Rc<Panel>>,
    pub(in crate::app) reading: Option<(Read, Job<Loaded>)>,
    pub(in crate::app) change: Option<Job<Sent>>,
    /// Set where the loop has no tick of its own.
    pub(in crate::app) waker: Option<FrameRequester>,
}

impl Board {
    /// Only the overlay holds a second reference to the dialog.
    pub(in crate::app) fn visible(&self) -> bool {
        self.panel
            .as_ref()
            .is_some_and(|panel| Rc::strong_count(panel) > 1)
    }

    /// Closes the dialog. A change that was sent goes on.
    pub(in crate::app) fn close(&mut self, app: &mut ChatApp) {
        if self.visible() {
            app.session_ui.overlay = None;
            app.viewport.full_redraw.set(true);
        }
        self.panel = None;
        self.reading = None;
    }

    pub(in crate::app) fn open(&mut self, app: &mut ChatApp, dialog: ProjectDialog) {
        self.close(app);
        let panel = Rc::new(Panel(RefCell::new(dialog)));
        app.open_overlay_view(Box::new(Rc::clone(&panel)));
        app.viewport.full_redraw.set(true);
        self.panel = Some(panel);
    }

    pub(in crate::app) fn read(&mut self, source: Option<Arc<dyn ProjectSource>>, read: Read) {
        match source {
            Some(source) => {
                let work = memory_view::read(source, read.clone());
                self.reading = Some((read, Job::read(self.waker.clone(), work)));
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

    pub(in crate::app) fn poll_reading(&mut self) -> bool {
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

    /// Hands the change of the dialog to the source once.
    pub(in crate::app) fn send(&mut self, source: Option<Arc<dyn ProjectSource>>, change: Change) {
        match source {
            Some(source) => {
                let work = memory_view::send(source, change);
                self.change = Some(Job::change(self.waker.clone(), work));
            }
            None => {
                let sent = Sent::not_done(change, NotDone::NoConnection);
                if let Some(panel) = &self.panel {
                    panel.0.borrow_mut().sent(sent);
                }
            }
        }
    }

    /// The end of the running change. The inner `None`: its work ended
    /// without an answer, so its outcome is not known.
    pub(in crate::app) fn poll_change(&mut self) -> Option<Option<Sent>> {
        let ended = match self.change.as_mut()?.poll() {
            Polled::Pending => return None,
            Polled::Done(sent) => Some(sent),
            Polled::Lost => None,
        };
        self.change = None;
        Some(ended)
    }

    /// Shows the end of a change in the dialog that waits for it. Without one
    /// this is the notice for the chat, to be told once.
    pub(in crate::app) fn finish(
        &self,
        ended: Option<Sent>,
        language: UiLanguage,
        local: bool,
    ) -> Option<String> {
        match (&self.panel, ended) {
            (Some(panel), Some(sent)) => panel.0.borrow_mut().sent(sent),
            (Some(panel), None) => panel.0.borrow_mut().lost(),
            (None, Some(sent)) => return Some(sent.notice(language, local)),
            (None, None) => return Some(memory_view::lost_notice(language, local)),
        }
        None
    }

    /// `at` is when the terminal delivered the event. `None` without a dialog.
    pub(in crate::app) fn input(&self, event: &TuiEvent, at: Instant) -> Option<Step> {
        let panel = self.panel.as_ref()?;
        Some(panel.0.borrow_mut().input(event, at))
    }

    /// The dialog was on the last frame, or it has to be read again.
    pub(in crate::app) fn did_draw(&self) {
        if let Some(panel) = &self.panel {
            panel.0.borrow().did_draw(self.visible());
        }
    }

    /// The size changed, so the dialog counts as unread.
    pub(in crate::app) fn resized(&self) {
        if let Some(panel) = &self.panel {
            panel.0.borrow().resized();
        }
    }
}

/// `/project` as typed.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum Request<'a> {
    List,
    New(&'a str),
    Memory,
}

impl<'a> Request<'a> {
    /// `None` for a line that is none of these.
    pub(in crate::app) fn parse(argument: &'a str) -> Option<Self> {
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
