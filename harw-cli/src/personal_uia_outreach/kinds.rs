//! Evidence of each kind of opening. The host chooses the reason from stored
//! records and checks it again before every effect. The model only words it.
//! No search term, URL, excerpt or page text of a finding is ever part of a
//! request. The only text of a conversation in one is [`Talk`].

use std::{
    collections::{BTreeSet, VecDeque},
    fs::File,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_config::UiLanguage;
use harw_fsutil::open_dir_at;
use harw_ops::workbench::agenda::{Delta, WakeSource};
use harw_protocol::items::{ContentPart, TurnItem};
use harw_session_host::{AssistantInteractionReceipt, HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord, TranscriptStore};
use harw_tui::i18n::tr_args_for;
use harw_types::{ContentDigest, ItemId, MessagePhase, SessionId};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::policy::{
    AllowedTopic, Authorization, Basis, Opening, Outbox, OutreachKind, State, Topic,
};
use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::with_outreach_fact,
    personal_uia_persona::learning::may_teach,
    personal_uia_provision::open_private,
    personal_uia_workbench::{RECORDED_AGE, Recorded, RecordedContent},
};

/// Second topics offered for one topic in one search.
pub(super) const MAX_PARTNERS: usize = 4;
const MAX_SOURCE_LINE: usize = 600;
/// An older conversation is no reason for a follow-up. This limits only the
/// evidence of an optional message, never an access.
const FOLLOW_UP_AGE: SignedDuration = SignedDuration::from_hours(30 * 24);
/// Bounds of the recent talk in one request.
const TALK_PAIRS: usize = 4;
const TALK_PERSON_BYTES: usize = 400;
const TALK_ASSISTANT_BYTES: usize = 200;
const TALK_ANSWER_BYTES: usize = 600;
const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const COMPLETED: &str = "personal_uia_submit_complete";

/// The second topic of a possible connection, with its own rights.
pub(super) struct Partner {
    pub topic: Topic,
    pub fact_revision: u64,
    pub fact_digest: ContentDigest,
    pub fact_grant_revision: NonZeroU64,
    pub until: Timestamp,
    pub text: Zeroizing<String>,
}

/// Read one second topic. This takes the send grant itself, so it runs before
/// `with_evidence` and never inside it.
pub(super) fn partner(
    home: &Path,
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    topic: &Topic,
) -> Result<Partner, HostError> {
    with_outreach_fact(
        home,
        target,
        dir,
        record,
        &topic.space,
        &topic.fact,
        |text, fact_revision, fact_digest, until, fact_grant_revision, _| {
            Ok(Partner {
                topic: topic.clone(),
                fact_revision,
                fact_digest,
                fact_grant_revision,
                until,
                text: Zeroizing::new(text.to_owned()),
            })
        },
    )
}

/// Topics that may form a new pair with `row`. Each pair is looked at once,
/// because only the topics after `row` are given. Their rights are not checked
/// here, so the caller applies [`MAX_PARTNERS`] to those it could read.
pub(super) fn pairs<'a>(
    store: &Outbox,
    row: &AllowedTopic,
    later: &[&'a AllowedTopic],
) -> Vec<&'a AllowedTopic> {
    if !store.open_to(OutreachKind::Connection) {
        return Vec::new();
    }
    later
        .iter()
        .copied()
        .filter(|other| {
            other.device == row.device
                && other.owner == row.owner
                && !muted(&store.muted, &other.topic)
                && !paired(store, &row.topic, &other.topic)
        })
        .collect()
}

fn muted(muted: &BTreeSet<ContentDigest>, topic: &Topic) -> bool {
    topic.key().map_or(true, |key| muted.contains(&key))
}

/// Whether both topics were already named together, in either order.
fn paired(store: &Outbox, one: &Topic, two: &Topic) -> bool {
    store.events.iter().any(|event| {
        event.basis.other().is_some_and(|other| {
            let own = &event.authorization.topic;
            (own == one && other == two) || (own == two && other == one)
        })
    })
}

/// What the check of one reason needs besides its records.
pub(super) struct Grounds<'a> {
    pub store: &'a Outbox,
    pub authorization: &'a Authorization,
    pub language: UiLanguage,
    pub now: Timestamp,
}

