//! Persistent read-only watches of an assistant on work the owner may see.
//!
//! One pure step compares the last stored state of a source with a current
//! reading. The host reads the source, stores the result and hands every event
//! to the inbox. An event stays pending until the host confirms its entry, so
//! a restart neither loses nor repeats it. There is no clock, storage, model
//! or transport here, and a watch carries no right of its own.

use std::{collections::HashSet, num::NonZeroU16};

use harw_knowledge::workbench::assistant::valid_id;
use harw_protocol::uia::{
    ASSISTANT_MAX_WATCHES, AssistantWatchEvent, AssistantWatchField, AssistantWatchFreshness,
    AssistantWatchGap, AssistantWatchGapReason, AssistantWatchPredicate, AssistantWatchSource,
    AssistantWatchStatus,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::agenda::Binding;

pub const MAX_WATCHES: usize = ASSISTANT_MAX_WATCHES;
/// A project may hold more sessions. The most recently changed ones count.
pub const MAX_SEEN: usize = 64;
const MAX_PENDING: usize = 16;
/// A short interruption is no event.
const UNREACHABLE_AFTER: SignedDuration = SignedDuration::from_secs(60);
const STALE_AFTER: SignedDuration = SignedDuration::from_secs(600);
/// Longer than the host may wait before it stores a verification.
const DOWNTIME: SignedDuration = SignedDuration::from_secs(30 * 60);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    pub id: WorkId,
    /// Notebook revision of its creation. An ID used again gets new inbox keys.
    pub created: u64,
    pub binding: Binding,
    /// Created through the release of a device and removed together with it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub granted: bool,
    pub source: AssistantWatchSource,
    pub predicate: AssistantWatchPredicate,
    /// Without an end the watch lasts until it is removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_events: Option<NonZeroU16>,
    pub status: AssistantWatchStatus,
    /// Last known state per item. None before the first reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Vec<Seen>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreachable_since: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Outage::is_empty")]
    pub outage_reported: Outage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<AssistantWatchGap>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub events: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<Timestamp>,
    /// Number of the last event, also of one which `events` does not count.
    #[serde(default, skip_serializing_if = "is_unnumbered")]
    pub sequence: u64,
    /// Events without a confirmed inbox entry, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<Event>,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_unnumbered(value: &u64) -> bool {
    *value == 0
}

/// What the current outage already reported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outage {
    #[serde(default, skip_serializing_if = "is_false")]
    pub unreachable: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

impl Outage {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One item of the source at the last reading. Identities and titles are kept
/// only as digests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub key: ContentDigest,
    pub state: Condition,
    pub changed_at: Timestamp,
    pub revision: u64,
    pub title: ContentDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// Ready for input. Says nothing about the last turn of a session.
    Idle,
    Active,
    Waiting,
    Completed,
    Failed,
    Blocked,
    /// The source itself does not know its outcome.
    Stale,
    /// Cancelled or closed. No event of its own.
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub key: ContentDigest,
    pub state: Condition,
    pub changed_at: Timestamp,
    /// Zero for a source without its own revision.
    pub revision: u64,
    pub title: ContentDigest,
    /// ID of the inbox entry which the work notice uses for this state.
    pub shared: Option<WorkId>,
}

