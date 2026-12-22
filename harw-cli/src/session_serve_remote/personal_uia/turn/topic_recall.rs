//! Data section for a message that asks to go back to an earlier topic. It
//! searches only the conversation of this turn, under the turn's own grant.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{AssistantAdmission, AssistantTurnTarget, HostConnection};

use super::{Preparation, Submission};
use crate::personal_uia_topic_recall::{Found, Reference, Search};

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    let reference = Reference::parse(&message.text)?;
    // Without this route the turn cannot carry any data section.
    composer.recall_processor_route()?;
    let binding = composer.binding();
    let target = AssistantTurnTarget {
        instance: binding.instance.clone(),
        canonical_session: binding.canonical_session.clone(),
        definition: binding.definition.clone(),
        config_revision: binding.config_revision,
        model_route: submission.record.model_route.clone()?,
        expected_head: message.expected_head,
    };
    let connection = Arc::clone(connection);
    let admission = admission.clone();
    Some(Box::new(move || {
        let found = search(&connection, &admission, &target, reference);
        let expires_at = admission.expires_at();
        Ok(Some(PersonalDataSection {
            name: "topic-recall",
            body: found.body(),
            // Quoting earlier messages needs the same grant until the send.
            current: Arc::new(move || {
                connection
                    .revalidate_persistent_uia_send_target(&admission, &target)
                    .is_ok()
            }),
            // The writer already holds this grant and the append-only transcript.
            commit: Arc::new(|append| append()),
            expires_at,
        }))
    }))
}

fn search(
    connection: &HostConnection,
    admission: &AssistantAdmission,
    target: &AssistantTurnTarget,
    reference: Reference,
) -> Found {
    if !reference.is_searchable() {
        return Found::Unnamed;
    }
    let mut search = Search::new(reference);
    let read = connection.search_persistent_uia_history(admission, target, |message, at| {
        search.visit(message, at);
    });
    match read {
        Ok(()) => search.finish(),
        // Whatever was collected before the error does not count.
        Err(_) => Found::Unavailable,
    }
}
