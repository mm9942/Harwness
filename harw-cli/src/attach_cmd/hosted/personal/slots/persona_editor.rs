//! Identity and personality of the assistant.

use super::Slot;
use harw_tui::hosted::personal::slots::persona_editor::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
