//! Private directory of transfers and of receipts of started commands.
//!
//! ```text
//! lock                    held by the one process that may write
//! j-<job>/job             what the job is to do
//! j-<job>/states          one byte for the job, each folder and each file
//! j-<job>/f-<index>/file  ids, key and phase of a file under way
//! j-<job>/f-<index>/parts one byte per part
//! j-<job>/f-<index>/data  sealed parts, each at its fixed place
//! r-<request>             receipt of one command
//! ```
//!
//! A copy of the directory shows sizes, counts, kinds, phases and times. Names,
//! paths, places, hosts, revisions, digests and keys are wrapped with
//! [`KeyWrap`]. What cannot be read is reported and never guessed.
//!
//! The order of writing makes a kill harmless: a record is written last when
//! something is created and deleted first when it is removed, and a part is
//! marked only after its bytes are synced.
//!
//! Every function here blocks.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_owned_directory, ensure_private_regular,
    open_dir_nofollow, open_nofollow, write_atomic,
};
use harw_protocol::cloud_files_v2::{FileOrigin, PART_SIZES, part_count, part_len};
use harw_protocol::operator_command::Receipt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::lock;
use crate::transfer::{CopyFile, DownloadFile, FailReason, TransferKind, UploadFile};

/// Untouched transfers and receipts are removed after this time. The journal of
/// the host remembers longer, so an old change is never asked for too late.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// What sealing adds to each part: nonce and tag.
pub(crate) const SEALED_EXTRA: u32 = 40;

const VERSION: u32 = 1;
const RECORD_MAGIC: &[u8; 4] = b"HFSR";
const MARKS_MAGIC: &[u8; 4] = b"HFSM";

const LOCK: &str = "lock";
const JOB: &str = "job";
const STATES: &str = "states";
const FILE: &str = "file";
const PARTS: &str = "parts";
const DATA: &str = "data";

/// Files of one job, and folders of one job.
pub(crate) const MAX_ENTRIES: usize = 10_000;
const MAX_JOBS: usize = 1000;
const MAX_COMMANDS: usize = 1000;
const MAX_PLAN_BYTES: usize = 16 * 1024 * 1024;
const MAX_SMALL_BYTES: usize = 128 * 1024;
/// For the header and what wrapping adds.
const RECORD_EXTRA: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WrapError {
    /// Usable again after the device was unlocked.
    #[error("the wrapping key is locked")]
    Locked,
    /// The key no longer exists. What it wrapped is lost.
    #[error("the wrapping key is lost")]
    Lost,
    #[error("wrapping failed")]
    Failed,
}

/// Encrypts small records with a key that the platform protects. The result
/// must be authenticated. Both functions may block.
pub trait KeyWrap: Send + Sync + 'static {
    fn wrap(&self, clear: &[u8]) -> Result<Vec<u8>, WrapError>;
    fn unwrap(&self, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, WrapError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("transfer store: {0}")]
    Io(io::ErrorKind),
    #[error("no space left for transfers")]
    NoSpace,
    #[error("a transfer record is damaged")]
    Damaged,
    #[error("a transfer record was written by a newer version")]
    Newer,
    #[error("another process uses the transfer store")]
    ReadOnly,
    #[error("the record already exists")]
    Exists,
    #[error("too many or too large transfers")]
    TooMany,
    #[error(transparent)]
    Wrap(#[from] WrapError),
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::NoSpace,
            kind => Self::Io(kind),
        }
    }
}

/// A started command, stored before it is sent.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRecord {
    pub host: String,
    pub receipt: Receipt,
    pub profile: String,
    pub folder: String,
    pub started_ms: u64,
}

