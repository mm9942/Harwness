//! Local copy of the conversation for offline reading.

use super::Slot;
use harw_tui::hosted::personal::slots::transcript::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
