//! The switch and the recent single decisions of one instance, in one sealed
//! file next to its other private state. Without the file the switch is off.
//! Reading creates neither the file nor its lock, and a damaged file is an
//! error, never an empty journal: it could hide a decision already asked for.
//!
//! An occurrence enters together with the mark of its watch and the count of
//! the day, before anything is sent. The mark outlives its row and the switch,
//! so the same occurrence is never decided twice.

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
use harw_ops::workbench::watch::MAX_WATCHES;
use harw_protocol::uia::{ASSISTANT_WATCH_DECISIONS_PER_DAY, AssistantInstanceKey};
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, Time},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::personal_uia_memory::custody;

const VERSION: u8 = 1;
const PURPOSE: &str = "wake-decisions";
pub(super) const FILE: &str = "wake-decisions-v1.sealed";
const LOCK: &str = ".wake-decisions.lock";
/// Held for a whole pass, while the journal lock covers only one change.
const DRIVER: &str = ".wake-decisions-driver.lock";
const MAX_PLAINTEXT: usize = 512 * 1024;
/// The sealed form writes each byte as a number.
const MAX_CIPHERTEXT: u64 = 2 * 1024 * 1024 + 64 * 1024;
pub(super) const MAX_ROWS: usize = 64;
/// The same bound as on the wire.
pub(super) const MAX_PER_DAY: u8 = ASSISTANT_WATCH_DECISIONS_PER_DAY;
pub(super) const DEFAULT_PER_DAY: u8 = 4;
/// Shortest distance between two decisions about the same watch.
pub(super) const DISTANCE: SignedDuration = SignedDuration::from_mins(15);
/// Longest distance. The model cannot silence a watch for longer.
pub(super) const MAX_DISTANCE: SignedDuration = SignedDuration::from_hours(168);
const MAX_ZONE_BYTES: usize = 64;
/// The bounds of the composer.
const MAX_TEXT_BYTES: usize = 800;
const MAX_REASON_BYTES: usize = 256;
/// The bound of an inbox entry.
const MAX_NOTICE_BYTES: usize = 4096;
const MAX_PROPOSAL_BYTES: usize = 128;
/// A proposal stands for so long, and its row proves where it came from.
const PROPOSAL_LIFE: SignedDuration = SignedDuration::from_hours(30 * 24);
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

/// The switch. It has no end: it stays on until the owner switches it off.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Approval {
    pub(super) device: DeviceId,
    /// Instance, conversation, coordinator and exact identity of the device.
    pub(super) owner: ContentDigest,
    /// The exact model destination.
    pub(super) destination: ContentDigest,
    pub(super) zone: String,
    pub(super) quiet_from: Time,
    pub(super) quiet_until: Time,
    pub(super) per_day: u8,
    pub(super) at: Timestamp,
    /// Switched on through a device grant. It decides only while that device
    /// still holds the release for watches.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) granted: bool,
}

impl Approval {
    fn valid(&self) -> bool {
        !self.zone.is_empty()
            && self.zone.len() <= MAX_ZONE_BYTES
            && self.quiet_from != self.quiet_until
            && (1..=MAX_PER_DAY).contains(&self.per_day)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Day {
    date: Date,
    count: u8,
}

/// The newest decided event of one watch.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mark {
    pub(super) watch: WorkId,
    pub(super) created: u64,
    pub(super) sequence: u64,
    pub(super) not_before: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Observe,
    Answer,
    Plan,
    Delegate,
    Ask,
    Wait,
}

impl Kind {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        [
            Self::Observe,
            Self::Answer,
            Self::Plan,
            Self::Delegate,
            Self::Ask,
            Self::Wait,
        ]
        .into_iter()
        .find(|kind| kind.name() == name)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Answer => "answer",
            Self::Plan => "plan",
            Self::Delegate => "delegate",
            Self::Ask => "ask",
            Self::Wait => "wait",
        }
    }

    /// Whether anything follows, and with it whether the decision has a text.
    pub(super) fn acts(self) -> bool {
        !matches!(self, Self::Observe | Self::Wait)
    }

    pub(super) fn proposes(self) -> bool {
        matches!(self, Self::Plan | Self::Delegate)
    }
}

