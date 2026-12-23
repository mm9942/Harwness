//! One sealed file next to the other private state of one instance. Reading
//! creates neither the file nor its lock, and a damaged file is an error,
//! never an empty list: it could hide a change whose outcome is unknown.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantIntentBlock, AssistantIntentBody, AssistantIntentQuestion,
    AssistantIntentReceipt, AssistantIntentRow, AssistantIntentSource, AssistantIntentState,
    AssistantIntentTarget, AssistantIntentTargetKind, AssistantIntentWish, AssistantThreadId,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{Draft, unavailable};
use crate::personal_uia_memory::custody;

const VERSION: u8 = 1;
const PURPOSE: &str = "intents";
pub(super) const FILE: &str = "intents-v1.sealed";
const LOCK: &str = ".intents.lock";
/// Holds [`MAX_ROWS`] rows of [`MAX_ROW_BYTES`] and all marks.
const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;
/// The sealed form writes each byte as a number.
const MAX_CIPHERTEXT: u64 = 8 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 14 * 1024;
/// A new row leaves room for its later receipt.
const MAX_NEW_ROW_BYTES: usize = 12 * 1024;
pub(super) const MAX_ROWS: usize = 128;
/// Rows without an end, together with the ones that are not shown yet.
pub(super) const MAX_OPEN: usize = 64;
pub(super) const MAX_PER_MESSAGE: usize = 3;
pub(super) const MAX_MARKS: usize = 64;
const MAX_CANDIDATES: usize = 8;
const MAX_MESSAGE_BYTES: usize = 128;
pub(super) const EVIDENCE_BYTES: std::ops::RangeInclusive<usize> = 3..=512;
const LIFETIME: SignedDuration = SignedDuration::from_hours(30 * 24);
/// A change without a known outcome stays visible longer.
const UNSETTLED: SignedDuration = SignedDuration::from_hours(60 * 24);
/// The reply to the message ends long before.
const STAGING: SignedDuration = SignedDuration::from_hours(1);
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// Noted by the tool while the reply is not stored yet. Never shown.
    Staged,
    Pending,
    NeedsAnswer,
    /// Saved directly before the one effect. After a crash it stays, and the
    /// effect is never tried again.
    Started,
    Applied,
    Failed,
    Uncertain,
    Dismissed,
    Retracted,
}

impl Phase {
    fn wire(self) -> Option<AssistantIntentState> {
        Some(match self {
            Self::Staged => return None,
            Self::Pending => AssistantIntentState::Pending,
            Self::NeedsAnswer => AssistantIntentState::NeedsAnswer,
            Self::Started => AssistantIntentState::Started,
            Self::Applied => AssistantIntentState::Applied,
            Self::Failed => AssistantIntentState::Failed,
            Self::Uncertain => AssistantIntentState::Uncertain,
            Self::Dismissed => AssistantIntentState::Dismissed,
            Self::Retracted => AssistantIntentState::Retracted,
        })
    }

    /// The owner decided, and the outcome is known.
    pub(super) fn settled(self) -> bool {
        matches!(
            self,
            Self::Applied | Self::Failed | Self::Dismissed | Self::Retracted
        )
    }

    /// The effect may have happened.
    pub(super) fn unsettled(self) -> bool {
        matches!(self, Self::Started | Self::Uncertain)
    }

    /// Waits for the owner.
    pub(super) fn waits(self) -> bool {
        matches!(self, Self::Pending | Self::NeedsAnswer)
    }
}

/// A finished first step of an effect with two steps.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoteStep {
    pub(super) id: String,
    pub(super) revision: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Effect {
    /// Names the change at the target feature, and only this one attempt.
    pub(super) request_id: String,
    pub(super) started_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<NoteStep>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub(super) id: String,
    /// Zero only while the row is staged.
    pub(super) revision: u64,
    pub(super) message: ItemId,
    pub(super) digest: ContentDigest,
    /// The committed reply. None only while the row is staged.
    pub(super) head: Option<ItemId>,
    pub(super) body: AssistantIntentBody,
    pub(super) phase: Phase,
    pub(super) question: Option<AssistantIntentQuestion>,
    pub(super) candidates: Vec<AssistantIntentTarget>,
    pub(super) receipt: Option<AssistantIntentReceipt>,
    pub(super) created_at: Timestamp,
    pub(super) expires_at: Timestamp,
    /// The words of the message that the tool named. Only while staged.
    pub(super) evidence: Option<String>,
    /// Present from the confirmation on.
    pub(super) effect: Option<Effect>,
    /// None is the main conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thread: Option<AssistantThreadId>,
    /// The message that a DoNotGeneralize proposal keeps out of learning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) about: Option<ItemId>,
}

