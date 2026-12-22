//! Approvals that wait for the owner.

use super::MobilePersonalUiaVisit;

pub(super) fn available(_: &MobilePersonalUiaVisit) -> bool {
    false
}
