//! Answers of other own assistants to earlier requests of this one, and what
//! they did for it because the owner asked. They are untrusted evidence in a
//! data section.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{Preparation, Submission};
use crate::{personal_uia_chat_tools::answers_section, personal_uia_team::requests::Asker};

/// An unreadable request store gives no section and never refuses the turn.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    _message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    // Without this route the turn cannot carry any data section.
    composer.recall_processor_route()?;
    let home = submission.processor.spec().home.clone();
    let (admission, record) = (admission.clone(), submission.record.clone());
    Some(Box::new(move || {
        Ok(Asker::new(&home, &admission, &record).and_then(answers_section))
    }))
}
