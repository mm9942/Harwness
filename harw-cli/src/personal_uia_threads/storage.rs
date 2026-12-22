//! One sealed file next to the other private state of one instance. Reading
//! creates neither the file nor its lock, and a damaged file is an error,
//! never an empty list: it would hide conversations.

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
use harw_protocol::uia::{AssistantInstanceKey, AssistantThreadId, is_safe_display_name};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::unavailable;
use crate::personal_uia_memory::custody;

const VERSION: u8 = 1;
const PURPOSE: &str = "threads";
pub(super) const FILE: &str = "threads-v1.sealed";
const LOCK: &str = ".threads.lock";
/// The largest valid list needs less than 48 KiB.
const MAX_PLAINTEXT: usize = 64 * 1024;
const MAX_CIPHERTEXT: u64 = 512 * 1024;
/// Archived ones count, because their messages stay.
pub(super) const MAX_NAMED: usize = 64;
/// Enough for every request which one device can still repeat.
pub(super) const MAX_MARKS: usize = 32;
const MAX_SELECTED: usize = 64;
const ID_PREFIX: &str = "thread-";
const ID_BYTES: usize = 16;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub(super) id: AssistantThreadId,
    pub(super) name: String,
    pub(super) revision: u64,
    pub(super) archived: bool,
    pub(super) created_at: Timestamp,
}

/// The stored outcome of one confirmed request.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mark {
    pub(super) id: ContentDigest,
    pub(super) content: ContentDigest,
    pub(super) thread: AssistantThreadId,
}

/// The conversation that one device opened last. It is no grant.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    device: ContentDigest,
    thread: AssistantThreadId,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Threads {
    version: u8,
    /// Zero only for the empty list, which is never stored. A selection does
    /// not raise it.
    pub(super) revision: u64,
    /// In the order of their creation.
    pub(super) rows: Vec<Row>,
    marks: Vec<Mark>,
    selected: Vec<Selection>,
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            rows: Vec::new(),
            marks: Vec::new(),
            selected: Vec::new(),
        }
    }
}

/// A new thread ID. It names nothing of the owner or of the conversation.
pub(super) fn new_id() -> Result<AssistantThreadId, HostError> {
    let mut random = [0; ID_BYTES];
    getrandom::fill(&mut random).map_err(|_| unavailable())?;
    let mut id = String::from(ID_PREFIX);
    for byte in random {
        id.push_str(&format!("{byte:02x}"));
    }
    AssistantThreadId::parse(&id).map_err(|_| unavailable())
}

fn generated(id: &AssistantThreadId) -> bool {
    id.as_str().strip_prefix(ID_PREFIX).is_some_and(|random| {
        random.len() == 2 * ID_BYTES
            && random
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl Threads {
    fn valid(&self) -> bool {
        self.version == VERSION
            && self.revision > 0
            && self.rows.len() <= MAX_NAMED
            && self.rows.iter().enumerate().all(|(i, row)| {
                generated(&row.id)
                    && is_safe_display_name(&row.name)
                    && (1..=self.revision).contains(&row.revision)
                    && !self.rows[..i].iter().any(|other| other.id == row.id)
            })
            && self.marks.len() <= MAX_MARKS
            && self.marks.iter().enumerate().all(|(i, mark)| {
                self.row(mark.thread.as_str()).is_some()
                    && !self.marks[..i].iter().any(|other| other.id == mark.id)
            })
            && self.selected.len() <= MAX_SELECTED
            && self.selected.iter().enumerate().all(|(i, selection)| {
                self.row(selection.thread.as_str()).is_some()
                    && !self.selected[..i]
                        .iter()
                        .any(|other| other.device == selection.device)
            })
    }

    pub(super) fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.id.as_str() == id)
    }

    pub(super) fn committed(&self, id: ContentDigest) -> Option<&Mark> {
        self.marks.iter().find(|mark| mark.id == id)
    }

    /// The successor of this list with exactly this row new or replaced. The
    /// oldest marks are dropped.
    pub(super) fn commit(mut self, row: Row, mark: Mark) -> Result<Self, HostError> {
        self.revision = self.revision.checked_add(1).ok_or_else(unavailable)?;
        match self.rows.iter_mut().find(|stored| stored.id == row.id) {
            Some(stored) => *stored = row,
            None => self.rows.push(row),
        }
        self.marks.push(mark);
        let surplus = self.marks.len().saturating_sub(MAX_MARKS);
        self.marks.drain(..surplus);
        Ok(self)
    }

    /// None is the canonical conversation, also when the selected thread was
    /// archived since.
    pub(super) fn active(&self, device: ContentDigest) -> Option<&AssistantThreadId> {
        self.selection(device)
            .filter(|thread| self.row(thread.as_str()).is_some_and(|row| !row.archived))
    }

    pub(super) fn selection(&self, device: ContentDigest) -> Option<&AssistantThreadId> {
        self.selected
            .iter()
            .find(|selection| selection.device == device)
            .map(|selection| &selection.thread)
    }

    /// The oldest selection of another device is dropped. That device then
    /// starts in the canonical conversation.
    pub(super) fn select(
        mut self,
        device: ContentDigest,
        thread: Option<&AssistantThreadId>,
    ) -> Self {
        self.selected.retain(|selection| selection.device != device);
        self.selected.extend(thread.map(|thread| Selection {
            device,
            thread: thread.clone(),
        }));
        let surplus = self.selected.len().saturating_sub(MAX_SELECTED);
        self.selected.drain(..surplus);
        self
    }
}

/// The exclusive right to replace the list of one instance.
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
                        "Die Gesprächsliste wird gerade geändert.".into(),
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

    pub(super) fn read(&self) -> Result<Threads, HostError> {
        read(self.instance, self.key)
    }

    /// `authorized` is checked again directly before the file is replaced.
    /// After an uncertain write the caller must not repeat it.
    pub(super) fn save(
        &self,
        threads: &Threads,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !threads.valid() {
            return Err(unavailable());
        }
        let clear = Zeroizing::new(serde_json::to_vec(threads).map_err(|_| unavailable())?);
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
                "Der Speicherstatus der Gesprächsliste ist unklar. Prüfe den Stand erneut.".into(),
            )),
        }
    }
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.threads/v1", FILE, key)).map_err(|_| unavailable())
}

/// Without a file there is only the canonical conversation.
pub(super) fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Threads, HostError> {
    require_private(instance)?;
    let path = Path::new(FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(Threads::default()),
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
    let threads: Threads = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    threads.valid().then_some(threads).ok_or_else(unavailable)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}
