//! Resumable downloads, uploads and copies between two hosts.
//!
//! One engine for phone, gateway and desktop. The platform supplies the person's
//! files through [`LocalFiles`], [`Source`] and [`Sink`], the hosts through
//! [`Hosts`], and calls [`TransferEngine::run`] whenever it may work. Dropping
//! that future is as safe as a kill: everything needed to continue is in the
//! [`TransferStore`].
//!
//! - A download collects sealed parts, checks all of them and the digest of the
//!   whole file, and only then writes to its destination.
//! - An upload is sealed into the store first, so that later changes of the
//!   source cannot mix in.
//! - A copy passes sealed parts from one host to the other. They never touch
//!   this disk, and the target never learns the path on the source.
//!
//! Every request can be repeated without a second effect: a host knows a
//! transfer, a part and a change by their ids.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use harw_protocol::cloud_files_v2::{
    Change, ChangeOp, ChangeResult, Expected, FileOrigin, HostRefusal, HostReply, HostRequest,
    MAX_COMPONENT_BYTES, MAX_FILE_BYTES, MAX_FILE_FRAMES_IN_FLIGHT, PART_SIZES, PartRange,
    TransferKey, TransferManifest, part_count, part_len, valid_id, valid_path,
};
use harw_session_remote::BackoffPolicy;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{AbortHandle, JoinError, JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use zeroize::Zeroizing;

use crate::client::{HostClient, HostError, Lane, TRANSFER_LANES};
use crate::part::{ContentKey, PartBinding, PartError, PartSeal};
use crate::store::{
    FileRecord, FileSecret, JobHeader, JobPlan, MAX_ENTRIES, Marks, Parts, Phase, PlanFile,
    PlanFolder, StoreError, StoredJob, TransferStore, WrapError, index, is_over, new_id,
    sealed_bytes, state,
};
use crate::{lock, now_ms};

/// Files under way at once with one host.
const FILES_PER_HOST: usize = 4;
/// Parts of one file that may wait for a lane: what all lanes can carry.
const OPEN_PARTS: usize = TRANSFER_LANES as usize * MAX_FILE_FRAMES_IN_FLIGHT;
const MAX_WINDOW: u32 = MAX_FILE_FRAMES_IN_FLIGHT as u32;
/// The host refused one more connection. Others of this device use them.
const LANE_OFF: Duration = Duration::from_secs(5 * 60);
const MAX_VISIT_REFUSALS: u32 = 5;
const BACKOFF: BackoffPolicy = BackoffPolicy {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(300),
    jitter_permille: 200,
};
/// First and longest pause while the host still computes.
const POLL: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(5));
/// Notices about bytes alone are not more frequent.
const NOTICE: Duration = Duration::from_millis(250);
const CANCEL_TIME: Duration = Duration::from_secs(10);
/// One part should not take longer. The host ends a connection that is quiet
/// for a minute.
const PART_SECONDS: u64 = 4;

const MEMORY_UNIT: usize = PART_SIZES[0] as usize;
const MIB: u64 = 1024 * 1024;
const MAX_PLACE_BYTES: usize = 16 * 1024;
const MAX_LABEL_BYTES: usize = 1024;
const MAX_COPIES: u32 = 99;

/// Problems of the person's files, reported by the platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LocalError {
    /// Usable again after the device was unlocked.
    #[error("the file is locked")]
    Locked,
    /// The place or the right to use it is gone.
    #[error("the place is gone")]
    Gone,
    #[error("a file with this name already exists")]
    Exists,
    #[error("no space left")]
    NoSpace,
    #[error("the file has changed")]
    Changed,
    #[error("the file cannot be used")]
    Failed,
}

/// A file that is uploaded. Read once from the start.
pub trait Source: Send {
    fn size(&mut self) -> Result<u64, LocalError>;
    /// Zero means the end of the file.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, LocalError>;
}

/// The destination of a download. Nothing is visible under its final name
/// before [`Self::finish`].
pub trait Sink: Send {
    /// Whether an earlier run already published exactly this file here.
    fn holds(&mut self, _size: u64, _digest: &[u8; 32]) -> Result<bool, LocalError> {
        Ok(false)
    }
    /// Empty what an earlier attempt left.
    fn restart(&mut self) -> Result<(), LocalError>;
    fn write(&mut self, bytes: &[u8]) -> Result<(), LocalError>;
    /// Sync the content and make it visible. Another file is replaced only if
    /// the rule says so; otherwise the answer is [`LocalError::Exists`].
    fn finish(&mut self) -> Result<(), LocalError>;
    /// Remove what is unfinished. A published file stays.
    fn discard(&mut self);
}

/// The person's files. Every function may block. A place is an opaque string,
/// for example a path or a URI, that still works after a restart.
pub trait LocalFiles: Send + Sync + 'static {
    /// Whether a download could be written there, before anything is loaded.
    fn check(&self, place: &str, rule: LocalRule, size: Option<u64>) -> Result<(), LocalError>;
    /// Create a folder. An existing one is a success.
    fn folder(&self, place: &str) -> Result<(), LocalError>;
    fn source(&self, place: &str) -> Result<Box<dyn Source>, LocalError>;
    fn sink(&self, place: &str, rule: LocalRule) -> Result<Box<dyn Sink>, LocalError>;
}

/// The hosts this device knows, by the platform's own name for them.
pub trait Hosts: Send + Sync + 'static {
    /// `None`: the host was removed. Must return at once.
    fn client(&self, host: &str) -> Option<Arc<HostClient>>;
}

/// What happens if a download finds a file with its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalRule {
    /// Stop with [`FailReason::Exists`].
    NewOnly,
    Skip,
    /// The sink chooses another name.
    KeepBoth,
    Replace,
}

/// What happens if an upload or copy finds a file with its name.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetRule {
    /// Stop with [`FailReason::Exists`].
    NewOnly,
    Skip,
    /// Use the next free name such as `report (2).pdf`.
    KeepBoth,
    /// Replace exactly this revision and no other.
    Replace {
        revision: String,
        digest: Option<[u8; 32]>,
    },
}

impl TargetRule {
    fn is_valid(&self) -> bool {
        match self {
            Self::Replace { revision, .. } => valid_id(revision),
            Self::NewOnly | Self::Skip | Self::KeepBoth => true,
        }
    }

