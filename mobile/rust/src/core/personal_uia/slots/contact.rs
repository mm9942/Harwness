//! When and how the assistant may reach out.

use super::MobilePersonalUiaVisit;

pub(super) fn available(_: &MobilePersonalUiaVisit) -> bool {
    false
}