impl Grounds<'_> {
    /// A finding names a topic by its note or term. A reflection must rest on
    /// exactly this fact and on no muted one.
    fn matches_topic(&self, recorded: &Recorded) -> bool {
        let auth = self.authorization;
        match &recorded.content {
            RecordedContent::Finding { .. } => recorded.labels.iter().any(|label| {
                [&auth.topic.fact, &auth.topic.space]
                    .into_iter()
                    .any(|name| normal(name) == normal(label))
            }),
            RecordedContent::Reflection { sources, .. } => {
                let mut found = false;
                for source in sources {
                    let WakeSource::Memory {
                        space,
                        fact,
                        revision,
                        digest,
                        ..
                    } = source
                    else {
                        continue;
                    };
                    let topic = Topic {
                        space: space.clone(),
                        fact: fact.clone(),
                    };
                    if muted(&self.store.muted, &topic) {
                        return false;
                    }
                    found |= topic == auth.topic
                        && *revision == auth.fact_revision
                        && *digest == auth.fact_digest;
                }
                found
            }
        }
    }

    /// The published opening which the next follow-up continues. A follow-up
    /// is never continued itself. Neither is a finding, because its text holds
    /// the source line, which the model never gets. That the owner answered is
    /// shown by a free conversation horizon, which the caller checks.
    fn follow_up(&self) -> Option<(&Opening, &AssistantInteractionReceipt)> {
        let (row, receipt) = self
            .store
            .events
            .iter()
            .filter(|row| row.authorization.topic == self.authorization.topic)
            .filter_map(|row| match &row.state {
                State::Published { receipt } => Some((row, receipt)),
                _ => None,
            })
            .max_by_key(|(_, receipt)| receipt.sequence)?;
        (!matches!(
            row.kind(),
            OutreachKind::FollowUp | OutreachKind::ResearchFinding
        ) && receipt.recorded_at <= self.now
            && self.now.duration_since(receipt.recorded_at) <= FOLLOW_UP_AGE)
            .then_some((row, receipt))
    }

    /// The basis of a recorded result about this topic, with its source line.
    fn told(&self, recorded: &Recorded) -> Option<(Basis, Option<String>)> {
        if !self.matches_topic(recorded) {
            return None;
        }
        let schedule = recorded.schedule.clone();
        let work = recorded.work.clone();
        let evidence = recorded.evidence;
        match &recorded.content {
            RecordedContent::Finding {
                host,
                url,
                observed_at,
                ..
            } => {
                let quiet = self.store.standing.as_ref()?.quiet.as_ref()?;
                // Without its complete source a finding is never offered.
                let line = source_line(self.language, &quiet.zone, host, url, *observed_at)?;
                let basis = Basis::ResearchFinding {
                    schedule,
                    work,
                    evidence,
                };
                Some((basis, Some(line)))
            }
            RecordedContent::Reflection { .. } => {
                let basis = Basis::ReflectionSummary {
                    schedule,
                    work,
                    evidence,
                };
                Some((basis, None))
            }
        }
    }

    /// Reasons from recorded results that are allowed and still unused, with
    /// the end of their evidence.
    pub fn recorded(&self, records: &[Recorded]) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let found = records
            .iter()
            .filter_map(|row| {
                let (basis, _) = self.told(row)?;
                Some((basis, row.completed_at.checked_add(RECORDED_AGE).ok()?))
            })
            .collect();
        self.unused(found)
    }

    /// Reasons from the topic itself, the most specific one first.
    pub fn chosen(&self, partners: &[Partner]) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let end = self.authorization.expires_at;
        let mut found = Vec::new();
        if let Some((row, receipt)) = self.follow_up()
            && let Ok(until) = receipt.recorded_at.checked_add(FOLLOW_UP_AGE)
        {
            let previous = row.occurrence;
            found.push((Basis::FollowUp { previous }, until.min(end)));
        }
        for partner in partners {
            let basis = Basis::Connection {
                other: partner.topic.clone(),
                fact_revision: partner.fact_revision,
                fact_digest: partner.fact_digest,
                fact_grant_revision: partner.fact_grant_revision,
            };
            found.push((basis, partner.until.min(end)));
        }
        found.push((Basis::TopicQuestion {}, end));
        found.push((Basis::Suggestion {}, end));
        self.unused(found)
    }

    fn unused(&self, found: Vec<(Basis, Timestamp)>) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let mut open = Vec::new();
        for (basis, until) in found {
            if !self.store.open_to(basis.kind()) {
                continue;
            }
            let occurrence = basis.occurrence(self.authorization)?;
            if self.store.index(occurrence).is_err() {
                open.push((basis, until));
            }
        }
        Ok(open)
    }

    /// Check a stored reason against what is there now. Any difference in ID,
    /// digest, revision or topic means that it was withdrawn.
    pub fn support(
        &self,
        basis: &Basis,
        partner: Option<&Partner>,
        records: &[Recorded],
    ) -> Result<Support, HostError> {
        let mut support = Support::default();
        match basis {
            Basis::TopicQuestion {} | Basis::Suggestion {} => {}
            Basis::FollowUp { previous } => {
                let (row, receipt) = self.follow_up().ok_or(HostError::Revoked)?;
                if row.occurrence != *previous {
                    return Err(HostError::Revoked);
                }
                support.earlier = Some(receipt.clone());
            }
            Basis::Connection {
                other,
                fact_revision,
                fact_digest,
                fact_grant_revision,
            } => {
                let partner = partner
                    .filter(|partner| {
                        partner.topic == *other
                            && partner.fact_revision == *fact_revision
                            && partner.fact_digest == *fact_digest
                            && partner.fact_grant_revision == *fact_grant_revision
                            && self.now < partner.until
                    })
                    .ok_or(HostError::Revoked)?;
                support.text = Some(partner.text.clone());
            }
            Basis::ResearchFinding { .. } | Basis::ReflectionSummary { .. } => {
                let (recorded, source) = records
                    .iter()
                    .find_map(|row| {
                        let (current, source) = self.told(row)?;
                        (current == *basis).then_some((row, source))
                    })
                    .ok_or(HostError::Revoked)?;
                support.text = Some(Zeroizing::new(told_text(&recorded.content)));
                support.source = source;
            }
        }
        Ok(support)
    }
}

