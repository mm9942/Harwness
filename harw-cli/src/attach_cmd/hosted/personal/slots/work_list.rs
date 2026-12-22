//! Jobs of the assistant and their state.

use harw_tui::hosted::personal::slots::work_list::Action;

use super::super::Chat;
use super::{Handled, Slot};

/// Hidden until the host has answered once with the current device rights.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.work_offered(),
    menu: true,
    header: |chat| chat.work_header(),
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.work(action))
}
