//! Changes that the owner's message names. A proposal follows the stored
//! reply, and only the owner can confirm it. The data section keeps that reply
//! from calling anything done. Phrases and proposals are in
//! [`crate::personal_uia_intents`].

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_protocol::{
    items::TurnItem,
    uia::{
        AssistantChatToolClass, AssistantIntentBody, AssistantIntentQuestion as Question,
        AssistantIntentWish, AssistantThreadId,
    },
};
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{
    AssistantAdmission, HostConnection, HostError,
    uia_catalog::{PersonalUiaRecord, ThreadKey},
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord, TranscriptStore};
use harw_types::{ItemId, MessagePhase, SessionId, ThreadId};
use jiff::{Timestamp, tz::TimeZone};

use super::{Committed, ConversationKind, FollowUp, Preparation, Submission, contact::feedback};
use crate::{
    personal_uia_chat_tools::{noted, running_schedule, zoned},
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_intents::{Draft, Kind, Reply, discusses, parse, promote, takes_back, withdraw},
    personal_uia_provision::open_private,
};

/// The limit of the transcript writer, which stops growth beyond it.
const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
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
const DISCUSSED: &str = "The owner corrects the last exchange: it was meant for discussion, not to \
    be done. Nothing new is started. If a proposal of your last reply is still open, the host \
    withdraws it after this reply. Nothing else ends: work that was already admitted goes on and \
    is not undone. Do not claim that anything was withdrawn or cancelled. Continue the \
    discussion.";
const WHICH_STATEMENT: &str = "The owner's message asks to remember a statement, but it does not \
    name the statement. Nothing is stored. Ask which statement is meant, so that the owner can \
    write it in a new message.";

fn body(kind: Kind, question: Option<Question>) -> &'static str {
    match (kind, question) {
        (Kind::Change, Some(Question::Time)) => NO_TIME,
        (Kind::Change, Some(Question::Source)) => NO_SOURCE,
        (Kind::Change, _) => PROPOSED,
        (Kind::Stop, _) => STOP,
        (Kind::Discussed, _) => DISCUSSED,
        (Kind::WhichStatement, _) => WHICH_STATEMENT,
    }
}

/// Whether a fixed phrase can match. The zone decides only about the time. A
/// wish for less contact has its own way, and a message that is only for
/// discussion asks for no change.
fn matches(submission: &Submission, message: &PersonalForegroundMessage) -> bool {
    let text = &message.text;
    feedback(submission, message).is_none()
        && (takes_back(text) || !discusses(text))
        && parse(text, &Timestamp::now().to_zoned(TimeZone::UTC)).is_some()
}

/// A project with its own memory makes no proposals.
fn in_project(submission: &Submission) -> bool {
    matches!(submission.kind, ConversationKind::Project(_))
}

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    if in_project(submission) || !matches(submission, message) {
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
    if in_project(submission) || start.is_empty() || start.starts_with('/') {
        return None;
    }
    let named = matches(submission, message);
    let (record, text) = (submission.record.clone(), message.text.clone());
    let thread = submission.thread.clone();
    Some(Box::new(move |committed| {
        Box::pin(async move {
            let updated = tokio::task::spawn_blocking(move || {
                if takes_back(&text) {
                    take_back(&committed, thread.as_ref())
                } else {
                    show(&committed, &record, thread.as_ref(), &text, named)
                }
            })
            .await;
            if !matches!(updated, Ok(Ok(()))) {
                // No message, thread, target or device in diagnostics.
                tracing::debug!("Personal UIA proposals were not updated after a reply.");
            }
        })
    }))
}

/// Shows what the tool noted for this message and what a fixed phrase names.
/// Without either nothing is locked or written.
fn show(
    committed: &Committed,
    record: &PersonalUiaRecord,
    thread: Option<&AssistantThreadId>,
    text: &str,
    named: bool,
) -> Result<(), HostError> {
    let (home, admission) = (&committed.home, &committed.admission);
    // Reads the background work, so it comes before every lock.
    let mut local = if named {
        local(committed, record, text)
    } else {
        None
    };
    if local.is_none() && !noted(home, admission, record, thread, &committed.user_message) {
        return Ok(());
    }
    let target = opened(committed)?;
    let mut about = None;
    if local.as_ref().is_some_and(keeps_out) {
        // Without a message to exclude there is nothing to propose.
        about = session_of(target.record(), thread)
            .and_then(|session| before(&target, &session, &committed.user_message))
            .ok()
            .and_then(|before| before.message);
        if about.is_none() {
            local = None;
        }
    }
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
                thread,
                about: about.as_ref(),
            },
            local,
            enabled,
            || Timestamp::now() < admission.expires_at(),
        )
    })
}