pub enum StoredCommand {
    Readable(CommandRecord),
    /// The command may have run; its record cannot be read now.
    Unreadable {
        request_id: String,
        error: StoreError,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandHeader {
    version: u32,
    started_ms: u64,
}

/// Read before anything else of a header.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobHeader {
    version: u32,
    pub(crate) kind: TransferKind,
    pub(crate) files: u32,
    pub(crate) folders: u32,
    /// Absent if the size of a file is not known.
    pub(crate) bytes: Option<u64>,
    pub(crate) created_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PlanFolder {
    Local {
        place: String,
    },
    Remote {
        change_id: String,
        target: FileOrigin,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlanFile {
    Download(DownloadFile),
    Upload(UploadFile),
    Copy(CopyFile),
}

/// The wrapped part of a job.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobPlan {
    pub(crate) job: String,
    pub(crate) name: String,
    /// Source of a download or copy, target of an upload.
    pub(crate) host: String,
    /// Target of a copy.
    pub(crate) to: Option<String>,
    pub(crate) folders: Vec<PlanFolder>,
    pub(crate) files: Vec<PlanFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// An upload is being sealed. It cannot be continued.
    Staging,
    /// Nothing was accepted by a host yet.
    Ready,
    /// Parts are on their way.
    Moving,
    /// Download: the destination may hold a part of the file. Otherwise: the
    /// target host may have been told to publish the file.
    Saving,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileHeader {
    version: u32,
    phase: Phase,
    /// Absent until the host has stated it.
    size: Option<u64>,
    part_size: u32,
}

/// The wrapped part of a file under way.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileSecret {
    pub(crate) job: String,
    pub(crate) index: u32,
    pub(crate) transfer_id: String,
    /// Transfer id on the target of a copy.
    pub(crate) upload_id: Option<String>,
    pub(crate) change_id: Option<String>,
    pub(crate) key: [u8; 32],
    /// Of the source, or a random snapshot id of an upload.
    pub(crate) revision: String,
    /// The name that was chosen on the target host.
    pub(crate) target: Option<FileOrigin>,
    pub(crate) digest: Option<[u8; 32]>,
}

impl Drop for FileSecret {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[derive(Clone)]
pub(crate) struct FileRecord {
    pub(crate) phase: Phase,
    pub(crate) size: Option<u64>,
    pub(crate) part_size: u32,
    pub(crate) secret: FileSecret,
}

/// What a file under way shows without its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileProgress {
    pub(crate) phase: Phase,
    pub(crate) size: Option<u64>,
    pub(crate) done: Option<u64>,
}

/// One job as found on disk. Each piece may be unreadable by itself.
pub(crate) struct StoredJob {
    pub(crate) id: String,
    pub(crate) header: Result<JobHeader, StoreError>,
    pub(crate) plan: Result<JobPlan, StoreError>,
    pub(crate) marks: Result<Marks, StoreError>,
}

hide_content!(
    CommandRecord,
    StoredCommand,
    PlanFolder,
    PlanFile,
    JobPlan,
    FileSecret,
    FileRecord,
    StoredJob,
    TransferStore,
);

impl JobHeader {
    pub(crate) fn new(
        kind: TransferKind,
        plan: &JobPlan,
        bytes: Option<u64>,
        created_ms: u64,
    ) -> Result<Self, StoreError> {
        let count = |len: usize| u32::try_from(len).map_err(|_| StoreError::TooMany);
        Ok(Self {
            version: VERSION,
            kind,
            files: count(plan.files.len())?,
            folders: count(plan.folders.len())?,
            bytes,
            created_ms,
        })
    }

    fn fits(&self, plan: &JobPlan) -> bool {
        plan.files.len() == index(self.files)
            && plan.folders.len() == index(self.folders)
            && (self.kind == TransferKind::Copy) == plan.to.is_some()
            && plan.files.iter().all(|file| {
                matches!(
                    (self.kind, file),
                    (TransferKind::Download, PlanFile::Download(_))
                        | (TransferKind::Upload, PlanFile::Upload(_))
                        | (TransferKind::Copy, PlanFile::Copy(_))
                )
            })
    }
}

impl FileRecord {
    fn is_valid(&self) -> bool {
        PART_SIZES.contains(&self.part_size)
            && self
                .size
                .is_none_or(|size| part_count(size, self.part_size).is_some())
    }
}

/// `u32` always fits on the supported platforms; a failure reads as absent.
pub(crate) fn index(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Random id of a job, transfer, change or snapshot: 32 hex digits.
pub(crate) fn new_id() -> Result<String, StoreError> {
    use std::fmt::Write as _;
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Io(io::ErrorKind::Other))?;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

fn is_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A file that must exist beside its record.
fn required<T>(result: io::Result<T>) -> Result<T, StoreError> {
    result.map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => StoreError::Damaged,
        _ => error.into(),
    })
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match File::from(open_dir_nofollow(path)?).sync_all() {
        // Some file systems cannot sync a directory.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        result => result,
    }
}

fn make_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Deletes the record durably before the rest of its directory.
fn remove_recorded(dir: &Path, record: &str) -> Result<(), StoreError> {
    if !dir.try_exists()? {
        return Ok(());
    }
    remove_file(&dir.join(record))?;
    sync_dir(dir)?;
    remove_tree(dir)?;
    Ok(())
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        // Every name of this store is plain text.
        if let Ok(name) = entry?.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// Newest change of any file below `path`, or of `path` itself.
fn newest_change(path: &Path) -> io::Result<SystemTime> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return metadata.modified();
    }
    let mut newest = None;
    for entry in fs::read_dir(path)? {
        let changed = newest_change(&entry?.path())?;
        if newest.is_none_or(|newest| changed > newest) {
            newest = Some(changed);
        }
    }
    match newest {
        Some(newest) => Ok(newest),
        None => metadata.modified(),
    }
}

/// A time in the future does not count as old.
fn expired(path: &Path, now: SystemTime) -> bool {
    newest_change(path)
        .ok()
        .and_then(|changed| now.duration_since(changed).ok())
        .is_some_and(|age| age > KEEP)
}

fn read_private(path: &Path, limit: usize) -> Result<Vec<u8>, StoreError> {
    let file = open_nofollow(path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(StoreError::Damaged);
    }
    Ok(bytes)
}

/// Returns the header and the wrapped part of
/// `magic | header_len: u32 BE | header | wrapped`.
fn read_record<H: DeserializeOwned>(path: &Path, limit: usize) -> Result<(H, Vec<u8>), StoreError> {
    let bytes = read_private(path, limit + RECORD_EXTRA)?;
    let (header_len, rest) = bytes
        .strip_prefix(RECORD_MAGIC)
        .and_then(|rest| rest.split_first_chunk::<4>())
        .ok_or(StoreError::Damaged)?;
    let (header, wrapped) = rest
        .split_at_checked(index(u32::from_be_bytes(*header_len)))
        .ok_or(StoreError::Damaged)?;
    // A newer version may have other fields, so the version is read alone.
    let Version { version } = serde_json::from_slice(header).map_err(|_| StoreError::Damaged)?;
    if version > VERSION {
        return Err(StoreError::Newer);
    }
    if version != VERSION {
        return Err(StoreError::Damaged);
    }
    let header = serde_json::from_slice(header).map_err(|_| StoreError::Damaged)?;
    Ok((header, wrapped.to_vec()))
}

/// Values of [`Marks`] for a job.
pub(crate) mod state {
    pub(crate) const ACTIVE: u8 = 0;
    pub(crate) const PAUSED: u8 = 1;
    pub(crate) const CANCELLED: u8 = 2;

    pub(crate) const OPEN: u8 = 0;
    pub(crate) const DONE: u8 = 1;
    pub(crate) const SKIPPED: u8 = 2;
    /// Only for a folder: the host may have been asked to create it, and its
    /// answer is not known yet.
    pub(crate) const SENT: u8 = 3;
    /// The code of the reason is added.
    pub(crate) const FAILED: u8 = 16;
}

fn known_state(position: usize, value: u8) -> bool {
    match (position, value) {
        (0, state::ACTIVE | state::PAUSED | state::CANCELLED)
        | (1.., state::OPEN | state::DONE | state::SKIPPED | state::SENT) => true,
        (0, _) => false,
        (1.., _) => value
            .checked_sub(state::FAILED)
            .and_then(FailReason::from_code)
            .is_some(),
    }
}

/// Whether nothing of a file is needed any more.
pub(crate) fn is_over(value: u8) -> bool {
    match value {
        state::OPEN | state::SENT => false,
        state::DONE | state::SKIPPED => true,
        _ => value
            .checked_sub(state::FAILED)
            .and_then(FailReason::from_code)
            .is_some_and(|reason| !reason.can_resume()),
    }
}

fn known_part(_: usize, value: u8) -> bool {
    value <= 1
}

/// `magic | count: u32 BE | one byte per item`, changed in place.
pub(crate) struct Marks {
    file: File,
    values: Vec<u8>,
}

impl Marks {
    const HEAD: usize = MARKS_MAGIC.len() + 4;

