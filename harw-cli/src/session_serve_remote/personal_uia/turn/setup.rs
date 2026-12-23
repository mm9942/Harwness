//! Data section with the setup checks, only for a message that opens with
//! `/setup`. Without the owner's approval it says that nothing is shared.

use std::sync::Arc;

use harw_core::turn_loop::PersonalTurnPurpose;
use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{AssistantAdmission, AssistantTurnTarget, HostConnection};

use super::{Preparation, Submission};
use crate::personal_uia_setup::SetupRead;

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    if message.purpose != PersonalTurnPurpose::Setup {
        return None;
    }
    // Without this route the turn cannot carry any data section.
    let route = composer.recall_processor_route()?.to_owned();
    let binding = composer.binding();
    let read = SetupRead {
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
    Some(Box::new(move || Ok(Some(read.section(&handle)))))
}
