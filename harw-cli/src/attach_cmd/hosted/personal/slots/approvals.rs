//! Approvals that wait for the owner.

use super::Slot;
use harw_tui::hosted::personal::slots::approvals::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