    fn create(path: &Path, count: usize) -> Result<Self, StoreError> {
        let stated = u32::try_from(count).map_err(|_| StoreError::TooMany)?;
        let mut bytes = MARKS_MAGIC.to_vec();
        bytes.extend_from_slice(&stated.to_be_bytes());
        bytes.resize(Self::HEAD + count, 0);
        write_atomic(path, &bytes, AtomicWriteOptions::private())?;
        Self::open(path, count, true, known_part)
    }

    fn open(
        path: &Path,
        count: usize,
        writable: bool,
        known: fn(usize, u8) -> bool,
    ) -> Result<Self, StoreError> {
        let mode = if writable {
            OpenMode::read_write()
        } else {
            OpenMode::read_only()
        };
        let file = required(open_nofollow(path, mode))?;
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file)
            .take((Self::HEAD + count) as u64 + 1)
            .read_to_end(&mut bytes)?;
        let (stated, values) = bytes
            .strip_prefix(MARKS_MAGIC)
            .and_then(|rest| rest.split_first_chunk::<4>())
            .ok_or(StoreError::Damaged)?;
        if index(u32::from_be_bytes(*stated)) != count
            || values.len() != count
            || !values
                .iter()
                .enumerate()
                .all(|(position, value)| known(position, *value))
        {
            return Err(StoreError::Damaged);
        }
        Ok(Self {
            values: values.to_vec(),
            file,
        })
    }

    pub(crate) fn values(&self) -> &[u8] {
        &self.values
    }

    /// Durable when this returns.
    pub(crate) fn set(&mut self, marks: &[(usize, u8)]) -> Result<(), StoreError> {
        self.write(marks)?;
        self.file.sync_data()?;
        self.remember(marks);
        Ok(())
    }

    /// For a value that is only displayed and may be lost.
    fn note(&mut self, marks: &[(usize, u8)]) -> Result<(), StoreError> {
        self.write(marks)?;
        self.remember(marks);
        Ok(())
    }

    fn write(&self, marks: &[(usize, u8)]) -> Result<(), StoreError> {
        if marks
            .iter()
            .any(|(position, _)| *position >= self.values.len())
        {
            return Err(StoreError::Damaged);
        }
        for (position, value) in marks {
            self.file
                .write_all_at(&[*value], (Self::HEAD + position) as u64)?;
        }
        Ok(())
    }

    fn remember(&mut self, marks: &[(usize, u8)]) {
        for (position, value) in marks {
            if let Some(current) = self.values.get_mut(*position) {
                *current = *value;
            }
        }
    }
}

/// The parts of one file under way.
pub(crate) struct Parts {
    /// Absent for a copy, whose parts never touch this disk.
    data: Option<File>,
    marks: Mutex<Marks>,
    size: u64,
    part_size: u32,
}

impl Parts {
    /// Place and length of a sealed part.
    fn slot(&self, part: u32) -> Result<(u64, usize), StoreError> {
        let len = part_len(self.size, self.part_size, part).ok_or(StoreError::Damaged)?;
        let step = u64::from(self.part_size) + u64::from(SEALED_EXTRA);
        Ok((u64::from(part) * step, index(len + SEALED_EXTRA)))
    }

    /// Write sealed parts and sync them. [`Self::mark`] follows as a step of
    /// its own.
    pub(crate) fn write<'a>(
        &self,
        parts: impl IntoIterator<Item = (u32, &'a [u8])>,
    ) -> Result<(), StoreError> {
        for (part, sealed) in parts {
            self.put(part, sealed)?;
        }
        self.sync()
    }

    /// Write one part without syncing it.
    pub(crate) fn put(&self, part: u32, sealed: &[u8]) -> Result<(), StoreError> {
        let (at, len) = self.slot(part)?;
        if sealed.len() != len {
            return Err(StoreError::Damaged);
        }
        let data = self.data.as_ref().ok_or(StoreError::Damaged)?;
        data.write_all_at(sealed, at)?;
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<(), StoreError> {
        let data = self.data.as_ref().ok_or(StoreError::Damaged)?;
        data.sync_data()?;
        Ok(())
    }

    /// Only for parts whose [`Self::write`] has returned.
    pub(crate) fn mark(&self, parts: &[u32]) -> Result<(), StoreError> {
        lock(&self.marks).set(&marked(parts, 1))
    }

    pub(crate) fn unmark(&self, parts: &[u32]) -> Result<(), StoreError> {
        lock(&self.marks).set(&marked(parts, 0))
    }

    /// What the receiving host has. Only displayed: the host states again what
    /// it misses.
    pub(crate) fn note(&self, part: u32) -> Result<(), StoreError> {
        lock(&self.marks).note(&marked(&[part], 1))
    }

    /// Take over what the receiving host misses. Returns the bytes it has.
    pub(crate) fn note_missing(&self, missing: &HashSet<u32>) -> Result<u64, StoreError> {
        let mut marks = lock(&self.marks);
        let changed: Vec<_> = (0..)
            .zip(marks.values())
            .map(|(part, value)| (part, *value, u8::from(!missing.contains(&part))))
            .filter(|(_, before, now)| before != now)
            .map(|(part, _, now)| (index(part), now))
            .collect();
        marks.note(&changed)?;
        drop(marks);
        Ok(self.done_bytes())
    }

    pub(crate) fn read(&self, part: u32) -> Result<Vec<u8>, StoreError> {
        let (at, len) = self.slot(part)?;
        let mut sealed = vec![0; len];
        let data = self.data.as_ref().ok_or(StoreError::Damaged)?;
        data.read_exact_at(&mut sealed, at)
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => StoreError::Damaged,
                _ => error.into(),
            })?;
        Ok(sealed)
    }

    pub(crate) fn total(&self) -> u32 {
        part_count(self.size, self.part_size).unwrap_or_default()
    }

    pub(crate) fn missing(&self) -> Vec<u32> {
        (0..)
            .zip(lock(&self.marks).values())
            .filter(|(_, value)| **value == 0)
            .map(|(part, _)| part)
            .collect()
    }

    pub(crate) fn done_bytes(&self) -> u64 {
        done_bytes(self.size, self.part_size, lock(&self.marks).values())
    }
}