/// The same proposal of the same message always has the same ID. The question
/// belongs to it, because without a target the body does not tell whether a
/// schedule or work shall end.
pub(super) fn row_id(
    key: &AssistantInstanceKey,
    message: &ItemId,
    body: &AssistantIntentBody,
    question: Option<AssistantIntentQuestion>,
) -> Result<String, HostError> {
    serde_json::to_vec(&("harw.personal-uia.intent/v1", key, message, body, question))
        .map(|bytes| ContentDigest::of(&bytes).to_string())
        .map_err(|_| unavailable())
}

/// Whether this proposal keeps one message out of learning.
pub(super) fn excludes(body: &AssistantIntentBody) -> bool {
    matches!(
        body,
        AssistantIntentBody::LearningWish {
            wish: AssistantIntentWish::DoNotGeneralize {}
        }
    )
}

impl Row {
    /// A staged row of the main conversation. The committed reply makes it
    /// visible.
    pub(super) fn new(
        key: &AssistantInstanceKey,
        message: &ItemId,
        digest: ContentDigest,
        draft: Draft,
        evidence: Option<String>,
        now: Timestamp,
    ) -> Result<Self, HostError> {
        let Draft {
            body,
            question,
            candidates,
        } = draft;
        Ok(Self {
            id: row_id(key, message, &body, question)?,
            revision: 0,
            message: message.clone(),
            digest,
            head: None,
            body,
            phase: Phase::Staged,
            question,
            candidates,
            receipt: None,
            created_at: now,
            expires_at: now.checked_add(LIFETIME).map_err(|_| unavailable())?,
            evidence,
            effect: None,
            thread: None,
            about: None,
        })
    }

    /// The same row in its conversation. Message IDs repeat between
    /// conversations, so a named one is part of the ID. A project with its own
    /// memory makes no proposals.
    pub(super) fn within(
        mut self,
        key: &AssistantInstanceKey,
        thread: Option<&AssistantThreadId>,
        about: Option<&ItemId>,
    ) -> Result<Self, HostError> {
        if thread.is_some_and(|thread| thread.project_part().is_some()) {
            return Err(unavailable());
        }
        if let Some(thread) = thread {
            let named = (
                "harw.personal-uia.intent/v2",
                key,
                thread,
                &self.message,
                &self.body,
                self.question,
            );
            let bytes = serde_json::to_vec(&named).map_err(|_| unavailable())?;
            self.id = ContentDigest::of(&bytes).to_string();
        }
        self.thread = thread.cloned();
        self.about = about.cloned();
        Ok(self)
    }

    /// What this proposal shall end. Before the owner's answer only the
    /// candidates tell it.
    pub(super) fn cancels(&self) -> Option<AssistantIntentTargetKind> {
        let AssistantIntentBody::Cancel { target } = &self.body else {
            return None;
        };
        target
            .as_ref()
            .or(self.candidates.first())
            .map(|target| target.kind)
    }

    fn valid(&self) -> bool {
        use Phase as P;
        let staged = self.phase == P::Staged;
        id(&self.id)
            && (self.revision == 0) == staged
            && self.head.is_none() == staged
            && self.message.as_str().len() <= MAX_MESSAGE_BYTES
            && self
                .thread
                .as_ref()
                .is_none_or(|thread| thread.project_part().is_none())
            // A row without it stays readable, but nobody can confirm it.
            && self.about.as_ref().is_none_or(|message| {
                excludes(&self.body) && message.as_str().len() <= MAX_MESSAGE_BYTES
            })
            && self.body.valid()
            && (self.body.complete()
                || self.question.is_some()
                || matches!(self.phase, P::Dismissed | P::Retracted))
            && (staged || self.question.is_some() == (self.phase == P::NeedsAnswer))
            && (self.candidates.is_empty() || self.question.is_some())
            && self.candidates.len() <= MAX_CANDIDATES
            && self.candidates.iter().enumerate().all(|(i, target)| {
                target.valid()
                    && !self.candidates[..i]
                        .iter()
                        .any(|other| other.kind == target.kind && other.id == target.id)
            })
            && self.receipt.is_some() == (self.phase == P::Applied)
            && self.receipt.as_ref().is_none_or(|row| row.target.valid())
            && (staged || self.evidence.is_none())
            && self.effect.is_some()
                == matches!(
                    self.phase,
                    P::Started | P::Applied | P::Failed | P::Uncertain
                )
            && self.expires_at > self.created_at
            && self.expires_at.duration_since(self.created_at) <= LIFETIME
            && size(self) <= MAX_ROW_BYTES
    }