/// What became of a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Ending {
    /// Nothing had to follow, or nothing has followed yet.
    None,
    Entered,
    Proposed,
    /// There were too many open proposals.
    ListFull,
    /// The switch went off or no longer fits its owner.
    Dropped,
    NotDelivered,
}

impl Ending {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Entered => "entered",
            Self::Proposed => "proposed",
            Self::ListFull => "list_full",
            Self::Dropped => "dropped",
            Self::NotDelivered => "not_delivered",
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Decided {
    pub(super) kind: Kind,
    /// Message, question or objective.
    pub(super) text: Option<String>,
    /// One short sentence, or a fixed code of the host for no usable answer.
    pub(super) reason: String,
    pub(super) not_before: Timestamp,
    /// There was no usable answer. Its text is never stored.
    pub(super) invalid: bool,
    /// None is unknown use, never zero.
    pub(super) tokens: Option<u64>,
    /// The complete inbox text. A retry must not write another one.
    pub(super) notice: Option<String>,
    pub(super) decided_at: Timestamp,
    /// ID of the stored proposal.
    pub(super) proposal: Option<String>,
    pub(super) ending: Ending,
}

impl Decided {
    fn valid(&self) -> bool {
        let text = |text: &Option<String>, limit: usize| {
            text.as_deref()
                .is_none_or(|text| !text.trim().is_empty() && text.len() <= limit)
        };
        text(&self.text, MAX_TEXT_BYTES)
            && text(&self.notice, MAX_NOTICE_BYTES)
            && text(&self.proposal, MAX_PROPOSAL_BYTES)
            && !self.reason.trim().is_empty()
            && self.reason.len() <= MAX_REASON_BYTES
            && self.text.is_some() == self.kind.acts()
            && self.notice.is_some() == self.kind.acts()
            && (self.proposal.is_none() || self.kind.proposes())
            && (!self.invalid || self.kind == Kind::Wait)
            && self.not_before >= self.decided_at
            && self.not_before.duration_since(self.decided_at) <= MAX_DISTANCE
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    /// Saved directly before the one request. After a crash nobody knows
    /// whether it was sent, so it is never asked again.
    Reserved,
    /// What follows has not happened yet.
    Decided(Decided),
    Done(Decided),
    Interrupted,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub(super) occurrence: ContentDigest,
    pub(super) watch: WorkId,
    pub(super) created: u64,
    pub(super) sequence: u64,
    pub(super) at: Timestamp,
    pub(super) stage: Stage,
}

impl Row {
    pub(super) fn unfinished(&self) -> bool {
        matches!(self.stage, Stage::Reserved | Stage::Decided(_))
    }

    /// Also a finished one.
    pub(super) fn decided(&self) -> Option<&Decided> {
        match &self.stage {
            Stage::Decided(decided) | Stage::Done(decided) => Some(decided),
            Stage::Reserved | Stage::Interrupted => None,
        }
    }

    fn proves_proposal(&self, now: Timestamp) -> bool {
        self.decided().is_some_and(|decided| {
            decided.proposal.is_some() && now.duration_since(decided.decided_at) < PROPOSAL_LIFE
        })
    }
}

/// One event of a watch that asks for a decision.
pub(super) struct Claim<'a> {
    pub(super) occurrence: ContentDigest,
    pub(super) watch: &'a WorkId,
    pub(super) created: u64,
    pub(super) sequence: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    version: u8,
    pub(super) revision: u64,
    pub(super) approval: Option<Approval>,
    day: Option<Day>,
    marks: Vec<Mark>,
    /// Oldest first.
    pub(super) rows: Vec<Row>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            approval: None,
            day: None,
            marks: Vec::new(),
            rows: Vec::new(),
        }
    }
}

