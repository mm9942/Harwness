//! The same TTY reader routes terminal and chat events across the focus boundary.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crossterm::event::{Event, KeyEventKind};
use harw_protocol::terminal::MAX_TERMINAL_BLOCK_BYTES;
use tokio::sync::mpsc;

use crate::frame_requester::FrameRequester;

use super::Action;

pub(super) const CAPACITY: usize = 32;
const TERMINAL: u64 = 1 << 63;
const DRAW_PENDING: u64 = 1 << 62;
pub(super) const MAX_GENERATION: u64 = DRAW_PENDING - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChatInputGeneration(u64);

pub(super) struct RoutedEvent {
    pub(crate) focus: u64,
    pub(crate) event: Event,
}

#[derive(Clone)]
pub(crate) struct Capture {
    focus: Arc<AtomicU64>,
    tx: mpsc::Sender<RoutedEvent>,
    wake: FrameRequester,
}

impl Capture {
    pub(super) fn channel(wake: FrameRequester) -> (Self, mpsc::Receiver<RoutedEvent>) {
        let (tx, rx) = mpsc::channel(CAPACITY);
        (
            Self {
                focus: Arc::default(),
                tx,
                wake,
            },
            rx,
        )
    }

    pub(super) fn wait_for_draw(&self, generation: u64) {
        self.focus
            .store(DRAW_PENDING | generation, Ordering::Release);
    }

    pub(super) fn did_draw(&self, generation: u64, terminal_visible: bool) {
        let surface = if terminal_visible { TERMINAL } else { 0 };
        self.focus.store(surface | generation, Ordering::Release);
    }

    pub(super) fn accepts_chat(&self, input: Option<ChatInputGeneration>) -> bool {
        let focus = self.focus.load(Ordering::Acquire);
        focus <= MAX_GENERATION && input.is_none_or(|input| input.0 == focus)
    }

    fn terminal_is_current(&self, generation: u64) -> bool {
        generation != 0 && self.focus.load(Ordering::Acquire) == (TERMINAL | generation)
    }

    /// Returns only events that were read while chat owned the input. During
    /// terminal focus even a rejected oversized event stays out of chat.
    pub(crate) fn route(&self, event: Event) -> Option<(Event, ChatInputGeneration)> {
        let focus = self.focus.load(Ordering::Acquire);
        if focus & DRAW_PENDING != 0 {
            if matches!(event, Event::Resize(..)) {
                self.wake.schedule_frame();
            }
            return None;
        }
        if focus & TERMINAL == 0 {
            return Some((event, ChatInputGeneration(focus)));
        }
        if matches!(&event, Event::Paste(text) if text.len() > MAX_TERMINAL_BLOCK_BYTES)
            || matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release)
        {
            return None;
        }
        let key = RoutedEvent {
            focus: focus & MAX_GENERATION,
            event,
        };
        if self.tx.try_send(key).is_ok() {
            self.wake.schedule_frame();
        }
        None
    }
}

/// The workspace queues one action per terminal. Only input is scoped to
/// focus. Resize and explicit detach have their own socket state checks.
pub(super) struct QueuedAction {
    action: Action,
    focus: Option<u64>,
}

impl QueuedAction {
    pub(super) fn new(action: Action, focus: u64) -> Self {
        let focus = matches!(&action, Action::Input(_)).then_some(focus);
        Self { action, focus }
    }

    pub(super) fn take_current(self, capture: &Capture) -> Option<Action> {
        if self
            .focus
            .is_some_and(|generation| !capture.terminal_is_current(generation))
        {
            return None;
        }
        Some(self.action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn switching_terminal_focus_preserves_each_events_original_route() {
        let (wake, _) = crate::frame_requester::frame_channel();
        let (capture, mut events) = Capture::channel(wake);
        let interrupt = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let (_, prior_chat) = capture.route(interrupt.clone()).expect("chat input");
        assert!(capture.accepts_chat(Some(prior_chat)));
        capture.wait_for_draw(10);
        assert_eq!(capture.route(interrupt.clone()), None);
        assert!(!capture.accepts_chat(Some(prior_chat)));
        capture.did_draw(10, true);
        assert_eq!(capture.route(interrupt.clone()), None);
        capture.did_draw(11, true);
        assert_eq!(capture.route(Event::Paste("focused".into())), None);
        let first = events
            .try_recv()
            .ok()
            .map(|message| (message.focus, message.event));
        let second = events
            .try_recv()
            .ok()
            .map(|message| (message.focus, message.event));
        assert_eq!(first, Some((10, interrupt.clone())));
        assert_eq!(second, Some((11, Event::Paste("focused".into()))));
        capture.wait_for_draw(12);
        assert_eq!(capture.route(interrupt.clone()), None);
        capture.did_draw(12, false);
        assert!(!capture.accepts_chat(Some(prior_chat)));
        let (_, current_chat) = capture.route(interrupt).expect("new chat input");
        assert!(capture.accepts_chat(Some(current_chat)));
    }

    #[test]
    fn action_waiting_in_worker_queue_cannot_write_after_focus_changes() {
        let (wake, _) = crate::frame_requester::frame_channel();
        let (capture, _) = Capture::channel(wake);
        let (actions, mut queued) = mpsc::channel(2);
        capture.did_draw(10, true);
        assert!(
            actions
                .try_send(QueuedAction::new(Action::Input(b"old focus".to_vec()), 10))
                .is_ok()
        );
        capture.wait_for_draw(11);
        let stale = queued.try_recv().expect("delayed input");
        assert!(stale.take_current(&capture).is_none());
        capture.did_draw(11, true);
        assert!(
            actions
                .try_send(QueuedAction::new(Action::Input(b"new focus".to_vec()), 11))
                .is_ok()
        );
        let current = queued.try_recv().expect("new input");
        assert!(
            matches!(current.take_current(&capture), Some(Action::Input(bytes)) if bytes == b"new focus")
        );
    }

    #[test]
    fn full_and_oversized_terminal_paste_never_spills_to_chat() {
        let (wake, _) = crate::frame_requester::frame_channel();
        let (capture, mut events) = Capture::channel(wake);
        capture.did_draw(3, true);
        assert_eq!(
            capture.route(Event::Paste("x".repeat(MAX_TERMINAL_BLOCK_BYTES + 1))),
            None
        );
        assert!(events.try_recv().is_err());
        for _ in 0..=CAPACITY {
            assert_eq!(capture.route(Event::Paste("private".into())), None);
        }
        assert_eq!(events.len(), CAPACITY);
    }
}