/// Ends what the last reply before this message proposed, if it still waits.
/// Nothing new is shown, and nothing else ends.
fn take_back(committed: &Committed, thread: Option<&AssistantThreadId>) -> Result<(), HostError> {
    let target = opened(committed)?;
    let session = session_of(target.record(), thread)?;
    let Some(reply) = before(&target, &session, &committed.user_message)?.reply else {
        return Ok(());
    };
    target.with_current_work_directory_at_live_epoch(|directory, _, record, _| {
        if record.config_revision != committed.config_revision {
            return Err(HostError::Revoked);
        }
        withdraw(directory, &record.instance, thread, &reply, || {
            Timestamp::now() < committed.admission.expires_at()
        })
    })
}

/// The instance of the committed turn, only for the same owner device.
fn opened(committed: &Committed) -> Result<Target, HostError> {
    let admission = &committed.admission;
    let device = &admission.member().device;
    let target = Target::open_mounted(&committed.home, device, admission.instance())
        .map_err(|_| HostError::Revoked)?;
    if target.member() != admission.member() {
        return Err(HostError::Revoked);
    }
    require_delegate_owner(target.remote_dir(), target.member())?;
    Ok(target)
}

/// The transcript of exactly this conversation.
fn session_of(
    record: &PersonalUiaRecord,
    thread: Option<&AssistantThreadId>,
) -> Result<SessionId, HostError> {
    match thread {
        None => Ok(record.canonical_session.clone()),
        Some(id) => Ok(ThreadKey::of(record, &ThreadId::from_str(id.as_str()))?.session()),
    }
}

fn keeps_out(draft: &Draft) -> bool {
    matches!(
        draft.body,
        AssistantIntentBody::LearningWish {
            wish: AssistantIntentWish::DoNotGeneralize {}
        }
    )
}

/// What stands directly before a message of the owner in its conversation.
#[derive(Debug, Default, PartialEq)]
struct Before {
    /// The message of the owner before it.
    message: Option<ItemId>,
    /// The last stored reply after that one. A contact that the assistant
    /// started counts too, because then the correction may mean it.
    reply: Option<ItemId>,
}

fn before(target: &Target, session: &SessionId, user: &ItemId) -> Result<Before, HostError> {
    let root = target.instance_dir().join("transcripts");
    let _private = open_private(&root)?;
    let store = TranscriptStore::new(&root);
    let mut snapshot = match store.snapshot_reader(session, MAX_TRANSCRIPT_BYTES) {
        Ok(snapshot) => snapshot,
        Err(SessionStoreError::NotFound { .. }) => return Err(HostError::NotFound),
        Err(error) => return Err(error.into()),
    };
    let found = find(session, user, snapshot.by_ref())?;
    if !store.confirm_snapshot_durable(session, &snapshot)? {
        return Err(HostError::Busy(
            "The conversation changed. Try again.".into(),
        ));
    }
    Ok(found)
}

/// The record rules of the host's own submit receipt. A foreign, reordered or
/// incomplete transcript tells nothing.
fn find(
    session: &SessionId,
    user: &ItemId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
) -> Result<Before, HostError> {
    let mut next = 0_u64;
    let mut last = Before::default();
    let mut found = None;
    for record in records {
        let record = record?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != next
        {
            return Err(invalid());
        }
        next = next.checked_add(1).ok_or_else(invalid)?;
        match record.kind {
            RecordKind::Lifecycle => continue,
            RecordKind::Item => {}
            RecordKind::Turn | RecordKind::ToolCall => return Err(invalid()),
        }
        let item: TurnItem = serde_json::from_value(record.payload).map_err(|_| invalid())?;
        let named = item.id() == user;
        match item {
            TurnItem::UserMessage(_) if named && found.is_none() => {
                found = Some(std::mem::take(&mut last));
            }
            _ if named => return Err(invalid()),
            TurnItem::UserMessage(message) => {
                last = Before {
                    message: Some(message.id),
                    reply: None,
                };
            }
            TurnItem::AssistantMessage(reply) if reply.phase == Some(MessagePhase::FinalAnswer) => {
                last.reply = Some(reply.id);
            }
            _ => {}
        }
    }
    found.ok_or(HostError::NotFound)
}