    /// None for a staged row. After a change of the clock no time is shown
    /// that would lie in the future.
    pub(super) fn shown(
        &self,
        now: Timestamp,
        block: Option<AssistantIntentBlock>,
    ) -> Option<AssistantIntentRow> {
        let created_at = self.created_at.min(now);
        let latest = created_at.checked_add(LIFETIME).ok()?;
        Some(AssistantIntentRow {
            id: self.id.clone(),
            revision: self.revision,
            source: AssistantIntentSource {
                message: self.message.clone(),
                digest: self.digest,
                thread: self.thread.clone(),
            },
            body: self.body.clone(),
            state: self.phase.wire()?,
            question: self.question,
            candidates: self.candidates.clone(),
            block,
            receipt: self.receipt.clone().map(|receipt| AssistantIntentReceipt {
                recorded_at: receipt.recorded_at.min(now),
                ..receipt
            }),
            created_at,
            expires_at: self.expires_at.min(latest),
        })
    }

    fn gone(&self, now: Timestamp) -> bool {
        let age = now.duration_since(self.created_at);
        match self.phase {
            Phase::Staged => age > STAGING,
            phase if phase.unsettled() => age > UNSETTLED,
            _ => now >= self.expires_at,
        }
    }
}

fn id(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn size(row: &Row) -> usize {
    serde_json::to_vec(row).map_or(usize::MAX, |bytes| Zeroizing::new(bytes).len())
}

/// The stored outcome of one confirmed request.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mark {
    pub(super) id: ContentDigest,
    pub(super) content: ContentDigest,
    pub(super) row: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    version: u8,
    /// Changes only with a row that is shown, so noting a proposal ends no
    /// open page.
    pub(super) revision: u64,
    /// In the order of their creation.
    pub(super) rows: Vec<Row>,
    marks: Vec<Mark>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            rows: Vec::new(),
            marks: Vec::new(),
        }
    }
}

/// What became of a new row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Added {
    New,
    /// The same proposal of the same message is already there.
    Known,
    /// One of the limits is reached. Nothing changed.
    Full,
}

impl Journal {
    fn valid(&self) -> bool {
        let open = self.rows.iter().filter(|row| !row.phase.settled()).count();
        self.version == VERSION
            && self.rows.len() <= MAX_ROWS
            && open <= MAX_OPEN
            && self.rows.iter().enumerate().all(|(i, row)| {
                row.valid()
                    && row.revision <= self.revision
                    && !self.rows[..i].iter().any(|other| other.id == row.id)
            })
            && self.marks.len() <= MAX_MARKS
            && self.marks.iter().enumerate().all(|(i, mark)| {
                self.row(&mark.row).is_some()
                    && !self.marks[..i].iter().any(|other| other.id == mark.id)
            })
    }

