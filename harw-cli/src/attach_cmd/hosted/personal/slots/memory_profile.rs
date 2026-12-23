//! Memory profile of the conversation. The requests, tokens and confirmations
//! are those of the memory administration. This module only mounts them and
//! keeps the last confirmed text for the presence line.

use std::time::Instant;

use harw_tui::hosted::personal::slots::memory_profile::Action;

use super::super::Chat;
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the right.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    header: |chat| chat.memory_profile.header(),
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    match action {
        Action::Open => Box::pin(chat.open_memory_profile()),
    }
}

/// Lives as long as the selection.
#[derive(Default)]
pub(in super::super) struct State {
    shown: Option<(String, Instant)>,
    tried: bool,
}

impl State {
    pub(in super::super) fn show(&mut self, text: String, until: Instant) {
        self.shown = Some((text, until));
    }

    /// A change of the selection or profile makes the shown text a guess.
    pub(in super::super) fn forget(&mut self) {
        self.shown = None;
    }

    /// True once. An older or busy host is not asked again.
    pub(in super::super) fn first_try(&mut self) -> bool {
        !std::mem::replace(&mut self.tried, true)
    }

    pub(in super::super) fn header(&self) -> Option<String> {
        self.shown
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(text, _)| text.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_header_ends_with_its_proof_and_the_host_is_asked_once() {
        let mut state = State::default();
        assert!(state.header().is_none());
        assert!(state.first_try());
        assert!(!state.first_try());
        let now = Instant::now();
        state.show("old".into(), now);
        assert!(state.header().is_none());
        state.show("new".into(), now + Duration::from_secs(60));
        assert_eq!(state.header().as_deref(), Some("new"));
        state.forget();
        assert!(state.header().is_none());
        assert!(!state.first_try());
    }
}
