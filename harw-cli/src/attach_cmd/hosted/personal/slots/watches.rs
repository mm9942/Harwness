//! Sources the assistant keeps an eye on.

use super::Slot;
use harw_tui::hosted::personal::slots::watches::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
