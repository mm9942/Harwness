//! Bounded reading of the turns that may be a source of the daily look back or
//! of a preference that was not consumed yet. One read opens one conversation.
//! A turn is returned only if the caller names its message, because the
//! transcript does not tell which turns may teach.

use std::{
    collections::HashSet,
    ops::Range,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
};

use harw_fsutil::open_dir_at;
use harw_protocol::items::{ContentPart, TurnItem};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptRecord, TranscriptStore};
use harw_types::{MessagePhase, SessionId};
use zeroize::Zeroizing;

use super::*;
use crate::personal_uia_provision::open_private;

const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const MARKER: &str = "personal_uia_submit_complete";
/// A longer pause starts a new episode.
const EPISODE_GAP: SignedDuration = SignedDuration::from_hours(2);
const EPISODE_TURNS: usize = 16;

/// One completed pair of one conversation. No `Debug`, because both
/// texts are private.
pub(crate) struct MarkedTurn {
    pub(crate) user: ItemId,
    pub(crate) assistant: ItemId,
    /// Position of the owner's message.
    pub(crate) sequence: u64,
    pub(crate) recorded_at: Timestamp,
    /// Of the owner's text, as the completion names it.
    pub(crate) digest: ContentDigest,
    pub(crate) asked: Zeroizing<String>,
    pub(crate) answered: Zeroizing<String>,
}

/// The fields of the host's completion that decide which pair it closes.
#[derive(Deserialize)]
struct Completion {
    marker: String,
    version: u32,
    user_sequence: u64,
    user_message: ItemId,
    assistant_message: ItemId,
    text_digest: ContentDigest,
}

/// A wanted message whose completion was not read yet.
struct Open {
    user: ItemId,
    sequence: u64,
    recorded_at: Timestamp,
    asked: Zeroizing<String>,
    answer: Option<(u64, ItemId, Zeroizing<String>)>,
}

impl Open {
    /// None unless this record completes exactly this pair.
    fn close(self, record: TranscriptRecord) -> Option<MarkedTurn> {
        let done: Completion = serde_json::from_value(record.payload).ok()?;
        let (position, assistant, answered) = self.answer?;
        let digest = ContentDigest::of(self.asked.as_bytes());
        (done.marker == MARKER
            && done.version == 1
            && position.checked_add(1) == Some(record.sequence)
            && done.user_sequence == self.sequence
            && done.user_message == self.user
            && done.assistant_message == assistant
            && done.text_digest == digest)
            .then_some(MarkedTurn {
                user: self.user,
                assistant,
                sequence: self.sequence,
                recorded_at: self.recorded_at,
                digest,
                asked: self.asked,
                answered,
            })
    }
}

fn unreadable() -> HostError {
    HostError::Storage("Personal UIA conversation is unavailable".into())
}

fn final_text(content: &[ContentPart]) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::new());
    for part in content {
        if let ContentPart::Text { text: part } = part {
            text.push_str(part);
        }
    }
    text
}