    pub(super) fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.id == id)
    }

    pub(super) fn committed(&self, id: ContentDigest) -> Option<&Mark> {
        self.marks.iter().find(|mark| mark.id == id)
    }

    /// What the tool noted for this message of exactly this conversation.
    pub(super) fn staged<'a>(
        &'a self,
        thread: Option<&'a AssistantThreadId>,
        message: &'a ItemId,
    ) -> impl Iterator<Item = &'a Row> {
        self.rows.iter().filter(move |row| {
            row.phase == Phase::Staged && row.thread.as_ref() == thread && row.message == *message
        })
    }

    /// Drops what has ended. Nothing asks or tells the owner about it.
    pub(super) fn tidy(&mut self, now: Timestamp) {
        self.remove(|row| row.gone(now));
    }

    /// Each shown row counts, so that two readers with the same revision see
    /// the same rows, even if neither can write.
    pub(super) fn remove(&mut self, ended: impl Fn(&Row) -> bool) {
        let shown = self
            .rows
            .iter()
            .filter(|row| row.phase != Phase::Staged && ended(row))
            .count();
        self.rows.retain(|row| !ended(row));
        let rows = &self.rows;
        self.marks
            .retain(|mark| rows.iter().any(|row| row.id == mark.row));
        self.revision = self
            .revision
            .saturating_add(u64::try_from(shown).unwrap_or(u64::MAX));
    }

    /// An open row is never dropped for a new one. The oldest settled one is.
    pub(super) fn add(&mut self, row: Row) -> Added {
        if self.row(&row.id).is_some() {
            return Added::Known;
        }
        let open = self.rows.iter().filter(|row| !row.phase.settled()).count();
        let same = self
            .rows
            .iter()
            .filter(|other| other.thread == row.thread && other.message == row.message)
            .count();
        if open >= MAX_OPEN || same >= MAX_PER_MESSAGE || size(&row) > MAX_NEW_ROW_BYTES {
            return Added::Full;
        }
        if self.rows.len() >= MAX_ROWS {
            let Some(oldest) = self
                .rows
                .iter()
                .find(|row| row.phase.settled())
                .map(|row| row.id.clone())
            else {
                return Added::Full;
            };
            self.remove(|row| row.id == oldest);
        }
        self.rows.push(row);
        Added::New
    }

    /// Replaces a row, or shows a staged one for the first time. Both
    /// revisions rise.
    pub(super) fn put(&mut self, mut row: Row) -> Result<(), HostError> {
        let revision = self.revision.checked_add(1).ok_or_else(unavailable)?;
        let stored = self
            .rows
            .iter_mut()
            .find(|stored| stored.id == row.id)
            .ok_or_else(unavailable)?;
        row.revision = stored.revision.checked_add(1).ok_or_else(unavailable)?;
        *stored = row;
        self.revision = revision;
        Ok(())
    }

    /// The oldest marks are dropped.
    pub(super) fn mark(&mut self, mark: Mark) {
        self.marks.push(mark);
        let surplus = self.marks.len().saturating_sub(MAX_MARKS);
        self.marks.drain(..surplus);
    }
}

/// The exclusive right to replace the proposals of one instance. No target
/// feature and no grant store may be asked while it is held.
pub(super) struct Writer<'a> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
}

impl<'a> Writer<'a> {
    /// Waits only for a few short polls and then reports `Busy`.
    pub(super) fn begin(
        instance: &'a File,
        key: &'a AssistantInstanceKey,
    ) -> Result<Self, HostError> {
        require_private(instance)?;
        let path = Path::new(LOCK);
        if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
            return Err(unavailable());
        }
        let lock = open_beneath(
            instance.as_fd(),
            path,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        for attempt in 1.. {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempt < LOCK_TRIES => {
                    std::thread::sleep(LOCK_POLL);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(HostError::Busy(
                        "Die Vorschläge werden gerade geändert.".into(),
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        let writer = Self {
            instance,
            key,
            lock,
        };
        if !writer.holds()? {
            return Err(unavailable());
        }
        Ok(writer)
    }

    fn holds(&self) -> std::io::Result<bool> {
        Ok(self.lock.metadata()?.nlink() == 1
            && same_file_at(self.instance.as_fd(), Path::new(LOCK), &self.lock)?)
    }

    pub(super) fn read(&self) -> Result<Journal, HostError> {
        read(self.instance, self.key)
    }

    /// `authorized` is checked again directly before the file is replaced.
    /// After an uncertain write the caller must not repeat it.
    pub(super) fn save(
        &self,
        journal: &Journal,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !journal.valid() {
            return Err(unavailable());
        }
        let clear = Zeroizing::new(serde_json::to_vec(journal).map_err(|_| unavailable())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(unavailable());
        }
        let bytes = custody::seal(self.instance, PURPOSE, &scope(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT {
            return Err(unavailable());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if !self.holds()? || !authorized() {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Der Speicherstatus der Vorschläge ist unklar. Prüfe den Stand erneut.".into(),
            )),
        }
    }
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.intents/v1", FILE, key)).map_err(|_| unavailable())
}

/// Without a file there is no proposal.
pub(super) fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Journal, HostError> {
    require_private(instance)?;
    let path = Path::new(FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(Journal::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() {
        return Err(unavailable());
    }
    let clear = custody::open(instance, PURPOSE, &scope(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let journal: Journal = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    journal.valid().then_some(journal).ok_or_else(unavailable)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}
