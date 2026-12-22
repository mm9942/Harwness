//! Keeping one message as a memory.

use super::Slot;
use harw_tui::hosted::personal::slots::remember::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
