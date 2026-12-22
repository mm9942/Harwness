//! Changes that the owner's message names. A proposal follows the stored
//! reply, and only the owner can confirm it. The data section keeps that reply
//! from calling anything done. Phrases and proposals are in
//! [`crate::personal_uia_intents`].

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_protocol::uia::{AssistantChatToolClass, AssistantIntentQuestion as Question};
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{
    AssistantAdmission, HostConnection, HostError, uia_catalog::PersonalUiaRecord,
};
use jiff::{Timestamp, tz::TimeZone};

use super::{Committed, FollowUp, Preparation, Submission};
use crate::{
    personal_uia_chat_tools::{noted, running_schedule, zoned},
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_intents::{Draft, Kind, Reply, parse, promote},
    personal_uia_outreach::ContactFeedback,
};

const PROPOSED: &str = "The owner's message asks for a change. Nothing is stored or changed yet. A \
    proposal may appear after this reply, and only the owner can confirm it. Answer briefly and \
    do not say that the change is done or certain. If the proposal says that this is not \
    released, the owner can allow it on the server, see `harw uia capabilities`.";
const NO_TIME: &str = "The owner's message asks for something at a time, but the exact time is \
    missing, past or unclear. Nothing is stored or changed. Ask for exactly the date and the time \
    and do not assume one. The answer is a new message, and only the owner can confirm the \
    proposal that may follow.";
const NO_SOURCE: &str = "The owner's message asks for a regular research, but no usable address is \
    named. Nothing is stored or changed. Ask for exactly one https address without a query. The \
    answer is a new message, and only the owner can confirm the proposal that may follow.";
const STOP: &str = "The owner's message asks to end a reminder or a schedule. Nothing has ended. A \
    proposal may appear after this reply, also with the question which one is meant, and only the \
    owner can confirm it. If none appears, no schedule was found or this device may not see them. \
    Answer briefly and do not say that anything has ended.";
const UNSUPPORTED: &str = "The owner's message asks that a statement is not generalized. This \
    cannot be done from the chat, and nothing is changed. Say so.";
const WHICH_STATEMENT: &str = "The owner's message asks to remember a statement, but it does not \
    name the statement. Nothing is stored. Ask which statement is meant, so that the owner can \
    write it in a new message.";

fn body(kind: Kind, question: Option<Question>) -> &'static str {
    match (kind, question) {
        (Kind::Change, Some(Question::Time)) => NO_TIME,
        (Kind::Change, Some(Question::Source)) => NO_SOURCE,
        (Kind::Change, _) => PROPOSED,
        (Kind::Stop, _) => STOP,
        (Kind::Unsupported, _) => UNSUPPORTED,
        (Kind::WhichStatement, _) => WHICH_STATEMENT,
    }
}

/// Whether a fixed phrase can match. The zone decides only about the time. A
/// wish for less contact has its own way.
fn matches(message: &PersonalForegroundMessage) -> bool {
    ContactFeedback::parse(&message.text, message.expected_head).is_none()
        && parse(&message.text, &Timestamp::now().to_zoned(TimeZone::UTC)).is_some()
}

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    // Nothing follows in a named thread.
    if submission.in_thread || !matches(message) {
        return None;
    }
    // Without this route the turn cannot carry any data section.
    composer.recall_processor_route()?;
    let home = submission.processor.spec().home.clone();
    let (admission, record) = (admission.clone(), submission.record.clone());
    let text = message.text.clone();
    Some(Box::new(move || {
        let found = zoned(&home, &admission, &record).and_then(|now| parse(&text, &now));
        Ok(Some(PersonalDataSection {
            name: "intent-proposal",
            body: found
                .map_or(PROPOSED, |found| body(found.kind, found.question))
                .to_owned(),
            current: Arc::new(|| true),
            commit: Arc::new(|append| append()),
            expires_at: admission.expires_at(),
        }))
    }))
}

pub(super) fn listen(
    submission: &Submission,
    message: &PersonalForegroundMessage,
) -> Option<FollowUp> {
    let start = message.text.trim_start();
    if submission.in_thread || start.is_empty() || start.starts_with('/') {
        return None;
    }
    let named = matches(message);
    let (record, text) = (submission.record.clone(), message.text.clone());
    Some(Box::new(move |committed| {
        Box::pin(async move {
            let shown =
                tokio::task::spawn_blocking(move || show(&committed, &record, &text, named)).await;
            if !matches!(shown, Ok(Ok(()))) {
                // No message, target or device in diagnostics.
                tracing::debug!("Personal UIA proposals were not shown after a reply.");
            }
        })
    }))
}

/// Shows what the tool noted for this message and what a fixed phrase names.
/// Without either nothing is locked or written.
fn show(
    committed: &Committed,
    record: &PersonalUiaRecord,
    text: &str,
    named: bool,
) -> Result<(), HostError> {
    let (home, admission) = (&committed.home, &committed.admission);
    // Reads the background work, so it comes before every lock.
    let local = if named {
        local(committed, record, text)
    } else {
        None
    };
    if local.is_none() && !noted(home, admission, record, &committed.user_message) {
        return Ok(());
    }
    let target = Target::open_mounted(home, &admission.member().device, admission.instance())
        .map_err(|_| HostError::Revoked)?;
    if target.member() != admission.member() {
        return Err(HostError::Revoked);
    }
    require_delegate_owner(target.remote_dir(), target.member())?;
    target.with_current_work_directory_at_live_epoch(|directory, _, record, _| {
        if record.config_revision != committed.config_revision {
            return Err(HostError::Revoked);
        }
        let enabled = crate::personal_uia_chat_settings::current(directory, record)
            .is_ok_and(|settings| settings.allows_tool(AssistantChatToolClass::Proposals));
        promote(
            directory,
            &record.instance,
            &Reply {
                message: &committed.user_message,
                reply: &committed.assistant_message,
                text,
            },
            local,
            enabled,
            || Timestamp::now() < admission.expires_at(),
        )
    })
}

fn local(committed: &Committed, record: &PersonalUiaRecord, text: &str) -> Option<Draft> {
    let (home, admission) = (&committed.home, &committed.admission);
    let found = parse(text, &zoned(home, admission, record)?)?;
    match found.kind {
        Kind::Change => Some(Draft {
            body: found.body?,
            question: found.question,
            candidates: Vec::new(),
        }),
        Kind::Stop => running_schedule(home, admission, record),
        Kind::Unsupported | Kind::WhichStatement => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_section_text_claims_a_change() {
        let texts = [
            body(Kind::Change, None),
            body(Kind::Change, Some(Question::Time)),
            body(Kind::Change, Some(Question::Source)),
            body(Kind::Stop, Some(Question::Schedule)),
            body(Kind::Unsupported, None),
            body(Kind::WhichStatement, None),
        ];
        for (at, text) in texts.iter().enumerate() {
            assert!(text.contains("Nothing") || text.contains("nothing"));
            assert!(text.len() < 4096);
            assert!(!texts[..at].contains(text));
        }
    }
}