    fn expected(&self) -> Expected {
        match self {
            Self::Replace { revision, digest } => Expected::Revision {
                revision: revision.clone(),
                digest: *digest,
            },
            Self::NewOnly | Self::Skip | Self::KeepBoth => Expected::Absent,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadFile {
    pub origin: FileOrigin,
    pub revision: String,
    pub size: Option<u64>,
    pub place: String,
    pub rule: LocalRule,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadFile {
    pub place: String,
    pub size: u64,
    pub target: FileOrigin,
    pub rule: TargetRule,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyFile {
    pub origin: FileOrigin,
    pub revision: String,
    pub size: Option<u64>,
    pub target: FileOrigin,
    pub rule: TargetRule,
}

/// One file or a folder. Folders are created in the given order.
#[derive(Clone)]
pub struct NewDownload {
    pub host: String,
    pub name: String,
    pub folders: Vec<String>,
    pub files: Vec<DownloadFile>,
}

#[derive(Clone)]
pub struct NewUpload {
    pub host: String,
    pub name: String,
    pub folders: Vec<FileOrigin>,
    pub files: Vec<UploadFile>,
}

#[derive(Clone)]
pub struct NewCopy {
    pub from: String,
    pub to: String,
    pub name: String,
    pub folders: Vec<FileOrigin>,
    pub files: Vec<CopyFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferKind {
    Download,
    Upload,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferState {
    Queued,
    Running,
    WaitingNetwork,
    WaitingUnlock,
    Paused,
    /// All parts are there; the whole file is compared with its digest.
    Checking,
    /// The checked file is written to its destination.
    Saving,
    Done,
    Failed(FailReason),
}

impl TransferState {
    /// The lowest rank of its files is the state of a job.
    fn rank(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Checking => 1,
            Self::Saving => 2,
            Self::WaitingUnlock => 3,
            Self::WaitingNetwork => 4,
            Self::Queued => 5,
            Self::Paused => 6,
            Self::Failed(_) => 7,
            Self::Done => 8,
        }
    }
}

/// Why a file stopped. The position in [`Self::ALL`] is stored: never reorder,
/// only append.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailReason {
    SourceChanged,
    TargetChanged,
    Exists,
    /// The export is not shared with this device, or no longer.
    NotShared,
    NotWritable,
    /// Content did not match its seal or digest.
    Integrity,
    /// The stored transfer is damaged.
    Damaged,
    /// A newer version of the program stored the transfer.
    NewerStore,
    /// The key that protects the stored transfer no longer exists.
    KeyLost,
    NoSpace,
    HostNoSpace,
    TooLarge,
    /// The local place is gone. It can be replaced by another one.
    PlaceGone,
    LocalFile,
    HostGone,
    IdentityChanged,
    VisitRefused,
    Unsupported,
    Conflict,
    /// The host cannot say whether the file was stored. Final: only looking at
    /// the target helps.
    OutcomeUnknown,
    HostRefused,
    Protocol,
}

impl FailReason {
    const ALL: [Self; 22] = [
        Self::SourceChanged,
        Self::TargetChanged,
        Self::Exists,
        Self::NotShared,
        Self::NotWritable,
        Self::Integrity,
        Self::Damaged,
        Self::NewerStore,
        Self::KeyLost,
        Self::NoSpace,
        Self::HostNoSpace,
        Self::TooLarge,
        Self::PlaceGone,
        Self::LocalFile,
        Self::HostGone,
        Self::IdentityChanged,
        Self::VisitRefused,
        Self::Unsupported,
        Self::Conflict,
        Self::OutcomeUnknown,
        Self::HostRefused,
        Self::Protocol,
    ];

    pub(crate) fn code(self) -> u8 {
        self as u8
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }

    /// Whether the file keeps its parts and can continue. Everything else needs
    /// a new transfer with a new id and key.
    #[must_use]
    pub fn can_resume(self) -> bool {
        matches!(
            self,
            Self::Exists
                | Self::NotWritable
                | Self::NoSpace
                | Self::HostNoSpace
                | Self::PlaceGone
                | Self::LocalFile
                | Self::HostGone
                | Self::IdentityChanged
                | Self::VisitRefused
                | Self::Unsupported
                | Self::HostRefused
                | Self::Protocol
        )
    }
}

/// One job for display. `None` means not known, for example because the keys
/// are locked, and never zero.
#[derive(Clone, PartialEq, Eq)]
pub struct TransferView {
    pub id: String,
    pub kind: Option<TransferKind>,
    pub name: Option<String>,
    pub state: TransferState,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub bytes_per_second: Option<u64>,
    pub files_total: Option<usize>,
    pub files_done: Option<usize>,
    pub files_skipped: Option<usize>,
    pub files_failed: Option<usize>,
    pub folders_failed: Option<usize>,
}

/// One file of a job.
#[derive(Clone, PartialEq, Eq)]
pub struct FileView {
    /// Path on the host. For uploads and copies the requested target.
    pub name: Option<String>,
    pub state: TransferState,
    /// Finished without a transfer, because the name was taken.
    pub skipped: bool,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelEnd {
    Cancelled,
    /// The file was about to be finished, and nobody confirmed that it was
    /// stopped. It may exist at its destination.
    MayExist,
}

#[derive(Clone, Copy, Debug)]
pub struct EngineOptions {
    /// Parts held in memory at once, at least 64 KiB. Sealing and sending hold
    /// one more copy of a part for a moment.
    pub memory_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error("another process runs the transfers")]
    ReadOnly,
    #[error("the transfers are already running")]
    AlreadyRunning,
    #[error("no such transfer")]
    Unknown,
    #[error("invalid transfer")]
    Invalid,
    #[error("not possible in the present state")]
    NotPossible,
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for EngineError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::ReadOnly => Self::ReadOnly,
            error => Self::Store(error),
        }
    }
}

hide_content!(
    TargetRule,
    DownloadFile,
    UploadFile,
    CopyFile,
    NewDownload,
    NewUpload,
    NewCopy,
    TransferView,
    FileView,
    TransferEngine,
);

/// Why work on a file or folder stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// Paused, cancelled, or the engine was stopped.
    Halted,
    /// Keys or files of this device are locked.
    Locked,
    /// The host forgot the transfer. Begin again with the same id and key.
    Reload,
    /// The name is taken. The rule of the file decides.
    Exists,
    Fail(FailReason),
}

impl Stop {
    fn source(error: LocalError) -> Self {
        match error {
            LocalError::Locked => Self::Locked,
            LocalError::Gone => Self::Fail(FailReason::PlaceGone),
            LocalError::Changed => Self::Fail(FailReason::SourceChanged),
            LocalError::NoSpace => Self::Fail(FailReason::NoSpace),
            LocalError::Exists | LocalError::Failed => Self::Fail(FailReason::LocalFile),
        }
    }

    fn sink(error: LocalError) -> Self {
        match error {
            LocalError::Exists => Self::Exists,
            LocalError::Changed => Self::Fail(FailReason::TargetChanged),
            error => Self::source(error),
        }
    }
}

impl From<StoreError> for Stop {
    fn from(error: StoreError) -> Self {
        Self::Fail(match error {
            StoreError::Wrap(WrapError::Locked) => return Self::Locked,
            StoreError::Wrap(WrapError::Lost) => FailReason::KeyLost,
            StoreError::NoSpace => FailReason::NoSpace,
            StoreError::Damaged => FailReason::Damaged,
            StoreError::Newer => FailReason::NewerStore,
            StoreError::Io(_)
            | StoreError::ReadOnly
            | StoreError::Exists
            | StoreError::TooMany
            | StoreError::Wrap(WrapError::Failed) => FailReason::LocalFile,
        })
    }
}

impl From<PartError> for Stop {
    fn from(error: PartError) -> Self {
        Self::Fail(match error {
            PartError::Invalid | PartError::Refused => FailReason::Damaged,
            PartError::Random => FailReason::LocalFile,
        })
    }
}

fn entropy() -> u64 {
    let mut bytes = [0; 8];
    // Without random data the pauses only lose their variation.
    let _ = getrandom::fill(&mut bytes);
    u64::from_ne_bytes(bytes)
}

fn backoff(attempt: u32) -> Duration {
    BACKOFF.delay(attempt, entropy()).unwrap_or(BACKOFF.max)
}

fn per_second(bytes: u64, time: Duration) -> Option<u64> {
    let speed = u128::from(bytes) * 1_000_000 / time.as_micros().max(1);
    u64::try_from(speed).ok()
}

/// `speed`: bytes per second of the last part, if known.
fn choose_part_size(size: Option<u64>, speed: Option<u64>, memory_bytes: usize) -> u32 {
    let [smallest, second, ..] = PART_SIZES;
    let wanted = match (size, speed) {
        (Some(size), _) if size <= MIB => smallest,
        (_, Some(speed)) => PART_SIZES
            .into_iter()
            .rev()
            .find(|part| u64::from(*part) <= speed.saturating_mul(PART_SECONDS))
            .unwrap_or(smallest),
        (Some(size), None) if size >= 64 * MIB => second,
        (_, None) => smallest,
    };
    PART_SIZES
        .into_iter()
        .rev()
        .find(|part| *part <= wanted && index(*part) <= memory_bytes)
        .unwrap_or(smallest)
}

/// `stem (number).ext`, cut to the length of one name.
fn numbered(path: &str, number: u32) -> Option<String> {
    let (folder, name) = match path.rsplit_once('/') {
        Some((folder, name)) => (Some(folder), name),
        None => (None, path),
    };
    let (stem, extension) = name
        .rsplit_once('.')
        .filter(|(stem, extension)| !stem.is_empty() && extension.len() < 64)
        .map_or((name, String::new()), |(stem, extension)| {
            (stem, format!(".{extension}"))
        });
    let ending = format!(" ({number}){extension}");
    let mut end = stem
        .len()
        .min(MAX_COMPONENT_BYTES.checked_sub(ending.len())?);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let name = format!("{}{ending}", &stem[..end]);
    let path = match folder {
        Some(folder) => format!("{folder}/{name}"),
        None => name,
    };
    valid_path(&path).then_some(path)
}

/// The name to try after `current` was taken.
fn next_target(requested: &FileOrigin, current: Option<&FileOrigin>) -> Option<FileOrigin> {
    let mut names = (2..=MAX_COPIES).filter_map(|number| numbered(&requested.path, number));
    let path = match current {
        None => names.next(),
        Some(current) => names.skip_while(|name| *name != current.path).nth(1),
    }?;
    Some(FileOrigin {
        export: requested.export.clone(),
        path,
    })
}

// --- Lanes ---------------------------------------------------------------

/// One connection of a host as the transfers see it.
#[derive(Default)]
struct LaneNow {
    /// Requests allowed at once while the lane works.
    window: u32,
    open: u32,
    /// Counts what went wrong. Requests that were under way during the same
    /// loss carry an older number, so that one loss counts once.
    epoch: u64,
    works: bool,
    misses: u32,
    closed_until: Option<Instant>,
    /// Bytes per second of the last round.
    speed: Option<u64>,
    /// The present round: a window full of answered parts.
    answers: u32,
    bytes: u64,
    since: Option<Instant>,
}

impl LaneNow {
    /// Until a connection has proved to work, one request opens it.
    fn limit(&self) -> u32 {
        if self.works { self.window.max(1) } else { 1 }
    }

    fn end_round(&mut self) {
        self.answers = 0;
        self.bytes = 0;
        self.since = None;
    }

    fn part_answered(&mut self, bytes: u64, begun: Instant, now: Instant) {
        let since = *self.since.get_or_insert(begun);
        self.answers += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.answers < self.limit() {
            return;
        }
        let speed = per_second(self.bytes, now.duration_since(since));
        let faster = match (self.speed, speed) {
            (Some(before), Some(speed)) => speed > before.saturating_add(before / 10),
            _ => true,
        };
        if faster {
            self.window = (self.limit() + 1).min(MAX_WINDOW);
        }
        self.speed = speed;
        self.end_round();
        self.since = Some(now);
    }
}

#[derive(Default)]
struct PoolNow {
    lanes: [LaneNow; TRANSFER_LANES as usize],
    visit_refusals: u32,
    /// Bytes per second of the last part on one lane.
    part_speed: Option<u64>,
}

#[derive(Clone, Copy)]
enum Choice {
    Take(u8),
    /// Every usable lane carries as much as it may.
    Full,
    Closed {
        until: Instant,
        offline: bool,
    },
}

impl PoolNow {
    fn choose(&self, now: Instant) -> Choice {
        let first_works = self.lanes[0].works;
        let mut best: Option<(u8, (bool, u64))> = None;
        let mut full = false;
        let mut retry: Option<Instant> = None;
        for (number, lane) in (0..).zip(&self.lanes) {
            if let Some(until) = lane.closed_until.filter(|until| *until > now) {
                retry = Some(retry.map_or(until, |retry| retry.min(until)));
            } else if number > 0 && !first_works && !lane.works {
                // Extra lanes only beside a first one that works.
            } else if lane.open >= lane.limit() {
                full = true;
            } else {
                let rank = (lane.works, lane.speed.unwrap_or_default());
                if best.is_none_or(|(_, best)| rank > best) {
                    best = Some((number, rank));
                }
            }
        }
        match (best, retry) {
            (Some((number, _)), _) => Choice::Take(number),
            (None, Some(until)) if !full => Choice::Closed {
                until,
                offline: !self.lanes.iter().any(|lane| lane.works),
            },
            _ => Choice::Full,
        }
    }
}

/// The lanes of one host, shared by all its transfers.
#[derive(Default)]
struct HostPool {
    now: Mutex<PoolNow>,
    changed: Notify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loss {
    Busy,
    Network,
    /// No further connection allowed.
    Lane,
    Visit,
    /// The connection cannot be opened for a reason that stops the file.
    Closed,
}

/// One request on one lane.
struct LaneUse {
    pool: Arc<HostPool>,
    number: u8,
    epoch: u64,
}

impl Drop for LaneUse {
    fn drop(&mut self) {
        if let Some(lane) = lock(&self.pool.now).lanes.get_mut(usize::from(self.number)) {
            lane.open = lane.open.saturating_sub(1);
        }
        self.pool.changed.notify_waiters();
    }
}

impl LaneUse {
    /// `bytes`: content of a part, zero for everything else.
    fn answered(&self, bytes: u64, begun: Instant) {
        let now = Instant::now();
        let mut pool = lock(&self.pool.now);
        pool.visit_refusals = 0;
        if bytes > 0 {
            pool.part_speed = per_second(bytes, now.duration_since(begun));
        }
        let Some(lane) = pool.lanes.get_mut(usize::from(self.number)) else {
            return;
        };
        if lane.epoch != self.epoch {
            return;
        }
        lane.works = true;
        lane.misses = 0;
        if bytes > 0 {
            lane.part_answered(bytes, begun, now);
        }
    }

    /// Returns whether the host has refused the visit too often.
    fn lost(&self, loss: Loss) -> bool {
        let mut pool = lock(&self.pool.now);
        let Some(lane) = pool.lanes.get_mut(usize::from(self.number)) else {
            return false;
        };
        if lane.epoch != self.epoch {
            return false;
        }
        lane.epoch += 1;
        lane.works &= loss == Loss::Busy;
        lane.speed = None;
        lane.end_round();
        let pause = match loss {
            Loss::Closed => None,
            Loss::Lane => Some(LANE_OFF),
            Loss::Busy | Loss::Network | Loss::Visit => {
                lane.window = (lane.window / 2).max(1);
                let pause = backoff(lane.misses);
                lane.misses = lane.misses.saturating_add(1);
                Some(pause)
            }
        };
        lane.closed_until = pause.map(|pause| Instant::now() + pause);
        if loss == Loss::Visit {
            pool.visit_refusals = pool.visit_refusals.saturating_add(1);
        }
        loss == Loss::Visit && pool.visit_refusals >= MAX_VISIT_REFUSALS
    }
}

impl HostPool {
    fn choose(&self) -> Choice {
        lock(&self.now).choose(Instant::now())
    }

    fn take(self: &Arc<Self>) -> Option<LaneUse> {
        let mut now = lock(&self.now);
        let Choice::Take(number) = now.choose(Instant::now()) else {
            return None;
        };
        let lane = now.lanes.get_mut(usize::from(number))?;
        lane.open += 1;
        lane.closed_until = None;
        Some(LaneUse {
            pool: Arc::clone(self),
            number,
            epoch: lane.epoch,
        })
    }

    /// Wait until a lane is free. Without any usable lane the work shows that
    /// it waits for the network.
    async fn ready(&self, work: &Work) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before looking, so that no change is missed.
            changed.as_mut().enable();
            match self.choose() {
                Choice::Take(_) => return,
                Choice::Full => changed.await,
                Choice::Closed { until, offline } => {
                    if offline {
                        work.offline(true);
                    }
                    tokio::select! {
                        () = changed => {}
                        () = sleep_until(until) => {}
                    }
                }
            }
        }
    }

    /// Like [`Self::take`], but waits while the lanes only are full.
    async fn take_connected(self: &Arc<Self>) -> Option<LaneUse> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(lane) = self.take() {
                return Some(lane);
            }
            if matches!(self.choose(), Choice::Closed { .. }) {
                return None;
            }
            changed.await;
        }
    }

    fn part_speed(&self) -> Option<u64> {
        lock(&self.now).part_speed
    }

    /// Forget all pauses: the network is back or a person asked to go on.
    fn clear(&self) {
        {
            let mut now = lock(&self.now);
            now.visit_refusals = 0;
            for lane in &mut now.lanes {
                lane.closed_until = None;
                lane.misses = 0;
            }
        }
        self.changed.notify_waiters();
    }
}

// --- Jobs in memory ------------------------------------------------------

/// Held by everything that works on one file, also by blocking work that
/// outlives its task. Nobody else may start on the file before it is gone.
struct Lease {
    stop: AtomicBool,
    wake: Arc<Notify>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

/// Held by the task itself. All other holders stop when it goes.
struct LeaseHold(Arc<Lease>);

impl Drop for LeaseHold {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Idle,
    Running,
    Checking,
    Saving,
}

/// Work on one file, or on all folders of a job.
#[derive(Default)]
struct Task {
    lease: Weak<Lease>,
    abort: Option<AbortHandle>,
    stage: Stage,
    offline: bool,
    locked: bool,
}

impl Task {
    fn is_held(&self) -> bool {
        self.lease.strong_count() > 0
    }

    fn halt(&mut self) {
        if let Some(lease) = self.lease.upgrade() {
            lease.stop.store(true, Ordering::Release);
        }
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.stage = Stage::Idle;
        self.offline = false;
    }

    fn state(&self) -> TransferState {
        match self.stage {
            _ if self.locked => TransferState::WaitingUnlock,
            Stage::Idle => TransferState::Queued,
            _ if self.offline => TransferState::WaitingNetwork,
            Stage::Running => TransferState::Running,
            Stage::Checking => TransferState::Checking,
            Stage::Saving => TransferState::Saving,
        }
    }
}

enum Plan {
    Open(Arc<JobPlan>),
    Locked,
    Broken(FailReason),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flag {
    Active,
    Paused,
    Cancelled,
}

struct FileNow {
    mark: u8,
    task: Task,
    done: Option<u64>,
    total: Option<u64>,
}

/// Speed of a job over the last seconds.
#[derive(Default)]
struct Meter {
    since: Option<Instant>,
    bytes: u64,
    last: Option<(Instant, u64)>,
}

impl Meter {
    const SPAN: Duration = Duration::from_secs(2);
    const VALID: Duration = Duration::from_secs(15);

    fn add(&mut self, bytes: u64, now: Instant) {
        let Some(since) = self.since else {
            self.since = Some(now);
            return;
        };
        self.bytes = self.bytes.saturating_add(bytes);
        let time = now.duration_since(since);
        if time >= Self::SPAN {
            self.last = per_second(self.bytes, time).map(|speed| (now, speed));
            self.since = Some(now);
            self.bytes = 0;
        }
    }