impl Journal {
    fn valid(&self) -> bool {
        self.version == VERSION
            && self.approval.as_ref().is_none_or(Approval::valid)
            && self.day.as_ref().is_none_or(|day| day.count <= MAX_PER_DAY)
            && self.marks.len() <= MAX_WATCHES
            && self.marks.iter().enumerate().all(|(i, mark)| {
                !self.marks[..i]
                    .iter()
                    .any(|other| other.watch == mark.watch && other.created == mark.created)
            })
            && self.rows.len() <= MAX_ROWS
            && self.rows.iter().enumerate().all(|(i, row)| {
                row.decided().is_none_or(Decided::valid)
                    && !self.rows[..i]
                        .iter()
                        .any(|other| other.occurrence == row.occurrence)
            })
    }

    pub(super) fn mark(&self, watch: &WorkId, created: u64) -> Option<&Mark> {
        self.marks
            .iter()
            .find(|mark| &mark.watch == watch && mark.created == created)
    }

    pub(super) fn row(&self, occurrence: ContentDigest) -> Option<&Row> {
        self.rows.iter().find(|row| row.occurrence == occurrence)
    }

    /// Decisions of this day. A clock that was set back does not start a new
    /// day, so the stored later one still counts.
    pub(super) fn used(&self, today: Date) -> u8 {
        self.day
            .as_ref()
            .filter(|day| day.date >= today)
            .map_or(0, |day| day.count)
    }

    pub(super) fn unfinished(&self) -> bool {
        self.rows.iter().any(Row::unfinished)
    }

    /// Enter one occurrence with its mark and count. False means that it was
    /// already decided or that there is no room, and then nothing changed.
    /// `present` names every watch which still exists.
    pub(super) fn reserve(
        &mut self,
        claim: &Claim<'_>,
        present: &[(&WorkId, u64)],
        today: Date,
        now: Timestamp,
    ) -> bool {
        let used = self.used(today);
        let known = self
            .mark(claim.watch, claim.created)
            .is_some_and(|mark| claim.sequence <= mark.sequence || now < mark.not_before);
        if self
            .approval
            .as_ref()
            .is_none_or(|approval| used >= approval.per_day)
            || known
            || self.row(claim.occurrence).is_some()
            || !present.contains(&(claim.watch, claim.created))
            || present.len() > MAX_WATCHES
        {
            return false;
        }
        if self.rows.len() >= MAX_ROWS {
            // A row which proves an open proposal goes last.
            let Some(oldest) = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.unfinished())
                .min_by_key(|(index, row)| (row.proves_proposal(now), *index))
                .map(|(index, _)| index)
            else {
                return false;
            };
            self.rows.remove(oldest);
        }
        self.marks.retain(|mark| {
            present.contains(&(&mark.watch, mark.created))
                && (&mark.watch != claim.watch || mark.created != claim.created)
        });
        self.marks.push(Mark {
            watch: claim.watch.clone(),
            created: claim.created,
            sequence: claim.sequence,
            not_before: now + DISTANCE,
        });
        self.day = Some(Day {
            date: self.day.as_ref().map_or(today, |day| day.date.max(today)),
            count: used + 1,
        });
        self.rows.push(Row {
            occurrence: claim.occurrence,
            watch: claim.watch.clone(),
            created: claim.created,
            sequence: claim.sequence,
            at: now,
            stage: Stage::Reserved,
        });
        true
    }

    /// End every request without a known outcome. True means a change.
    pub(super) fn interrupt(&mut self) -> bool {
        let mut changed = false;
        for row in &mut self.rows {
            if row.stage == Stage::Reserved {
                row.stage = Stage::Interrupted;
                changed = true;
            }
        }
        changed
    }

    /// Store the answer of a reserved occurrence. False if it is not reserved.
    pub(super) fn decide(&mut self, occurrence: ContentDigest, decided: Decided) -> bool {
        let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.occurrence == occurrence && row.stage == Stage::Reserved)
        else {
            return false;
        };
        if let Some(mark) = self
            .marks
            .iter_mut()
            .find(|mark| mark.watch == row.watch && mark.created == row.created)
        {
            mark.not_before = mark.not_before.max(decided.not_before);
        }
        row.stage = if decided.kind.acts() {
            Stage::Decided(decided)
        } else {
            Stage::Done(decided)
        };
        true
    }

    /// Note the stored proposal before its notice.
    pub(super) fn propose(&mut self, occurrence: ContentDigest, id: String) -> bool {
        self.open(occurrence, |decided| {
            decided.proposal = Some(id);
            None
        })
    }

    pub(super) fn finish(&mut self, occurrence: ContentDigest, ending: Ending) -> bool {
        self.open(occurrence, |_| Some(ending))
    }

    fn open(
        &mut self,
        occurrence: ContentDigest,
        change: impl FnOnce(&mut Decided) -> Option<Ending>,
    ) -> bool {
        let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.occurrence == occurrence)
        else {
            return false;
        };
        let Stage::Decided(decided) = &mut row.stage else {
            return false;
        };
        if let Some(ending) = change(decided) {
            decided.ending = ending;
            row.stage = Stage::Done(decided.clone());
        }
        true
    }

    /// Give up what has not followed yet. A proposal already stands in its
    /// list, and only its notice is dropped. True means a change.
    pub(super) fn drop_effects(&mut self) -> bool {
        let mut changed = false;
        for row in &mut self.rows {
            if let Stage::Decided(decided) = &mut row.stage {
                decided.ending = if decided.proposal.is_some() {
                    Ending::Proposed
                } else {
                    Ending::Dropped
                };
                row.stage = Stage::Done(decided.clone());
                changed = true;
            }
        }
        changed
    }
}

