//! When and how the assistant may reach out.

use super::Slot;
use harw_tui::hosted::personal::slots::contact::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
