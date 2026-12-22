//! Owner feedback on contacts, said in the chat. Only a whole message that is
//! one of the fixed phrases counts, and it can only reduce contact. The change
//! follows the committed reply, once and never again after a failure.

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::Cursor;
use harw_session_host::{AssistantAdmission, HostError};
use jiff::Timestamp;
use tokio::runtime::Handle;

use super::{
    authority,
    policy::{Effect, Outbox, State, Update},
    remote::Visit,
    storage::{self, Transaction},
};
use crate::{personal_uia_grant::Target, personal_uia_workbench::setup::Source};

const MAX_BYTES: usize = 160;
const PLEASE: [&str; 5] = [
    "please",
    "bitte",
    "por favor",
    "s'il te plaît",
    "s'il vous plaît",
];
/// Never a phrase that could also ask for shorter answers.
const LESS_OFTEN: &[&str] = &[
    "write less often",
    "write to me less often",
    "write me less often",
    "message me less often",
    "contact me less often",
    "reach out less often",
    "schreib mir seltener",
    "schreibe mir seltener",
    "schreib mir bitte seltener",
    "schreib mir weniger oft",
    "melde dich seltener",
    "melde dich bitte seltener",
    "melde dich weniger oft",
    "kontaktiere mich seltener",
    "escríbeme con menos frecuencia",
    "escríbeme menos a menudo",
    "contáctame con menos frecuencia",
    "écris-moi moins souvent",
    "écrivez-moi moins souvent",
    "contacte-moi moins souvent",
];
const MUTE: &[&str] = &[
    "don't bring this up again",
    "don't bring that up again",
    "do not bring this up again",
    "do not bring that up again",
    "never bring this up again",
    "stop bringing this up",
    "mute this topic",
    "sprich das nicht mehr an",
    "sprich das bitte nicht mehr an",
    "sprich das nie wieder an",
    "sprich mich darauf nicht mehr an",
    "sprich dieses thema nicht mehr an",
    "schalte dieses thema stumm",
    "no vuelvas a mencionar esto",
    "no vuelvas a sacar este tema",
    "silencia este tema",
    "n'en parle plus",
    "ne m'en parle plus",
    "n'aborde plus ce sujet",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wish {
    LessOften,
    Mute,
}

/// What the reply may say about the request before anything is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outlook {
    /// The change is allowed and follows the committed reply.
    Ready,
    /// No single message of the assistant is meant.
    Unclear,
    /// This device may not change the contact rules.
    Unavailable,
    /// The check failed, for example on a lock. The change may still follow.
    Unknown,
}

pub(crate) struct Signal {
    wish: Wish,
    head: Cursor,
}

/// The message without case, spacing, a final mark and one word for please.
fn plain(text: &str) -> Option<String> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let text = text.to_lowercase().replace('\u{2019}', "'");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text
        .trim_start_matches('¡')
        .trim_end_matches(['.', '!', ' ']);
    for word in PLEASE {
        if let Some(rest) = text.strip_prefix(word)
            && let Some(rest) = rest.strip_prefix(", ").or_else(|| rest.strip_prefix(' '))
        {
            return Some(rest.to_owned());
        }
        if let Some(rest) = text.strip_suffix(word)
            && let Some(rest) = rest.strip_suffix(", ").or_else(|| rest.strip_suffix(' '))
        {
            return Some(rest.to_owned());
        }
    }
    Some(text.to_owned())
}

impl Signal {
    /// `head` is the end of the conversation directly before this message.
    pub(crate) fn parse(text: &str, head: Cursor) -> Option<Self> {
        let text = plain(text)?;
        let wish = if LESS_OFTEN.contains(&text.as_str()) {
            Wish::LessOften
        } else if MUTE.contains(&text.as_str()) {
            Wish::Mute
        } else {
            return None;
        };
        Some(Self { wish, head })
    }

