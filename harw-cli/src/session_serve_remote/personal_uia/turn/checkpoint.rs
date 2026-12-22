//! Mount point for the conversation checkpoint data section. It adds nothing yet.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{Preparation, Submission};

pub(super) fn prepare(
    _submission: &Submission,
    _composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    _admission: &AssistantAdmission,
    _message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    None
}
