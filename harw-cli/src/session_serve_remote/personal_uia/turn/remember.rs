//! A chat message that starts with `/remember`. What the owner wrote behind it
//! is saved or waits for a decision once the turn is stored. The reply never
//! waits for that, and the answer of the assistant is never remembered here.

use harw_local_host::personal_uia::PersonalForegroundMessage;

use super::{FollowUp, Submission};
use crate::personal_uia_memory::RememberDirective;

pub(super) fn listen(
    submission: &Submission,
    message: &PersonalForegroundMessage,
) -> Option<FollowUp> {
    let directive = RememberDirective::parse(&message.text, &message.client_message_id)?
        .in_thread(submission.thread.clone())?;
    Some(Box::new(move |committed| {
        Box::pin(directive.after_commit(
            committed.home,
            committed.admission,
            committed.config_revision,
            committed.user_message,
            committed.assistant_message,
        ))
    }))
}