impl Reading {
    fn seen(&self) -> Seen {
        Seen {
            key: self.key,
            state: self.state,
            changed_at: self.changed_at,
            revision: self.revision,
            title: self.title,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Readings(Vec<Reading>),
    /// Unreadable now. Never a proof that the source is gone.
    Unavailable,
    /// Proven missing or no longer visible to the owner.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "event", rename_all = "snake_case")]
pub enum Notice {
    Event(AssistantWatchEvent),
    Changed,
    AccessLost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub sequence: u64,
    pub notice: Notice,
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<WorkId>,
}

/// Whether the host can watch this. Only sessions and projects have a title.
#[must_use]
pub fn supports(source: &AssistantWatchSource, predicate: &AssistantWatchPredicate) -> bool {
    use AssistantWatchSource as S;
    source.valid()
        && predicate.valid_for(source)
        && match source {
            S::Session { .. } | S::Project { .. } | S::Node { .. } => true,
            S::Job { .. } | S::Goal { .. } | S::Work { .. } | S::Approvals => {
                !matches!(predicate, AssistantWatchPredicate::Change { fields, .. }
                    if fields.contains(&AssistantWatchField::Title))
            }
        }
}

impl Watch {
    #[must_use]
    pub fn valid(&self) -> bool {
        let max = self.max_events.map(|max| u32::from(max.get()));
        let mut keys = HashSet::new();
        let mut last = 0;
        valid_id(&self.id)
            && self.created > 0
            && supports(&self.source, &self.predicate)
            && max.is_none_or(|max| {
                self.events < max
                    || self.events == max && self.status != AssistantWatchStatus::Active
            })
            && self.last_event_at.is_some() == (self.events > 0)
            && self.cursor.as_ref().is_none_or(|cursor| {
                self.last_verified_at.is_some()
                    && self.status != AssistantWatchStatus::AccessLost
                    && cursor.len() <= MAX_SEEN
                    && cursor.iter().all(|seen| keys.insert(seen.key))
            })
            && self.pending.len() <= MAX_PENDING
            && self.pending.iter().all(|event| {
                let next = event.sequence > last;
                last = event.sequence;
                next && event.shared.as_ref().is_none_or(valid_id)
            })
            && last <= self.sequence
    }

    /// Whether the owner asked for exactly this watch.
    #[must_use]
    pub fn same_definition(
        &self,
        source: &AssistantWatchSource,
        predicate: &AssistantWatchPredicate,
        expires_at: Option<Timestamp>,
        max_events: Option<NonZeroU16>,
    ) -> bool {
        self.source == *source
            && self.predicate == *predicate
            && self.expires_at == expires_at
            && self.max_events == max_events
    }

    /// The end counts at once, also before the next step stores it.
    #[must_use]
    pub fn status_at(&self, now: Timestamp) -> AssistantWatchStatus {
        if self.status == AssistantWatchStatus::Active
            && self.expires_at.is_some_and(|end| end <= now)
        {
            AssistantWatchStatus::Expired
        } else {
            self.status
        }
    }

    /// `verified` is the latest successful reading the host knows.
    #[must_use]
    pub fn freshness(
        &self,
        verified: Option<Timestamp>,
        now: Timestamp,
    ) -> AssistantWatchFreshness {
        match verified {
            None => AssistantWatchFreshness::Unverified,
            Some(_) if self.unreachable_since.is_some() => AssistantWatchFreshness::Unreachable,
            Some(at) if now.duration_since(at) > STALE_AFTER + self.poll() => {
                AssistantWatchFreshness::Stale
            }
            Some(_) => AssistantWatchFreshness::Fresh,
        }
    }

    /// Whether the source has to be read now.
    #[must_use]
    pub fn reads(&self, verified: Option<Timestamp>, now: Timestamp) -> bool {
        self.status_at(now) == AssistantWatchStatus::Active
            && match &self.predicate {
                AssistantWatchPredicate::Events { .. } => true,
                AssistantWatchPredicate::Change { .. } => {
                    verified.is_none_or(|at| now.duration_since(at) >= self.poll())
                }
            }
    }

    /// Whether anything is left to do: a reading, a delivery or its end.
    #[must_use]
    pub fn due(&self, verified: Option<Timestamp>, now: Timestamp) -> bool {
        !self.pending.is_empty() || self.status_at(now) != self.status || self.reads(verified, now)
    }

    /// The inbox holds this event.
    pub fn settle(&mut self, sequence: u64) {
        self.pending.retain(|event| event.sequence != sequence);
    }

    /// Whether only the time of the last verification differs.
    #[must_use]
    pub fn unchanged_since(&self, before: &Self) -> bool {
        let mut current = self.clone();
        current.last_verified_at = before.last_verified_at;
        current == *before
    }

    fn poll(&self) -> SignedDuration {
        match &self.predicate {
            AssistantWatchPredicate::Events { .. } => SignedDuration::ZERO,
            AssistantWatchPredicate::Change { poll_seconds, .. } => {
                SignedDuration::from_secs(i64::from(*poll_seconds))
            }
        }
    }

    fn has_room(&self) -> bool {
        self.status == AssistantWatchStatus::Active && self.pending.len() < MAX_PENDING
    }

    fn names(&self, event: AssistantWatchEvent) -> bool {
        matches!(&self.predicate, AssistantWatchPredicate::Events { on } if on.contains(&event))
    }

    fn push(&mut self, notice: Notice, at: Timestamp, shared: Option<WorkId>) {
        self.sequence = self.sequence.saturating_add(1);
        self.pending.push(Event {
            sequence: self.sequence,
            notice,
            at,
            shared,
        });
    }

    fn report(&mut self, notice: Notice, at: Timestamp, shared: Option<WorkId>) {
        self.push(notice, at, shared);
        self.events = self.events.saturating_add(1);
        self.last_event_at = Some(at);
        if self
            .max_events
            .is_some_and(|max| self.events >= u32::from(max.get()))
        {
            self.status = AssistantWatchStatus::Finished;
        }
    }

    fn missed(&mut self, reason: AssistantWatchGapReason, since: Timestamp, now: Timestamp) {
        self.gap = Some(AssistantWatchGap {
            reason,
            since: since.min(now),
        });
    }

    fn lose(&mut self, now: Timestamp) {
        // Without room the next step finds the same loss again.
        if !self.has_room() {
            return;
        }
        self.push(Notice::AccessLost, now, None);
        self.status = AssistantWatchStatus::AccessLost;
        self.cursor = None;
        self.unreachable_since = None;
        self.outage_reported = Outage::default();
    }

    /// Keeps the position and the time of the last verification.
    fn interrupt(&mut self, now: Timestamp) {
        use AssistantWatchEvent::{Stale, Unreachable};
        let since = *self.unreachable_since.get_or_insert(now);
        let Some(verified) = self.last_verified_at else {
            return;
        };
        self.missed(AssistantWatchGapReason::SourceUnavailable, verified, now);
        if !self.outage_reported.unreachable
            && now.duration_since(since) >= UNREACHABLE_AFTER
            && self.names(Unreachable)
            && self.has_room()
        {
            self.outage_reported.unreachable = true;
            self.report(Notice::Event(Unreachable), now, None);
        }
        if !self.outage_reported.stale
            && now.duration_since(verified) >= STALE_AFTER
            && self.names(Stale)
            && self.has_room()
        {
            self.outage_reported.stale = true;
            self.report(Notice::Event(Stale), now, None);
        }
    }

    fn observe(&mut self, mut readings: Vec<Reading>, now: Timestamp) {
        readings.sort_by(|left, right| {
            right
                .changed_at
                .cmp(&left.changed_at)
                .then_with(|| left.key.cmp(&right.key))
        });
        let mut keys = HashSet::new();
        readings.retain(|reading| keys.insert(reading.key));
        readings.truncate(MAX_SEEN);

        if matches!(self.source, AssistantWatchSource::Node { .. })
            && self
                .unreachable_since
                .is_some_and(|since| now.duration_since(since) >= UNREACHABLE_AFTER)
            && self.names(AssistantWatchEvent::Available)
        {
            // Without room the next step finds the same return again.
            if !self.has_room() {
                return;
            }
            self.report(Notice::Event(AssistantWatchEvent::Available), now, None);
        }
        let verified = self.last_verified_at.replace(now);
        self.unreachable_since = None;
        self.outage_reported = Outage::default();
        let position = self.cursor.as_ref().map(Vec::len);
        let start = match (verified, position) {
            (None, _) => Start::First,
            (Some(since), None) => {
                self.missed(AssistantWatchGapReason::CursorLost, since, now);
                Start::Lost
            }
            (Some(since), Some(length)) => {
                if now.duration_since(since) > DOWNTIME + self.poll() {
                    self.missed(AssistantWatchGapReason::SourceUnavailable, since, now);
                }
                Start::Known {
                    // An older item was only outside of a full position.
                    forgotten: (length >= MAX_SEEN).then(|| since - UNREACHABLE_AFTER),
                }
            }
        };
        let before = self.cursor.take().unwrap_or_default();
        let changes = match &self.predicate {
            AssistantWatchPredicate::Events { .. } => None,
            AssistantWatchPredicate::Change { fields, .. } => Some(fields.clone()),
        };
        let session = matches!(
            self.source,
            AssistantWatchSource::Session { .. } | AssistantWatchSource::Project { .. }
        );
        let mut moved = false;
        let mut after = Vec::with_capacity(readings.len());
        for reading in &readings {
            let old = before.iter().find(|seen| seen.key == reading.key);
            let from = match old {
                Some(old)
                    if reading.revision < old.revision || reading.changed_at < old.changed_at =>
                {
                    self.missed(
                        AssistantWatchGapReason::CursorReset,
                        verified.unwrap_or(old.changed_at),
                        now,
                    );
                    None
                }
                Some(old) => Some(old.clone()),
                None => self
                    .appears(start, changes.is_some(), reading)
                    .then(|| reading.idle()),
            };
            let Some(from) = from else {
                after.push(reading.seen());
                continue;
            };
            if let Some(fields) = &changes {
                moved |= fields.iter().any(|field| match field {
                    AssistantWatchField::State => from.state != reading.state,
                    AssistantWatchField::Title => from.title != reading.title,
                });
            } else {
                if let Some(event) =
                    entered(session, &from, reading).filter(|event| self.names(*event))
                {
                    if !self.has_room() {
                        // The next step finds the same event again.
                        after.push(from);
                        continue;
                    }
                    self.report(Notice::Event(event), now, reading.shared.clone());
                }
                if session
                    && from.state == Condition::Idle
                    && reading.state == Condition::Idle
                    && reading.changed_at > from.changed_at
                {
                    // A rename or a whole turn between two readings.
                    self.missed(AssistantWatchGapReason::CursorReset, from.changed_at, now);
                }
            }
            // Progress of running work is no new state and needs no storage.
            let running = from.state == Condition::Active
                && reading.state == Condition::Active
                && from.title == reading.title;
            after.push(if running { from } else { reading.seen() });
        }
        if moved {
            if !self.has_room() {
                self.cursor = Some(before);
                return;
            }
            self.report(Notice::Changed, now, None);
        }
        // An item which is missing now is not new when it is back.
        let mut missing: Vec<Seen> = before
            .into_iter()
            .filter(|seen| !keys.contains(&seen.key))
            .collect();
        missing.sort_by(|left, right| right.changed_at.cmp(&left.changed_at));
        after.extend(missing);
        after.truncate(MAX_SEEN);
        after.sort_by(|left, right| left.key.cmp(&right.key));
        self.cursor = Some(after);
    }

    /// Whether an item without a position counts as an entry into its state.
    /// Otherwise it is taken over silently.
    fn appears(&self, start: Start, change: bool, reading: &Reading) -> bool {
        match start {
            Start::First => !change && !matches!(self.source, AssistantWatchSource::Project { .. }),
            // A shared entry exists only once, so it cannot be repeated.
            Start::Lost => !change && reading.shared.is_some(),
            Start::Known { forgotten } => {
                forgotten.is_none_or(|before| reading.changed_at > before)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Start {
    First,
    Lost,
    Known { forgotten: Option<Timestamp> },
}

impl Reading {
    /// The assumed state before this item appeared.
    fn idle(&self) -> Seen {
        Seen {
            state: Condition::Idle,
            ..self.seen()
        }
    }
}

/// The event of a transition, if any. The end of a session's work only means
/// that it is ready again.
fn entered(session: bool, from: &Seen, reading: &Reading) -> Option<AssistantWatchEvent> {
    use Condition as C;
    if session
        && matches!(from.state, C::Active | C::Waiting)
        && matches!(reading.state, C::Idle | C::Ended)
    {
        return Some(AssistantWatchEvent::Completed);
    }
    let again = from.state == reading.state;
    if again && reading.revision <= from.revision {
        return None;
    }
    match reading.state {
        C::Waiting => Some(AssistantWatchEvent::Waiting),
        C::Completed => Some(AssistantWatchEvent::Completed),
        C::Failed => Some(AssistantWatchEvent::Failed),
        C::Blocked => Some(AssistantWatchEvent::Blocked),
        C::Stale => (!again).then_some(AssistantWatchEvent::Stale),
        C::Idle | C::Active | C::Ended => None,
    }
}

/// Applies one observation and returns the new events. They also stay pending
/// in the watch until [`Watch::settle`].
#[must_use]
pub fn step(mut watch: Watch, observation: Observation, now: Timestamp) -> (Watch, Vec<Event>) {
    if watch.status != AssistantWatchStatus::Active {
        return (watch, Vec::new());
    }
    watch.status = watch.status_at(now);
    if watch.status != AssistantWatchStatus::Active {
        return (watch, Vec::new());
    }
    let known = watch.sequence;
    match observation {
        Observation::Lost => watch.lose(now),
        Observation::Unavailable => watch.interrupt(now),
        Observation::Readings(readings) => watch.observe(readings, now),
    }
    let events = watch
        .pending
        .iter()
        .filter(|event| event.sequence > known)
        .cloned()
        .collect();
    (watch, events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(1_800_000_000 + second)?)
    }

    fn session() -> TestResult<AssistantWatchSource> {
        Ok(AssistantWatchSource::Session {
            node: None,
            session: "one".try_into()?,
        })
    }

    fn project() -> AssistantWatchSource {
        AssistantWatchSource::Project {
            node: None,
            project: "app".into(),
        }
    }

    fn work() -> AssistantWatchSource {
        AssistantWatchSource::Work { work: "job".into() }
    }

    fn all() -> AssistantWatchPredicate {
        use AssistantWatchEvent::*;
        AssistantWatchPredicate::Events {
            on: vec![Waiting, Completed, Failed, Blocked, Stale, Unreachable],
        }
    }

    fn change(fields: Vec<AssistantWatchField>) -> AssistantWatchPredicate {
        AssistantWatchPredicate::Change {
            fields,
            poll_seconds: 60,
        }
    }

    fn watch(
        source: AssistantWatchSource,
        predicate: AssistantWatchPredicate,
    ) -> TestResult<Watch> {
        Ok(Watch {
            id: WorkId::try_from_str("watch")?,
            created: 1,
            binding: Binding {
                device: "phone".try_into()?,
                enrollment: 1,
                grant_revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"binding"),
            },
            granted: false,
            source,
            predicate,
            expires_at: None,
            max_events: None,
            status: AssistantWatchStatus::Active,
            cursor: None,
            last_verified_at: None,
            unreachable_since: None,
            outage_reported: Outage::default(),
            gap: None,
            events: 0,
            last_event_at: None,
            sequence: 0,
            pending: Vec::new(),
        })
    }

    fn reading(name: &str, state: Condition, second: i64, revision: u64) -> TestResult<Reading> {
        Ok(Reading {
            key: ContentDigest::of(name.as_bytes()),
            state,
            changed_at: at(second)?,
            revision,
            title: ContentDigest::of(b"title"),
            shared: None,
        })
    }

    /// Every step survives a restart, so nothing may live outside the record.
    fn observe(watch: Watch, seen: Observation, second: i64) -> TestResult<(Watch, Vec<Notice>)> {
        let (watch, events) = step(watch, seen, at(second)?);
        assert!(watch.valid());
        let stored: Watch = serde_json::from_str(&serde_json::to_string(&watch)?)?;
        assert!(stored == watch);
        let notices = events.into_iter().map(|event| event.notice).collect();
        Ok((stored, notices))
    }

    fn read(watch: Watch, items: Vec<Reading>, second: i64) -> TestResult<(Watch, Vec<Notice>)> {
        observe(watch, Observation::Readings(items), second)
    }

    fn event(event: AssistantWatchEvent) -> Vec<Notice> {
        vec![Notice::Event(event)]
    }

    #[test]
    fn a_server_reports_its_return_after_an_outage_of_a_minute() -> TestResult {
        use AssistantWatchEvent::{Available, Unreachable};
        let node = AssistantWatchSource::Node {
            node: "other".try_into()?,
        };
        let named = AssistantWatchPredicate::Events {
            on: vec![Available, Unreachable],
        };
        assert!(supports(&node, &named));
        let here = || reading("one", Condition::Active, 0, 0);
        // It was off before it was ever read.
        let (off, none) = observe(
            watch(node.clone(), named.clone())?,
            Observation::Unavailable,
            0,
        )?;
        assert!(none.is_empty());
        let (on, back) = read(off, vec![here()?], 60)?;
        assert_eq!(back, event(Available));
        let (on, none) = read(on, vec![here()?], 120)?;
        assert!(none.is_empty());
        let (off, none) = observe(on, Observation::Unavailable, 180)?;
        assert!(none.is_empty());
        // A shorter outage gives nothing.
        assert!(read(off.clone(), vec![here()?], 239)?.1.is_empty());
        let (off, gone) = observe(off, Observation::Unavailable, 240)?;
        assert_eq!(gone, event(Unreachable));
        assert_eq!(read(off, vec![here()?], 300)?.1, event(Available));
        Ok(())
    }

    #[test]
    fn a_session_reports_each_transition_once_and_never_a_mere_bump() -> TestResult {
        use AssistantWatchEvent as E;
        use Condition as C;
        let mut current = watch(session()?, all())?;
        for (second, (state, changed, expected)) in [
            (C::Idle, 0, None),
            (C::Active, 10, None),
            (C::Active, 20, None),
            (C::Waiting, 30, Some(E::Waiting)),
            (C::Waiting, 30, None),
            (C::Active, 40, None),
            (C::Idle, 50, Some(E::Completed)),
            (C::Idle, 50, None),
            (C::Failed, 60, Some(E::Failed)),
            (C::Failed, 60, None),
            (C::Blocked, 70, Some(E::Blocked)),
            (C::Active, 80, None),
            (C::Ended, 90, Some(E::Completed)),
            (C::Ended, 90, None),
        ]
        .into_iter()
        .enumerate()
        {
            let second = 100 + i64::try_from(second)?;
            let (next, notices) = read(current, vec![reading("one", state, changed, 0)?], second)?;
            assert_eq!(notices, expected.map(event).unwrap_or_default());
            assert!(next.gap.is_none());
            current = next;
        }
        assert_eq!(current.events, 5);

        let idle = watch(session()?, all())?;
        let (idle, _) = read(idle, vec![reading("one", C::Idle, 0, 0)?], 100)?;
        let (idle, notices) = read(idle, vec![reading("one", C::Idle, 50, 0)?], 105)?;
        assert!(notices.is_empty());
        let gap = idle.gap.ok_or("gap")?;
        assert_eq!(gap.reason, AssistantWatchGapReason::CursorReset);
        assert_eq!(gap.since, at(0)?);
        Ok(())
    }

    #[test]
    fn progress_of_running_work_needs_no_storage() -> TestResult {
        let running = |second, revision| reading("job", Condition::Active, second, revision);
        let (first, _) = read(watch(work(), all())?, vec![running(0, 1)?], 100)?;
        let (second, _) = read(first.clone(), vec![running(50, 9)?], 105)?;
        assert!(second.unchanged_since(&first));
        assert!(second != first);
        Ok(())
    }

    #[test]
    fn a_present_condition_is_reported_once_but_a_project_starts_silent() -> TestResult {
        use AssistantWatchEvent as E;
        use Condition as C;
        for (source, state, expected) in [
            (session()?, C::Idle, None),
            (session()?, C::Ended, None),
            (session()?, C::Waiting, Some(E::Waiting)),
            (work(), C::Completed, Some(E::Completed)),
            (work(), C::Failed, Some(E::Failed)),
            (work(), C::Blocked, Some(E::Blocked)),
            (work(), C::Stale, Some(E::Stale)),
            (work(), C::Active, None),
            (work(), C::Ended, None),
            (project(), C::Waiting, None),
            (project(), C::Failed, None),
        ] {
            let item = reading("one", state, 0, 1)?;
            let (next, notices) = read(watch(source, all())?, vec![item.clone()], 100)?;
            assert_eq!(notices, expected.map(event).unwrap_or_default());
            assert!(read(next, vec![item], 105)?.1.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_retried_job_is_a_new_episode() -> TestResult {
        use AssistantWatchEvent as E;
        let failed = |revision| reading("job", Condition::Failed, 0, revision);
        let (watch, notices) = read(watch(work(), all())?, vec![failed(3)?], 100)?;
        assert_eq!(notices, event(E::Failed));
        let (watch, notices) = read(watch, vec![failed(6)?], 105)?;
        assert_eq!(notices, event(E::Failed));
        assert_eq!(watch.status, AssistantWatchStatus::Active);
        Ok(())
    }

    #[test]
    fn a_project_follows_every_session() -> TestResult {
        use AssistantWatchEvent as E;
        use Condition as C;
        let (watch, _) = read(
            watch(project(), all())?,
            vec![
                reading("a", C::Active, 0, 0)?,
                reading("b", C::Active, 0, 0)?,
            ],
            100,
        )?;
        let (watch, notices) = read(
            watch,
            vec![
                reading("a", C::Idle, 101, 0)?,
                reading("b", C::Waiting, 102, 0)?,
                reading("c", C::Failed, 103, 0)?,
            ],
            105,
        )?;
        assert_eq!(
            notices,
            [E::Failed, E::Waiting, E::Completed].map(Notice::Event)
        );
        // One session is missing for a moment and comes back unchanged.
        let rest = vec![
            reading("a", C::Idle, 101, 0)?,
            reading("b", C::Waiting, 102, 0)?,
        ];
        let (watch, notices) = read(watch, rest.clone(), 110)?;
        assert!(notices.is_empty());
        let back = [rest, vec![reading("c", C::Failed, 103, 0)?]].concat();
        let (watch, notices) = read(watch, back, 115)?;
        assert!(notices.is_empty() && watch.events == 3);
        Ok(())
    }

    #[test]
    fn a_lost_or_reset_position_is_a_gap_and_takes_the_state_silently() -> TestResult {
        use Condition as C;
        let (mut lost, _) = read(
            watch(work(), all())?,
            vec![reading("job", C::Active, 50, 5)?],
            100,
        )?;
        let mut backwards = lost.clone();
        backwards.cursor = Some(vec![reading("job", C::Active, 50, 5)?.seen()]);
        for item in [
            reading("job", C::Failed, 60, 4)?,
            reading("job", C::Failed, 40, 6)?,
        ] {
            let (next, notices) = read(backwards.clone(), vec![item.clone()], 105)?;
            assert!(notices.is_empty());
            let gap = next.gap.ok_or("gap")?;
            assert_eq!(gap.reason, AssistantWatchGapReason::CursorReset);
            assert_eq!(gap.since, at(100)?);
            assert!(read(next, vec![item], 110)?.1.is_empty());
        }

        lost.cursor = None;
        let mut failed = reading("job", C::Failed, 60, 6)?;
        let (next, notices) = read(lost.clone(), vec![failed.clone()], 105)?;
        assert!(notices.is_empty());
        let gap = next.gap.ok_or("gap")?;
        assert_eq!(gap.reason, AssistantWatchGapReason::CursorLost);
        assert_eq!(gap.since, at(100)?);
        // The inbox recognises a shared entry, so it is offered again.
        failed.shared = Some(WorkId::try_from_str("shared")?);
        let (_, notices) = read(lost, vec![failed], 105)?;
        assert_eq!(notices, event(AssistantWatchEvent::Failed));
        Ok(())
    }

    #[test]
    fn an_outage_keeps_the_position_and_reports_each_threshold_once() -> TestResult {
        use AssistantWatchEvent as E;
        use Condition as C;
        let item = |state, second| reading("one", state, second, 0);
        let (watch, _) = read(watch(session()?, all())?, vec![item(C::Active, 0)?], 100)?;
        let mut current = watch;
        for (second, expected) in [
            (105, None),
            (164, None),
            (165, Some(E::Unreachable)),
            (300, None),
            (699, None),
            (700, Some(E::Stale)),
            (900, None),
        ] {
            let (next, notices) = observe(current, Observation::Unavailable, second)?;
            assert_eq!(notices, expected.map(event).unwrap_or_default());
            assert_eq!(next.last_verified_at, Some(at(100)?));
            let gap = next.gap.ok_or("gap")?;
            assert_eq!(gap.reason, AssistantWatchGapReason::SourceUnavailable);
            assert_eq!(gap.since, at(100)?);
            assert_eq!(
                next.freshness(next.last_verified_at, at(second)?),
                AssistantWatchFreshness::Unreachable
            );
            current = next;
        }
        // The position survived, so the end of the work is not lost.
        let (next, notices) = read(current, vec![item(C::Idle, 400)?], 905)?;
        assert_eq!(notices, event(E::Completed));
        assert!(next.gap.is_some() && next.unreachable_since.is_none());
        assert!(next.outage_reported.is_empty());

        // A source which was never read cannot become unreachable.
        let (never, _) = observe(self::watch(work(), all())?, Observation::Unavailable, 0)?;
        let (never, notices) = observe(never, Observation::Unavailable, 9_000)?;
        assert!(notices.is_empty() && never.gap.is_none());
        assert_eq!(
            never.freshness(None, at(9_000)?),
            AssistantWatchFreshness::Unverified
        );
        Ok(())
    }

    #[test]
    fn downtime_of_the_host_is_a_gap_and_still_compares() -> TestResult {
        use Condition as C;
        let (watch, _) = read(
            watch(session()?, all())?,
            vec![reading("one", C::Active, 0, 0)?],
            100,
        )?;
        let (watch, notices) = read(watch, vec![reading("one", C::Idle, 200, 0)?], 2_000)?;
        assert_eq!(notices, event(AssistantWatchEvent::Completed));
        let gap = watch.gap.ok_or("gap")?;
        assert_eq!(gap.reason, AssistantWatchGapReason::SourceUnavailable);
        assert_eq!(gap.since, at(100)?);
        Ok(())
    }

    #[test]
    fn a_lost_source_ends_the_watch_with_one_uncounted_event() -> TestResult {
        let (watch, _) = read(
            watch(work(), all())?,
            vec![reading("job", Condition::Active, 0, 1)?],
            100,
        )?;
        let (watch, notices) = observe(watch, Observation::Lost, 105)?;
        assert_eq!(notices, [Notice::AccessLost]);
        assert_eq!(watch.status, AssistantWatchStatus::AccessLost);
        assert!(watch.events == 0 && watch.last_event_at.is_none() && watch.cursor.is_none());
        let (watch, notices) = observe(watch, Observation::Lost, 110)?;
        assert!(notices.is_empty() && watch.pending.len() == 1);
        Ok(())
    }

    #[test]
    fn a_watch_ends_by_time_or_count_but_still_delivers() -> TestResult {
        use Condition as C;
        let mut counted = watch(work(), all())?;
        counted.max_events = Some(NonZeroU16::MIN);
        let (mut counted, notices) = read(counted, vec![reading("job", C::Failed, 0, 1)?], 100)?;
        assert_eq!(notices.len(), 1);
        assert_eq!(counted.status, AssistantWatchStatus::Finished);
        assert!(counted.due(None, at(100)?) && !counted.reads(None, at(100)?));
        counted.settle(1);
        assert!(counted.pending.is_empty() && !counted.due(None, at(100)?));
        let (_, notices) = read(counted, vec![reading("job", C::Failed, 0, 9)?], 105)?;
        assert!(notices.is_empty());

        let mut timed = watch(work(), all())?;
        timed.expires_at = Some(at(200)?);
        let (timed, _) = read(timed, vec![reading("job", C::Failed, 0, 1)?], 100)?;
        assert_eq!(timed.status_at(at(200)?), AssistantWatchStatus::Expired);
        let (timed, notices) = read(timed, vec![reading("job", C::Failed, 0, 2)?], 200)?;
        assert!(notices.is_empty() && timed.pending.len() == 1);
        assert_eq!(timed.status, AssistantWatchStatus::Expired);
        Ok(())
    }

    #[test]
    fn a_full_queue_delays_events_but_loses_none() -> TestResult {
        use Condition as C;
        let items = (0..40)
            .map(|index| reading(&format!("job-{index}"), C::Waiting, index, 1))
            .collect::<TestResult<Vec<_>>>()?;
        let waiting = AssistantWatchPredicate::Events {
            on: vec![AssistantWatchEvent::Waiting],
        };
        let mut current = watch(AssistantWatchSource::Approvals, waiting)?;
        let mut reported = 0;
        for second in 100..104 {
            let (mut next, notices) = read(current, items.clone(), second)?;
            assert_eq!(next.pending.len(), notices.len());
            let (_, blocked) = read(next.clone(), items.clone(), second)?;
            assert!(next.pending.len() < MAX_PENDING || blocked.is_empty());
            reported += notices.len();
            for sequence in next
                .pending
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>()
            {
                next.settle(sequence);
            }
            current = next;
        }
        assert_eq!(reported, items.len());
        Ok(())
    }

    #[test]
    fn a_change_is_reported_only_for_a_named_field() -> TestResult {
        use AssistantWatchField as F;
        use Condition as C;
        let mut renamed = reading("one", C::Idle, 10, 0)?;
        renamed.title = ContentDigest::of(b"other");
        for (fields, item, expected) in [
            (vec![F::Title], renamed.clone(), 1),
            (vec![F::State], renamed, 0),
            (vec![F::State], reading("one", C::Failed, 10, 0)?, 1),
            (vec![F::Title], reading("one", C::Failed, 10, 0)?, 0),
        ] {
            let current = watch(session()?, change(fields))?;
            let (current, notices) = read(current, vec![reading("one", C::Idle, 0, 0)?], 100)?;
            assert!(notices.is_empty());
            assert!(!current.reads(current.last_verified_at, at(159)?));
            assert!(current.reads(current.last_verified_at, at(160)?));
            let (current, notices) = read(current, vec![item.clone()], 160)?;
            assert_eq!(notices.len(), expected);
            assert!(read(current, vec![item], 220)?.1.is_empty());
        }
        assert!(!supports(&work(), &change(vec![F::Title])));
        assert!(supports(&work(), &change(vec![F::State])));
        Ok(())
    }

    #[test]
    fn a_damaged_record_is_not_valid() -> TestResult {
        let (watch, _) = read(
            watch(work(), all())?,
            vec![reading("job", Condition::Failed, 0, 1)?],
            100,
        )?;
        let refused = |edit: &dyn Fn(&mut Watch)| {
            let mut damaged = watch.clone();
            edit(&mut damaged);
            !damaged.valid()
        };
        assert!(refused(&|watch| watch.sequence = 0));
        assert!(refused(&|watch| watch.events = 0));
        assert!(refused(&|watch| watch.created = 0));
        assert!(refused(&|watch| watch.last_verified_at = None));
        assert!(refused(&|watch| watch.max_events = Some(NonZeroU16::MIN)));
        assert!(refused(&|watch| {
            let again = watch.cursor.clone().unwrap_or_default();
            watch.cursor.get_or_insert_default().extend(again);
        }));
        Ok(())
    }
}