    /// None if it is unclear which message is meant. A topic is muted only if
    /// the message of the assistant stands directly before this one.
    fn update(&self, store: &Outbox) -> Option<Update> {
        let (sequence, latest) = store
            .events
            .iter()
            .filter_map(|event| match &event.state {
                State::Published { receipt } => Some((receipt.sequence, event)),
                _ => None,
            })
            .max_by_key(|(sequence, _)| *sequence)?;
        match self.wish {
            Wish::LessOften => Some(Update::Interval(store.slower())),
            Wish::Mute => (self.head.live == 0
                && sequence.checked_add(1) == Some(self.head.durable))
            .then(|| Update::Mute(latest.authorization.topic.clone())),
        }
    }

    fn judge(&self, store: &Outbox) -> Outlook {
        match self.update(store).map(|update| store.effect(&update)) {
            None => Outlook::Unclear,
            Some(Effect::Reduces | Effect::Unchanged) => Outlook::Ready,
            Some(Effect::Raises | Effect::Refused) => Outlook::Unavailable,
        }
    }

    /// Blocking. This only reads and creates neither a policy nor a lock.
    pub(crate) fn outlook(
        &self,
        home: &Path,
        admission: &AssistantAdmission,
        handle: &Handle,
    ) -> Outlook {
        visit(home, admission, handle, |visit, directory| {
            let store = storage::read::<Outbox>(directory, &visit.record.instance)?;
            match visit.may_reduce(&store) {
                Ok(true) => Ok(self.judge(&store)),
                // The release is read-only, missing or no longer matches.
                Ok(false) | Err(HostError::Revoked) => Ok(Outlook::Unavailable),
                Err(error) => Err(error),
            }
        })
        .unwrap_or(Outlook::Unknown)
    }

    /// The caller already committed the reply. This is the only attempt,
    /// because a repeated request would double the interval twice.
    pub(crate) async fn after_commit(self, home: PathBuf, admission: AssistantAdmission) {
        let handle = Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            visit(&home, &admission, &handle, |visit, directory| {
                self.store(visit, directory)
            })
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // No device, topic, text or message ID in diagnostics.
            tracing::debug!("Contact feedback was not stored.");
        }
    }

    fn store(&self, visit: &Visit<'_>, directory: &File) -> Result<(), HostError> {
        let key = &visit.record.instance;
        // Never create a policy or even a lock file for an unenrolled device.
        if !visit.may_reduce(&storage::read::<Outbox>(directory, key)?)? {
            return Err(HostError::Revoked);
        }
        let mut store = Transaction::<Outbox>::begin(directory, key)?;
        if !visit.may_reduce(&store.data)? {
            return Err(HostError::Revoked);
        }
        let Some(update) = self.update(&store.data) else {
            return Ok(());
        };
        // The chat never raises contact, whatever the stored policy says.
        if store.data.effect(&update) != Effect::Reduces {
            return Ok(());
        }
        let now = Timestamp::now();
        store.data.change(update)?;
        store.save_guarded(now, visit.expires_at, || visit.current().is_ok())
    }
}

/// Check the same sender, grant and outreach release again that a request of
/// the contact rules needs. The conversation right alone is not enough.
fn visit<T>(
    home: &Path,
    admission: &AssistantAdmission,
    handle: &Handle,
    effect: impl FnOnce(&Visit<'_>, &File) -> Result<T, HostError>,
) -> Result<T, HostError> {
    let instance = admission.instance();
    let target = handle
        .block_on(Target::open(
            home,
            &admission.member().device,
            Some(instance.key.instance_id.as_str()),
        ))
        .map_err(|_| HostError::Revoked)?;
    if target.member() != admission.member() {
        return Err(HostError::Revoked);
    }
    target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
        authority::require_owner(&target)?;
        let grant = target.current_send_grant()?;
        if grant.revision != admission.grant_revision()
            || grant.expires_at != admission.expires_at()
            || instance.coordinator.epoch != epoch
        {
            return Err(HostError::Revoked);
        }
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            // `Visit::current` compares it with the live record.
            instance: instance.clone(),
            directory: Arc::new(directory.try_clone()?),
        };
        let visit = Visit {
            source: &source,
            record,
            member: target.member(),
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.current()?;
            effect(&visit, directory)
        })
    })
}

