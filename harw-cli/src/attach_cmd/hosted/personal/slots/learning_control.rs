//! What the assistant has learned.

use super::Slot;
use harw_tui::hosted::personal::slots::learning_control::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