fn marked(parts: &[u32], value: u8) -> Vec<(usize, u8)> {
    parts.iter().map(|part| (index(*part), value)).collect()
}

fn done_bytes(size: u64, part_size: u32, marks: &[u8]) -> u64 {
    (0..)
        .zip(marks)
        .filter(|(_, value)| **value == 1)
        .filter_map(|(part, _)| part_len(size, part_size, part))
        .map(u64::from)
        .sum()
}

pub struct TransferStore {
    dir: PathBuf,
    wrap: Arc<dyn KeyWrap>,
    /// Held for the life of the store. `None`: another process has it, and this
    /// one only reads.
    lock: Option<File>,
    /// Makes "not there yet" and "written" one step for command records.
    commands: Mutex<()>,
}

impl TransferStore {
    /// Open the private directory, which is created if missing. Only one store
    /// at a time may write; every other one only lists.
    pub fn open(dir: &Path, wrap: Arc<dyn KeyWrap>) -> Result<Self, StoreError> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let handle = File::from(open_dir_nofollow(dir)?);
        ensure_owned_directory(&handle)?;
        if handle.metadata()?.mode() & 0o077 != 0 {
            return Err(StoreError::Io(io::ErrorKind::PermissionDenied));
        }
        let lock = open_nofollow(
            &dir.join(LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        let lock = match lock.try_lock() {
            Ok(()) => Some(lock),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Error(error)) => return Err(error.into()),
        };
        let store = Self {
            dir: dir.to_owned(),
            wrap,
            lock,
            commands: Mutex::new(()),
        };
        if store.is_writer() {
            store.clean_up()?;
        }
        Ok(store)
    }

    #[must_use]
    pub fn is_writer(&self) -> bool {
        self.lock.is_some()
    }

    fn writer(&self) -> Result<(), StoreError> {
        if self.is_writer() {
            Ok(())
        } else {
            Err(StoreError::ReadOnly)
        }
    }

    fn job_dir(&self, job: &str) -> PathBuf {
        self.dir.join(format!("j-{job}"))
    }

    fn file_dir(&self, job: &str, file: usize) -> PathBuf {
        self.job_dir(job).join(format!("f-{file}"))
    }

