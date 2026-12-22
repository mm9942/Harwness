//! Separate conversations with one assistant.

use super::Slot;
use harw_tui::hosted::personal::slots::threads::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
