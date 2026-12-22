//! A chat message that only asks for less contact. The change follows the
//! stored reply. The data section keeps that reply from calling it done.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{AssistantAdmission, HostConnection};

use super::{FollowUp, Preparation, Submission};
use crate::personal_uia_outreach::{ContactFeedback, ContactOutlook};

/// Fixed texts. They name no topic and give no detail of the contact rules.
fn body(outlook: ContactOutlook) -> &'static str {
    match outlook {
        ContactOutlook::Ready => {
            "The owner's message asks for less contact that the assistant starts. Nothing is \
             stored yet and nothing is confirmed. The change can only follow after this reply. \
             It may also not happen, for example because the message carries a restriction. \
             The contact rules show what really applies. Acknowledge the request briefly and do \
             not say that the change is done or certain."
        }
        ContactOutlook::Unclear => {
            "The owner's message asks for less contact that the assistant starts, but it is \
             unclear which message is meant. Nothing is changed. Say so and ask which topic is \
             meant."
        }
        ContactOutlook::Unavailable => {
            "The owner's message asks for less contact that the assistant starts. Nothing is \
             changed from this chat. Say so and refer to the contact rules or to the server."
        }
        ContactOutlook::Unknown => {
            "The owner's message asks for less contact that the assistant starts. It is not \
             known whether anything changes from this chat. Say so, claim neither a change nor \
             a refusal, and refer to the contact rules or to the server."
        }
    }
}

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    // The feedback names a message of the canonical conversation, and nothing
    // follows from it in a named thread.
    if submission.in_thread {
        return None;
    }
    let feedback = ContactFeedback::parse(&message.text, message.expected_head)?;
    // Without this route the turn cannot carry any data section.
    composer.recall_processor_route()?;
    let home = submission.processor.spec().home.clone();
    let admission = admission.clone();
    let handle = tokio::runtime::Handle::current();
    Some(Box::new(move || {
        Ok(Some(PersonalDataSection {
            name: "contact-feedback",
            body: body(feedback.outlook(&home, &admission, &handle)).to_owned(),
            current: Arc::new(|| true),
            commit: Arc::new(|append| append()),
            expires_at: admission.expires_at(),
        }))
    }))
}

pub(super) fn listen(
    _submission: &Submission,
    message: &PersonalForegroundMessage,
) -> Option<FollowUp> {
    let feedback = ContactFeedback::parse(&message.text, message.expected_head)?;
    Some(Box::new(move |committed| {
        Box::pin(feedback.after_commit(committed.home, committed.admission))
    }))
}
