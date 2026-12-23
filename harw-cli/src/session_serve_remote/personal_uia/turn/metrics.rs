//! Marks the start and the stored reply of a turn for its measurements. They
//! hold only counts and times, and nothing here can change or delay a turn.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{FollowUp, Preparation, Submission};
use crate::personal_uia_metrics;

/// Runs for every message, also for a restricted one and in a named thread.
/// The composer then holds the session of the thread. It adds no section.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    _admission: &AssistantAdmission,
    _message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    personal_uia_metrics::begin(
        &submission.record.instance,
        &composer.binding().canonical_session,
    );
    None
}

/// The tools of the reply are recorded before this and counted at the next
/// save, so there is no file work here.
pub(super) fn listen(
    _submission: &Submission,
    _message: &PersonalForegroundMessage,
) -> Option<FollowUp> {
    Some(Box::new(|committed| {
        Box::pin(async move {
            personal_uia_metrics::answered(
                &committed.admission.instance().key,
                committed.assistant_message,
            );
        })
    }))
}