/// What a checked reason adds to its topic.
#[derive(Default)]
pub(super) struct Support {
    /// For the model.
    pub text: Option<Zeroizing<String>>,
    /// Only for the reader. The host adds it after the model call.
    pub source: Option<String>,
    /// The earlier message of a follow-up. Its text is read only for a request.
    pub earlier: Option<AssistantInteractionReceipt>,
    /// The recent main conversation. The caller reads it only for a request.
    pub talk: Option<Talk>,
}

/// A message of the person and the reply to it.
pub(super) struct Exchange {
    messages: [ItemId; 2],
    pub person: Zeroizing<String>,
    pub assistant: Zeroizing<String>,
}

/// What the request may know of the main conversation. No `Debug`, because the
/// texts are private.
#[derive(Default)]
pub(super) struct Talk {
    /// Oldest first.
    pub pairs: Vec<Exchange>,
    /// What the person answered to the earlier message of a follow-up.
    pub answer: Option<(ItemId, Zeroizing<String>)>,
}

impl Talk {
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty() && self.answer.is_none()
    }

    /// Every message whose text is in here.
    pub fn messages(&self) -> Vec<ItemId> {
        let answer = self.answer.iter().map(|(message, _)| message);
        self.pairs
            .iter()
            .flat_map(|pair| &pair.messages)
            .chain(answer)
            .cloned()
            .collect()
    }
}

/// Whether the owner kept neither the main conversation nor one of these
/// messages out of memory and learning. Anything unreadable means no.
pub(super) fn may_tell(dir: &File, record: &PersonalUiaRecord, messages: &[ItemId]) -> bool {
    messages
        .iter()
        .all(|message| may_teach(dir, record, None, message))
}

/// The last completed exchanges of the main conversation and the answer to the
/// message at `earlier`. None if there is no usable talk or it cannot be read,
/// so the request is then the one without it. The caller checked that this
/// conversation may be remembered.
pub(super) fn recent_talk(
    instance: &Path,
    dir: &File,
    record: &PersonalUiaRecord,
    oldest: Timestamp,
    earlier: Option<u64>,
) -> Option<Talk> {
    let path = instance.join("transcripts");
    let pinned = open_dir_at(dir.as_fd(), Path::new("transcripts"))
        .ok()?
        .metadata()
        .ok()?;
    let same_directory = || {
        open_private(&path)
            .ok()
            .and_then(|actual| actual.metadata().ok())
            .is_some_and(|actual| (pinned.dev(), pinned.ino()) == (actual.dev(), actual.ino()))
    };
    if !same_directory() {
        return None;
    }
    let store = TranscriptStore::new(&path);
    let session = &record.canonical_session;
    let mut snapshot = store.snapshot_reader(session, MAX_TRANSCRIPT_BYTES).ok()?;
    let mut talk = scan(session, snapshot.by_ref(), oldest, earlier)?;
    if !store
        .confirm_snapshot_durable(session, &snapshot)
        .unwrap_or(false)
        || !same_directory()
    {
        return None;
    }
    talk.pairs
        .retain(|pair| may_tell(dir, record, &pair.messages));
    talk.answer = talk
        .answer
        .filter(|(message, _)| may_teach(dir, record, None, message));
    (!talk.is_empty()).then_some(talk)
}

