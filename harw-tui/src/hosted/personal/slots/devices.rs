//! Devices that can reach the assistant.

use std::num::NonZeroU64;

use crate::i18n::tr_for;
use harw_config::UiLanguage;

/// Typed inputs of this function. The driver checks each one against its
/// live selection. No input gives a right.
#[derive(Clone)]
pub enum Action {
    /// The first page.
    Open,
    /// The page after an opaque cursor of the host.
    Page { after: String },
    /// Ends the access of one device at the exact displayed revision.
    Revoke {
        device: String,
        expected: NonZeroU64,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_devices.title", "Devices with access")
}