    fn speed(&self, now: Instant) -> Option<u64> {
        self.last
            .filter(|(at, _)| now.duration_since(*at) < Self::VALID)
            .map(|(_, speed)| speed)
    }
}

struct Job {
    id: Arc<str>,
    kind: Option<TransferKind>,
    created_ms: u64,
    bytes: Option<u64>,
    plan: Plan,
    /// Absent if the job is unreadable.
    marks: Option<Arc<Mutex<Marks>>>,
    flag: Flag,
    folders: Vec<u8>,
    /// Creates the folders before any file starts.
    maker: Task,
    files: Vec<FileNow>,
    meter: Meter,
}

fn failed(mark: u8) -> Option<FailReason> {
    mark.checked_sub(state::FAILED)
        .and_then(FailReason::from_code)
}

/// `None` as soon as one of the values is not known.
fn sum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values
        .into_iter()
        .try_fold(0_u64, |sum, value| sum.checked_add(value?))
}

fn planned_size(file: &PlanFile) -> Option<u64> {
    match file {
        PlanFile::Download(file) => file.size,
        PlanFile::Upload(file) => Some(file.size),
        PlanFile::Copy(file) => file.size,
    }
}

impl Job {
    fn load(store: &TransferStore, stored: StoredJob) -> Self {
        let mut job = Self {
            id: stored.id.into(),
            kind: None,
            created_ms: 0,
            bytes: None,
            plan: Plan::Locked,
            marks: None,
            flag: Flag::Active,
            folders: Vec::new(),
            maker: Task::default(),
            files: Vec::new(),
            meter: Meter::default(),
        };
        let header = match stored.header {
            Ok(header) => header,
            Err(error) => {
                job.plan = broken(error);
                return job;
            }
        };
        job.kind = Some(header.kind);
        job.created_ms = header.created_ms;
        job.bytes = header.bytes;
        let marks = match stored.marks {
            Ok(marks) => marks,
            Err(error) => {
                job.plan = broken(error);
                return job;
            }
        };
        let mut values = marks.values().iter().copied();
        job.flag = match values.next() {
            Some(state::PAUSED) => Flag::Paused,
            Some(state::CANCELLED) => Flag::Cancelled,
            _ => Flag::Active,
        };
        job.folders = values.by_ref().take(index(header.folders)).collect();
        job.files = values
            .map(|mark| FileNow {
                mark,
                task: Task::default(),
                done: None,
                total: None,
            })
            .collect();
        job.marks = Some(Arc::new(Mutex::new(marks)));
        job.open(stored.plan);
        for file in store.file_indexes(&job.id).unwrap_or_default() {
            if let (Some(now), Ok(progress)) = (
                job.files.get_mut(file),
                store.file_progress(&job.id, file),
            ) {
                now.done = progress.done;
                now.total = progress.size.or(now.total);
            }
        }
        job
    }

    /// Take over the plan and what it says about sizes.
    fn open(&mut self, plan: Result<JobPlan, StoreError>) {
        match plan {
            Ok(plan) => {
                for (now, file) in self.files.iter_mut().zip(&plan.files) {
                    now.total = now.total.or(planned_size(file));
                    // Without a record nothing was loaded yet.
                    now.done = now.done.or(Some(0));
                }
                self.plan = Plan::Open(Arc::new(plan));
            }
            Err(error) => self.plan = broken(error),
        }
    }

    fn task(&mut self, file: Option<usize>) -> Option<&mut Task> {
        match file {
            None => Some(&mut self.maker),
            Some(file) => self.files.get_mut(file).map(|file| &mut file.task),
        }
    }

    fn tasks(&mut self) -> impl Iterator<Item = &mut Task> {
        std::iter::once(&mut self.maker).chain(self.files.iter_mut().map(|file| &mut file.task))
    }

    fn is_held(&self) -> bool {
        self.maker.is_held() || self.files.iter().any(|file| file.task.is_held())
    }

    fn has_open(&self) -> bool {
        self.folders.contains(&state::OPEN)
            || self.files.iter().any(|file| file.mark == state::OPEN)
    }

    /// Whether the runner still has something to do here.
    fn is_pending(&self) -> bool {
        if self.flag != Flag::Active || !matches!(self.plan, Plan::Open(_)) {
            return false;
        }
        if self.folders.contains(&state::OPEN) {
            return !self.maker.locked;
        }
        self.files
            .iter()
            .any(|file| file.mark == state::OPEN && !file.task.locked)
    }

    /// Position in [`Marks`]: the job, its folders, its files.
    fn position(&self, file: usize) -> usize {
        1 + self.folders.len() + file
    }

    /// State of something that is not over yet.
    fn open_state(&self, task: &Task) -> TransferState {
        match (self.flag, &self.plan) {
            (Flag::Paused | Flag::Cancelled, _) => TransferState::Paused,
            (Flag::Active, Plan::Locked) => TransferState::WaitingUnlock,
            (Flag::Active, _) => task.state(),
        }
    }

    fn file_state(&self, file: &FileNow) -> TransferState {
        match file.mark {
            state::DONE | state::SKIPPED => TransferState::Done,
            mark => failed(mark).map_or_else(
                || self.open_state(&file.task),
                TransferState::Failed,
            ),
        }
    }

    fn state(&self) -> TransferState {
        if let Plan::Broken(reason) = self.plan {
            return TransferState::Failed(reason);
        }
        let maker = self
            .folders
            .contains(&state::OPEN)
            .then(|| self.open_state(&self.maker));
        let folders = self.folders.iter().copied().filter_map(failed);
        self.files
            .iter()
            .map(|file| self.file_state(file))
            .chain(maker)
            .chain(folders.map(TransferState::Failed))
            .min_by_key(|state| state.rank())
            .unwrap_or(TransferState::Done)
    }

    fn view(&self) -> TransferView {
        let state = self.state();
        let readable = self.marks.is_some();
        let count = |wanted: fn(u8) -> bool| {
            readable.then(|| self.files.iter().filter(|file| wanted(file.mark)).count())
        };
        let moved = || self.files.iter().filter(|file| file.mark != state::SKIPPED);
        let skipped = count(|mark| mark == state::SKIPPED);
        let total = sum(moved().map(|file| file.total));
        let stated = self.bytes.filter(|_| skipped == Some(0));
        TransferView {
            id: self.id.to_string(),
            kind: self.kind,
            name: match &self.plan {
                Plan::Open(plan) => Some(plan.name.clone()),
                Plan::Locked | Plan::Broken(_) => None,
            },
            state,
            bytes_done: sum(moved().map(|file| match file.mark {
                state::DONE => file.total,
                _ => file.done,
            }))
            .filter(|_| readable),
            bytes_total: total.filter(|_| readable).or(stated),
            bytes_per_second: self
                .meter
                .speed(Instant::now())
                .filter(|_| state == TransferState::Running),
            files_total: count(|_| true),
            files_done: count(|mark| mark == state::DONE),
            files_skipped: skipped,
            files_failed: count(|mark| failed(mark).is_some()),
            folders_failed: readable
                .then(|| self.folders.iter().filter(|mark| failed(**mark).is_some()).count()),
        }
    }

    fn file_views(&self) -> Vec<FileView> {
        let plan = match &self.plan {
            Plan::Open(plan) => Some(plan),
            Plan::Locked | Plan::Broken(_) => None,
        };
        self.files
            .iter()
            .enumerate()
            .map(|(number, file)| FileView {
                name: plan
                    .and_then(|plan| plan.files.get(number))
                    .map(|file| match file {
                        PlanFile::Download(file) => file.origin.path.clone(),
                        PlanFile::Upload(file) => file.target.path.clone(),
                        PlanFile::Copy(file) => file.target.path.clone(),
                    }),
                state: self.file_state(file),
                skipped: file.mark == state::SKIPPED,
                bytes_done: match file.mark {
                    state::DONE => file.total,
                    _ => file.done,
                },
                bytes_total: file.total,
            })
            .collect()
    }
}

fn broken(error: StoreError) -> Plan {
    match Stop::from(error) {
        Stop::Fail(reason) => Plan::Broken(reason),
        _ => Plan::Locked,
    }
}

#[derive(Default)]
struct Pace {
    last: Option<Instant>,
    /// Progress that nobody was told yet.
    due: bool,
}

struct Inner {
    store: Arc<TransferStore>,
    hosts: Arc<dyn Hosts>,
    files: Arc<dyn LocalFiles>,
    memory_bytes: usize,
    memory: Arc<Semaphore>,
    /// In the order of creation.
    jobs: Mutex<Vec<Job>>,
    pools: Mutex<HashMap<String, Arc<HostPool>>>,
    revision: watch::Sender<u64>,
    pace: Mutex<Pace>,
    running: AtomicBool,
    /// Plans that were locked are to be tried again.
    recheck: AtomicBool,
    /// For the runner.
    wake: Arc<Notify>,
    /// Ends the pauses of single files.
    nudge: Notify,
}

fn load_jobs(store: &TransferStore) -> Result<Vec<Job>, StoreError> {
    let mut jobs: Vec<Job> = store
        .job_ids()?
        .iter()
        .map(|id| Job::load(store, store.load_job(id)))
        .collect();
    jobs.sort_by(|a, b| (a.created_ms, &a.id).cmp(&(b.created_ms, &b.id)));
    Ok(jobs)
}

/// Resets what only a running engine may say.
struct Running(Arc<Inner>);

impl Drop for Running {
    fn drop(&mut self) {
        for job in lock(&self.0.jobs).iter_mut() {
            job.tasks().for_each(Task::halt);
        }
        self.0.running.store(false, Ordering::Release);
        self.0.changed();
    }
}

impl Inner {
    fn update<T>(&self, job: &str, change: impl FnOnce(&mut Job) -> T) -> Option<T> {
        lock(&self.jobs)
            .iter_mut()
            .find(|known| *known.id == *job)
            .map(change)
    }

    fn pool(&self, host: &str) -> Arc<HostPool> {
        Arc::clone(lock(&self.pools).entry(host.to_owned()).or_default())
    }