/// The fields of the host's completion that decide which exchange it closes.
#[derive(Deserialize)]
struct Completion {
    marker: String,
    version: u32,
    user_sequence: u64,
    user_message: ItemId,
    assistant_message: ItemId,
    text_digest: ContentDigest,
}

/// A message of the person whose completion was not read yet.
struct Asked {
    message: ItemId,
    sequence: u64,
    recorded_at: Timestamp,
    text: Zeroizing<String>,
    reply: Option<(u64, ItemId, Zeroizing<String>)>,
}

impl Asked {
    /// None unless this record completes exactly this exchange. The texts are
    /// still those of the transcript.
    fn close(self, record: TranscriptRecord) -> Option<Exchange> {
        let done: Completion = serde_json::from_value(record.payload).ok()?;
        let (position, reply, assistant) = self.reply?;
        (done.marker == COMPLETED
            && done.version == 1
            && position.checked_add(1) == Some(record.sequence)
            && done.user_sequence == self.sequence
            && done.user_message == self.message
            && done.assistant_message == reply
            && done.text_digest == ContentDigest::of(self.text.as_bytes()))
        .then_some(Exchange {
            messages: [self.message, reply],
            person: self.text,
            assistant,
        })
    }
}

/// One pass in stored order. The assistant's own openings have no completion
/// and are left out, like an unfinished exchange. A foreign record, a gap or an
/// unreadable one makes the whole conversation unusable.
fn scan(
    session: &SessionId,
    records: impl Iterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    oldest: Timestamp,
    earlier: Option<u64>,
) -> Option<Talk> {
    let mut last: VecDeque<Exchange> = VecDeque::new();
    let mut open: Option<Asked> = None;
    let mut answer = None;
    let mut awaited = earlier;
    for (index, record) in records.enumerate() {
        let record = record.ok()?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != index as u64
        {
            return None;
        }
        if record.kind == RecordKind::Lifecycle {
            let Some(asked) = open.take() else { continue };
            let (sequence, recorded_at) = (asked.sequence, asked.recorded_at);
            let Some(pair) = asked.close(record) else {
                continue;
            };
            // Only the first exchange after the message can answer it. An old
            // or withheld one is never replaced by a later one.
            let answers = awaited.is_some_and(|earlier| sequence > earlier);
            if answers {
                awaited = None;
            }
            if recorded_at < oldest {
                continue;
            }
            if answers {
                let [message, _] = pair.messages;
                answer = Some((message, pair.person));
                continue;
            }
            if last.len() == TALK_PAIRS {
                last.pop_front();
            }
            last.push_back(pair);
            continue;
        }
        if record.kind != RecordKind::Item {
            continue;
        }
        match serde_json::from_value::<TurnItem>(record.payload).ok()? {
            TurnItem::UserMessage(message) => {
                open = match message.content.as_slice() {
                    [ContentPart::Text { text }] => Some(Asked {
                        text: Zeroizing::new(text.clone()),
                        message: message.id,
                        sequence: record.sequence,
                        recorded_at: record.recorded_at,
                        reply: None,
                    }),
                    _ => None,
                };
            }
            TurnItem::AssistantMessage(message)
                if message.phase == Some(MessagePhase::FinalAnswer) =>
            {
                if let Some(asked) = &mut open {
                    let mut text = Zeroizing::new(String::new());
                    for part in &message.content {
                        if let ContentPart::Text { text: part } = part {
                            text.push_str(part);
                        }
                    }
                    if !text.trim().is_empty() {
                        asked.reply = Some((record.sequence, message.id, text));
                    }
                }
            }
            _ => {}
        }
    }
    let pairs = last
        .into_iter()
        .filter_map(|pair| {
            Some(Exchange {
                person: shortened(&pair.person, TALK_PERSON_BYTES)?,
                assistant: shortened(&pair.assistant, TALK_ASSISTANT_BYTES)?,
                messages: pair.messages,
            })
        })
        .collect();
    let answer =
        answer.and_then(|(message, text)| Some((message, shortened(&text, TALK_ANSWER_BYTES)?)));
    Some(Talk { pairs, answer })
}

/// Secrets are removed first, so the cut can never split one that would then
/// go unnoticed.
fn shortened(text: &str, limit: usize) -> Option<Zeroizing<String>> {
    let clean = Zeroizing::new(harw_memory::facts::redact(text));
    let clean = clean.trim();
    let mut end = clean.len().min(limit);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    let short = clean[..end].trim_end();
    (!short.is_empty()).then(|| Zeroizing::new(short.to_owned()))
}

