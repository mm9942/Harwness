//! The same TTY reader routes terminal and chat events across the focus boundary.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crossterm::event::{Event, KeyEventKind};
use harw_protocol::terminal::MAX_TERMINAL_BLOCK_BYTES;
use tokio::sync::mpsc;

use crate::frame_requester::FrameRequester;

pub(super) const CAPACITY: usize = 32;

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

    pub(super) fn select(&self, focus: u64) {
        self.focus.store(focus, Ordering::Release);
    }

    /// Returns only events that were read while chat owned the input. During
    /// terminal focus even a rejected oversized event stays out of chat.
    pub(crate) fn route(&self, event: Event) -> Option<Event> {
        let focus = self.focus.load(Ordering::Acquire);
        if focus == 0 {
            return Some(event);
        }
        if matches!(&event, Event::Paste(text) if text.len() > MAX_TERMINAL_BLOCK_BYTES)
            || matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release)
        {
            return None;
        }
        if self.tx.try_send(RoutedEvent { focus, event }).is_ok() {
            self.wake.schedule_frame();
        }
        None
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
        assert_eq!(capture.route(interrupt.clone()), Some(interrupt.clone()));
        capture.select(10);
        assert_eq!(capture.route(interrupt.clone()), None);
        capture.select(11);
        assert_eq!(capture.route(Event::Paste("focused".into())), None);
        let first = events
            .try_recv()
            .ok()
            .map(|message| (message.focus, message.event));
        let second = events
            .try_recv()
            .ok()
            .map(|message| (message.focus, message.event));
        assert_eq!(first, Some((10, interrupt)));
        assert_eq!(second, Some((11, Event::Paste("focused".into()))));
    }

    #[test]
    fn full_and_oversized_terminal_paste_never_spills_to_chat() {
        let (wake, _) = crate::frame_requester::frame_channel();
        let (capture, mut events) = Capture::channel(wake);
        capture.select(3);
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
