//! Steering and stopping a running job.

use crate::i18n::tr_for;
use harw_config::UiLanguage;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_work_control.title", "Steer or stop jobs")
}
