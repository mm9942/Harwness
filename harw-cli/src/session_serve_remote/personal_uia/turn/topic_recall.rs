//! Data section for a message that asks to go back to an earlier topic. It
//! searches the conversation of this turn, or the other ones of the same
//! assistant when the owner names one, under the turn's own grant.

use std::{path::Path, sync::Arc};

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{
    AssistantAdmission, AssistantTurnTarget, HostConnection, uia_catalog::PersonalUiaRecord,
};

use super::{Preparation, Submission};
use crate::personal_uia_topic_recall::{Found, Reference, Search, search_elsewhere};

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
    let record = submission.record.clone();
    let home = submission.processor.spec().home.clone();
    Some(Box::new(move || {
        let body = search(&connection, &admission, &target, &record, &home, reference);
        let expires_at = admission.expires_at();
        Ok(Some(PersonalDataSection {
            name: "topic-recall",
            body,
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
    record: &PersonalUiaRecord,
    home: &Path,
    reference: Reference,
) -> String {
    if !reference.is_searchable() {
        return Found::Unnamed.body();
    }
    // Only an explicit request leaves the conversation of this turn.
    if reference.asks_elsewhere() {
        let Ok(directory) = crate::personal_uia_checkpoint::directory(home, &record.instance)
        else {
            return Found::Unavailable.body();
        };
        return search_elsewhere(
            &directory,
            record,
            &reference,
            &target.canonical_session,
            |thread, visit| {
                connection.search_persistent_uia_thread(admission, target, thread, visit)
            },
        )
        .body();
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
    .body()
}
