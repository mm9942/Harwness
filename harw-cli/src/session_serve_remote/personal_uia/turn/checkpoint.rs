//! Registers the sealed storage for the summary of a long conversation. The
//! summary itself is part of the history that the composer shows the model, so
//! this adds no data section and can never refuse a turn.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{Preparation, Submission};

pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    _admission: &AssistantAdmission,
    _message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    crate::personal_uia_checkpoint::mount(
        composer,
        &submission.processor.spec().home,
        &submission.record,
    );
    None
}
