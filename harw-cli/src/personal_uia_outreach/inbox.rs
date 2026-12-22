//! Pull-only delivery. Openings refer to the canonical transcript and reminders
//! have their own encrypted device-bound inbox. A read receipt is never a reply.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use clap::ValueEnum;
use harw_fsutil::open_dir_at;
use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::is_personal_interaction_item_id,
};
use harw_session_host::{
    AssistantInteractionReceipt, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::{RecordKind, TranscriptReader, TranscriptStore};
use harw_types::{ContentDigest, MessagePhase, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    owner,
    policy::{Outbox, State},
    storage::{self, Journal, Transaction, invalid},
};
use crate::{personal_uia_grant::Target, personal_uia_provision::open_private};

#[cfg(test)]
mod tests;

const MAX_REMINDERS: usize = 512;
/// Making room stops here, so recent history normally stays readable.
const RETAINED_REMINDERS: usize = 128;
/// An anniversary's contact deadline lasts at most a minute, but its plan can
/// be retried until the end of the same civil day.
const RETRY_MARGIN: SignedDuration = SignedDuration::from_hours(48);
/// No approved plan lasts longer than this (366 days).
const MAX_PLAN: SignedDuration = SignedDuration::from_hours(24 * 366);
/// Plaintext kept free so that later acknowledgements can still be saved.
const ACK_RESERVE: usize = 128 * 1024;
const MAX_DEVICES: usize = 32;
const MAX_PAGE: usize = 16;

#[derive(Clone, Copy, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Openings,
    Reminders,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadState {
    read_at: Option<Timestamp>,
    delivered: BTreeMap<ContentDigest, Timestamp>,
}

impl ReadState {
    pub(super) fn is_empty(&self) -> bool {
        self.read_at.is_none() && self.delivered.is_empty()
    }

    pub fn valid(&self) -> bool {
        self.delivered.len() <= MAX_DEVICES
    }

    fn project(&self, device: ContentDigest) -> Value {
        json!({"read_at": self.read_at, "device_delivery": self.delivered.get(&device)})
    }

    fn ack(&mut self, device: ContentDigest, read: bool) -> Result<Value, HostError> {
        if self.delivered.len() >= MAX_DEVICES && !self.delivered.contains_key(&device) {
            return Err(invalid());
        }
        let now = Timestamp::now();
        self.delivered.entry(device).or_insert(now);
        if read {
            self.read_at.get_or_insert(now);
        }
        Ok(self.project(device))
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reminders {
    events: Vec<Reminder>,
}

impl Reminders {
    fn fits(&self, incoming: &str) -> Result<bool, HostError> {
        let clear = Zeroizing::new(serde_json::to_vec(self).map_err(|_| invalid())?);
        // JSON escaping at most doubles a valid message.
        let needed = clear.len() + 2 * incoming.len() + 1024 + ACK_RESERVE;
        Ok(self.events.len() < MAX_REMINDERS && needed <= storage::MAX_PLAINTEXT)
    }

    /// Retire the oldest settled rows, but only when the next row would not
    /// fit. The caller has already looked up the incoming event ID.
    fn make_room(
        &mut self,
        incoming: &str,
        who: ContentDigest,
        grant_revision: Option<NonZeroU64>,
        now: Timestamp,
    ) -> Result<(), HostError> {
        if self.fits(incoming)? {
            return Ok(());
        }
        let mut excess = self.events.len().saturating_sub(RETAINED_REMINDERS);
        self.events.retain(|row| {
            let retire = excess > 0 && row.settled(who, grant_revision, now);
            if retire {
                excess -= 1;
            }
            !retire
        });
        if self.fits(incoming)? {
            return Ok(());
        }
        // Not Busy: the gateway sweep would silently ignore that.
        Err(HostError::Storage(
            "Die Erinnerungsablage ist voll. Lies oder ziehe zuerst ältere Erinnerungen zurück."
                .into(),
        ))
    }
}

impl Journal for Reminders {
    const PURPOSE: &'static str = "requested-reminders";
    const FILE: &'static str = "requested-reminders-v1.sealed";
    const LOCK: &'static str = ".requested-reminders.lock";

    fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        self.events.len() <= MAX_REMINDERS
            && self.events.iter().all(|row| {
                valid_id(&row.id)
                    && ids.insert(row.id.as_str())
                    && row.delivery.valid()
                    && row.body.as_ref().is_none_or(|body| {
                        valid_message(&body.message) && body.due <= body.created_at
                    })
            })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reminder {
    id: WorkId,
    owner: ContentDigest,
    // None is a durable tombstone, including cancellation before delivery.
    body: Option<Body>,
    delivery: ReadState,
    /// Last instant at which the scheduler may still retry this publication.
    /// Unknown for rows written before retention existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_until: Option<Timestamp>,
}

impl Reminder {
    /// Whether dropping this row can neither lose an unread reminder nor let
    /// a retry publish it again.
    fn settled(
        &self,
        who: ContentDigest,
        grant_revision: Option<NonZeroU64>,
        now: Timestamp,
    ) -> bool {
        // Reading and publishing both require the exact grant revision, and
        // revisions only increase.
        let unreachable = self.owner == who
            && self
                .body
                .as_ref()
                .zip(grant_revision)
                .is_some_and(|(body, current)| body.grant_revision < current);
        // An unknown or unrepresentable deadline never counts as over.
        let retry_over = self
            .retry_until
            .and_then(|until| until.checked_add(RETRY_MARGIN).ok())
            .is_some_and(|until| until <= now);
        unreachable || (retry_over && (self.body.is_none() || !self.delivery.is_empty()))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    grant_revision: NonZeroU64,
    message: String,
    due: Timestamp,
    created_at: Timestamp,
}

impl Drop for Body {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.message.zeroize();
    }
}

fn valid_id(id: &WorkId) -> bool {
    id.as_str().len() <= 128
        && id
            .as_str()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

fn valid_message(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 4096
        && !text.chars().any(|ch| (ch.is_control() && !matches!(ch, '\n' | '\t'))
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'))
}

/// Only the workbench scheduler calls this, inside its live owner, exact
/// reminder, epoch, catalog and read/send grant guards. No conversation or
/// model authority is consulted, created, or inherited from a reminder.
#[allow(clippy::too_many_arguments)]
pub(crate) fn enqueue_reminder(
    dir: &File,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    event_id: &WorkId,
    message: &str,
    due: Timestamp,
    created_at: Timestamp,
    grant_revision: NonZeroU64,
    deadline: Timestamp,
) -> Result<(), HostError> {
    if !record.is_active()
        || Timestamp::now() >= deadline
        || !valid_id(event_id)
        || !valid_message(message)
        || due > created_at
        || created_at > Timestamp::now()
    {
        return Err(HostError::Revoked);
    }
    let who = owner(record, member)?;
    let mut store = Transaction::<Reminders>::begin(dir, &record.instance)?;
    if let Some(previous) = store.data.events.iter().find(|row| &row.id == event_id) {
        if previous.owner != who {
            return Err(HostError::Revoked);
        }
        return match &previous.body {
            Some(original)
                if original.grant_revision == grant_revision
                    && original.due == due
                    && original.created_at == created_at
                    && original.message == message =>
            {
                Ok(())
            }
            None => Ok(()),
            _ => Err(HostError::Revoked),
        };
    }
    store
        .data
        .make_room(message, who, Some(grant_revision), Timestamp::now())?;
    let body = Body {
        grant_revision,
        message: message.to_owned(),
        due,
        created_at,
    };
    store.data.events.push(Reminder {
        id: event_id.clone(),
        owner: who,
        body: Some(body),
        delivery: ReadState::default(),
        retry_until: Some(deadline),
    });
    store.save_between(created_at, deadline)
}

/// Suppress even a delayed first delivery under this exact occurrence.
pub(crate) fn withdraw_reminder(
    dir: &File,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    event_id: &WorkId,
) -> Result<(), HostError> {
    if !valid_id(event_id) {
        return Err(HostError::Revoked);
    }
    let who = owner(record, member)?;
    let mut store = Transaction::<Reminders>::begin(dir, &record.instance)?;
    if let Some(previous) = store.data.events.iter_mut().find(|row| &row.id == event_id) {
        if previous.owner != who {
            return Err(HostError::Revoked);
        }
        if previous.body.take().is_none() {
            return Ok(());
        }
        previous.delivery = ReadState::default();
    } else {
        let now = Timestamp::now();
        store.data.make_room("", who, None, now)?;
        store.data.events.push(Reminder {
            id: event_id.clone(),
            owner: who,
            body: None,
            delivery: ReadState::default(),
            retry_until: now.checked_add(MAX_PLAN).ok(),
        });
    }
    store.save()
}

/// A current authorized reader may settle an interrupted publication even
/// after the original device has been revoked. This path can only recover
/// existing evidence. The policy lock excludes every new assistant append.
pub(super) fn reconcile_pending(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<(), HostError> {
    let pending = |outbox: &Outbox| {
        outbox
            .events
            .iter()
            .position(|row| matches!(row.state, State::Publishing { .. }))
    };
    if pending(&storage::read::<Outbox>(dir, &record.instance)?).is_none() {
        return Ok(());
    }
    let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
    let Some(index) = pending(&store.data) else {
        return Ok(());
    };
    let committed = store
        .data
        .events
        .iter()
        .any(|event| matches!(event.state, State::Published { .. }));
    let event = &mut store.data.events[index];
    let receipt = with_snapshot(target, dir, record, |snapshot| {
        match snapshot {
            Some(snapshot) => {
                AssistantInteractionReceipt::recover(record, event.occurrence, snapshot)
            }
            // A first append can stop before it even creates the journal.
            // Never interpret disappearance of a known journal as a receipt.
            None if !committed => Ok(None),
            None => Err(invalid()),
        }
    })?;
    event.reconcile(record, receipt)?;
    store.save()
}

pub(super) fn verify_opening(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    row: &super::policy::Opening,
) -> Result<(), HostError> {
    let State::Published { receipt } = &row.state else {
        return Err(HostError::NotFound);
    };
    if receipt.id != AssistantInteractionReceipt::event_id(record, row.occurrence)? {
        return Err(invalid());
    }
    let who = owner(record, target.member())?;
    read_canonical(target, dir, record, &[(receipt, &row.delivery)], who)?;
    Ok(())
}

pub(super) fn page(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    revision: NonZeroU64,
    kind: Kind,
    after: Option<&str>,
    limit: usize,
) -> Result<Value, HostError> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(HostError::Protocol("Ungültige Seitengröße.".into()));
    }
    let who = owner(record, target.member())?;
    let mut rows = Vec::new();
    let mut found = after.is_none();
    match kind {
        Kind::Reminders => {
            let inbox = storage::read::<Reminders>(dir, &record.instance)?;
            for event in inbox.events.iter().filter(|row| row.owner == who) {
                if !found {
                    found = after == Some(event.id.as_str());
                    continue;
                }
                let Some(body) = &event.body else { continue };
                if body.grant_revision != revision {
                    continue;
                }
                rows.push(json!({
                    "event": event.id, "message": body.message,
                    "due": body.due, "created_at": body.created_at,
                    "delivery": event.delivery.project(who),
                }));
                if rows.len() > limit {
                    break;
                }
            }
        }
        Kind::Openings => {
            let outbox = storage::read::<Outbox>(dir, &record.instance)?;
            let mut committed = Vec::new();
            for row in &outbox.events {
                if let State::Published { receipt } = &row.state {
                    if receipt.id != AssistantInteractionReceipt::event_id(record, row.occurrence)?
                    {
                        return Err(invalid());
                    }
                    committed.push((receipt, &row.delivery));
                }
            }
            committed.sort_unstable_by_key(|(receipt, _)| receipt.sequence);
            let mut selected = Vec::new();
            for (receipt, delivery) in committed {
                if !found {
                    found = after == Some(receipt.id.as_str());
                    continue;
                }
                selected.push((receipt, delivery));
                if selected.len() > limit {
                    break;
                }
            }
            rows = read_canonical(target, dir, record, &selected, who)?;
        }
    }
    // The cursor row may have been retired to make room: the client restarts
    // without a cursor, only settled rows can disappear.
    if !found {
        return Err(HostError::NotFound);
    }
    let more = rows.len() > limit;
    rows.truncate(limit);
    Ok(json!({
        "kind": kind, "has_more": more,
        "cursor": rows.last().and_then(|row| row["event"].as_str()).or(after),
        "events": rows,
    }))
}

// Pull the exact text from the same authorized transcript. A missing row,
// different record, uncommitted suffix or replacement invalidates the page.
fn read_canonical(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    selected: &[(&AssistantInteractionReceipt, &ReadState)],
    who: ContentDigest,
) -> Result<Vec<Value>, HostError> {
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    with_snapshot(target, dir, record, |snapshot| {
        let snapshot = snapshot.ok_or_else(invalid)?;
        let session = &record.canonical_session;
        let mut rows = Vec::with_capacity(selected.len());
        for (sequence, entry) in snapshot.by_ref().enumerate() {
            let entry = entry?;
            if &entry.session_id != session
                || entry.thread.as_str() != session.as_str()
                || sequence as u64 != entry.sequence
            {
                return Err(invalid());
            }
            let Some((receipt, delivery)) = selected.get(rows.len()) else {
                continue;
            };
            if entry.sequence != receipt.sequence {
                continue;
            }
            if entry.kind != RecordKind::Item || entry.recorded_at != receipt.recorded_at {
                return Err(invalid());
            }
            let TurnItem::AssistantMessage(item) =
                serde_json::from_value(entry.payload).map_err(|_| invalid())?
            else {
                return Err(invalid());
            };
            let [ContentPart::Text { text }] = item.content.as_slice() else {
                return Err(invalid());
            };
            if item.phase != Some(MessagePhase::FinalAnswer)
                || item.id != receipt.id
                || !is_personal_interaction_item_id(&item.id)
                || text.len() > 1024
                || ContentDigest::of(text.as_bytes()) != receipt.text_digest
            {
                return Err(invalid());
            }
            rows.push(json!({
                "event": item.id, "message": text, "created_at": receipt.recorded_at,
                "reason": "owner_approved_remembered_topic", "delivery": delivery.project(who),
            }));
        }
        if rows.len() != selected.len() {
            return Err(invalid());
        }
        Ok(rows)
    })
}

fn with_snapshot<T>(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    inspect: impl FnOnce(Option<&mut TranscriptReader>) -> Result<T, HostError>,
) -> Result<T, HostError> {
    let path = target.instance_dir().join("transcripts");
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
    let session = &record.canonical_session;
    let result = match store.snapshot_reader(session, 16 * 1024 * 1024) {
        Ok(mut snapshot) => {
            let result = inspect(Some(&mut snapshot))?;
            if !store.confirm_snapshot_durable(session, &snapshot)? {
                return Err(invalid());
            }
            result
        }
        Err(harw_session_store::SessionStoreError::NotFound { .. })
            if harw_session_store::head(&store, session)?.next_sequence == 0 =>
        {
            inspect(None)?
        }
        Err(error) => return Err(error.into()),
    };
    same_directory()?;
    Ok(result)
}

pub(super) fn acknowledge(
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    revision: NonZeroU64,
    kind: Kind,
    event: &str,
    read: bool,
) -> Result<Value, HostError> {
    let who = owner(record, target.member())?;
    let delivery = match kind {
        Kind::Reminders => {
            let mut store = Transaction::<Reminders>::begin(dir, &record.instance)?;
            let row = store
                .data
                .events
                .iter_mut()
                .find(|row| {
                    row.id.as_str() == event
                        && row.owner == who
                        && row
                            .body
                            .as_ref()
                            .is_some_and(|body| body.grant_revision == revision)
                })
                .ok_or(HostError::NotFound)?;
            let result = row.delivery.ack(who, read)?;
            store.save()?;
            result
        }
        Kind::Openings => {
            let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
            let row = store.data.events.iter_mut().find(|row| {
                matches!(&row.state, State::Published { receipt } if receipt.id.as_str() == event)
            }).ok_or(HostError::NotFound)?;
            verify_opening(target, dir, record, row)?;
            let result = row.delivery.ack(who, read)?;
            store.save()?;
            result
        }
    };
    Ok(json!({"event": event, "kind": kind, "delivery": delivery}))
}
