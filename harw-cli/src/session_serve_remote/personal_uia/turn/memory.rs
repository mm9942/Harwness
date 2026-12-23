//! Data section with approved memories that match an ordinary message. It needs
//! a pin of this conversation with automatic recall. A message with a recall
//! directive names its memories itself and gets no section.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{Preparation, Submission};
use crate::personal_uia_recall::for_automatic;

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    let recall = for_automatic(
        &submission.recall_directory,
        &submission.record,
        composer,
        connection,
        admission,
        message,
    )?;
    let processor = Arc::clone(&submission.processor);
    Some(Box::new(move || Ok(recall.section(processor))))
}