    /// Tell everybody at once.
    fn changed(&self) {
        {
            let mut pace = lock(&self.pace);
            pace.last = Some(Instant::now());
            pace.due = false;
        }
        self.revision
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    /// Only bytes moved. The runner makes up for a notice that is skipped here.
    fn progressed(&self) {
        {
            let mut pace = lock(&self.pace);
            if pace.last.is_some_and(|last| last.elapsed() < NOTICE) {
                if !pace.due {
                    pace.due = true;
                    self.wake.notify_one();
                }
                return;
            }
        }
        self.changed();
    }

    fn notice_at(&self) -> Option<Instant> {
        let pace = lock(&self.pace);
        pace.last.filter(|_| pace.due).map(|last| last + NOTICE)
    }

    /// Clear all pauses and look again at what was locked.
    fn refresh(&self) {
        for job in lock(&self.jobs).iter_mut() {
            job.tasks().for_each(|task| task.locked = false);
        }
        for pool in lock(&self.pools).values() {
            pool.clear();
        }
        self.recheck.store(true, Ordering::Release);
        self.nudge.notify_waiters();
        self.wake.notify_one();
        self.changed();
    }

    fn is_pending(&self) -> bool {
        lock(&self.jobs).iter().any(Job::is_pending)
    }

    /// Start whatever may start now.
    fn start(self: &Arc<Self>, tasks: &mut JoinSet<()>) {
        let mut jobs = lock(&self.jobs);
        let mut busy: HashMap<String, usize> = HashMap::new();
        for job in jobs.iter() {
            let Plan::Open(plan) = &job.plan else {
                continue;
            };
            let held = job.files.iter().filter(|file| file.task.is_held()).count()
                + usize::from(job.maker.is_held());
            for host in std::iter::once(&plan.host).chain(&plan.to) {
                *busy.entry(host.clone()).or_default() += held;
            }
        }
        for job in jobs.iter_mut() {
            if !job.is_pending() {
                continue;
            }
            let (Plan::Open(plan), Some(marks)) = (&job.plan, &job.marks) else {
                continue;
            };
            let (plan, marks) = (Arc::clone(plan), Arc::clone(marks));
            let units: Vec<Option<usize>> = if job.folders.contains(&state::OPEN) {
                vec![None]
            } else {
                (0..job.files.len()).map(Some).collect()
            };
            for unit in units {
                if let Some(file) = unit.and_then(|file| job.files.get(file))
                    && file.mark != state::OPEN
                {
                    continue;
                }
                let hosts = || std::iter::once(&plan.host).chain(&plan.to);
                if hosts().any(|host| busy.get(host).is_some_and(|busy| *busy >= FILES_PER_HOST)) {
                    break;
                }
                let id = Arc::clone(&job.id);
                let Some(task) = job.task(unit).filter(|task| !task.locked && !task.is_held())
                else {
                    continue;
                };
                let lease = Arc::new(Lease {
                    stop: AtomicBool::new(false),
                    wake: Arc::clone(&self.wake),
                });
                let work = Work {
                    inner: Arc::clone(self),
                    job: id,
                    plan: Arc::clone(&plan),
                    marks: Arc::clone(&marks),
                    file: unit,
                    lease: Arc::clone(&lease),
                };
                task.lease = Arc::downgrade(&lease);
                task.stage = Stage::Running;
                task.offline = false;
                task.abort = Some(tasks.spawn(work.run(LeaseHold(lease))));
                for host in hosts() {
                    *busy.entry(host.clone()).or_default() += 1;
                }
            }
        }
    }

    /// A task that panicked must not start again and again.
    fn ended(&self, end: Result<(), JoinError>) {
        let Err(error) = end else {
            return;
        };
        if !error.is_panic() {
            return;
        }
        let failed = state::FAILED + FailReason::Protocol.code();
        let is_it = |task: &Task| {
            task.abort
                .as_ref()
                .is_some_and(|abort| abort.id() == error.id())
        };
        for job in lock(&self.jobs).iter_mut() {
            if is_it(&job.maker) {
                job.maker.halt();
                for folder in job.folders.iter_mut().filter(|mark| **mark == state::OPEN) {
                    *folder = failed;
                }
            }
            for file in job.files.iter_mut().filter(|file| is_it(&file.task)) {
                file.task.halt();
                file.mark = failed;
            }
        }
        self.changed();
    }

    /// Try the plans again that could not be opened while the keys were locked.
    fn open_locked(&self) {
        let locked: Vec<Arc<str>> = lock(&self.jobs)
            .iter()
            .filter(|job| matches!(job.plan, Plan::Locked))
            .map(|job| Arc::clone(&job.id))
            .collect();
        for id in locked {
            let plan = self.store.load_plan(&id);
            self.update(&id, |job| job.open(plan));
            self.changed();
        }
    }

    /// Remove what was cancelled or is too old.
    fn clean_up(&self) -> Result<(), EngineError> {
        let cancelled: Vec<_> = lock(&self.jobs)
            .iter()
            .filter(|job| job.flag == Flag::Cancelled && !job.is_held())
            .map(|job| Cancelled::new(job, false))
            .collect();
        for job in cancelled {
            job.abandon(self)?;
            self.forget(&job.id);
        }
        let busy = lock(&self.jobs)
            .iter()
            .filter(|job| job.is_held())
            .map(|job| job.id.to_string())
            .collect();
        for id in self.store.expire(SystemTime::now(), &busy)? {
            self.forget(&id);
        }
        Ok(())
    }

    fn forget(&self, id: &str) {
        lock(&self.jobs).retain(|job| *job.id != *id);
        self.changed();
    }
}

/// Blocking work for the engine itself.
async fn on_disk<T: Send + 'static>(
    inner: &Arc<Inner>,
    work: impl FnOnce(&Inner) -> Result<T, EngineError> + Send + 'static,
) -> Result<T, EngineError> {
    let inner = Arc::clone(inner);
    spawn_blocking(move || work(&inner)).await.unwrap_or(Err(
        EngineError::Store(StoreError::Io(std::io::ErrorKind::Other)),
    ))
}

/// A request to forget a transfer on a host.
struct Withdrawal {
    host: String,
    transfer_id: String,
    /// The host may already have been told to publish the file.
    finishing: bool,
}

/// What is needed to give up a job.
struct Cancelled {
    id: Arc<str>,
    kind: Option<TransferKind>,
    plan: Option<Arc<JobPlan>>,
    /// Some blocking work has not ended yet, so its files must stay.
    held: bool,
}

impl Cancelled {
    fn new(job: &Job, held: bool) -> Self {
        Self {
            id: Arc::clone(&job.id),
            kind: job.kind,
            plan: match &job.plan {
                Plan::Open(plan) => Some(Arc::clone(plan)),
                Plan::Locked | Plan::Broken(_) => None,
            },
            held,
        }
    }

    /// Clear destinations and delete local parts and keys. Returns what the
    /// hosts should forget, and whether a file may exist anyway.
    fn abandon(&self, inner: &Inner) -> Result<(Vec<Withdrawal>, bool), EngineError> {
        let mut withdrawals = Vec::new();
        let mut may_exist = false;
        for file in inner.store.file_indexes(&self.id)? {
            let phase = inner.store.file_progress(&self.id, file).map(|now| now.phase);
            let record = inner.store.load_file(&self.id, file).ok().flatten();
            let planned = self.plan.as_ref().and_then(|plan| plan.files.get(file));
            let (Some(plan), Some(record), Some(planned)) = (&self.plan, record, planned) else {
                // Without its record nobody can be asked.
                may_exist |= !matches!(phase, Ok(Phase::Staging | Phase::Ready | Phase::Moving));
                continue;
            };
            if record.phase == Phase::Staging {
                continue;
            }
            let finishing = record.phase == Phase::Saving;
            let secret = &record.secret;
            if let PlanFile::Download(file) = planned
                && finishing
            {
                may_exist |= self.held || self.clear_sink(inner, file, &record);
            }
            if self.kind != Some(TransferKind::Upload) {
                withdrawals.push(Withdrawal {
                    host: plan.host.clone(),
                    transfer_id: secret.transfer_id.clone(),
                    finishing: false,
                });
            }
            if self.kind != Some(TransferKind::Download) {
                withdrawals.push(Withdrawal {
                    host: plan.to.as_ref().unwrap_or(&plan.host).clone(),
                    transfer_id: upload_id(&record).to_owned(),
                    finishing,
                });
            }
        }
        if !self.held {
            inner.store.remove_job(&self.id)?;
        }
        // The answer to these matters most.
        withdrawals.sort_by_key(|withdrawal| !withdrawal.finishing);
        Ok((withdrawals, may_exist))
    }

    /// Returns whether the finished file is already there.
    fn clear_sink(&self, inner: &Inner, file: &DownloadFile, record: &FileRecord) -> bool {
        let Ok(mut sink) = inner.files.sink(&file.place, file.rule) else {
            return false;
        };
        if let (Some(size), Some(digest)) = (record.size, &record.secret.digest)
            && sink.holds(size, digest) == Ok(true)
        {
            return true;
        }
        sink.discard();
        false
    }
}

/// Transfer id on the host that receives the file.
fn upload_id(record: &FileRecord) -> &str {
    let secret = &record.secret;
    secret.upload_id.as_deref().unwrap_or(&secret.transfer_id)
}

// --- The engine ----------------------------------------------------------

/// All transfers of this device.
pub struct TransferEngine {
    inner: Arc<Inner>,
}

fn valid_label(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_LABEL_BYTES
}

fn valid_place(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_PLACE_BYTES
}

/// Two files of one job must not write to the same place.
fn all_different<'a, T: Eq + std::hash::Hash>(values: impl Iterator<Item = &'a T>) -> bool
where
    T: 'a,
{
    let mut seen = HashSet::new();
    values.into_iter().all(|value| seen.insert(value))
}

fn different_targets<'a>(targets: impl Iterator<Item = &'a FileOrigin>) -> bool {
    let mut seen = HashSet::new();
    targets
        .into_iter()
        .all(|target| seen.insert((&target.export, &target.path)))
}

fn remote_folders(folders: Vec<FileOrigin>) -> Result<Vec<PlanFolder>, EngineError> {
    folders
        .into_iter()
        .map(|target| {
            if !target.is_valid() {
                return Err(EngineError::Invalid);
            }
            Ok(PlanFolder::Remote {
                change_id: new_id()?,
                target,
            })
        })
        .collect()
}

