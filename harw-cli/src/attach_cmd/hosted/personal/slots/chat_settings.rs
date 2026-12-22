//! Limits and models of the conversation.

use super::Slot;
use harw_tui::hosted::personal::slots::chat_settings::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
