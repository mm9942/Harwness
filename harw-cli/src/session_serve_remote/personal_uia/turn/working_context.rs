//! Data section with the current work of the owner. Only a standing approval of
//! the owner opens it, and the turn carries nothing about it otherwise.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, AssistantTurnTarget, HostConnection};

use super::{Preparation, Submission};
use crate::personal_uia_context::ContextRead;

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    // Without this route the turn cannot carry any data section.
    let route = composer.recall_processor_route()?.to_owned();
    let binding = composer.binding();
    let read = ContextRead {
        connection: Arc::clone(connection),
        admission: admission.clone(),
        target: AssistantTurnTarget {
            instance: binding.instance.clone(),
            canonical_session: binding.canonical_session.clone(),
            definition: binding.definition.clone(),
            config_revision: binding.config_revision,
            model_route: submission.record.model_route.clone()?,
            expected_head: message.expected_head,
        },
        record: submission.record.clone(),
        directory: submission.recall_directory.clone(),
        processor: Arc::clone(&submission.processor),
        route,
    };
    let handle = tokio::runtime::Handle::current();
    Some(Box::new(move || Ok(read.section(&handle))))
}