impl TransferEngine {
    /// Reads the store and therefore blocks.
    pub fn new(
        store: Arc<TransferStore>,
        hosts: Arc<dyn Hosts>,
        files: Arc<dyn LocalFiles>,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        let units = options.memory_bytes / MEMORY_UNIT;
        if units == 0 {
            return Err(EngineError::Invalid);
        }
        let jobs = if store.is_writer() {
            load_jobs(&store)?
        } else {
            // Another process changes them, so they are read again each time.
            Vec::new()
        };
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                hosts,
                files,
                memory_bytes: options.memory_bytes,
                memory: Arc::new(Semaphore::new(units.min(Semaphore::MAX_PERMITS))),
                jobs: Mutex::new(jobs),
                pools: Mutex::default(),
                revision: watch::Sender::new(0),
                pace: Mutex::default(),
                running: AtomicBool::new(false),
                recheck: AtomicBool::new(false),
                wake: Arc::default(),
                nudge: Notify::new(),
            }),
        })
    }

    fn writer(&self) -> Result<(), EngineError> {
        if self.inner.store.is_writer() {
            Ok(())
        } else {
            Err(EngineError::ReadOnly)
        }
    }

    pub async fn enqueue_download(&self, new: NewDownload) -> Result<String, EngineError> {
        let valid = new.folders.iter().all(|place| valid_place(place))
            && new.files.iter().all(|file| {
                file.origin.is_valid() && valid_id(&file.revision) && valid_place(&file.place)
            })
            && all_different(new.files.iter().map(|file| &file.place));
        if !valid {
            return Err(EngineError::Invalid);
        }
        let folders = new
            .folders
            .into_iter()
            .map(|place| PlanFolder::Local { place })
            .collect();
        let files = new.files.into_iter().map(PlanFile::Download).collect();
        self.enqueue(TransferKind::Download, new.host, None, new.name, folders, files)
            .await
    }

    pub async fn enqueue_upload(&self, new: NewUpload) -> Result<String, EngineError> {
        let valid = new.files.iter().all(|file| {
            valid_place(&file.place) && file.target.is_valid() && file.rule.is_valid()
        }) && different_targets(new.files.iter().map(|file| &file.target));
        if !valid {
            return Err(EngineError::Invalid);
        }
        let folders = remote_folders(new.folders)?;
        let files = new.files.into_iter().map(PlanFile::Upload).collect();
        self.enqueue(TransferKind::Upload, new.host, None, new.name, folders, files)
            .await
    }

    /// Copy from one host to another. This device only passes sealed parts on.
    pub async fn enqueue_copy(&self, new: NewCopy) -> Result<String, EngineError> {
        let valid = valid_label(&new.to)
            && new.files.iter().all(|file| {
                file.origin.is_valid()
                    && valid_id(&file.revision)
                    && file.target.is_valid()
                    && file.rule.is_valid()
            })
            && different_targets(new.files.iter().map(|file| &file.target));
        if !valid {
            return Err(EngineError::Invalid);
        }
        let folders = remote_folders(new.folders)?;
        let files = new.files.into_iter().map(PlanFile::Copy).collect();
        self.enqueue(
            TransferKind::Copy,
            new.from,
            Some(new.to),
            new.name,
            folders,
            files,
        )
        .await
    }

    async fn enqueue(
        &self,
        kind: TransferKind,
        host: String,
        to: Option<String>,
        name: String,
        folders: Vec<PlanFolder>,
        files: Vec<PlanFile>,
    ) -> Result<String, EngineError> {
        self.writer()?;
        if !valid_label(&host) || !valid_label(&name) || (files.is_empty() && folders.is_empty()) {
            return Err(EngineError::Invalid);
        }
        if files.len() > MAX_ENTRIES || folders.len() > MAX_ENTRIES {
            return Err(StoreError::TooMany.into());
        }
        let sizes = || files.iter().map(planned_size);
        if sizes().flatten().any(|size| size > MAX_FILE_BYTES) {
            return Err(EngineError::Invalid);
        }
        let bytes = sum(sizes());
        let plan = JobPlan {
            job: new_id()?,
            name,
            host,
            to,
            folders,
            files,
        };
        let id = plan.job.clone();
        on_disk(&self.inner, move |inner| {
            let header = JobHeader::new(kind, &plan, bytes, now_ms())?;
            let marks = inner.store.create_job(&header, &plan)?;
            let job = Job::load(
                &inner.store,
                StoredJob {
                    id: plan.job.clone(),
                    header: Ok(header),
                    plan: Ok(plan),
                    marks: Ok(marks),
                },
            );
            lock(&inner.jobs).push(job);
            Ok(())
        })
        .await?;
        self.inner.changed();
        self.inner.wake.notify_one();
        Ok(id)
    }

    /// Stop a job until [`Self::resume`]. It stays paused after a restart.
    pub async fn pause(&self, id: &str) -> Result<(), EngineError> {
        self.writer()?;
        let marks = self
            .inner
            .update(id, |job| match (job.flag, &job.marks) {
                (Flag::Active, Some(marks)) if job.has_open() => Ok(Arc::clone(marks)),
                _ => Err(EngineError::NotPossible),
            })
            .ok_or(EngineError::Unknown)??;
        on_disk(&self.inner, move |_| {
            Ok(lock(&marks).set(&[(0, state::PAUSED)])?)
        })
        .await?;
        self.inner.update(id, |job| {
            if job.flag == Flag::Active {
                job.flag = Flag::Paused;
                job.tasks().for_each(Task::halt);
            }
        });
        self.inner.changed();
        Ok(())
    }

    /// Continue a paused job, and try again what failed and
    /// [can resume](FailReason::can_resume).
    pub async fn resume(&self, id: &str) -> Result<(), EngineError> {
        self.writer()?;
        let resumable = |mark: u8| failed(mark).is_some_and(FailReason::can_resume);
        let (marks, again, waits) = self
            .inner
            .update(id, |job| {
                let marks = job.marks.clone()?;
                let folders = (1..).zip(job.folders.iter().copied());
                let files = (job.position(0)..).zip(job.files.iter().map(|file| file.mark));
                let mut again: Vec<_> = folders
                    .chain(files)
                    .filter(|(_, mark)| resumable(*mark))
                    .map(|(position, _)| (position, state::OPEN))
                    .collect();
                if job.flag == Flag::Paused {
                    again.push((0, state::ACTIVE));
                }
                let waits = job.flag == Flag::Active && job.has_open();
                (job.flag != Flag::Cancelled).then_some((marks, again, waits))
            })
            .ok_or(EngineError::Unknown)?
            .ok_or(EngineError::NotPossible)?;
        if again.is_empty() && !waits {
            return Err(EngineError::NotPossible);
        }
        let stored = again.clone();
        on_disk(&self.inner, move |_| Ok(lock(&marks).set(&stored)?)).await?;
        self.inner.update(id, |job| {
            let first = job.position(0);
            for (position, _) in again {
                if position == 0 {
                    if job.flag == Flag::Paused {
                        job.flag = Flag::Active;
                    }
                } else if let Some(file) = position.checked_sub(first) {
                    if let Some(file) = job.files.get_mut(file) {
                        file.mark = state::OPEN;
                    }
                } else if let Some(folder) = job.folders.get_mut(position - 1) {
                    *folder = state::OPEN;
                }
            }
        });
        self.inner.refresh();
        Ok(())
    }

    /// Stop a job and delete its parts and keys, or remove a finished job from
    /// the list. What was completed before stays.
    pub async fn cancel(&self, id: &str) -> Result<CancelEnd, EngineError> {
        self.writer()?;
        let inner = &self.inner;
        let marks = inner
            .update(id, |job| (job.flag != Flag::Cancelled).then(|| job.marks.clone()))
            .flatten()
            .ok_or(EngineError::Unknown)?;
        if let Some(marks) = marks {
            on_disk(inner, move |_| {
                Ok(lock(&marks).set(&[(0, state::CANCELLED)])?)
            })
            .await?;
        }
        let halted: Vec<usize> = inner
            .update(id, |job| {
                job.flag = Flag::Cancelled;
                let halted = (0..)
                    .zip(&job.files)
                    .filter(|(_, file)| file.task.is_held() && file.mark == state::OPEN)
                    .map(|(number, _)| number)
                    .collect();
                job.tasks().for_each(Task::halt);
                halted
            })
            .unwrap_or_default();
        inner.changed();
        let until = Instant::now() + CANCEL_TIME;
        let held = loop {
            let held = inner.update(id, |job| job.is_held()).unwrap_or(false);
            if !held || Instant::now() >= until {
                break held;
            }
            sleep(Duration::from_millis(20)).await;
        };
        let (job, finished) = inner
            .update(id, |job| {
                let finished = halted.iter().any(|file| {
                    job.files
                        .get(*file)
                        .is_some_and(|file| file.mark == state::DONE)
                });
                (Cancelled::new(job, held), finished)
            })
            .ok_or(EngineError::Unknown)?;
        let (withdrawals, saved) = on_disk(inner, move |inner| job.abandon(inner)).await?;
        if !held {
            inner.forget(id);
        }
        let mut confirmed = 0;
        // The list begins with those whose answer matters.
        let _ = timeout(CANCEL_TIME, async {
            for withdrawal in &withdrawals {
                let Some(client) = inner.hosts.client(&withdrawal.host) else {
                    continue;
                };
                let request = HostRequest::CancelTransfer {
                    transfer_id: withdrawal.transfer_id.clone(),
                };
                let answer = client.transfer(Lane::Transfer(0), request).await;
                if withdrawal.finishing && answer == Ok(HostReply::Cancelled) {
                    confirmed += 1;
                }
            }
        })
        .await;
        let finishing = withdrawals.iter().filter(|sent| sent.finishing).count();
        Ok(if finished || saved || confirmed < finishing {
            CancelEnd::MayExist
        } else {
            CancelEnd::Cancelled
        })
    }

    /// Give a file whose place is gone another one. Its parts are kept, and it
    /// continues at once.
    pub async fn change_place(
        &self,
        id: &str,
        file: usize,
        place: String,
    ) -> Result<(), EngineError> {
        self.writer()?;
        if !valid_place(&place) {
            return Err(EngineError::Invalid);
        }
        let gone = state::FAILED + FailReason::PlaceGone.code();
        let (mut plan, marks, position) = self
            .inner
            .update(id, |job| {
                let is_gone = job.files.get(file).is_some_and(|file| file.mark == gone);
                match (&job.plan, &job.marks) {
                    (Plan::Open(plan), Some(marks)) if is_gone && job.flag != Flag::Cancelled => {
                        Some((JobPlan::clone(plan), Arc::clone(marks), job.position(file)))
                    }
                    _ => None,
                }
            })
            .ok_or(EngineError::Unknown)?
            .ok_or(EngineError::NotPossible)?;
        match plan.files.get_mut(file) {
            Some(PlanFile::Download(file)) => file.place = place,
            Some(PlanFile::Upload(file)) => file.place = place,
            Some(PlanFile::Copy(_)) | None => return Err(EngineError::NotPossible),
        }
        let destinations = plan.files.iter().filter_map(|file| match file {
            PlanFile::Download(file) => Some(&file.place),
            PlanFile::Upload(_) | PlanFile::Copy(_) => None,
        });
        if !all_different(destinations) {
            return Err(EngineError::Invalid);
        }
        let plan = on_disk(&self.inner, move |inner| {
            inner.store.replace_plan(&plan)?;
            lock(&marks).set(&[(position, state::OPEN)])?;
            Ok(plan)
        })
        .await?;
        self.inner.update(id, |job| {
            job.plan = Plan::Open(Arc::new(plan));
            if let Some(file) = job.files.get_mut(file) {
                file.mark = state::OPEN;
            }
        });
        self.inner.changed();
        self.inner.wake.notify_one();
        Ok(())
    }

    /// All jobs in the order in which they were started. Beside another process
    /// that runs them this reads the disk and blocks.
    #[must_use]
    pub fn list(&self) -> Vec<TransferView> {
        let views = |jobs: &[Job]| {
            jobs.iter()
                .filter(|job| job.flag != Flag::Cancelled)
                .map(Job::view)
                .collect()
        };
        if self.inner.store.is_writer() {
            views(&lock(&self.inner.jobs))
        } else {
            views(&load_jobs(&self.inner.store).unwrap_or_default())
        }
    }

    /// The files of one job. Blocks like [`Self::list`].
    #[must_use]
    pub fn files(&self, id: &str) -> Option<Vec<FileView>> {
        if self.inner.store.is_writer() {
            return self
                .inner
                .update(id, |job| {
                    (job.flag != Flag::Cancelled).then(|| job.file_views())
                })
                .flatten();
        }
        load_jobs(&self.inner.store)
            .unwrap_or_default()
            .iter()
            .find(|job| *job.id == *id && job.flag != Flag::Cancelled)
            .map(Job::file_views)
    }

    /// A number that changes with the list: at once for states, at most every
    /// 250 ms for bytes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.revision.subscribe()
    }

    /// The network is back or the device was unlocked: try everything again
    /// that waits.
    pub fn network_available(&self) {
        self.inner.refresh();
    }

    /// Work until nothing is left that could go on by itself. The caller runs
    /// it again after an unlock or when something new was added meanwhile.
    pub async fn run(&self) -> Result<(), EngineError> {
        self.writer()?;
        let inner = &self.inner;
        if inner.running.swap(true, Ordering::AcqRel) {
            return Err(EngineError::AlreadyRunning);
        }
        // Declared before the tasks, so that it goes after them.
        let _running = Running(Arc::clone(inner));
        let mut tasks = JoinSet::new();
        inner.refresh();
        on_disk(inner, Inner::clean_up).await?;
        loop {
            if inner.recheck.swap(false, Ordering::AcqRel) {
                on_disk(inner, |inner| {
                    inner.open_locked();
                    Ok(())
                })
                .await?;
            }
            inner.start(&mut tasks);
            if tasks.is_empty() && !inner.is_pending() {
                return Ok(());
            }
            let notice = inner.notice_at();
            tokio::select! {
                Some(end) = tasks.join_next() => inner.ended(end),
                () = inner.wake.notified() => {}
                () = sleep_until(notice.unwrap_or_else(Instant::now)), if notice.is_some() => {
                    inner.changed();
                }
            }
        }
    }
}

// --- One file ------------------------------------------------------------

/// Which host of a transfer a request goes to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Source,
    Target,
}

/// Why one attempt brought no answer to use.
enum Miss {
    Again,
    Stop(Stop),
}

enum End {
    Done,
    Skipped,
}

/// State of an upload on its target after `BeginUpload`.
enum Begun {
    Missing(Vec<u32>),
    Finishing,
    Finished,
    Skipped,
}

/// A sealed part and the memory it uses.
struct Loaded {
    part: u32,
    sealed: Vec<u8>,
    _memory: OwnedSemaphorePermit,
}

/// Where the parts for a target host come from.
enum Supply {
    Store(Arc<Parts>),
    /// Another host, under its own transfer id.
    Host(String),
}

/// Everything that work on one file, or on the folders of a job, needs.
#[derive(Clone)]
struct Work {
    inner: Arc<Inner>,
    job: Arc<str>,
    plan: Arc<JobPlan>,
    marks: Arc<Mutex<Marks>>,
    /// `None`: the folders.
    file: Option<usize>,
    lease: Arc<Lease>,
}

fn joined<T>(end: Result<Result<T, Stop>, JoinError>) -> Result<T, Stop> {
    end.unwrap_or(Err(Stop::Fail(FailReason::Protocol)))
}

/// A record with new ids and a new key.
fn new_record(
    work: &Work,
    phase: Phase,
    size: Option<u64>,
    part_size: u32,
    revision: String,
) -> Result<FileRecord, Stop> {
    let file = work.file.unwrap_or_default();
    Ok(FileRecord {
        phase,
        size,
        part_size,
        secret: FileSecret {
            job: work.job.to_string(),
            index: u32::try_from(file).map_err(|_| Stop::Fail(FailReason::Protocol))?,
            transfer_id: new_id()?,
            upload_id: None,
            change_id: None,
            key: *ContentKey::generate()?.to_transfer_key().as_bytes(),
            revision,
            target: None,
            digest: None,
        },
    })
}

fn known_size(record: &FileRecord) -> Result<u64, Stop> {
    record.size.ok_or(Stop::Fail(FailReason::Damaged))
}

fn manifest(origin: &FileOrigin, record: &FileRecord) -> Result<TransferManifest, Stop> {
    let size = known_size(record)?;
    Ok(TransferManifest {
        transfer_id: record.secret.transfer_id.clone(),
        origin: origin.clone(),
        revision: record.secret.revision.clone(),
        size,
        part_size: record.part_size,
        parts: part_count(size, record.part_size).ok_or(Stop::Fail(FailReason::Damaged))?,
    })
}

fn part_seal(origin: &FileOrigin, record: &FileRecord) -> Result<PartSeal, Stop> {
    let manifest = manifest(origin, record)?;
    let key = ContentKey::from_transfer_key(&TransferKey::new(record.secret.key));
    let binding = PartBinding::from_manifest(&manifest)?;
    Ok(PartSeal::new(
        &key,
        &binding,
        manifest.size,
        manifest.part_size,
    )?)
}

/// Fills the whole buffer. A source that ends earlier has changed.
fn read_full(source: &mut dyn Source, mut buf: &mut [u8]) -> Result<(), Stop> {
    while !buf.is_empty() {
        let read = source.read(buf).map_err(Stop::source)?;
        if read == 0 || read > buf.len() {
            return Err(Stop::Fail(FailReason::SourceChanged));
        }
        buf = buf.split_at_mut(read).1;
    }
    Ok(())
}

impl Work {
    async fn run(self, hold: LeaseHold) {
        let _hold = hold;
        match self.file {
            None => self.run_folders().await,
            Some(file) => self.run_file(file).await,
        }
    }

    fn stopped(&self) -> bool {
        self.lease.stop.load(Ordering::Acquire)
    }

    /// Changes the task in the list, unless it was halted meanwhile.
    fn show(&self, change: impl FnOnce(&mut Task) -> bool) {
        let changed = self.inner.update(&self.job, |job| {
            !self.stopped() && job.task(self.file).is_some_and(change)
        });
        if changed == Some(true) {
            self.inner.changed();
        }
    }

    fn stage(&self, stage: Stage) {
        self.show(|task| std::mem::replace(&mut task.stage, stage) != stage);
    }

    fn offline(&self, offline: bool) {
        self.show(|task| std::mem::replace(&mut task.offline, offline) != offline);
    }

    /// Bytes that are known to have arrived, and the size.
    fn set_progress(&self, done: u64, total: u64) {
        if let Some(file) = self.file {
            self.inner.update(&self.job, |job| {
                if let Some(file) = job.files.get_mut(file) {
                    file.done = Some(done);
                    file.total = Some(total);
                }
            });
            self.inner.progressed();
        }
    }

    fn advance(&self, bytes: u64) {
        if let Some(file) = self.file {
            self.inner.update(&self.job, |job| {
                job.meter.add(bytes, Instant::now());
                if let Some(file) = job.files.get_mut(file) {
                    file.done = Some(file.done.unwrap_or_default().saturating_add(bytes));
                }
            });
            self.inner.progressed();
        }
    }