/// The change of a source without its name, address or content.
fn told_text(content: &RecordedContent) -> String {
    match content {
        RecordedContent::Finding {
            observed_at,
            change,
            ..
        } => {
            let change = match change {
                Delta::Appeared => "a match appeared",
                Delta::Removed => "the match is gone",
                Delta::Changed | Delta::Baseline | Delta::NoMatch | Delta::Unchanged => "changed",
            };
            format!(
                "Watched source: {change}, observed {}",
                observed_at.strftime("%Y-%m-%d")
            )
        }
        RecordedContent::Reflection { progress, .. } => progress.clone(),
    }
}

fn normal(label: &str) -> String {
    label.trim().to_lowercase()
}

/// Name, address, time and uncertainty of a finding, only from the stored
/// measurement. None if this is not one short plain line.
fn source_line(
    language: UiLanguage,
    zone: &str,
    host: &str,
    url: &str,
    observed_at: Timestamp,
) -> Option<String> {
    let local = observed_at.to_zoned(TimeZone::get(zone).ok()?);
    let date = format!("{} {zone}", local.strftime("%Y-%m-%d %H:%M"));
    let line = tr_args_for(
        language,
        "uia_contact.finding_line",
        "Source: {name}, {url}, observed {date}. This is one automatically read source and not independently confirmed.",
        &[("name", host), ("url", url), ("date", date.as_str())],
    );
    let plain = harw_knowledge::workbench::assistant::valid_text(&line, MAX_SOURCE_LINE, false);
    (plain && line.trim() == line).then_some(line)
}

#[cfg(test)]
mod tests {
    use harw_protocol::items::{AssistantMessageItem, UserMessageItem};
    use harw_types::{ThreadRef, WorkId};
    use serde_json::{Value, json};