/// One pass in stored order. An unfinished pair is left out. A foreign record
/// or a gap makes the whole conversation unreadable.
fn scan(
    session: &SessionId,
    records: impl Iterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    wanted: &HashSet<ItemId>,
) -> Result<Vec<MarkedTurn>, HostError> {
    let mut turns: Vec<MarkedTurn> = Vec::new();
    let mut open: Option<Open> = None;
    for (index, record) in records.enumerate() {
        let record = record?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != index as u64
        {
            return Err(unreadable());
        }
        if record.kind == RecordKind::Lifecycle {
            turns.extend(open.take().and_then(|pair| pair.close(record)));
            continue;
        }
        if record.kind != RecordKind::Item {
            continue;
        }
        match serde_json::from_value::<TurnItem>(record.payload).map_err(|_| unreadable())? {
            TurnItem::UserMessage(message) => {
                open = None;
                if !wanted.contains(&message.id) {
                    continue;
                }
                if turns.iter().any(|turn| turn.user == message.id) {
                    return Err(unreadable());
                }
                if let [ContentPart::Text { text }] = message.content.as_slice() {
                    open = Some(Open {
                        user: message.id.clone(),
                        sequence: record.sequence,
                        recorded_at: record.recorded_at,
                        asked: Zeroizing::new(text.clone()),
                        answer: None,
                    });
                }
            }
            TurnItem::AssistantMessage(message)
                if message.phase == Some(MessagePhase::FinalAnswer) =>
            {
                if let Some(pair) = &mut open {
                    let text = final_text(&message.content);
                    if !text.trim().is_empty() {
                        pair.answer = Some((record.sequence, message.id, text));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(turns)
}

/// Read the wanted pairs of one session of the instance, oldest first.
pub(super) fn read_pairs(
    dir: &File,
    instance_dir: &Path,
    session: &SessionId,
    wanted: &HashSet<ItemId>,
) -> Result<Vec<MarkedTurn>, HostError> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let path = instance_dir.join("transcripts");
    let pinned = open_dir_at(dir.as_fd(), Path::new("transcripts"))?.metadata()?;
    let same_directory = || -> Result<(), HostError> {
        let actual = open_private(&path)?.metadata()?;
        if (pinned.dev(), pinned.ino()) != (actual.dev(), actual.ino()) {
            return Err(HostError::Revoked);
        }
        Ok(())
    };
    same_directory()?;
    let store = TranscriptStore::new(&path);
    let turns = match store.snapshot_reader(session, MAX_TRANSCRIPT_BYTES) {
        Ok(mut snapshot) => {
            let turns = scan(session, snapshot.by_ref(), wanted)?;
            if !store.confirm_snapshot_durable(session, &snapshot)? {
                // An append during the read. The next pass sees all of it.
                return Err(HostError::Busy(
                    "Personal UIA conversation is changing".into(),
                ));
            }
            turns
        }
        Err(SessionStoreError::NotFound { .. })
            if harw_session_store::head(&store, session)?.next_sequence == 0 =>
        {
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    same_directory()?;
    Ok(turns)
}

impl Target {
    /// Read the wanted pairs of one conversation, None for the main one. The
    /// caller holds the instance and has checked that this conversation may be
    /// remembered. An unlisted one and one of a project are not found.
    pub(crate) fn read_marked_turns(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        thread: Option<&AssistantThreadId>,
        wanted: &HashSet<ItemId>,
    ) -> Result<Vec<MarkedTurn>, HostError> {
        let session = session_of(dir, record, thread)?;
        read_pairs(dir, &self.instance_dir(), &session, wanted)
    }

    /// Consecutive turns of one episode, by the times of the turns in order.
    pub(crate) fn group_turns(times: &[Timestamp]) -> Vec<Range<usize>> {
        let mut episodes: Vec<Range<usize>> = Vec::new();
        for (index, at) in times.iter().enumerate() {
            let previous = index.checked_sub(1).and_then(|before| times.get(before));
            match episodes.last_mut() {
                Some(last)
                    if last.len() < EPISODE_TURNS
                        && previous
                            .is_some_and(|before| at.duration_since(*before) <= EPISODE_GAP) =>
                {
                    last.end = index + 1;
                }
                _ => episodes.push(index..index + 1),
            }
        }
        episodes
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::items::{AssistantMessageItem, UserMessageItem};
    use harw_types::ThreadRef;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn record(sequence: u64, kind: RecordKind, payload: Value) -> TestResult<TranscriptRecord> {
        Ok(TranscriptRecord {
            session_id: SessionId::try_from_str("session")?,
            thread: ThreadRef::try_from_str("session")?,
            sequence,
            recorded_at: Timestamp::from_second(i64::try_from(sequence)?)?,
            kind,
            payload,
        })
    }

    /// A question, its answer and the completion of both, from `sequence` on.
    fn pair(sequence: u64, id: &str, text: &str) -> TestResult<Vec<TranscriptRecord>> {
        let content = |text: &str| vec![ContentPart::Text { text: text.into() }];
        let question = TurnItem::UserMessage(UserMessageItem {
            files: Vec::new(),
            file_context: String::new(),
            id: ItemId::try_from_str(id)?,
            content: content(text),
        });
        let answer = TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::try_from_str(format!("{id}-answer"))?,
            content: content("Fine."),
            phase: Some(MessagePhase::FinalAnswer),
        });
        Ok(vec![
            record(sequence, RecordKind::Item, json!(question))?,
            record(sequence + 1, RecordKind::Item, json!(answer))?,
            record(
                sequence + 2,
                RecordKind::Lifecycle,
                json!({
                    "marker": MARKER, "version": 1, "config_revision": 1,
                    "user_sequence": sequence, "user_message": id,
                    "assistant_message": format!("{id}-answer"),
                    "text_digest": ContentDigest::of(text.as_bytes()),
                }),
            )?,
        ])
    }

    fn read(records: Vec<TranscriptRecord>, wanted: &[&str]) -> TestResult<Vec<MarkedTurn>> {
        let wanted = wanted
            .iter()
            .map(|id| ItemId::try_from_str(*id))
            .collect::<Result<HashSet<_>, _>>()?;
        let session = SessionId::try_from_str("session")?;
        Ok(scan(&session, records.into_iter().map(Ok), &wanted)?)
    }

    #[test]
    fn only_a_wanted_and_completed_pair_is_read() -> TestResult {
        let mut records = pair(0, "one", "My garden")?;
        records.extend(pair(3, "two", "Private")?);
        let mut unfinished = pair(6, "three", "Open")?;
        unfinished.pop();
        records.extend(unfinished);
        let turns = read(records, &["one", "three"])?;
        let [turn] = turns.as_slice() else {
            return Err("exactly one pair expected".into());
        };
        assert_eq!(turn.user.as_str(), "one");
        assert_eq!(turn.assistant.as_str(), "one-answer");
        assert_eq!(turn.sequence, 0);
        assert_eq!(turn.asked.as_str(), "My garden");
        assert_eq!(turn.answered.as_str(), "Fine.");
        assert_eq!(turn.digest, ContentDigest::of(b"My garden"));
        Ok(())
    }

    #[test]
    fn another_text_session_or_position_is_never_a_source() -> TestResult {
        let mut other_text = pair(0, "one", "My garden")?;
        other_text[2].payload["text_digest"] = json!(ContentDigest::of(b"Another text"));
        assert!(read(other_text, &["one"])?.is_empty());

        let mut other_answer = pair(0, "one", "My garden")?;
        other_answer[2].payload["assistant_message"] = json!("another");
        assert!(read(other_answer, &["one"])?.is_empty());

        let mut foreign = pair(0, "one", "My garden")?;
        foreign[1].session_id = SessionId::try_from_str("temporary")?;
        assert!(read(foreign, &["one"]).is_err());

        let mut gap = pair(0, "one", "My garden")?;
        gap.remove(1);
        assert!(read(gap, &["one"]).is_err());

        let mut twice = pair(0, "one", "My garden")?;
        twice.extend(pair(3, "one", "My garden")?);
        assert!(read(twice, &["one"]).is_err());
        Ok(())
    }

    #[test]
    fn a_long_pause_or_a_full_episode_starts_a_new_one() -> TestResult {
        let at = |minutes: i64| Timestamp::from_second(minutes * 60);
        let times = [at(0)?, at(10)?, at(130)?, at(251)?];
        assert_eq!(Target::group_turns(&times), [0..3, 3..4]);
        let many = (0..20).map(at).collect::<Result<Vec<_>, _>>()?;
        assert_eq!(Target::group_turns(&many), [0..16, 16..20]);
        assert!(Target::group_turns(&[]).is_empty());
        Ok(())
    }
}