    fn command_path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!("r-{request_id}"))
    }

    fn ids(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        Ok(names(&self.dir)?
            .iter()
            .filter_map(|name| name.strip_prefix(prefix))
            .filter(|id| is_id(id))
            .map(str::to_owned)
            .collect())
    }

    /// Removes what a kill left behind. Everything with a record stays, except
    /// the parts of files that are over.
    fn clean_up(&self) -> Result<(), StoreError> {
        remove_temporary(&self.dir)?;
        for job in self.ids("j-")? {
            let dir = self.job_dir(&job);
            if !dir.join(JOB).try_exists()? {
                remove_tree(&dir)?;
                continue;
            }
            remove_temporary(&dir)?;
            // An unreadable job is reported later and stays as it is.
            let Ok((header, _)) = read_record::<JobHeader>(&dir.join(JOB), MAX_PLAN_BYTES) else {
                continue;
            };
            let Ok(marks) = self.marks(&job, &header) else {
                continue;
            };
            for file in self.file_indexes(&job)? {
                let dir = self.file_dir(&job, file);
                let over = marks
                    .values()
                    .get(1 + index(header.folders)..)
                    .and_then(|files| files.get(file))
                    .is_some_and(|value| is_over(*value));
                if over || !dir.join(FILE).try_exists()? {
                    remove_recorded(&dir, FILE)?;
                } else {
                    remove_temporary(&dir)?;
                }
            }
        }
        Ok(())
    }

    fn write_record(
        &self,
        path: &Path,
        limit: usize,
        header: &impl Serialize,
        secret: &impl Serialize,
    ) -> Result<(), StoreError> {
        self.writer()?;
        let clear = Zeroizing::new(serde_json::to_vec(secret).map_err(|_| StoreError::Damaged)?);
        if clear.len() > limit {
            return Err(StoreError::TooMany);
        }
        let wrapped = self.wrap.wrap(&clear)?;
        let header = serde_json::to_vec(header).map_err(|_| StoreError::Damaged)?;
        let header_len = u32::try_from(header.len()).map_err(|_| StoreError::TooMany)?;
        let bytes = [
            &RECORD_MAGIC[..],
            &header_len.to_be_bytes()[..],
            &header,
            &wrapped,
        ]
        .concat();
        if bytes.len() > limit + RECORD_EXTRA {
            return Err(StoreError::TooMany);
        }
        write_atomic(path, &bytes, AtomicWriteOptions::private())?;
        Ok(())
    }

    fn open_secret<S: DeserializeOwned>(&self, wrapped: &[u8]) -> Result<S, StoreError> {
        let clear = self.wrap.unwrap(wrapped)?;
        serde_json::from_slice(&clear).map_err(|_| StoreError::Damaged)
    }

    /// Store a command before it is sent. The same request id is refused with
    /// [`StoreError::Exists`]: that command may already have run.
    pub fn put_command(&self, record: &CommandRecord) -> Result<(), StoreError> {
        self.writer()?;
        if !record.receipt.is_valid() {
            return Err(StoreError::Io(io::ErrorKind::InvalidInput));
        }
        let _only_one = lock(&self.commands);
        let path = self.command_path(&record.receipt.request_id);
        if path.try_exists()? {
            return Err(StoreError::Exists);
        }
        if self.ids("r-")?.len() >= MAX_COMMANDS {
            return Err(StoreError::TooMany);
        }
        let header = CommandHeader {
            version: VERSION,
            started_ms: record.started_ms,
        };
        self.write_record(&path, MAX_SMALL_BYTES, &header, record)
    }

    /// All stored commands, including those that cannot be read now. An error
    /// is never the same as "no commands".
    pub fn commands(&self) -> Result<Vec<StoredCommand>, StoreError> {
        Ok(self
            .ids("r-")?
            .into_iter()
            .map(|request_id| match self.command(&request_id) {
                Ok(record) => StoredCommand::Readable(record),
                Err(error) => StoredCommand::Unreadable { request_id, error },
            })
            .collect())
    }

    fn command(&self, request_id: &str) -> Result<CommandRecord, StoreError> {
        let path = self.command_path(request_id);
        let (header, wrapped) = read_record::<CommandHeader>(&path, MAX_SMALL_BYTES)?;
        let record: CommandRecord = self.open_secret(&wrapped)?;
        if record.receipt.request_id != request_id || record.started_ms != header.started_ms {
            return Err(StoreError::Damaged);
        }
        Ok(record)
    }

    pub fn remove_command(&self, request_id: &str) -> Result<(), StoreError> {
        self.writer()?;
        if !is_id(request_id) {
            return Err(StoreError::Io(io::ErrorKind::InvalidInput));
        }
        remove_file(&self.command_path(request_id))?;
        Ok(())
    }

    /// Free bytes for this directory. `None` means unknown, not zero.
    pub(crate) fn free_space(&self) -> Option<u64> {
        let space = rustix::fs::statvfs(&self.dir).ok()?;
        space.f_bavail.checked_mul(space.f_frsize)
    }

    pub(crate) fn create_job(
        &self,
        header: &JobHeader,
        plan: &JobPlan,
    ) -> Result<Marks, StoreError> {
        self.writer()?;
        if self.ids("j-")?.len() >= MAX_JOBS {
            return Err(StoreError::TooMany);
        }
        let dir = self.job_dir(&plan.job);
        make_dir(&dir)?;
        let create = || -> Result<Marks, StoreError> {
            let count = 1 + plan.folders.len() + plan.files.len();
            let marks = Marks::create(&dir.join(STATES), count)?;
            sync_dir(&self.dir)?;
            self.write_record(&dir.join(JOB), MAX_PLAN_BYTES, header, plan)?;
            Ok(marks)
        };
        create().inspect_err(|_| {
            // The caller is told that there is no such job. What cannot be
            // removed now has no record or expires.
            let _ = remove_recorded(&dir, JOB);
        })
    }

    /// Store a plan with another place for one of its files.
    pub(crate) fn replace_plan(&self, plan: &JobPlan) -> Result<(), StoreError> {
        let path = self.job_dir(&plan.job).join(JOB);
        let (header, _) = read_record::<JobHeader>(&path, MAX_PLAN_BYTES)?;
        if !header.fits(plan) {
            return Err(StoreError::Damaged);
        }
        self.write_record(&path, MAX_PLAN_BYTES, &header, plan)
    }

    pub(crate) fn job_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut jobs = Vec::new();
        for job in self.ids("j-")? {
            // Without its record it is still being created or removed.
            if self.job_dir(&job).join(JOB).try_exists()? {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    fn marks(&self, job: &str, header: &JobHeader) -> Result<Marks, StoreError> {
        let (folders, files) = (index(header.folders), index(header.files));
        if folders > MAX_ENTRIES || files > MAX_ENTRIES {
            return Err(StoreError::Damaged);
        }
        let count = 1 + folders + files;
        let marks = Marks::open(
            &self.job_dir(job).join(STATES),
            count,
            self.is_writer(),
            known_state,
        )?;
        if marks
            .values()
            .iter()
            .skip(1 + folders)
            .any(|value| *value == state::SENT)
        {
            return Err(StoreError::Damaged);
        }
        Ok(marks)
    }

    pub(crate) fn load_job(&self, job: &str) -> StoredJob {
        let path = self.job_dir(job).join(JOB);
        let id = job.to_owned();
        match read_record::<JobHeader>(&path, MAX_PLAN_BYTES) {
            Ok((header, wrapped)) => StoredJob {
                id,
                plan: self.open_plan(job, &header, &wrapped),
                marks: self.marks(job, &header),
                header: Ok(header),
            },
            Err(error) => StoredJob {
                id,
                header: Err(error),
                plan: Err(error),
                marks: Err(error),
            },
        }
    }

    pub(crate) fn load_plan(&self, job: &str) -> Result<JobPlan, StoreError> {
        let path = self.job_dir(job).join(JOB);
        let (header, wrapped) = read_record::<JobHeader>(&path, MAX_PLAN_BYTES)?;
        self.open_plan(job, &header, &wrapped)
    }

    fn open_plan(
        &self,
        job: &str,
        header: &JobHeader,
        wrapped: &[u8],
    ) -> Result<JobPlan, StoreError> {
        let plan: JobPlan = self.open_secret(wrapped)?;
        if plan.job != job || !header.fits(&plan) {
            return Err(StoreError::Damaged);
        }
        Ok(plan)
    }

    pub(crate) fn remove_job(&self, job: &str) -> Result<(), StoreError> {
        self.writer()?;
        remove_recorded(&self.job_dir(job), JOB)
    }

    /// Keeps a job that is still worked on from expiring.
    pub(crate) fn touch(&self, job: &str) -> Result<(), StoreError> {
        self.writer()?;
        let states = self.job_dir(job).join(STATES);
        required(open_nofollow(&states, OpenMode::read_write()))?.set_modified(SystemTime::now())?;
        Ok(())
    }

    /// Files that have a directory of their own.
    pub(crate) fn file_indexes(&self, job: &str) -> Result<Vec<usize>, StoreError> {
        Ok(names(&self.job_dir(job))?
            .iter()
            .filter_map(|name| name.strip_prefix("f-")?.parse().ok())
            .collect())
    }

    /// Begin a file from nothing. Anything left of an earlier try goes first.
    pub(crate) fn create_file(
        &self,
        job: &str,
        file: usize,
        record: &FileRecord,
    ) -> Result<(), StoreError> {
        self.remove_file(job, file)?;
        let dir = self.file_dir(job, file);
        make_dir(&dir)?;
        sync_dir(&self.job_dir(job))?;
        self.write_file(job, file, record)
    }

    pub(crate) fn write_file(
        &self,
        job: &str,
        file: usize,
        record: &FileRecord,
    ) -> Result<(), StoreError> {
        let header = FileHeader {
            version: VERSION,
            phase: record.phase,
            size: record.size,
            part_size: record.part_size,
        };
        let path = self.file_dir(job, file).join(FILE);
        self.write_record(&path, MAX_SMALL_BYTES, &header, &record.secret)
    }

    pub(crate) fn load_file(
        &self,
        job: &str,
        file: usize,
    ) -> Result<Option<FileRecord>, StoreError> {
        let path = self.file_dir(job, file).join(FILE);
        let (header, wrapped) = match read_record::<FileHeader>(&path, MAX_SMALL_BYTES) {
            Err(StoreError::Io(io::ErrorKind::NotFound)) => return Ok(None),
            result => result?,
        };
        let record = FileRecord {
            phase: header.phase,
            size: header.size,
            part_size: header.part_size,
            secret: self.open_secret(&wrapped)?,
        };
        if record.secret.job != job || index(record.secret.index) != file || !record.is_valid() {
            return Err(StoreError::Damaged);
        }
        Ok(Some(record))
    }

    /// Readable also while the keys are locked.
    pub(crate) fn file_progress(&self, job: &str, file: usize) -> Result<FileProgress, StoreError> {
        let dir = self.file_dir(job, file);
        let (header, _) = read_record::<FileHeader>(&dir.join(FILE), MAX_SMALL_BYTES)?;
        let done = header.size.and_then(|size| {
            let count = index(part_count(size, header.part_size)?);
            let marks = Marks::open(&dir.join(PARTS), count, false, known_part).ok()?;
            Some(done_bytes(size, header.part_size, marks.values()))
        });
        Ok(FileProgress {
            phase: header.phase,
            size: header.size,
            done,
        })
    }

    /// Room for the parts of a file whose size is known. `data`: the sealed
    /// parts are kept here and not only passed on.
    pub(crate) fn create_parts(
        &self,
        job: &str,
        file: usize,
        size: u64,
        part_size: u32,
        data: bool,
    ) -> Result<Parts, StoreError> {
        self.writer()?;
        let dir = self.file_dir(job, file);
        let count = part_count(size, part_size).ok_or(StoreError::Damaged)?;
        let data = if data {
            let path = dir.join(DATA);
            remove_file(&path)?;
            let file = open_nofollow(
                &path,
                OpenMode {
                    create_new: true,
                    ..OpenMode::read_write()
                },
            )?;
            file.set_len(sealed_bytes(size, count))?;
            Some(file)
        } else {
            None
        };
        let marks = Marks::create(&dir.join(PARTS), index(count))?;
        Ok(Parts {
            data,
            marks: Mutex::new(marks),
            size,
            part_size,
        })
    }

    pub(crate) fn open_parts(
        &self,
        job: &str,
        file: usize,
        size: u64,
        part_size: u32,
        data: bool,
    ) -> Result<Parts, StoreError> {
        self.writer()?;
        let dir = self.file_dir(job, file);
        let count = part_count(size, part_size).ok_or(StoreError::Damaged)?;
        let data = if data {
            let file = required(open_nofollow(&dir.join(DATA), OpenMode::read_write()))?;
            ensure_private_regular(&file)?;
            if file.metadata()?.len() != sealed_bytes(size, count) {
                return Err(StoreError::Damaged);
            }
            Some(file)
        } else {
            None
        };
        let marks = Marks::open(&dir.join(PARTS), index(count), true, known_part)?;
        Ok(Parts {
            data,
            marks: Mutex::new(marks),
            size,
            part_size,
        })
    }

    pub(crate) fn remove_file(&self, job: &str, file: usize) -> Result<(), StoreError> {
        self.writer()?;
        remove_recorded(&self.file_dir(job, file), FILE)
    }

    /// Remove jobs and receipts that nothing touched for seven days, also those
    /// that cannot be read. Returns the removed jobs. What cannot be removed now
    /// does not keep the others.
    pub(crate) fn expire(
        &self,
        now: SystemTime,
        busy_jobs: &HashSet<String>,
    ) -> Result<Vec<String>, StoreError> {
        self.writer()?;
        let mut removed = Vec::new();
        for job in self.ids("j-")? {
            let dir = self.job_dir(&job);
            if busy_jobs.contains(&job) || !expired(&dir, now) {
                continue;
            }
            // Without its record a job is gone. The next start removes the rest.
            if self.remove_job(&job).is_ok() || dir.join(JOB).try_exists().is_ok_and(|there| !there)
            {
                removed.push(job);
            }
        }
        // The removed jobs are reported in any case.
        for request_id in self.ids("r-").unwrap_or_default() {
            let path = self.command_path(&request_id);
            if expired(&path, now) {
                let _ = remove_file(&path);
            }
        }
        Ok(removed)
    }
}

/// Bytes that the sealed parts of a file need.
pub(crate) fn sealed_bytes(size: u64, parts: u32) -> u64 {
    size + u64::from(parts) * u64::from(SEALED_EXTRA)
}

/// Unfinished files of [`write_atomic`].
fn remove_temporary(dir: &Path) -> Result<(), StoreError> {
    for name in names(dir)? {
        if name.starts_with('.') && name.ends_with(".tmp") {
            remove_file(&dir.join(name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use harw_protocol::cloud_files_v2::MAX_PART_BYTES;

    use super::*;
    use crate::part::{ContentKey, PartBinding, PartSeal};
    use crate::transfer::LocalRule;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const PART: u32 = 64 * 1024;

    /// Hides content well enough to find it if it is stored in the clear.
    #[derive(Default)]
    pub(crate) struct TestWrap(pub(crate) Mutex<Option<WrapError>>);

    impl KeyWrap for TestWrap {
        fn wrap(&self, clear: &[u8]) -> Result<Vec<u8>, WrapError> {
            match *lock(&self.0) {
                Some(error) => Err(error),
                None => Ok(clear.iter().map(|byte| byte ^ 0xa5).collect()),
            }
        }

        fn unwrap(&self, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, WrapError> {
            self.wrap(wrapped).map(Zeroizing::new)
        }
    }

    fn plan(job: &str) -> JobPlan {
        JobPlan {
            job: job.into(),
            name: "secret-name".into(),
            host: "secret-host".into(),
            to: None,
            folders: Vec::new(),
            files: vec![PlanFile::Download(DownloadFile {
                origin: FileOrigin {
                    export: "secret-export".into(),
                    path: "secret-path".into(),
                },
                revision: "secret-revision".into(),
                size: Some(70_000),
                place: "secret-place".into(),
                rule: LocalRule::NewOnly,
            })],
        }
    }

    fn record(job: &str) -> FileRecord {
        FileRecord {
            phase: Phase::Moving,
            size: Some(70_000),
            part_size: PART,
            secret: FileSecret {
                job: job.into(),
                index: 0,
                transfer_id: "secret-transfer".into(),
                upload_id: None,
                change_id: None,
                key: *b"secret-key-secret-key-secret-key",
                revision: "secret-revision".into(),
                target: None,
                digest: None,
            },
        }
    }

    fn command(digit: &str) -> CommandRecord {
        CommandRecord {
            host: "secret-host".into(),
            receipt: Receipt {
                request_id: digit.repeat(32),
                digest: [1; 32],
            },
            profile: "secret-profile".into(),
            folder: "secret-folder".into(),
            started_ms: 5,
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        wrap: Arc<TestWrap>,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            Ok(Self {
                dir: tempfile::tempdir()?,
                wrap: Arc::default(),
            })
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("transfers")
        }

        fn open(&self) -> Result<TransferStore, StoreError> {
            let wrap: Arc<TestWrap> = Arc::clone(&self.wrap);
            TransferStore::open(&self.path(), wrap)
        }
    }

    fn with_file(store: &TransferStore) -> TestResult<(String, Parts)> {
        let job = new_id()?;
        let plan = plan(&job);
        let header = JobHeader::new(TransferKind::Download, &plan, Some(70_000), 5)?;
        store.create_job(&header, &plan)?;
        store.create_file(&job, 0, &record(&job))?;
        let parts = store.create_parts(&job, 0, 70_000, PART, true)?;
        Ok((job, parts))
    }

    /// Every byte below a directory.
    fn all_bytes(dir: &Path) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            bytes.extend_from_slice(path.to_string_lossy().as_bytes());
            bytes.extend(if path.is_dir() {
                all_bytes(&path)?
            } else {
                fs::read(&path)?
            });
        }
        Ok(bytes)
    }

    #[test]
    fn sealing_adds_the_reserved_bytes() -> TestResult {
        let seal = PartSeal::new(
            &ContentKey::generate()?,
            &PartBinding::from_bytes([1; 32]),
            1,
            MAX_PART_BYTES,
        )?;
        assert_eq!(seal.seal_part(0, b"x")?.len(), 1 + index(SEALED_EXTRA));
        Ok(())
    }

    #[test]
    fn a_part_counts_only_after_its_mark() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (job, parts) = with_file(&store)?;
        assert_eq!((parts.total(), parts.missing()), (2, vec![0, 1]));
        let first = vec![7; index(PART + SEALED_EXTRA)];
        let last = vec![8; 70_000 - 65_536 + 40];
        parts.write([(0, first.as_slice())])?;
        // Killed between the sync and the mark.
        drop((parts, store));

        let store = fixture.open()?;
        let parts = store.open_parts(&job, 0, 70_000, PART, true)?;
        assert_eq!(parts.missing(), [0, 1]);
        parts.write([(0, first.as_slice()), (1, last.as_slice())])?;
        parts.mark(&[1])?;
        assert_eq!(
            parts.write([(0, last.as_slice())]),
            Err(StoreError::Damaged)
        );
        assert_eq!(parts.mark(&[2]), Err(StoreError::Damaged));
        drop((parts, store));

        let store = fixture.open()?;
        let parts = store.open_parts(&job, 0, 70_000, PART, true)?;
        assert_eq!(
            (parts.missing(), parts.done_bytes()),
            (vec![0], 70_000 - 65_536)
        );
        assert_eq!(parts.read(1)?, last);
        parts.unmark(&[1])?;
        assert_eq!(parts.missing(), [0, 1]);
        assert_eq!(parts.note_missing(&HashSet::from([1]))?, 65_536);
        let progress = store.file_progress(&job, 0)?;
        assert_eq!((progress.size, progress.done), (Some(70_000), Some(65_536)));
        Ok(())
    }

    #[test]
    fn nothing_but_sizes_is_readable_on_disk() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (job, _parts) = with_file(&store)?;
        store.put_command(&command("a"))?;
        let bytes = all_bytes(&fixture.path())?;
        assert!(!bytes.windows(6).any(|piece| piece == b"secret"));
        assert!(bytes.windows(5).any(|piece| piece == b"70000"));

        let loaded = store.load_job(&job);
        assert_eq!(loaded.plan?.name, "secret-name");
        assert_eq!(loaded.marks?.values(), [state::ACTIVE, state::OPEN]);
        let file = store.load_file(&job, 0)?.ok_or("file expected")?;
        assert_eq!(file.secret.key, *b"secret-key-secret-key-secret-key");
        assert_eq!(
            format!("{file:?} {store:?}"),
            "FileRecord(..) TransferStore(..)"
        );
        Ok(())
    }

    #[test]
    fn damaged_and_newer_records_are_reported() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (job, _parts) = with_file(&store)?;
        let dir = store.job_dir(&job);

        // The record of another job does not fit this directory.
        let (other, _parts) = with_file(&store)?;
        fs::copy(store.job_dir(&other).join(JOB), dir.join(JOB))?;
        assert_eq!(store.load_job(&job).plan.err(), Some(StoreError::Damaged));

        let newer = [
            &RECORD_MAGIC[..],
            &[0, 0, 0, 23],
            br#"{"version":2,"more":[]}"#,
        ]
        .concat();
        fs::write(dir.join(JOB), newer)?;
        assert_eq!(store.load_job(&job).header.err(), Some(StoreError::Newer));
        for bytes in [&b""[..], b"HFSR", b"HFSR\0\0\0\x09{\"a\":1}"] {
            fs::write(dir.join(JOB), bytes)?;
            assert_eq!(store.load_job(&job).marks.err(), Some(StoreError::Damaged));
        }

        let states = store.job_dir(&other).join(STATES);
        for bytes in [
            &b"HFSM\0\0\0\x02\0"[..],
            b"HFSM\0\0\0\x02\0\0\0",
            b"HFSM\0\0\0\x02\x03\0",
            b"HFSM\0\0\0\x02\0\x05",
            // Only folders have this value.
            b"HFSM\0\0\0\x02\0\x03",
            b"HFSM\0\0\0\x02\0\xff",
        ] {
            fs::write(&states, bytes)?;
            assert_eq!(
                store.load_job(&other).marks.err(),
                Some(StoreError::Damaged)
            );
        }
        fs::remove_file(&states)?;
        assert_eq!(
            store.load_job(&other).marks.err(),
            Some(StoreError::Damaged)
        );
        // Still listed after the next start.
        drop(store);
        assert_eq!(fixture.open()?.job_ids()?.len(), 2);
        Ok(())
    }

    #[test]
    fn a_second_store_only_reads() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (job, _parts) = with_file(&store)?;
        let second = fixture.open()?;
        assert!(store.is_writer() && !second.is_writer());
        assert_eq!(second.job_ids()?, [job.as_str()]);
        assert!(second.load_job(&job).plan.is_ok());
        assert_eq!(second.remove_job(&job), Err(StoreError::ReadOnly));
        assert_eq!(second.put_command(&command("a")), Err(StoreError::ReadOnly));
        assert_eq!(
            second.expire(SystemTime::now(), &HashSet::new()),
            Err(StoreError::ReadOnly)
        );
        drop(store);
        assert!(fixture.open()?.is_writer());
        Ok(())
    }

    #[test]
    fn a_directory_of_others_is_refused() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new()?;
        drop(fixture.open()?);
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o750))?;
        assert_eq!(
            fixture.open().err(),
            Some(StoreError::Io(io::ErrorKind::PermissionDenied))
        );
        Ok(())
    }

    #[test]
    fn leftovers_go_at_the_next_start() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (kept, _parts) = with_file(&store)?;
        let (unrecorded, _parts) = with_file(&store)?;
        fs::remove_file(store.job_dir(&unrecorded).join(JOB))?;
        let (done, _parts) = with_file(&store)?;
        store.load_job(&done).marks?.set(&[(1, state::DONE)])?;
        let (failed, _parts) = with_file(&store)?;
        let gone = state::FAILED + FailReason::SourceChanged.code();
        store.load_job(&failed).marks?.set(&[(1, gone)])?;
        fs::write(fixture.path().join(".job.1.2.3.tmp"), b"half")?;
        drop(store);

        let store = fixture.open()?;
        assert_eq!(store.job_ids()?.len(), 3);
        assert!(!store.job_dir(&unrecorded).exists());
        assert!(store.load_file(&kept, 0)?.is_some());
        assert!(store.load_file(&done, 0)?.is_none());
        assert!(store.load_file(&failed, 0)?.is_none());
        assert!(!fixture.path().join(".job.1.2.3.tmp").exists());
        Ok(())
    }

    #[test]
    fn untouched_entries_go_after_seven_days() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (old, _parts) = with_file(&store)?;
        let (busy, _parts) = with_file(&store)?;
        store.put_command(&command("a"))?;
        let none = HashSet::new();
        let now = SystemTime::now();
        assert!(store.expire(now + KEEP / 2, &none)?.is_empty());
        // The clock was set back meanwhile.
        assert!(store.expire(now - KEEP * 2, &none)?.is_empty());
        let later = now + KEEP + Duration::from_secs(60);
        let removed = store.expire(later, &HashSet::from([busy.clone()]))?;
        assert_eq!(removed, [old]);
        assert!(store.commands()?.is_empty());
        assert_eq!(store.job_ids()?, [busy]);
        Ok(())
    }

    #[test]
    fn an_entry_that_stays_does_not_keep_the_others() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let mut jobs = Vec::new();
        for _ in 0..3 {
            jobs.push(with_file(&store)?.0);
        }
        jobs.sort_unstable();
        store.put_command(&command("a"))?;
        // A directory cannot be removed like a record.
        let stuck = jobs.remove(1);
        let record = store.job_dir(&stuck).join(JOB);
        fs::remove_file(&record)?;
        fs::create_dir(&record)?;
        fs::write(record.join("inside"), b"")?;
        let later = SystemTime::now() + KEEP + Duration::from_secs(60);
        assert_eq!(store.expire(later, &HashSet::new())?, jobs);
        assert_eq!(store.job_ids()?, [stuck]);
        assert!(store.commands()?.is_empty());
        Ok(())
    }

    #[test]
    fn locked_and_lost_keys_are_told_apart() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        let (job, _parts) = with_file(&store)?;
        store.put_command(&command("a"))?;
        for error in [WrapError::Locked, WrapError::Lost] {
            *lock(&fixture.wrap.0) = Some(error);
            let loaded = store.load_job(&job);
            assert_eq!(loaded.plan.err(), Some(StoreError::Wrap(error)));
            assert!(loaded.header.is_ok() && loaded.marks.is_ok());
            assert_eq!(
                store.load_file(&job, 0).err(),
                Some(StoreError::Wrap(error))
            );
            assert!(matches!(
                store.commands()?.as_slice(),
                [StoredCommand::Unreadable { error: found, .. }] if *found == error.into()
            ));
            assert_eq!(store.file_progress(&job, 0)?.done, Some(0));
        }
        Ok(())
    }

    #[test]
    fn a_command_is_stored_once() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        store.put_command(&command("a"))?;
        assert_eq!(store.put_command(&command("a")), Err(StoreError::Exists));
        store.put_command(&command("b"))?;
        drop(store);
        let store = fixture.open()?;
        let commands = store.commands()?;
        assert!(matches!(
            commands.as_slice(),
            [StoredCommand::Readable(first), StoredCommand::Readable(_)]
                if *first == command("a")
        ));
        store.remove_command(&"a".repeat(32))?;
        store.remove_command(&"a".repeat(32))?;
        assert!(store.remove_command("../job").is_err());
        assert_eq!(store.commands()?.len(), 1);
        Ok(())
    }
}