/// Excludes every other pass of this instance. None means another one runs.
pub(super) fn driver(instance: &File) -> Result<Option<File>, HostError> {
    require_private(instance)?;
    let lock = lock_file(instance, DRIVER)?;
    match lock.try_lock() {
        Ok(()) if held(instance, DRIVER, &lock)? => Ok(Some(lock)),
        Ok(()) => Err(unavailable()),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Holds the lock for one change.
pub(super) struct Writer<'a> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
}

impl<'a> Writer<'a> {
    /// Another holder only delays this for a moment, then it is `Busy`.
    pub(super) fn begin(
        instance: &'a File,
        key: &'a AssistantInstanceKey,
    ) -> Result<Self, HostError> {
        require_private(instance)?;
        let lock = lock_file(instance, LOCK)?;
        for attempt in 1.. {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempt < LOCK_TRIES => {
                    std::thread::sleep(LOCK_POLL);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(HostError::Busy(
                        "Die Entscheidungen werden gerade geändert.".into(),
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        if !held(instance, LOCK, &lock)? {
            return Err(unavailable());
        }
        Ok(Self {
            instance,
            key,
            lock,
        })
    }

    pub(super) fn read(&self) -> Result<Journal, HostError> {
        read(self.instance, self.key)
    }

    /// `authorized` is checked again directly before the file is replaced.
    /// After an uncertain write the caller must not send or deliver anything
    /// that depends on it.
    pub(super) fn save(
        &self,
        journal: &mut Journal,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        journal.revision = journal.revision.checked_add(1).ok_or_else(unavailable)?;
        if !journal.valid() {
            return Err(unavailable());
        }
        let clear = Zeroizing::new(serde_json::to_vec(&*journal).map_err(|_| unavailable())?);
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
                if !held(self.instance, LOCK, &self.lock)? || !authorized() {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Der Speicherstatus der Entscheidungen ist unklar. Prüfe den Stand erneut.".into(),
            )),
        }
    }
}

fn unavailable() -> HostError {
    HostError::Storage("Die Entscheidungen des Assistenten sind nicht verfügbar.".into())
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.wake-decisions/v1", FILE, key))
        .map_err(|_| unavailable())
}

fn lock_file(instance: &File, name: &str) -> Result<File, HostError> {
    let path = Path::new(name);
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
    Ok(lock)
}

fn held(instance: &File, name: &str, lock: &File) -> std::io::Result<bool> {
    Ok(lock.metadata()?.nlink() == 1 && same_file_at(instance.as_fd(), Path::new(name), lock)?)
}

/// Whether the switch was ever used here. Opens nothing.
pub(super) fn exists(instance: &File) -> Result<bool, HostError> {
    require_private(instance)?;
    Ok(entry_type_at(instance.as_fd(), Path::new(FILE))?.is_some())
}

/// Without a file the switch is off and nothing was decided.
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

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use jiff::tz::TimeZone;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn private() -> TestResult<(tempfile::TempDir, File, AssistantInstanceKey)> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let dir = File::open(root.path())?;
        let key = serde_json::from_value(serde_json::json!({
            "scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1_u8; 32],
                "tenant": "tenant", "user_id": "user"},
            "instance_id": "assistant",
        }))?;
        Ok((root, dir, key))
    }

    fn at(hours: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_hours(hours)
    }

    fn approval(per_day: u8) -> TestResult<Approval> {
        Ok(Approval {
            device: DeviceId::try_from_str("phone")?,
            owner: ContentDigest::of(b"owner"),
            destination: ContentDigest::of(b"route"),
            zone: "UTC".into(),
            quiet_from: Time::new(22, 0, 0, 0)?,
            quiet_until: Time::new(8, 0, 0, 0)?,
            per_day,
            at: at(0),
            granted: false,
        })
    }

    fn switched(per_day: u8) -> TestResult<Journal> {
        Ok(Journal {
            approval: Some(approval(per_day)?),
            ..Journal::default()
        })
    }

    fn name(sequence: u64) -> ContentDigest {
        ContentDigest::of(&sequence.to_be_bytes())
    }

    /// Reserve one event of the only watch at this hour.
    fn reserve(journal: &mut Journal, sequence: u64, hour: i64) -> TestResult<bool> {
        let watch = WorkId::try_from_str("one")?;
        let claim = Claim {
            occurrence: name(sequence),
            watch: &watch,
            created: 1,
            sequence,
        };
        let today = at(hour).to_zoned(TimeZone::UTC).date();
        Ok(journal.reserve(&claim, &[(&watch, 1)], today, at(hour)))
    }

    fn decided(kind: Kind, hour: i64) -> Decided {
        let text = kind.acts().then(|| "Text".to_owned());
        Decided {
            kind,
            notice: text.clone(),
            text,
            reason: "Reason".into(),
            not_before: at(hour) + DISTANCE,
            invalid: false,
            tokens: None,
            decided_at: at(hour),
            proposal: None,
            ending: Ending::None,
        }
    }

    fn save(dir: &File, key: &AssistantInstanceKey, journal: &mut Journal) -> TestResult {
        Writer::begin(dir, key)?.save(journal, || true)?;
        Ok(())
    }

    #[test]
    fn a_missing_file_is_off_and_reading_creates_nothing() -> TestResult {
        let (root, dir, key) = private()?;
        let journal = read(&dir, &key)?;
        assert!(journal.approval.is_none() && !journal.unfinished());
        assert!(!exists(&dir)?);
        assert_eq!(fs::read_dir(root.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_damaged_file_is_an_error_and_never_an_empty_journal() -> TestResult {
        let (root, dir, key) = private()?;
        save(&dir, &key, &mut switched(4)?)?;
        assert!(read(&dir, &key)?.approval.is_some());
        fs::write(root.path().join(FILE), b"broken")?;
        assert!(read(&dir, &key).is_err());
        assert!(Writer::begin(&dir, &key)?.read().is_err());
        Ok(())
    }

    #[test]
    fn an_approval_from_before_device_grants_keeps_its_form() -> TestResult {
        let mut approval = approval(4)?;
        let stored = serde_json::to_value(&approval)?;
        assert!(stored.get("granted").is_none());
        assert!(serde_json::from_value::<Approval>(stored)? == approval);
        approval.granted = true;
        let stored = serde_json::to_value(&approval)?;
        assert_eq!(stored["granted"], true);
        assert!(serde_json::from_value::<Approval>(stored)?.granted);
        Ok(())
    }

    #[test]
    fn a_refused_write_changes_nothing() -> TestResult {
        let (_root, dir, key) = private()?;
        let writer = Writer::begin(&dir, &key)?;
        assert!(writer.save(&mut switched(4)?, || false).is_err());
        assert!(!exists(&dir)?);
        Ok(())
    }

    #[test]
    fn an_occurrence_is_never_reserved_twice() -> TestResult {
        let mut journal = switched(MAX_PER_DAY)?;
        assert!(reserve(&mut journal, 5, 1)?);
        assert!(!reserve(&mut journal, 5, 100)?);
        assert!(journal.interrupt());
        // Neither without its row nor after the switch was off.
        journal.rows.clear();
        assert!(!reserve(&mut journal, 5, 100)?);
        let approval = journal.approval.take();
        assert!(!reserve(&mut journal, 6, 100)?);
        journal.approval = approval;
        for old in [4, 5] {
            assert!(!reserve(&mut journal, old, 100)?);
        }
        assert!(reserve(&mut journal, 6, 100)?);
        Ok(())
    }

    #[test]
    fn a_watch_created_again_starts_anew_and_a_removed_one_leaves_no_mark() -> TestResult {
        let mut journal = switched(4)?;
        assert!(reserve(&mut journal, 5, 1)?);
        let watch = WorkId::try_from_str("one")?;
        let claim = Claim {
            occurrence: ContentDigest::of(b"again"),
            watch: &watch,
            created: 2,
            sequence: 1,
        };
        let today = at(1).to_zoned(TimeZone::UTC).date();
        assert!(!journal.reserve(&claim, &[], today, at(1)));
        assert!(journal.reserve(&claim, &[(&watch, 2)], today, at(1)));
        assert!(journal.mark(&watch, 1).is_none());
        assert!(journal.mark(&watch, 2).is_some());
        Ok(())
    }

    #[test]
    fn a_request_without_an_outcome_ends_after_a_restart() -> TestResult {
        let (_root, dir, key) = private()?;
        let mut journal = switched(4)?;
        assert!(reserve(&mut journal, 1, 1)?);
        save(&dir, &key, &mut journal)?;
        let mut restarted = read(&dir, &key)?;
        assert!(restarted.unfinished() && restarted.interrupt());
        assert!(!restarted.unfinished() && !restarted.interrupt());
        assert!(!restarted.decide(name(1), decided(Kind::Answer, 1)));
        assert!(!reserve(&mut restarted, 1, 50)?);
        Ok(())
    }

    #[test]
    fn the_daily_limit_holds_with_a_clock_that_was_set_back() -> TestResult {
        let mut journal = switched(2)?;
        assert!(reserve(&mut journal, 1, 48)?);
        assert!(reserve(&mut journal, 2, 49)?);
        assert!(!reserve(&mut journal, 3, 50)?);
        let yesterday = at(26).to_zoned(TimeZone::UTC).date();
        assert_eq!(journal.used(yesterday), 2);
        journal.marks.clear();
        assert!(!reserve(&mut journal, 3, 26)?);
        // The next day counts again, and the switch itself has no end.
        assert!(reserve(&mut journal, 3, 72)?);
        assert_eq!(journal.used(at(72).to_zoned(TimeZone::UTC).date()), 1);
        assert!(reserve(&mut journal, 4, 24 * 400)?);
        Ok(())
    }

    #[test]
    fn a_full_journal_drops_the_oldest_finished_row_only() -> TestResult {
        let mut journal = switched(MAX_PER_DAY)?;
        let mut sequence = 0;
        while journal.rows.len() < MAX_ROWS {
            sequence += 1;
            let hour = i64::try_from(sequence)? * 2;
            assert!(reserve(&mut journal, sequence, hour)?);
            // The first two stay open, the third one proves a proposal.
            let kind = if sequence <= 3 {
                Kind::Plan
            } else {
                Kind::Wait
            };
            assert!(journal.decide(name(sequence), decided(kind, hour)));
            if sequence == 3 {
                assert!(journal.propose(name(3), "proposal".into()));
                assert!(journal.finish(name(3), Ending::Proposed));
            }
        }
        assert!(journal.valid());
        let hour = i64::try_from(sequence)? * 2 + 2;
        assert!(reserve(&mut journal, sequence + 1, hour)?);
        assert_eq!(journal.rows.len(), MAX_ROWS);
        assert!((1..=3).all(|kept| journal.row(name(kept)).is_some()));
        assert!(journal.row(name(4)).is_none());

        for row in &mut journal.rows {
            row.stage = Stage::Reserved;
        }
        assert!(!reserve(&mut journal, sequence + 2, hour + 2)?);
        Ok(())
    }

    #[test]
    fn switching_off_drops_only_what_has_not_followed() -> TestResult {
        let mut journal = switched(4)?;
        assert!(reserve(&mut journal, 1, 1)?);
        assert!(journal.decide(name(1), decided(Kind::Answer, 1)));
        assert!(reserve(&mut journal, 2, 2)?);
        assert!(journal.decide(name(2), decided(Kind::Delegate, 2)));
        assert!(journal.propose(name(2), "proposal".into()));
        assert!(reserve(&mut journal, 3, 3)?);
        assert!(journal.decide(name(3), decided(Kind::Observe, 3)));
        assert!(journal.drop_effects() && !journal.unfinished());
        let endings: Vec<_> = journal
            .rows
            .iter()
            .filter_map(|row| Some(row.decided()?.ending))
            .collect();
        assert_eq!(endings, [Ending::Dropped, Ending::Proposed, Ending::None]);
        assert!(!journal.drop_effects());
        Ok(())
    }

    #[test]
    fn values_outside_their_bounds_are_never_stored() -> TestResult {
        let (_root, dir, key) = private()?;
        let mut limit = switched(MAX_PER_DAY + 1)?;
        assert!(save(&dir, &key, &mut limit).is_err());
        let mut window = switched(4)?;
        if let Some(approval) = &mut window.approval {
            approval.quiet_until = approval.quiet_from;
        }
        assert!(save(&dir, &key, &mut window).is_err());
        let mut long = decided(Kind::Answer, 1);
        long.text = Some("z".repeat(MAX_TEXT_BYTES + 1));
        let mut late = decided(Kind::Wait, 1);
        late.not_before = late.decided_at + MAX_DISTANCE + DISTANCE;
        let mut silent = decided(Kind::Answer, 1);
        silent.notice = None;
        for wrong in [long, late, silent] {
            let mut journal = switched(4)?;
            assert!(reserve(&mut journal, 1, 1)?);
            assert!(journal.decide(name(1), wrong));
            assert!(save(&dir, &key, &mut journal).is_err());
        }
        assert!(!exists(&dir)?);
        Ok(())
    }

    #[test]
    fn one_pass_excludes_every_other() -> TestResult {
        let (_root, dir, _) = private()?;
        let first = driver(&dir)?;
        assert!(first.is_some() && driver(&dir)?.is_none());
        drop(first);
        assert!(driver(&dir)?.is_some());
        Ok(())
    }
}