    use super::super::{
        policy::{Quiet, Rule, Update},
        tests::{approved, fixture, timing},
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn now() -> TestResult<Timestamp> {
        Ok("2026-05-01T10:00:00Z".parse()?)
    }

    fn line(sequence: u64, kind: RecordKind, payload: Value) -> TestResult<TranscriptRecord> {
        Ok(TranscriptRecord {
            session_id: SessionId::try_from_str("session")?,
            thread: ThreadRef::try_from_str("session")?,
            sequence,
            recorded_at: Timestamp::from_second(i64::try_from(sequence)?)?,
            kind,
            payload,
        })
    }

    fn reply(sequence: u64, id: &str, text: &str) -> TestResult<TranscriptRecord> {
        let item = TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::try_from_str(id)?,
            content: vec![ContentPart::Text { text: text.into() }],
            phase: Some(MessagePhase::FinalAnswer),
        });
        line(sequence, RecordKind::Item, json!(item))
    }

    /// A message, its reply and the completion of both, from `sequence` on.
    fn exchange(sequence: u64, text: &str, answer: &str) -> TestResult<Vec<TranscriptRecord>> {
        let (user, assistant) = (format!("m{sequence}"), format!("r{sequence}"));
        let message = TurnItem::UserMessage(UserMessageItem {
            files: Vec::new(),
            file_context: String::new(),
            id: ItemId::try_from_str(&user)?,
            content: vec![ContentPart::Text { text: text.into() }],
        });
        Ok(vec![
            line(sequence, RecordKind::Item, json!(message))?,
            reply(sequence + 1, &assistant, answer)?,
            line(
                sequence + 2,
                RecordKind::Lifecycle,
                json!({
                    "marker": COMPLETED, "version": 1, "config_revision": 1,
                    "user_sequence": sequence, "user_message": user,
                    "assistant_message": assistant,
                    "text_digest": ContentDigest::of(text.as_bytes()),
                }),
            )?,
        ])
    }

    fn talk(
        records: Vec<TranscriptRecord>,
        oldest: i64,
        earlier: Option<u64>,
    ) -> TestResult<Option<Talk>> {
        let session = SessionId::try_from_str("session")?;
        let oldest = Timestamp::from_second(oldest)?;
        Ok(scan(&session, records.into_iter().map(Ok), oldest, earlier))
    }

    fn said(talk: &Talk) -> Vec<&str> {
        talk.pairs.iter().map(|pair| pair.person.as_str()).collect()
    }

    #[test]
    fn only_the_last_completed_exchanges_are_told_in_order() -> TestResult {
        let mut records = Vec::new();
        for (index, text) in (0_u64..).zip(["one", "two", "three", "four", "five", "six"]) {
            records.extend(exchange(index * 3, text, "Fine.")?);
        }
        let known = talk(records.clone(), 0, None)?.ok_or("no talk")?;
        assert_eq!(said(&known), ["three", "four", "five", "six"]);
        assert_eq!(known.pairs[0].assistant.as_str(), "Fine.");
        assert!(known.answer.is_none());
        assert_eq!(known.messages().len(), 8);
        let recent = talk(records.clone(), 12, None)?.ok_or("no talk")?;
        assert_eq!(said(&recent), ["five", "six"]);
        // The last exchange was never completed.
        records.pop();
        let known = talk(records, 0, None)?.ok_or("no talk")?;
        assert_eq!(said(&known), ["two", "three", "four", "five"]);
        Ok(())
    }

    #[test]
    fn an_own_opening_is_left_out_and_a_foreign_or_broken_talk_is_unusable() -> TestResult {
        let mut records = exchange(0, "Hello", "Hi.")?;
        records.push(reply(3, "opening", "How is the garden?")?);
        records.extend(exchange(4, "Good", "Nice.")?);
        let known = talk(records.clone(), 0, None)?.ok_or("no talk")?;
        assert_eq!(said(&known), ["Hello", "Good"]);
        assert!(
            known
                .pairs
                .iter()
                .all(|pair| !pair.assistant.contains("garden"))
        );

        let mut foreign = records.clone();
        foreign[1].session_id = SessionId::try_from_str("project")?;
        assert!(talk(foreign, 0, None)?.is_none());
        let mut gap = records.clone();
        gap.remove(3);
        assert!(talk(gap, 0, None)?.is_none());
        let mut other = exchange(0, "Hello", "Hi.")?;
        other[2].payload["text_digest"] = json!(ContentDigest::of(b"Another text"));
        assert!(talk(other, 0, None)?.is_some_and(|known| known.is_empty()));
        Ok(())
    }

    #[test]
    fn the_first_answer_after_the_earlier_message_is_told_once() -> TestResult {
        let mut records = exchange(0, "Hello", "Hi.")?;
        records.push(reply(3, "opening", "How is the garden?")?);
        records.extend(exchange(4, "The roses died", "Oh.")?);
        records.extend(exchange(7, "What now", "Wait.")?);
        let known = talk(records.clone(), 0, Some(3))?.ok_or("no talk")?;
        let (message, answer) = known.answer.as_ref().ok_or("no answer")?;
        assert_eq!(
            (message.as_str(), answer.as_str()),
            ("m4", "The roses died")
        );
        assert_eq!(said(&known), ["Hello", "What now"]);
        // An answer that is too old is missing, not replaced by a later one.
        let known = talk(records.clone(), 5, Some(3))?.ok_or("no talk")?;
        assert!(known.answer.is_none());
        assert_eq!(said(&known), ["What now"]);
        let known = talk(records, 0, Some(9))?.ok_or("no talk")?;
        assert!(known.answer.is_none());
        Ok(())
    }

    #[test]
    fn a_secret_at_the_cut_is_removed_before_the_text_is_shortened() -> TestResult {
        let secret = "ghp_ABCDEFGHIJ0123456789klmnopqrst";
        let text = format!("{} {secret} end", "ä".repeat(TALK_PERSON_BYTES / 2 - 4));
        let known = talk(exchange(0, &text, " ok ")?, 0, None)?.ok_or("no talk")?;
        let [pair] = known.pairs.as_slice() else {
            return Err("one exchange expected".into());
        };
        assert!(pair.person.len() <= TALK_PERSON_BYTES);
        assert!(!pair.person.contains("ghp_"));
        assert_eq!(pair.assistant.as_str(), "ok");
        Ok(())
    }

    /// Personal contact with every kind and the research switch on.
    fn open() -> TestResult<Outbox> {
        use harw_ops::proactive::ContactMode;
        let mut store = Outbox::default();
        store.change(Update::Quiet(Some(Quiet {
            zone: "Europe/Berlin".into(),
            from: "22:00".parse()?,
            until: "08:00".parse()?,
        })))?;
        store.change(Update::Mode(ContactMode::Personal))?;
        for kind in [
            OutreachKind::FollowUp,
            OutreachKind::Connection,
            OutreachKind::ResearchFinding,
            OutreachKind::Suggestion,
            OutreachKind::ReflectionSummary,
        ] {
            store.change(Update::Kind(kind, true))?;
        }
        Ok(store)
    }

    fn standing(fact: &str, now: Timestamp) -> TestResult<AllowedTopic> {
        let auth = approved(fact, now)?;
        Ok(AllowedTopic {
            topic: auth.topic,
            device: auth.device,
            owner: auth.owner,
        })
    }

    fn recorded(at: Timestamp, labels: &[&str], content: RecordedContent) -> TestResult<Recorded> {
        Ok(Recorded {
            schedule: WorkId::try_from_str("check")?,
            work: WorkId::try_from_str("run")?,
            completed_at: at,
            evidence: ContentDigest::of(b"evidence"),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            content,
        })
    }

    fn finding(at: Timestamp, labels: &[&str]) -> TestResult<Recorded> {
        let content = RecordedContent::Finding {
            host: "docs.example.org".into(),
            url: "https://docs.example.org/page".into(),
            observed_at: at,
            change: Delta::Appeared,
        };
        recorded(at, labels, content)
    }

    fn memory(auth: &Authorization) -> WakeSource {
        WakeSource::Memory {
            space: auth.topic.space.clone(),
            fact: auth.topic.fact.clone(),
            revision: auth.fact_revision,
            digest: auth.fact_digest,
            grant_revision: auth.fact_grant_revision,
            processor: ContentDigest::of(b"route"),
        }
    }

    fn grounds<'a>(store: &'a Outbox, auth: &'a Authorization, now: Timestamp) -> Grounds<'a> {
        Grounds {
            store,
            authorization: auth,
            language: UiLanguage::English,
            now,
        }
    }

    #[test]
    fn a_finding_needs_a_label_of_the_topic_and_the_research_switch() -> TestResult {
        let now = now()?;
        let auth = approved("garden", now)?;
        let mut store = open()?;
        let cases: [(&[&str], bool); 4] = [
            (&[" Garden "], true),
            (&["travel", "IDEAS"], true),
            (&["my garden"], false),
            (&[], false),
        ];
        for (labels, found) in cases {
            let rows = [finding(now, labels)?];
            let reasons = grounds(&store, &auth, now).recorded(&rows)?;
            assert_eq!(reasons.len(), usize::from(found), "{labels:?}");
        }
        let rows = [finding(now, &["garden"])?];
        let here = grounds(&store, &auth, now);
        let (basis, until) = here.recorded(&rows)?.remove(0);
        assert_eq!(until, now.checked_add(RECORDED_AGE)?);
        let support = here.support(&basis, None, &rows)?;
        let text = support.text.ok_or("no support")?;
        assert_eq!(
            text.as_str(),
            "Watched source: a match appeared, observed 2026-05-01"
        );
        let source = support.source.ok_or("no source")?;
        assert!(source.contains("docs.example.org, https://docs.example.org/page"));

        // Withdrawn or changed evidence ends the reason.
        assert!(here.support(&basis, None, &[]).is_err());
        let mut changed = finding(now, &["garden"])?;
        changed.evidence = ContentDigest::of(b"other");
        assert!(here.support(&basis, None, &[changed]).is_err());
        store.change(Update::Kind(OutreachKind::ResearchFinding, false))?;
        assert!(grounds(&store, &auth, now).recorded(&rows)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_reflection_needs_exactly_this_fact_and_no_muted_one() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let other = approved("garden", now)?;
        let mut store = open()?;
        let row = |sources| {
            let progress = "Two offers remain.".to_owned();
            recorded(now, &[], RecordedContent::Reflection { progress, sources })
        };
        let both = [row(vec![memory(&other), memory(&auth)])?];
        let here = grounds(&store, &auth, now);
        let (basis, _) = here.recorded(&both)?.remove(0);
        let support = here.support(&basis, None, &both)?;
        assert_eq!(
            support.text.ok_or("no support")?.as_str(),
            "Two offers remain."
        );
        assert!(support.source.is_none());
        assert!(here.recorded(&[row(vec![memory(&other)])?])?.is_empty());
        assert!(here.recorded(&[row(Vec::new())?])?.is_empty());
        let mut edited = auth.clone();
        edited.fact_revision += 1;
        assert!(grounds(&store, &edited, now).recorded(&both)?.is_empty());
        store.mute(&other.topic)?;
        assert!(grounds(&store, &auth, now).recorded(&both)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_follow_up_continues_only_the_newest_opening_and_never_a_follow_up() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let mut store = open()?;
        store.issue(auth.clone(), timing(now)?, now)?;
        assert!(grounds(&store, &auth, now).follow_up().is_none());
        let previous = store.events[0].occurrence;
        store.events[0].attempted_at = Some(now);
        store.events[0].state = State::Published {
            receipt: AssistantInteractionReceipt {
                id: AssistantInteractionReceipt::event_id(&fixture()?.0, previous)?,
                sequence: 1,
                recorded_at: now,
                text_digest: ContentDigest::of(b"text"),
            },
        };
        let basis = Basis::FollowUp { previous };
        let here = grounds(&store, &auth, now);
        let (first, until) = here.chosen(&[])?.remove(0);
        assert!(first == basis && until == auth.expires_at);
        let support = here.support(&basis, None, &[])?;
        assert!(support.text.is_none() && support.earlier.is_some());
        let unknown = Basis::FollowUp {
            previous: ContentDigest::of(b"unknown"),
        };
        assert!(here.support(&unknown, None, &[]).is_err());
        let end = now.checked_add(FOLLOW_UP_AGE)?;
        assert!(grounds(&store, &auth, end).follow_up().is_some());
        let later = end.checked_add(SignedDuration::from_secs(1))?;
        assert!(grounds(&store, &auth, later).follow_up().is_none());
        assert!(
            grounds(&store, &approved("garden", now)?, now)
                .follow_up()
                .is_none()
        );

        store.events[0].basis = basis;
        assert!(grounds(&store, &auth, now).follow_up().is_none());

        // The text of a finding names its source.
        store.events[0].rule = Some(Rule::ResearchInitiative);
        store.events[0].basis = Basis::ResearchFinding {
            schedule: WorkId::try_from_str("check")?,
            work: WorkId::try_from_str("run")?,
            evidence: ContentDigest::of(b"evidence"),
        };
        let here = grounds(&store, &auth, now);
        assert!(here.follow_up().is_none());
        assert!(
            here.support(&Basis::FollowUp { previous }, None, &[])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_pair_of_topics_is_looked_at_once() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let row = standing("sketch", now)?;
        let others = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|fact| standing(fact, now))
            .collect::<TestResult<Vec<_>>>()?;
        let later: Vec<&AllowedTopic> = others.iter().collect();
        let mut store = open()?;
        let names = |store: &Outbox| -> Vec<String> {
            pairs(store, &row, &later)
                .into_iter()
                .map(|row| row.topic.fact.clone())
                .collect()
        };
        // All of them, because the first ones may have no right any more.
        assert_eq!(names(&store), ["a", "b", "c", "d", "e"]);
        store.mute(&others[0].topic)?;
        store.issue(auth.clone(), timing(now)?, now)?;
        store.events[0].basis = Basis::Connection {
            other: others[1].topic.clone(),
            fact_revision: 1,
            fact_digest: ContentDigest::of(b"b"),
            fact_grant_revision: NonZeroU64::MIN,
        };
        assert_eq!(names(&store), ["c", "d", "e"]);
        store.change(Update::Kind(OutreachKind::Connection, false))?;
        assert!(names(&store).is_empty());

        let found = Partner {
            topic: others[2].topic.clone(),
            fact_revision: 1,
            fact_digest: ContentDigest::of(b"c"),
            fact_grant_revision: NonZeroU64::MIN,
            until: auth.expires_at,
            text: Zeroizing::new("The third topic".to_owned()),
        };
        let store = open()?;
        let here = grounds(&store, &auth, now);
        let partners = [found];
        let (basis, _) = here.chosen(&partners)?.remove(0);
        assert_eq!(basis.other(), Some(&others[2].topic));
        assert!(here.support(&basis, partners.first(), &[]).is_ok());
        assert!(here.support(&basis, None, &[]).is_err());
        let mut edited = partners;
        edited[0].fact_revision = 2;
        assert!(here.support(&basis, edited.first(), &[]).is_err());
        Ok(())
    }

    #[test]
    fn a_source_line_is_one_short_line_with_name_address_time_and_doubt() -> TestResult {
        let at = now()?;
        let line =
            |zone, url: &str| source_line(UiLanguage::English, zone, "docs.example.org", url, at);
        let text = line("Europe/Berlin", "https://docs.example.org/page").ok_or("no line")?;
        for part in [
            "docs.example.org",
            "https://docs.example.org/page",
            "2026-05-01 12:00 Europe/Berlin",
            "not independently confirmed",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.len() <= MAX_SOURCE_LINE && !text.contains('\n'));
        assert!(line("never/a-zone", "https://docs.example.org/").is_none());
        assert!(line("UTC", "https://docs.example.org/\u{202e}").is_none());
        let long = format!("https://docs.example.org/{}", "x".repeat(MAX_SOURCE_LINE));
        assert!(line("UTC", &long).is_none());
        Ok(())
    }
}