fn invalid() -> HostError {
    HostError::Storage("the conversation could not be verified".into())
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
        Kind::Discussed | Kind::WhichStatement => None,
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::items::{AssistantMessageItem, ContentPart, UserMessageItem};
    use harw_types::ThreadRef;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Consecutive records. A message with a phase is one of the assistant.
    fn conversation(
        session: &SessionId,
        items: &[(&ItemId, Option<MessagePhase>)],
    ) -> TestResult<Vec<TranscriptRecord>> {
        let mut records = Vec::new();
        for (sequence, (id, phase)) in items.iter().enumerate() {
            let content = vec![ContentPart::Text {
                text: "text".into(),
            }];
            let id = ItemId::clone(id);
            let item = if phase.is_some() {
                TurnItem::AssistantMessage(AssistantMessageItem {
                    id,
                    content,
                    phase: *phase,
                })
            } else {
                TurnItem::UserMessage(UserMessageItem {
                    files: Vec::new(),
                    file_context: String::new(),
                    id,
                    content,
                })
            };
            records.push(TranscriptRecord {
                session_id: session.clone(),
                thread: ThreadRef::try_from_str(session.as_str())?,
                sequence: u64::try_from(sequence)?,
                recorded_at: Timestamp::UNIX_EPOCH,
                kind: RecordKind::Item,
                payload: serde_json::to_value(&item)?,
            });
        }
        Ok(records)
    }

    #[test]
    fn a_correction_finds_only_the_exchange_directly_before_it() -> TestResult {
        let session = SessionId::new();
        let ids: Vec<ItemId> = (0..6).map(|_| ItemId::new()).collect();
        let [first, answer, asked, step, reply, correction] = ids.as_slice() else {
            return Err("six messages".into());
        };
        let last = Some(MessagePhase::FinalAnswer);
        let read = |records: Vec<TranscriptRecord>, user: &ItemId| {
            find(
                &session,
                user,
                records.into_iter().map(Ok::<_, SessionStoreError>),
            )
        };
        let records = conversation(
            &session,
            &[
                (first, None),
                (answer, last),
                (asked, None),
                (step, Some(MessagePhase::Commentary)),
                (reply, last),
                (correction, None),
                (&ItemId::new(), last),
            ],
        )?;
        let found = |message: &ItemId, reply: &ItemId| Before {
            message: Some(message.clone()),
            reply: Some(reply.clone()),
        };
        assert!(read(records.clone(), correction).is_ok_and(|seen| seen == found(asked, reply)));
        assert!(read(records.clone(), asked).is_ok_and(|seen| seen == found(first, answer)));
        assert!(read(records.clone(), first).is_ok_and(|seen| seen == Before::default()));

        // A contact in between is the last reply, so no proposal fits any more.
        let contact = ItemId::new();
        let between = [
            (asked, None),
            (reply, last),
            (&contact, last),
            (correction, None),
        ];
        let seen = read(conversation(&session, &between)?, correction);
        assert!(seen.is_ok_and(|seen| seen == found(asked, &contact)));

        // An unknown message, a reply in its place, a gap, a repeat and a
        // foreign conversation tell nothing.
        assert!(read(records.clone(), &ItemId::new()).is_err());
        assert!(read(records.clone(), reply).is_err());
        let mut gap = records.clone();
        gap.remove(1);
        assert!(read(gap, correction).is_err());
        let twice = [(correction, None), (correction, None)];
        assert!(read(conversation(&session, &twice)?, correction).is_err());
        let foreign = conversation(&SessionId::new(), &[(asked, None), (correction, None)])?;
        assert!(read(foreign, correction).is_err());
        Ok(())
    }

    #[test]
    fn no_section_text_claims_a_change() {
        let texts = [
            body(Kind::Change, None),
            body(Kind::Change, Some(Question::Time)),
            body(Kind::Change, Some(Question::Source)),
            body(Kind::Stop, Some(Question::Schedule)),
            body(Kind::Discussed, None),
            body(Kind::WhichStatement, None),
        ];
        for (at, text) in texts.iter().enumerate() {
            assert!(text.contains("Nothing") || text.contains("nothing"));
            assert!(text.len() < 4096);
            assert!(!texts[..at].contains(text));
        }
    }
}
