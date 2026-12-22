//! Mount point for proposals to remember something after a completed turn. It does nothing yet.

use harw_local_host::personal_uia::PersonalForegroundMessage;

use super::{FollowUp, Submission};

pub(super) fn listen(
    _submission: &Submission,
    _message: &PersonalForegroundMessage,
) -> Option<FollowUp> {
    None
}
