//! Steering and stopping a running job.

use super::Slot;
use harw_tui::hosted::personal::slots::work_control::Action;

pub(super) const SLOT: Slot<Action> = Slot::HIDDEN;
