//! Rules the assistant works under.

use super::Slot;
use harw_tui::hosted::personal::slots::policy::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
