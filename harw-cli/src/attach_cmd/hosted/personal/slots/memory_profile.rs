//! Memory profile the assistant uses.

use super::Slot;
use harw_tui::hosted::personal::slots::memory_profile::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
