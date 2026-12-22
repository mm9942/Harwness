//! Teams that work with the assistant.

use super::Slot;
use harw_tui::hosted::personal::slots::teams::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
