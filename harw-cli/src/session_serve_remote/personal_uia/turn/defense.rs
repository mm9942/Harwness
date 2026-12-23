//! Data section about the protection of the server, for an assistant with the
//! chat duty. The model can explain what was read here. It gets no tool, no
//! ticket and no way to change or trigger anything.

use std::sync::Arc;

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{AssistantAdmission, HostConnection};
use harw_session_store::SessionStoreError;
use jiff::Timestamp;

use super::super::assigned::{ChatOutcome, ChatRead};
use super::{Preparation, Submission};
use crate::personal_uia_defense::AssignedSource;

const NAME: &str = "server-protection";
const MAX_REFERENCES: usize = 16;

/// Fixed texts instead of findings. They name no finding, rule or assignment.
const NOT_RELEASED: &str = "The owner allowed this assistant to explain findings of the server \
    protection in the chat, but the model of this chat is not a released destination for them. \
    So no finding is included and nothing is known here about the server. If the owner's message \
    asks about server protection, say so and refer to the settings of the assignment. Otherwise \
    ignore this section.";
const SOURCE_UNCONFIRMED: &str = "The source of the server protection, its dispatcher or its \
    freshness could not be confirmed now. Nothing is known here about current findings, which \
    does not mean that nothing happened. If the owner's message asks about server protection, \
    say so. Otherwise ignore this section.";
const NO_FINDING: &str = "No finding released to this assistant could be confirmed on the current \
    page of the server protection. That is not proof that nothing happened, and older history is \
    not part of this view. If the owner's message asks about server protection, say so. \
    Otherwise ignore this section.";
const WITHDRAWN: &str = "The permission or the destination for findings of the server protection \
    changed, or could not be confirmed again, while they were read. No finding is included. If \
    the owner's message asks about server protection, say so. Otherwise ignore this section.";

/// There is no filter on the message, because a question like "What would you
/// suggest?" names no topic. An error would refuse the owner's whole turn, so
/// there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    _connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    let read = ChatRead {
        // Without this route the turn cannot carry any data section.
        route: composer.recall_processor_route()?.to_owned(),
        catalog: Arc::clone(&submission.catalog),
        record: submission.record.clone(),
        processor: Arc::clone(&submission.processor),
        owner: submission.dod_watch.clone(),
        admission: admission.clone(),
        references: references(&message.text),
    };
    let expires_at = admission.expires_at();
    Some(Box::new(move || {
        Ok(read.prepare().map(|outcome| section(outcome, expires_at)))
    }))
}

fn section(outcome: ChatOutcome, expires_at: Timestamp) -> PersonalDataSection {
    let body = match outcome {
        ChatOutcome::Evidence {
            body,
            check,
            expires_at,
        } => {
            let current = Arc::clone(&check);
            return PersonalDataSection {
                name: NAME,
                body,
                current: Arc::new(move || current().is_ok()),
                // The writer already holds sender admission.
                commit: Arc::new(move |append| {
                    let _held = check().map_err(|_| reply_denied())?;
                    append()
                }),
                expires_at,
            };
        }
        ChatOutcome::Unreleased => NOT_RELEASED.to_owned(),
        ChatOutcome::Unconfirmed => SOURCE_UNCONFIRMED.to_owned(),
        ChatOutcome::NoFinding { partial: false } => NO_FINDING.to_owned(),
        ChatOutcome::NoFinding { partial: true } => {
            format!("{NO_FINDING} {}", AssignedSource::CHAT_PARTIAL)
        }
        ChatOutcome::Withdrawn => WITHDRAWN.to_owned(),
    };
    PersonalDataSection {
        name: NAME,
        body,
        current: Arc::new(|| true),
        commit: Arc::new(|append| append()),
        expires_at,
    }
}

fn reply_denied() -> SessionStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "server protection disclosure unavailable",
    ))
}

/// Exact ids in the message, a digest or a UUID in the form shown to the
/// owner. They only select among findings which are released anyway.
fn references(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        if found.len() == MAX_REFERENCES {
            break;
        }
        if (is_digest(token) || is_uuid(token)) && !found.iter().any(|known| known == token) {
            found.push(token.to_owned());
        }
    }
    found
}

fn is_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

fn is_digest(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(is_hex)
}

fn is_uuid(token: &str) -> bool {
    token.len() == 36
        && token.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                is_hex(byte)
            }
        })
}

#[cfg(test)]
mod tests {
    use harw_core::turn_loop::TurnControl;
    use harw_session_host::HostError;

    use super::*;

    const ID: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";

    #[test]
    fn only_exact_ids_are_references() {
        let digest = "ab".repeat(32);
        let text = format!("Why ({ID}), and \"{digest}\"? Again {ID}.");
        assert_eq!(references(&text), [ID.to_owned(), digest.clone()]);
        for other in [
            "What would you suggest?".to_owned(),
            ID.to_uppercase(),
            digest.to_uppercase(),
            format!("{digest}a"),
            format!("{ID}0"),
            format!("a-{ID}"),
            ID.replace('-', ""),
            ID.replace('e', "g"),
        ] {
            assert!(references(&other).is_empty(), "{other}");
        }
        let many: Vec<_> = (0..20).map(|index| format!("{index:064x}")).collect();
        assert_eq!(references(&many.join(" ")), many[..MAX_REFERENCES]);
    }

    #[test]
    fn a_note_replaces_findings_without_a_value_and_never_ends_the_turn() {
        for outcome in [
            ChatOutcome::Unreleased,
            ChatOutcome::Unconfirmed,
            ChatOutcome::NoFinding { partial: false },
            ChatOutcome::NoFinding { partial: true },
            ChatOutcome::Withdrawn,
        ] {
            let note = section(outcome, Timestamp::MAX);
            assert!((1..=TurnControl::MAX_PERSONAL_DATA_BYTES).contains(&note.body.len()));
            assert!(!note.body.contains(|c: char| c.is_ascii_digit() || c == '{'));
            assert!((note.current)() && note.expires_at == Timestamp::MAX);
            assert!((note.commit)(&mut || Ok(())).is_ok());
        }
    }

    #[test]
    fn withdrawn_findings_are_neither_sent_nor_stored() {
        let evidence = |allowed: bool| {
            section(
                ChatOutcome::Evidence {
                    body: "finding".to_owned(),
                    check: Arc::new(move || {
                        if allowed {
                            Ok(Box::new(()))
                        } else {
                            Err(HostError::Revoked)
                        }
                    }),
                    expires_at: Timestamp::UNIX_EPOCH,
                },
                Timestamp::MAX,
            )
        };
        for allowed in [true, false] {
            let section = evidence(allowed);
            // The end of the assignment counts, not that of the session.
            assert_eq!(section.expires_at, Timestamp::UNIX_EPOCH);
            assert_eq!((section.current)(), allowed);
            let mut stored = 0;
            let result = (section.commit)(&mut || {
                stored += 1;
                Ok(())
            });
            assert_eq!(result.is_ok(), allowed);
            assert_eq!(stored, i32::from(allowed));
        }
    }
}