    /// Run blocking work. It holds the lease until it has really ended, even if
    /// nobody waits for it any more.
    async fn blocking<T: Send + 'static>(
        &self,
        task: impl FnOnce(&Work) -> Result<T, Stop> + Send + 'static,
    ) -> Result<T, Stop> {
        let work = self.clone();
        spawn_blocking(move || {
            if work.stopped() {
                return Err(Stop::Halted);
            }
            task(&work)
        })
        .await
        .unwrap_or(Err(Stop::Fail(FailReason::LocalFile)))
    }

    /// Store a mark, then show it.
    fn mark(&self, position: usize, value: u8) -> Result<(), Stop> {
        lock(&self.marks).set(&[(position, value)])?;
        self.remember(position, value);
        Ok(())
    }

    fn remember(&self, position: usize, value: u8) {
        self.inner.update(&self.job, |job| {
            let first = job.position(0);
            if let Some(file) = position.checked_sub(first) {
                if let Some(file) = job.files.get_mut(file) {
                    file.mark = value;
                    file.task.offline = false;
                }
            } else if let Some(folder) = position
                .checked_sub(1)
                .and_then(|folder| job.folders.get_mut(folder))
            {
                *folder = value;
            }
        });
        self.inner.changed();
    }

    /// Store how a file ended. Only then its parts and keys are deleted.
    fn conclude(&self, file: usize, value: u8) -> Result<(), Stop> {
        self.mark(1 + self.plan.folders.len() + file, value)?;
        if is_over(value) {
            // What cannot be removed now goes at the next start.
            let _ = self.inner.store.remove_file(&self.job, file);
        }
        Ok(())
    }

    fn wait_for_unlock(&self) {
        self.show(|task| {
            task.locked = true;
            task.stage = Stage::Idle;
            true
        });
    }

    // Folders

    async fn run_folders(&self) {
        for (number, folder) in self.plan.folders.iter().enumerate() {
            let open = self.inner.update(&self.job, |job| {
                job.folders.get(number) == Some(&state::OPEN)
            });
            if open != Some(true) {
                continue;
            }
            let value = match self.make_folder(folder).await {
                Ok(()) | Err(Stop::Exists) => state::DONE,
                Err(Stop::Fail(reason)) => state::FAILED + reason.code(),
                Err(Stop::Reload) => state::FAILED + FailReason::Protocol.code(),
                Err(Stop::Locked) => return self.wait_for_unlock(),
                Err(Stop::Halted) => return,
            };
            let stored = self
                .blocking(move |work| work.mark(1 + number, value))
                .await;
            match stored {
                Ok(()) => {}
                Err(Stop::Halted) => return,
                Err(_) => self.remember(1 + number, value),
            }
        }
        self.stage(Stage::Idle);
    }

    async fn make_folder(&self, folder: &PlanFolder) -> Result<(), Stop> {
        let (change_id, target) = match folder {
            PlanFolder::Local { place } => {
                let place = place.clone();
                return self
                    .blocking(move |work| work.inner.files.folder(&place).map_err(Stop::sink))
                    .await;
            }
            PlanFolder::Remote { change_id, target } => (change_id, target),
        };
        let request = HostRequest::Change(Change {
            change_id: change_id.clone(),
            origin: target.clone(),
            expected: Expected::Absent,
            op: ChangeOp::CreateFolder,
        });
        let mut reloads = 0;
        loop {
            match self.ask_ready(Role::Target, &request).await {
                Ok(HostReply::Changed { result }) if result.change_id == *change_id => {
                    return Ok(());
                }
                Ok(_) => return Err(Stop::Fail(FailReason::Protocol)),
                Err(Stop::Reload) => self.rest(&mut reloads).await,
                Err(stop) => return Err(stop),
            }
        }
    }

    // One file

    async fn run_file(&self, file: usize) {
        let end = match self.blocking(|work| Ok(work.inner.store.touch(&work.job)?)).await {
            Ok(()) => match self.plan.files.get(file) {
                Some(PlanFile::Download(file)) => self.download(file).await,
                Some(PlanFile::Upload(file)) => self.upload(file).await,
                Some(PlanFile::Copy(file)) => self.copy(file).await,
                None => Err(Stop::Fail(FailReason::Damaged)),
            },
            Err(stop) => Err(stop),
        };
        let value = match end {
            Ok(End::Done) => state::DONE,
            Ok(End::Skipped) => state::SKIPPED,
            Err(Stop::Fail(reason)) => state::FAILED + reason.code(),
            Err(Stop::Exists) => state::FAILED + FailReason::Exists.code(),
            Err(Stop::Reload) => state::FAILED + FailReason::Protocol.code(),
            Err(Stop::Locked) => return self.wait_for_unlock(),
            Err(Stop::Halted) => return,
        };
        let position = 1 + self.plan.folders.len() + file;
        let known = self.inner.update(&self.job, |job| {
            job.files.get(file).is_some_and(|file| file.mark == value)
        });
        if known != Some(true) {
            match self.blocking(move |work| work.conclude(file, value)).await {
                Ok(()) | Err(Stop::Halted) => {}
                // Not stored: the next start finds the file where it was.
                Err(Stop::Fail(reason)) => {
                    self.remember(position, state::FAILED + reason.code());
                }
                Err(_) => {
                    self.remember(position, state::FAILED + FailReason::LocalFile.code());
                }
            }
        }
        self.stage(Stage::Idle);
    }

    async fn load(&self, file: usize) -> Result<Option<FileRecord>, Stop> {
        self.blocking(move |work| Ok(work.inner.store.load_file(&work.job, file)?))
            .await
    }

    async fn store_record(&self, record: &FileRecord) -> Result<(), Stop> {
        let (record, file) = (record.clone(), self.file.unwrap_or_default());
        self.blocking(move |work| Ok(work.inner.store.write_file(&work.job, file, &record)?))
            .await
    }

    // Requests

    fn host(&self, role: Role) -> &str {
        match (role, &self.plan.to) {
            (Role::Target, Some(to)) => to,
            _ => &self.plan.host,
        }
    }

    fn pool(&self, role: Role) -> Arc<HostPool> {
        self.inner.pool(self.host(role))
    }

    /// Pause with growing length. The return of the network ends it at once.
    async fn rest(&self, attempts: &mut u32) {
        let nudged = self.inner.nudge.notified();
        tokio::select! {
            () = sleep(backoff(*attempts)) => {}
            () = nudged => {}
        }
        *attempts = attempts.saturating_add(1);
    }

    async fn memory(&self, part_size: u32) -> Result<OwnedSemaphorePermit, Stop> {
        let units = u32::try_from(index(part_size).div_ceil(MEMORY_UNIT))
            .map_err(|_| Stop::Fail(FailReason::Protocol))?;
        // Never closed.
        Arc::clone(&self.inner.memory)
            .acquire_many_owned(units)
            .await
            .map_err(|_| Stop::Halted)
    }

    /// Memory for one part together with a lane. Nobody keeps memory while it
    /// waits for a lane: a host that is offline must not stop the others.
    async fn part_lane(
        &self,
        role: Role,
        part_size: u32,
    ) -> Result<(OwnedSemaphorePermit, LaneUse), Stop> {
        let pool = self.pool(role);
        loop {
            pool.ready(self).await;
            let memory = self.memory(part_size).await?;
            if let Some(lane) = pool.take() {
                return Ok((memory, lane));
            }
        }
    }

    /// Send one request once. `sent`: bytes of the part in it.
    async fn attempt(
        &self,
        role: Role,
        lane: LaneUse,
        request: HostRequest,
        sent: u64,
    ) -> Result<HostReply, Miss> {
        let client = self
            .inner
            .hosts
            .client(self.host(role))
            .ok_or(Miss::Stop(Stop::Fail(FailReason::HostGone)))?;
        let begun = Instant::now();
        match client.transfer(Lane::Transfer(lane.number), request).await {
            Ok(reply) => {
                let bytes = match &reply {
                    HostReply::Part { bytes, .. } => bytes.len() as u64,
                    _ => sent,
                };
                lane.answered(bytes, begun);
                self.offline(false);
                Ok(reply)
            }
            Err(error) => Err(self.missed(role, &lane, begun, error)),
        }
    }

    fn missed(&self, role: Role, lane: &LaneUse, begun: Instant, error: HostError) -> Miss {
        let refusal = match error {
            HostError::Busy | HostError::Refused(HostRefusal::Busy) => {
                lane.lost(Loss::Busy);
                return Miss::Again;
            }
            HostError::Offline
            | HostError::Unanswered
            | HostError::Refused(HostRefusal::Unavailable) => {
                lane.lost(Loss::Network);
                return Miss::Again;
            }
            HostError::LaneRefused => {
                lane.lost(Loss::Lane);
                return Miss::Again;
            }
            HostError::VisitRefused => {
                return if lane.lost(Loss::Visit) {
                    Miss::Stop(Stop::Fail(FailReason::VisitRefused))
                } else {
                    Miss::Again
                };
            }
            HostError::Refused(refusal) => refusal,
            HostError::Locked
            | HostError::Revoked
            | HostError::IdentityChanged
            | HostError::Unsupported => {
                lane.lost(Loss::Closed);
                return Miss::Stop(match error {
                    HostError::Locked => Stop::Locked,
                    HostError::Revoked => Stop::Fail(FailReason::NotShared),
                    HostError::IdentityChanged => Stop::Fail(FailReason::IdentityChanged),
                    _ => Stop::Fail(FailReason::Unsupported),
                });
            }
            HostError::Invalid | HostError::Protocol => {
                return Miss::Stop(Stop::Fail(FailReason::Protocol));
            }
        };
        // An authentic refusal shows that the connection works.
        lane.answered(0, begun);
        self.offline(false);
        Miss::Stop(Stop::Fail(match refusal {
            HostRefusal::Reload => return Miss::Stop(Stop::Reload),
            HostRefusal::Exists => return Miss::Stop(Stop::Exists),
            HostRefusal::Changed if role == Role::Source => FailReason::SourceChanged,
            HostRefusal::Changed => FailReason::TargetChanged,
            HostRefusal::NotShared | HostRefusal::Revoked => FailReason::NotShared,
            HostRefusal::NotWritable => FailReason::NotWritable,
            HostRefusal::NoSpace => FailReason::HostNoSpace,
            HostRefusal::TooLarge => FailReason::TooLarge,
            HostRefusal::Conflict => FailReason::Conflict,
            HostRefusal::OutcomeUnknown => FailReason::OutcomeUnknown,
            _ => FailReason::HostRefused,
        }))
    }

    /// Ask until there is an answer. Only for requests that the host knows by
    /// their id, so that a repetition has no second effect.
    async fn ask(&self, role: Role, request: &HostRequest) -> Result<HostReply, Stop> {
        let pool = self.pool(role);
        loop {
            pool.ready(self).await;
            let Some(lane) = pool.take() else {
                continue;
            };
            match self.attempt(role, lane, request.clone(), 0).await {
                Ok(reply) => return Ok(reply),
                Err(Miss::Again) => {}
                Err(Miss::Stop(stop)) => return Err(stop),
            }
        }
    }

    /// Like [`Self::ask`], and waits while the host still computes.
    async fn ask_ready(&self, role: Role, request: &HostRequest) -> Result<HostReply, Stop> {
        let (mut pause, longest) = POLL;
        loop {
            match self.ask(role, request).await? {
                HostReply::Pending { .. } => {
                    sleep(pause).await;
                    pause = (pause * 2).min(longest);
                }
                reply => return Ok(reply),
            }
        }
    }

    // Source host

    /// Begin or continue on the source. The host must state exactly what was
    /// asked for.
    async fn begin_source(
        &self,
        origin: &FileOrigin,
        size: Option<u64>,
        record: &FileRecord,
    ) -> Result<u64, Stop> {
        let secret = &record.secret;
        let request = HostRequest::BeginDownload {
            transfer_id: secret.transfer_id.clone(),
            origin: origin.clone(),
            revision: secret.revision.clone(),
            part_size: record.part_size,
            key: TransferKey::new(secret.key),
        };
        let HostReply::DownloadReady { manifest } =
            self.ask_ready(Role::Source, &request).await?
        else {
            return Err(Stop::Fail(FailReason::Protocol));
        };
        if manifest.transfer_id != secret.transfer_id
            || manifest.origin != *origin
            || manifest.part_size != record.part_size
        {
            return Err(Stop::Fail(FailReason::Protocol));
        }
        if manifest.revision != secret.revision
            || record.size.or(size).is_some_and(|size| size != manifest.size)
        {
            return Err(Stop::Fail(FailReason::SourceChanged));
        }
        Ok(manifest.size)
    }

    /// Digest of the whole file as the source has read it.
    async fn finish_source(&self, record: &FileRecord) -> Result<[u8; 32], Stop> {
        self.stage(Stage::Checking);
        let request = HostRequest::FinishDownload {
            transfer_id: record.secret.transfer_id.clone(),
        };
        match self.ask_ready(Role::Source, &request).await? {
            HostReply::DownloadDone { revision, .. } if revision != record.secret.revision => {
                Err(Stop::Fail(FailReason::SourceChanged))
            }
            HostReply::DownloadDone { digest, .. } => Ok(digest),
            _ => Err(Stop::Fail(FailReason::Protocol)),
        }
    }

    // Download

    async fn download(&self, file: &DownloadFile) -> Result<End, Stop> {
        let number = self.file.unwrap_or_default();
        let mut record = match self.load(number).await? {
            Some(record) => record,
            None => match self.prepare_download(file).await {
                Err(Stop::Exists) if file.rule == LocalRule::Skip => return Ok(End::Skipped),
                record => record?,
            },
        };
        let mut reloads = 0;
        while record.phase != Phase::Saving {
            match self.collect(file, &mut record).await {
                Err(Stop::Reload) => {
                    self.stage(Stage::Running);
                    self.rest(&mut reloads).await;
                }
                end => end?,
            }
        }
        match self.save(file, record).await {
            Err(Stop::Exists) if file.rule == LocalRule::Skip => Ok(End::Skipped),
            end => end,
        }
    }

    /// Check the destination, then store ids and key before anything is sent.
    async fn prepare_download(&self, file: &DownloadFile) -> Result<FileRecord, Stop> {
        let speed = self.pool(Role::Source).part_speed();
        let part_size = choose_part_size(file.size, speed, self.inner.memory_bytes);
        let (place, rule, size) = (file.place.clone(), file.rule, file.size);
        let revision = file.revision.clone();
        self.blocking(move |work| {
            work.inner
                .files
                .check(&place, rule, size)
                .map_err(Stop::sink)?;
            let record = new_record(work, Phase::Ready, None, part_size, revision)?;
            let file = work.file.unwrap_or_default();
            work.inner.store.create_file(&work.job, file, &record)?;
            Ok(record)
        })
        .await
    }

    /// Load and check all parts. Afterwards the record is in
    /// [`Phase::Saving`].
    async fn collect(&self, file: &DownloadFile, record: &mut FileRecord) -> Result<(), Stop> {
        let size = self.begin_source(&file.origin, file.size, record).await?;
        let first = record.phase == Phase::Ready;
        record.size = Some(size);
        record.phase = Phase::Moving;
        let part_size = record.part_size;
        let stored = record.clone();
        let parts = self
            .blocking(move |work| {
                let (store, file) = (&work.inner.store, work.file.unwrap_or_default());
                if !first {
                    return Ok(store.open_parts(&work.job, file, size, part_size, true)?);
                }
                work.check_space(size, part_size)?;
                let parts = store.create_parts(&work.job, file, size, part_size, true)?;
                store.write_file(&work.job, file, &stored)?;
                Ok(parts)
            })
            .await;
        let parts = match parts {
            Ok(parts) => Arc::new(parts),
            Err(stop) => {
                if first {
                    record.phase = Phase::Ready;
                }
                return Err(stop);
            }
        };
        self.set_progress(parts.done_bytes(), size);
        let seal = Arc::new(part_seal(&file.origin, record)?);
        let mut loaded_again = false;
        loop {
            self.stage(Stage::Running);
            self.receive(record, &seal, &parts).await?;
            let digest = match record.secret.digest {
                Some(digest) => digest,
                None => self.finish_source(record).await?,
            };
            record.secret.digest = Some(digest);
            self.stage(Stage::Checking);
            match self.check(record, &seal, &parts).await? {
                Some(found) if found == digest => break,
                Some(_) => return Err(Stop::Fail(FailReason::Integrity)),
                None if loaded_again => return Err(Stop::Fail(FailReason::Damaged)),
                None => {
                    loaded_again = true;
                    self.set_progress(parts.done_bytes(), size);
                }
            }
        }
        // Stored before the first byte reaches the destination.
        record.phase = Phase::Saving;
        self.store_record(record).await
    }

    /// Unknown free space does not stop a transfer; a full disk does later.
    fn check_space(&self, size: u64, part_size: u32) -> Result<(), Stop> {
        let parts = part_count(size, part_size).ok_or(Stop::Fail(FailReason::TooLarge))?;
        match self.inner.store.free_space() {
            Some(free) if free < sealed_bytes(size, parts) => {
                Err(Stop::Fail(FailReason::NoSpace))
            }
            _ => Ok(()),
        }
    }

    /// Load all missing parts and store them.
    async fn receive(
        &self,
        record: &FileRecord,
        seal: &Arc<PartSeal>,
        parts: &Arc<Parts>,
    ) -> Result<(), Stop> {
        let mut waiting = VecDeque::from(parts.missing());
        let mut tasks = JoinSet::new();
        loop {
            while tasks.len() < OPEN_PARTS
                && let Some(part) = waiting.pop_front()
            {
                let (work, seal) = (self.clone(), Arc::clone(seal));
                let (id, part_size) = (record.secret.transfer_id.clone(), record.part_size);
                tasks.spawn(async move { work.fetch(&seal, &id, part_size, part).await });
            }
            let Some(first) = tasks.join_next().await else {
                return Ok(());
            };
            // Everything that is ready shares one sync. What did arrive is
            // stored even if another part failed.
            let mut ready = vec![joined(first)];
            while let Some(more) = tasks.try_join_next() {
                ready.push(joined(more));
            }
            let mut stop = None;
            let mut batch = Vec::with_capacity(ready.len());
            for part in ready {
                match part {
                    Ok(part) => batch.push(part),
                    Err(error) => stop = stop.or(Some(error)),
                }
            }
            if !batch.is_empty() {
                self.store_parts(record, batch, parts).await?;
            }
            if let Some(stop) = stop {
                return Err(stop);
            }
        }
    }

    async fn store_parts(
        &self,
        record: &FileRecord,
        batch: Vec<Loaded>,
        parts: &Arc<Parts>,
    ) -> Result<(), Stop> {
        let size = known_size(record)?;
        let bytes = batch
            .iter()
            .filter_map(|loaded| part_len(size, record.part_size, loaded.part))
            .map(u64::from)
            .sum();
        let parts = Arc::clone(parts);
        self.blocking(move |_| {
            parts.write(
                batch
                    .iter()
                    .map(|loaded| (loaded.part, loaded.sealed.as_slice())),
            )?;
            let numbers: Vec<_> = batch.iter().map(|loaded| loaded.part).collect();
            parts.mark(&numbers)?;
            Ok(())
        })
        .await?;
        self.advance(bytes);
        Ok(())
    }

    /// Load one part. One that is not authentic is asked for once more.
    async fn fetch(
        &self,
        seal: &PartSeal,
        transfer_id: &str,
        part_size: u32,
        part: u32,
    ) -> Result<Loaded, Stop> {
        let mut forged = false;
        loop {
            let (memory, lane) = self.part_lane(Role::Source, part_size).await?;
            let request = HostRequest::Part {
                transfer_id: transfer_id.to_owned(),
                index: part,
            };
            match self.attempt(Role::Source, lane, request, 0).await {
                Ok(HostReply::Part { index, bytes }) if index == part => {
                    if seal.open_part(part, &bytes).is_ok() {
                        return Ok(Loaded {
                            part,
                            sealed: bytes,
                            _memory: memory,
                        });
                    }
                    if forged {
                        return Err(Stop::Fail(FailReason::Integrity));
                    }
                    forged = true;
                }
                Ok(_) => return Err(Stop::Fail(FailReason::Protocol)),
                Err(Miss::Again) => {}
                Err(Miss::Stop(stop)) => return Err(stop),
            }
        }
    }

    /// Open every part from the disk and compute the digest of the file.
    /// `None`: some parts no longer open and were unmarked.
    async fn check(
        &self,
        record: &FileRecord,
        seal: &Arc<PartSeal>,
        parts: &Arc<Parts>,
    ) -> Result<Option<[u8; 32]>, Stop> {
        let memory = self.memory(record.part_size).await?;
        let (seal, parts) = (Arc::clone(seal), Arc::clone(parts));
        self.blocking(move |work| {
            let _memory = memory;
            let mut hasher = blake3::Hasher::new();
            let mut unreadable = Vec::new();
            for part in 0..parts.total() {
                if work.stopped() {
                    return Err(Stop::Halted);
                }
                match seal.open_part(part, &parts.read(part)?) {
                    Ok(clear) => {
                        hasher.update(&clear);
                    }
                    Err(_) => unreadable.push(part),
                }
            }
            if unreadable.is_empty() {
                return Ok(Some(*hasher.finalize().as_bytes()));
            }
            parts.unmark(&unreadable)?;
            Ok(None)
        })
        .await
    }

    /// Write the checked file to its destination. Needs no network. After an
    /// interruption the destination is emptied and written again.
    async fn save(&self, file: &DownloadFile, record: FileRecord) -> Result<End, Stop> {
        self.stage(Stage::Saving);
        let size = known_size(&record)?;
        let digest = record
            .secret
            .digest
            .ok_or(Stop::Fail(FailReason::Damaged))?;
        self.set_progress(size, size);
        let seal = part_seal(&file.origin, &record)?;
        let memory = self.memory(record.part_size).await?;
        let (place, rule) = (file.place.clone(), file.rule);
        self.blocking(move |work| {
            let _memory = memory;
            let number = work.file.unwrap_or_default();
            let mut sink = work.inner.files.sink(&place, rule).map_err(Stop::sink)?;
            if !sink.holds(size, &digest).map_err(Stop::sink)? {
                let parts = work.inner.store.open_parts(
                    &work.job,
                    number,
                    size,
                    record.part_size,
                    true,
                )?;
                if let Err(stop) = work.fill(sink.as_mut(), &seal, &parts) {
                    sink.discard();
                    return Err(stop);
                }
            }
            // Stored here, because nobody may be waiting any more.
            work.conclude(number, state::DONE)?;
            Ok(End::Done)
        })
        .await
    }

    fn fill(&self, sink: &mut dyn Sink, seal: &PartSeal, parts: &Parts) -> Result<(), Stop> {
        sink.restart().map_err(Stop::sink)?;
        for part in 0..parts.total() {
            if self.stopped() {
                return Err(Stop::Halted);
            }
            let clear = seal.open_part(part, &parts.read(part)?)?;
            sink.write(&clear).map_err(Stop::sink)?;
        }
        if self.stopped() {
            return Err(Stop::Halted);
        }
        sink.finish().map_err(Stop::sink)
    }

    // Upload

    async fn upload(&self, file: &UploadFile) -> Result<End, Stop> {
        let number = self.file.unwrap_or_default();
        let mut record = match self.load(number).await? {
            Some(record) if record.phase != Phase::Staging => record,
            // A half sealed source may have changed meanwhile.
            _ => self.seal_source(file).await?,
        };
        let binding = PartBinding::from_manifest(&manifest(&file.target, &record)?)?;
        let parts = Arc::new(self.open_parts(&record, true).await?);
        let supply = Arc::new(Supply::Store(Arc::clone(&parts)));
        let mut reloads = 0;
        loop {
            let end = self
                .deliver(file, &binding, &mut record, &parts, &supply)
                .await;
            match end {
                Err(Stop::Reload) => {
                    self.stage(Stage::Running);
                    self.rest(&mut reloads).await;
                }
                Err(Stop::Exists) if file.rule == TargetRule::Skip => {
                    self.withdraw(&record).await;
                    return Ok(End::Skipped);
                }
                end => return end,
            }
        }
    }

    async fn deliver(
        &self,
        file: &UploadFile,
        binding: &PartBinding,
        record: &mut FileRecord,
        parts: &Arc<Parts>,
        supply: &Arc<Supply>,
    ) -> Result<End, Stop> {
        match self
            .begin_target(&file.target, &file.rule, binding, record)
            .await?
        {
            Begun::Skipped => return Ok(End::Skipped),
            Begun::Finished => return Ok(End::Done),
            Begun::Finishing => {}
            Begun::Missing(missing) => self.send(record, missing, parts, supply).await?,
        }
        self.finish_target(record).await?;
        Ok(End::Done)
    }

    async fn open_parts(&self, record: &FileRecord, data: bool) -> Result<Parts, Stop> {
        let (size, part_size) = (known_size(record)?, record.part_size);
        self.blocking(move |work| {
            let file = work.file.unwrap_or_default();
            Ok(work
                .inner
                .store
                .open_parts(&work.job, file, size, part_size, data)?)
        })
        .await
    }

    /// Read the source once, sealing it into the store and computing its digest
    /// in the same pass.
    async fn seal_source(&self, file: &UploadFile) -> Result<FileRecord, Stop> {
        let speed = self.pool(Role::Target).part_speed();
        let part_size = choose_part_size(Some(file.size), speed, self.inner.memory_bytes);
        let memory = self.memory(part_size).await?;
        self.set_progress(0, file.size);
        let file = file.clone();
        self.blocking(move |work| {
            let _memory = memory;
            let changed = Stop::Fail(FailReason::SourceChanged);
            let (store, number) = (&work.inner.store, work.file.unwrap_or_default());
            let mut source = work.inner.files.source(&file.place).map_err(Stop::source)?;
            if source.size().map_err(Stop::source)? != file.size {
                return Err(changed);
            }
            work.check_space(file.size, part_size)?;
            let mut record = new_record(
                work,
                Phase::Staging,
                Some(file.size),
                part_size,
                new_id()?,
            )?;
            record.secret.change_id = Some(new_id()?);
            store.create_file(&work.job, number, &record)?;
            let parts = store.create_parts(&work.job, number, file.size, part_size, true)?;
            let seal = part_seal(&file.target, &record)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = Zeroizing::new(vec![0_u8; index(part_size)]);
            for part in 0..parts.total() {
                if work.stopped() {
                    return Err(Stop::Halted);
                }
                let len = part_len(file.size, part_size, part).map_or(0, index);
                let clear = buf
                    .get_mut(..len)
                    .ok_or(Stop::Fail(FailReason::Protocol))?;
                read_full(source.as_mut(), clear)?;
                hasher.update(clear);
                parts.put(part, &seal.seal_part(part, clear)?)?;
            }
            if source.read(&mut [0]).map_err(Stop::source)? != 0 {
                return Err(changed);
            }
            parts.sync()?;
            record.secret.digest = Some(*hasher.finalize().as_bytes());
            record.phase = Phase::Ready;
            store.write_file(&work.job, number, &record)?;
            Ok(record)
        })
        .await
    }

    // Target host

    /// Begin or continue on the target. Until the host has accepted the
    /// transfer, its name may still change; afterwards never.
    async fn begin_target(
        &self,
        target: &FileOrigin,
        rule: &TargetRule,
        binding: &PartBinding,
        record: &mut FileRecord,
    ) -> Result<Begun, Stop> {
        let protocol = Stop::Fail(FailReason::Protocol);
        let size = known_size(record)?;
        let parts = part_count(size, record.part_size).ok_or(protocol)?;
        loop {
            let secret = &record.secret;
            let request = HostRequest::BeginUpload {
                transfer_id: upload_id(record).to_owned(),
                binding: *binding.as_bytes(),
                size,
                part_size: record.part_size,
                parts,
                target: secret.target.as_ref().unwrap_or(target).clone(),
                expected: rule.expected(),
                change_id: secret
                    .change_id
                    .clone()
                    .ok_or(Stop::Fail(FailReason::Damaged))?,
                key: TransferKey::new(secret.key),
            };
            let accepted = record.phase != Phase::Ready;
            match self.ask(Role::Target, &request).await {
                Ok(HostReply::Upload { missing, next }) => {
                    self.accept(record).await?;
                    let missing = self.all_missing(record, parts, missing, next).await?;
                    return Ok(Begun::Missing(missing));
                }
                Ok(HostReply::Pending { .. }) => {
                    self.accept(record).await?;
                    return Ok(Begun::Finishing);
                }
                Ok(HostReply::Changed { result }) => {
                    check_result(record, &result)?;
                    return Ok(Begun::Finished);
                }
                Ok(_) => return Err(protocol),
                Err(Stop::Exists) if !accepted && *rule == TargetRule::Skip => {
                    return Ok(Begun::Skipped);
                }
                Err(Stop::Exists) if !accepted && *rule == TargetRule::KeepBoth => {
                    let next = next_target(target, record.secret.target.as_ref());
                    record.secret.target = Some(next.ok_or(Stop::Exists)?);
                    // Stored before the host hears of it.
                    self.store_record(record).await?;
                }
                Err(stop) => return Err(stop),
            }
        }
    }

    async fn accept(&self, record: &mut FileRecord) -> Result<(), Stop> {
        if record.phase == Phase::Ready {
            record.phase = Phase::Moving;
            self.store_record(record).await?;
        }
        Ok(())
    }

    /// Follow the host's list of missing parts to its end.
    async fn all_missing(
        &self,
        record: &FileRecord,
        total: u32,
        mut ranges: Vec<PartRange>,
        mut next: Option<u32>,
    ) -> Result<Vec<u32>, Stop> {
        let protocol = Stop::Fail(FailReason::Protocol);
        let mut missing = Vec::new();
        let mut asked = None;
        let mut free_from = 0;
        loop {
            for range in &ranges {
                let end = range
                    .first
                    .checked_add(range.count)
                    .filter(|end| *end <= total && range.first >= free_from)
                    .ok_or(protocol)?;
                missing.extend(range.first..end);
                free_from = end;
            }
            let Some(from) = next else {
                return Ok(missing);
            };
            // Otherwise the list would never end.
            if from < free_from || from >= total || asked.is_some_and(|asked| from <= asked) {
                return Err(protocol);
            }
            asked = Some(from);
            free_from = from;
            let request = HostRequest::UploadStatus {
                transfer_id: upload_id(record).to_owned(),
                from,
            };
            match self.ask(Role::Target, &request).await? {
                HostReply::Upload {
                    missing,
                    next: following,
                } => {
                    ranges = missing;
                    next = following;
                }
                _ => return Err(protocol),
            }
        }
    }

    /// Give the target all parts that it misses.
    async fn send(
        &self,
        record: &FileRecord,
        missing: Vec<u32>,
        parts: &Arc<Parts>,
        supply: &Arc<Supply>,
    ) -> Result<(), Stop> {
        let (size, part_size) = (known_size(record)?, record.part_size);
        let noted = Arc::clone(parts);
        let expected: HashSet<u32> = missing.iter().copied().collect();
        let done = self
            .blocking(move |_| Ok(noted.note_missing(&expected)?))
            .await?;
        self.set_progress(done, size);
        self.stage(Stage::Running);
        let mut waiting = VecDeque::from(missing);
        let mut tasks = JoinSet::new();
        loop {
            while tasks.len() < OPEN_PARTS
                && let Some(part) = waiting.pop_front()
            {
                let (work, supply) = (self.clone(), Arc::clone(supply));
                let id = upload_id(record).to_owned();
                tasks.spawn(async move {
                    work.pass_on(&supply, &id, part_size, part)
                        .await
                        .map(|()| part)
                });
            }
            let Some(end) = tasks.join_next().await else {
                return Ok(());
            };
            let part = joined(end)?;
            let parts = Arc::clone(parts);
            self.blocking(move |_| Ok(parts.note(part)?)).await?;
            self.advance(part_len(size, part_size, part).map_or(0, u64::from));
        }
    }

    /// Bring one part to the target. After a loss it is taken from its source
    /// again, so that no memory is held while a host is offline.
    async fn pass_on(
        &self,
        supply: &Supply,
        transfer_id: &str,
        part_size: u32,
        part: u32,
    ) -> Result<(), Stop> {
        let protocol = Stop::Fail(FailReason::Protocol);
        loop {
            let (memory, lane, bytes) = match supply {
                Supply::Store(parts) => {
                    let (memory, lane) = self.part_lane(Role::Target, part_size).await?;
                    let parts = Arc::clone(parts);
                    let bytes = self.blocking(move |_| Ok(parts.read(part)?)).await?;
                    (memory, lane, bytes)
                }
                Supply::Host(source_id) => {
                    let target = self.pool(Role::Target);
                    target.ready(self).await;
                    let (memory, lane) = self.part_lane(Role::Source, part_size).await?;
                    let request = HostRequest::Part {
                        transfer_id: source_id.clone(),
                        index: part,
                    };
                    let bytes = match self.attempt(Role::Source, lane, request, 0).await {
                        Ok(HostReply::Part { index, bytes }) if index == part => bytes,
                        Ok(_) => return Err(protocol),
                        Err(Miss::Again) => continue,
                        Err(Miss::Stop(stop)) => return Err(stop),
                    };
                    let Some(lane) = target.take_connected().await else {
                        continue;
                    };
                    (memory, lane, bytes)
                }
            };
            let sent = bytes.len() as u64;
            let request = HostRequest::PutPart {
                transfer_id: transfer_id.to_owned(),
                index: part,
                bytes,
            };
            let answer = self.attempt(Role::Target, lane, request, sent).await;
            drop(memory);
            match answer {
                Ok(HostReply::PartStored { index }) if index == part => return Ok(()),
                Ok(_) => return Err(protocol),
                Err(Miss::Again) => {}
                Err(Miss::Stop(stop)) => return Err(stop),
            }
        }
    }

    /// Let the target check and publish the file. A lost answer is asked for
    /// again with the same ids; the host publishes once.
    async fn finish_target(&self, record: &mut FileRecord) -> Result<(), Stop> {
        self.stage(Stage::Checking);
        let digest = record
            .secret
            .digest
            .ok_or(Stop::Fail(FailReason::Damaged))?;
        if record.phase != Phase::Saving {
            // From here on the file may exist on the target.
            record.phase = Phase::Saving;
            self.store_record(record).await?;
        }
        let request = HostRequest::FinishUpload {
            transfer_id: upload_id(record).to_owned(),
            digest,
        };
        match self.ask_ready(Role::Target, &request).await? {
            HostReply::Changed { result } => check_result(record, &result),
            _ => Err(Stop::Fail(FailReason::Protocol)),
        }
    }

    /// Tell the target once that the transfer is given up. It forgets it after
    /// seven days anyway.
    async fn withdraw(&self, record: &FileRecord) {
        let Some(client) = self.inner.hosts.client(self.host(Role::Target)) else {
            return;
        };
        let request = HostRequest::CancelTransfer {
            transfer_id: upload_id(record).to_owned(),
        };
        let _ = timeout(CANCEL_TIME, client.transfer(Lane::Transfer(0), request)).await;
    }

    // Copy

    async fn copy(&self, file: &CopyFile) -> Result<End, Stop> {
        let number = self.file.unwrap_or_default();
        let mut record = match self.load(number).await? {
            Some(record) => record,
            None => self.prepare_copy(file).await?,
        };
        let mut reloads = 0;
        loop {
            match self.relay(file, &mut record).await {
                Err(Stop::Reload) => {
                    self.stage(Stage::Running);
                    self.rest(&mut reloads).await;
                }
                Err(Stop::Exists) if file.rule == TargetRule::Skip => {
                    self.withdraw(&record).await;
                    return Ok(End::Skipped);
                }
                Err(stop @ Stop::Fail(FailReason::SourceChanged)) => {
                    // The target would wait for parts that never come.
                    if record.size.is_some() {
                        self.withdraw(&record).await;
                    }
                    return Err(stop);
                }
                end => return end,
            }
        }
    }

    async fn prepare_copy(&self, file: &CopyFile) -> Result<FileRecord, Stop> {
        let speeds = [Role::Source, Role::Target].map(|role| self.pool(role).part_speed());
        // The slower one counts. An unknown one makes both unknown.
        let speed = speeds[0].zip(speeds[1]).map(|(from, to)| from.min(to));
        let part_size = choose_part_size(file.size, speed, self.inner.memory_bytes);
        let revision = file.revision.clone();
        self.blocking(move |work| {
            let mut record = new_record(work, Phase::Ready, None, part_size, revision)?;
            record.secret.upload_id = Some(new_id()?);
            record.secret.change_id = Some(new_id()?);
            let file = work.file.unwrap_or_default();
            work.inner.store.create_file(&work.job, file, &record)?;
            Ok(record)
        })
        .await
    }

    async fn relay(&self, file: &CopyFile, record: &mut FileRecord) -> Result<End, Stop> {
        let mut begun = false;
        let parts = if record.size.is_some() {
            self.open_parts(record, false).await?
        } else {
            let size = self.begin_source(&file.origin, file.size, record).await?;
            begun = true;
            let mut stored = record.clone();
            stored.size = Some(size);
            let part_size = record.part_size;
            let parts = self
                .blocking(move |work| {
                    let (store, file) = (&work.inner.store, work.file.unwrap_or_default());
                    let parts = store.create_parts(&work.job, file, size, part_size, false)?;
                    store.write_file(&work.job, file, &stored)?;
                    Ok(parts)
                })
                .await?;
            record.size = Some(size);
            parts
        };
        let parts = Arc::new(parts);
        // The target gets this hash and never the manifest with the path.
        let binding = PartBinding::from_manifest(&manifest(&file.origin, record)?)?;
        let missing = match self
            .begin_target(&file.target, &file.rule, &binding, record)
            .await?
        {
            Begun::Skipped => return Ok(End::Skipped),
            Begun::Finished => return Ok(End::Done),
            Begun::Finishing => Vec::new(),
            Begun::Missing(missing) => missing,
        };
        if !begun && (!missing.is_empty() || record.secret.digest.is_none()) {
            self.begin_source(&file.origin, file.size, record).await?;
        }
        if !missing.is_empty() {
            let supply = Arc::new(Supply::Host(record.secret.transfer_id.clone()));
            self.send(record, missing, &parts, &supply).await?;
        }
        if record.secret.digest.is_none() {
            record.secret.digest = Some(self.finish_source(record).await?);
            self.store_record(record).await?;
        }
        self.finish_target(record).await?;
        Ok(End::Done)
    }
}

/// The host's result must belong to this file.
fn check_result(record: &FileRecord, result: &ChangeResult) -> Result<(), Stop> {
    let secret = &record.secret;
    if secret.change_id.as_deref() != Some(result.change_id.as_str()) {
        return Err(Stop::Fail(FailReason::Protocol));
    }
    match (secret.digest, result.digest) {
        (Some(own), Some(stated)) if own != stated => Err(Stop::Fail(FailReason::Integrity)),
        _ => Ok(()),
    }
}