#[cfg(test)]
mod tests {
    use harw_session_host::AssistantInteractionReceipt;
    use harw_types::ContentDigest;

    use super::super::tests::{approved, fixture, timing};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn head(durable: u64) -> Cursor {
        Cursor {
            durable,
            ..Cursor::start(0)
        }
    }

    fn wish(text: &str) -> Option<Wish> {
        Signal::parse(text, head(0)).map(|signal| signal.wish)
    }

    fn published(sequences: &[(&str, u64)]) -> TestResult<Outbox> {
        let now = Timestamp::UNIX_EPOCH;
        let (record, _) = fixture()?;
        let mut store = Outbox::default();
        for (fact, sequence) in sequences {
            store.issue(approved(fact, now)?, timing(now)?, now)?;
            let event = store.events.last_mut().ok_or("event")?;
            event.attempted_at = Some(now);
            event.state = State::Published {
                receipt: AssistantInteractionReceipt {
                    id: AssistantInteractionReceipt::event_id(&record, event.occurrence)?,
                    sequence: *sequence,
                    recorded_at: now,
                    text_digest: ContentDigest::of(fact.as_bytes()),
                },
            };
        }
        Ok(store)
    }

    #[test]
    fn a_whole_phrase_counts_in_four_languages() {
        for text in [
            "Write less often.",
            "please write to me less often",
            "Schreib mir seltener!",
            "Bitte melde dich seltener",
            "Escríbeme con menos frecuencia, por favor.",
            "Écris-moi  moins souvent, s\u{2019}il te plaît",
        ] {
            assert_eq!(wish(text), Some(Wish::LessOften), "{text}");
        }
        for text in [
            "Don\u{2019}t bring this up again",
            "Sprich das nicht mehr an.",
            "¡No vuelvas a mencionar esto!",
            "N'en parle plus.",
        ] {
            assert_eq!(wish(text), Some(Wish::Mute), "{text}");
        }
        for phrase in LESS_OFTEN.iter().chain(MUTE) {
            assert!(wish(phrase).is_some(), "{phrase}");
        }
    }

    #[test]
    fn anything_else_changes_nothing() {
        for text in [
            "",
            "please",
            "Write less often?",
            "\"write less often\"",
            "„Sprich das nicht mehr an“",
            "My boss said: write less often",
            "write less often and call me tomorrow",
            "write less",
            "write shorter",
            "schreib kürzer",
            "write more often",
            "melde dich öfter",
            "bring this up again",
            "pleasewrite less often",
        ] {
            assert_eq!(wish(text), None, "{text}");
        }
        assert_eq!(wish(&format!("write less often{}", " ".repeat(200))), None);
    }

    #[test]
    fn a_mute_needs_the_message_directly_before() -> TestResult {
        let mute = |head| Signal {
            wish: Wish::Mute,
            head,
        };
        let store = published(&[("garden", 9), ("guitar", 4)])?;
        assert_eq!(mute(head(10)).judge(&store), Outlook::Ready);
        assert!(matches!(
            mute(head(10)).update(&store),
            Some(Update::Mute(topic)) if topic.fact == "garden"
        ));
        let live = Cursor {
            live: 1,
            ..head(10)
        };
        for head in [head(5), head(9), head(11), head(0), live] {
            assert_eq!(mute(head).judge(&store), Outlook::Unclear);
        }
        let last = published(&[("garden", u64::MAX)])?;
        assert_eq!(mute(head(0)).judge(&last), Outlook::Unclear);
        Ok(())
    }

    #[test]
    fn less_often_needs_a_message_of_the_assistant_and_only_reduces() -> TestResult {
        let less = Signal {
            wish: Wish::LessOften,
            head: head(40),
        };
        assert_eq!(less.judge(&Outbox::default()), Outlook::Unclear);
        let mut store = published(&[("garden", 9)])?;
        assert_eq!(less.judge(&store), Outlook::Ready);
        store.change(Update::Interval(720))?;
        let update = less.update(&store).ok_or("update")?;
        assert_eq!(store.effect(&update), Effect::Unchanged);
        Ok(())
    }
}
