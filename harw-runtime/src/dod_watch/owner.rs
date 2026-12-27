//! Private Linux IPC between the root gateway and the installed DoD owner.
//!
//! The owner stages a complete checkpoint while holding its dispatcher lock.
//! The gateway stages and syncs the exact lease in its root-owned decision
//! journal. Its atomic replacement under current authority is the decision
//! point. A successful directory sync makes it durable. The daemon applies
//! that decision after a lost reply or process restart too.
//!
//! An observable private socket EOF before rename refuses the decision. Linux
//! cannot make a socket observation and a filesystem rename atomic. An EOF
//! first observable after the final check may race the rename, in which case
//! the journal determines the outcome and the exact receipt can be recovered.
//!
//! A separate lock serializes the gateway's prepare/decision round with owner
//! recovery. The gateway drops it before asking the daemon to settle. EOF has
//! the same settlement path as Apply: only the durable journal is authoritative.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harw_fsutil::{
    OpenMode, ensure_private_regular, entry_type_at, open_beneath, open_dir_nofollow, same_file_at,
    unlink_at,
};
use harw_observe::{DispatchMetrics, RoutingSink, TelemetrySink as _};
use harw_observe_file::FileSink;
use harw_protocol::{PortError, dod as wire};
use harw_types::cancel::{CancelReason, CancelToken};
use harw_types::{ContentDigest, FindingId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::OffsetDateTime;

use super::{
    DodRoute, DodWatch, HOST_OWNER, HOST_PARENT, Header, MAX_STATE, Namespace, STATE, denied,
    invalid, private, snapshot, source::check_directory, unavailable,
};
use harw_dod_dispatch::{DispatchConfig, Dispatcher};

mod workloads;

const VERSION: u32 = 1;
pub(super) const PREPARED: &str = "answer-prepare.v1";
const DECISION: &str = "decision.json";
const STAGED_DECISION: &str = ".decision.pending";
const DECISION_LOCK: &str = "lock";
const MAX_CONFIG: usize = 4096;
const MAX_REQUEST: usize = 16 * 1024;
const MAX_REPLY: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DECISION_TTL: i64 = 3;
const NOTIFY: &str = "notify only: configured watch mode (no new answerable questions)";

#[derive(Clone, Debug)]
pub enum DodOwnerHandle {
    Local(Arc<DodWatch>),
    Remote(RemoteDodOwner),
}

/// Read options derived by the authenticated session host.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DodOwnerReadOptions {
    pub question_paging: bool,
    pub actor: Option<String>,
}

impl DodOwnerHandle {
    /// Mount the explicitly requested remote owner after a real readiness check.
    pub fn connect(config: &Path) -> io::Result<Self> {
        RemoteDodOwner::load(config).map(Self::Remote)
    }

    #[must_use]
    pub fn as_local(&self) -> Option<&Arc<DodWatch>> {
        match self {
            Self::Local(watch) => Some(watch),
            Self::Remote(_) => None,
        }
    }

    /// Exact record and boot-scoped cgroup digests for a local operator view.
    /// This host-wide observation carries no tenant or job authority. The
    /// caller must restrict the join to the authenticated tenant's own jobs.
    /// Neither an IPC peer nor a caller-provided digest can supply evidence.
    #[must_use]
    pub fn observed_workloads(
        &self,
        snapshot: &wire::Snapshot,
    ) -> Vec<(ContentDigest, ContentDigest)> {
        self.as_local()
            .and_then(|watch| workloads::observe(watch, snapshot))
            .unwrap_or_default()
    }

    pub fn snapshot(
        owner: Option<&Self>,
        home: &Path,
        request: wire::SnapshotRequest,
        options: DodOwnerReadOptions,
    ) -> Result<wire::Snapshot, PortError> {
        match owner {
            Some(Self::Remote(remote)) => remote.snapshot(request, options),
            Some(Self::Local(watch)) => snapshot::snapshot(home, request, options, Some(watch)),
            None => snapshot::snapshot(home, request, options, None),
        }
    }

    /// Look up the exact actor's retained answer without preparing another decision.
    pub fn answer_receipt(
        &self,
        actor: &str,
        request: &wire::AnswerRequest,
        current: impl Fn() -> bool,
    ) -> Result<Option<wire::AnswerReceipt>, PortError> {
        request.validate()?;
        if !valid_digest(actor) || !current() {
            return Err(denied());
        }
        let receipt = match self {
            Self::Local(watch) => watch.answer_receipt(actor, request, &current)?,
            Self::Remote(remote) => {
                let snapshot = remote.snapshot(
                    wire::SnapshotRequest {
                        include_inbox: true,
                        receipt_request_id: Some(request.request_id.clone()),
                        ..wire::SnapshotRequest::default()
                    },
                    DodOwnerReadOptions {
                        question_paging: true,
                        actor: Some(actor.to_owned()),
                    },
                )?;
                let inbox = snapshot.inbox.ok_or_else(unavailable)?;
                if inbox.owner_epoch != request.ticket.owner_epoch {
                    return Err(denied());
                }
                inbox.receipt
            }
        };
        if !current()
            || receipt
                .as_ref()
                .is_some_and(|receipt| &receipt.request != request)
        {
            return Err(denied());
        }
        Ok(receipt)
    }

    pub fn answer(
        &self,
        actor: &str,
        request: wire::AnswerRequest,
        current: impl Fn() -> bool,
        authorize: impl FnOnce(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError>,
    ) -> Result<wire::AnswerReceipt, PortError> {
        match self {
            Self::Local(watch) => watch.answer(actor, request, current),
            Self::Remote(remote) => remote.answer(actor, request, current, authorize),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientConfig {
    socket: PathBuf,
    owner_uid: u32,
    decision_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct RemoteDodOwner {
    socket: PathBuf,
    owner_uid: u32,
    decisions: Arc<DecisionLog>,
    /// Generation of an owner service that closes on the newer read fields.
    legacy: Arc<Mutex<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionIdentity {
    directory_device: u64,
    directory_inode: u64,
    lock_inode: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    version: u32,
    generation: String,
    decisions: DecisionIdentity,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", deny_unknown_fields)]
enum Request {
    Snapshot {
        request: wire::SnapshotRequest,
        options: DodOwnerReadOptions,
    },
    Prepare {
        generation: String,
        actor: String,
        request: wire::AnswerRequest,
    },
    Apply {
        lease_id: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "type",
    content = "body",
    deny_unknown_fields
)]
enum Reply {
    Snapshot(Box<wire::Snapshot>),
    Prepared(Lease),
    Receipt(wire::AnswerReceipt),
    Error(ServiceError),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ServiceError {
    Denied,
    InvalidRequest,
    Unavailable,
}

impl From<PortError> for ServiceError {
    fn from(error: PortError) -> Self {
        match error {
            PortError::Denied(_) | PortError::Revoked => Self::Denied,
            PortError::Protocol(_) => Self::InvalidRequest,
            _ => Self::Unavailable,
        }
    }
}

impl From<ServiceError> for PortError {
    fn from(error: ServiceError) -> Self {
        match error {
            ServiceError::Denied => denied(),
            ServiceError::InvalidRequest => PortError::Protocol("invalid DoD owner request".into()),
            ServiceError::Unavailable => unavailable(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lease {
    generation: String,
    lease_id: String,
    actor: String,
    expires_unix: i64,
    checkpoint_digest: String,
    previous_journal_head: u64,
    receipt: wire::AnswerReceipt,
}

impl Lease {
    fn valid(&self) -> bool {
        harw_dod_dispatch::is_uuid_v4(&self.generation)
            && harw_dod_dispatch::is_uuid_v4(&self.lease_id)
            && valid_digest(&self.actor)
            && valid_digest(&self.checkpoint_digest)
            && self.receipt.validate().is_ok()
            && self.receipt.accepted_unix <= self.expires_unix
            && self.expires_unix <= self.receipt.accepted_unix.saturating_add(DECISION_TTL)
    }
}

fn valid_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

pub(super) fn bounded_read(file: &File, max: usize) -> io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() || file.metadata()?.len() > max as u64 {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(invalid());
    }
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn receive<T: DeserializeOwned>(stream: &mut UnixStream, max: usize) -> io::Result<T> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > max {
        return Err(invalid());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    decode(&bytes)
}

fn send<T: Serialize>(stream: &mut UnixStream, value: &T, max: usize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.is_empty() || bytes.len() > max {
        return Err(invalid());
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)
}

fn peer(stream: &UnixStream, expected_uid: u32) -> io::Result<()> {
    if rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw() != expected_uid {
        return Err(refused("DoD owner socket peer UID mismatch"));
    }
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

fn canonical_absolute(path: &Path) -> bool {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => normalized.push(component.as_os_str()),
            _ => return false,
        }
    }
    path.is_absolute() && normalized.as_os_str() == path.as_os_str()
}

fn directory(path: &Path, uid: u32) -> io::Result<File> {
    if !canonical_absolute(path) {
        return Err(refused("DoD owner path must be canonical and absolute"));
    }
    for ancestor in path.ancestors().skip(1) {
        check_directory(ancestor, 0)?;
    }
    check_directory(path, uid)?;
    let file = File::from(open_dir_nofollow(path)?);
    let meta = file.metadata()?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(refused("DoD owner directory is not protected"));
    }
    Ok(file)
}

fn socket_parent(socket: &Path, uid: u32) -> io::Result<()> {
    if !canonical_absolute(socket) {
        return Err(refused("DoD owner socket must be canonical and absolute"));
    }
    let dir = directory(socket.parent().ok_or_else(invalid)?, uid)?;
    if dir.metadata()?.mode() & 0o077 != 0 {
        return Err(refused("DoD owner socket directory is not private"));
    }
    Ok(())
}

fn socket_metadata(path: &Path, uid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(refused("DoD owner socket is not private"));
    }
    Ok(())
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };

    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    connect(&fd, &SocketAddrUnix::new(path)?)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

impl RemoteDodOwner {
    fn load(config: &Path) -> io::Result<Self> {
        if rustix::process::geteuid().as_raw() != 0 || rustix::process::getuid().as_raw() != 0 {
            return Err(refused(
                "DoD owner client requires the root gateway account",
            ));
        }
        let parent = directory(config.parent().ok_or_else(invalid)?, 0)?;
        if !canonical_absolute(config) {
            return Err(refused(
                "DoD owner configuration must have a canonical absolute path",
            ));
        }
        let file = open_beneath(
            parent.as_fd(),
            Path::new(config.file_name().ok_or_else(invalid)?),
            OpenMode::read_only(),
        )?;
        ensure_private_regular(&file)?;
        if file.metadata()?.nlink() != 1 {
            return Err(refused("DoD owner configuration has file aliases"));
        }
        let config: ClientConfig = decode(&bounded_read(&file, MAX_CONFIG)?)?;
        if config.owner_uid == 0 {
            return Err(refused("DoD owner server must use a separate nonroot UID"));
        }
        let remote = Self {
            socket: config.socket,
            owner_uid: config.owner_uid,
            decisions: Arc::new(DecisionLog::open(&config.decision_dir)?),
            legacy: Arc::default(),
        };
        // Type=simple can start the gateway while the owner is restoring its
        // checkpoint. Only absent/refused sockets get a short startup retry.
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            match remote.open() {
                Ok(_) => return Ok(remote),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn open(&self) -> io::Result<(UnixStream, String)> {
        socket_parent(&self.socket, self.owner_uid)?;
        socket_metadata(&self.socket, self.owner_uid)?;
        let mut stream = connect(&self.socket)?;
        peer(&stream, self.owner_uid)?;
        let ready: Ready = receive(&mut stream, MAX_REQUEST)?;
        if ready.version != VERSION
            || !harw_dod_dispatch::is_uuid_v4(&ready.generation)
            || ready.decisions != self.decisions.identity()?
        {
            return Err(refused("DoD owner protocol or decision journal mismatch"));
        }
        Ok((stream, ready.generation))
    }

    fn snapshot(
        &self,
        request: wire::SnapshotRequest,
        options: DodOwnerReadOptions,
    ) -> Result<wire::Snapshot, PortError> {
        self.snapshot_over(request, options, || self.open())
    }

    /// An older owner service refuses unknown request fields by closing without
    /// a reply. Such a read is repeated once without them. It changes nothing,
    /// so the repetition is safe. An answer is never repeated.
    fn snapshot_over(
        &self,
        request: wire::SnapshotRequest,
        options: DodOwnerReadOptions,
        mut open: impl FnMut() -> io::Result<(UnixStream, String)>,
    ) -> Result<wire::Snapshot, PortError> {
        request.validate()?;
        let query = |request: wire::SnapshotRequest| Request::Snapshot {
            request,
            options: options.clone(),
        };
        let older = wire::SnapshotRequest {
            include_origin: false,
            history: None,
            ..request.clone()
        };
        let (mut stream, generation) = open().map_err(|_| unavailable())?;
        let legacy = self
            .legacy
            .lock()
            .is_ok_and(|legacy| legacy.as_deref() == Some(generation.as_str()));
        let sent = if legacy { &older } else { &request };
        let mut reply = exchange(&mut stream, &query(sent.clone()))?;
        if reply.is_none() && *sent != older {
            let (mut stream, _) = open().map_err(|_| unavailable())?;
            reply = exchange(&mut stream, &query(older))?;
            if reply.is_some()
                && let Ok(mut legacy) = self.legacy.lock()
            {
                *legacy = Some(generation);
            }
        }
        match reply.ok_or_else(unavailable)? {
            Reply::Snapshot(snapshot) => {
                snapshot.validate()?;
                snapshot.validate_replay(request.feed.as_ref())?;
                snapshot.validate_verdict_page(request.verdict_before.as_ref())?;
                Ok(*snapshot)
            }
            Reply::Error(error) => Err(error.into()),
            _ => Err(PortError::Protocol("unexpected DoD snapshot reply".into())),
        }
    }

    fn answer(
        &self,
        actor: &str,
        request: wire::AnswerRequest,
        current: impl Fn() -> bool,
        authorize: impl FnOnce(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError>,
    ) -> Result<wire::AnswerReceipt, PortError> {
        request.validate()?;
        if !valid_digest(actor) || !current() {
            return Err(denied());
        }
        let (mut stream, generation) = self.open().map_err(|_| unavailable())?;
        let guard = self.decisions.try_lock().map_err(|_| unavailable())?;
        let query = Request::Prepare {
            generation: generation.clone(),
            actor: actor.to_owned(),
            request: request.clone(),
        };
        send(&mut stream, &query, MAX_REQUEST).map_err(|_| unavailable())?;
        let lease = match receive(&mut stream, MAX_REPLY).map_err(|_| unavailable())? {
            Reply::Prepared(lease) => lease,
            Reply::Receipt(receipt) => return check_receipt(receipt, &request),
            Reply::Error(error) => return Err(error.into()),
            _ => return Err(PortError::Protocol("unexpected DoD prepare reply".into())),
        };
        if !lease.valid()
            || lease.generation != generation
            || lease.actor != actor
            || lease.receipt.request != request
        {
            return Err(PortError::Protocol("DoD answer lease mismatch".into()));
        }
        commit_prepared(&self.decisions, &guard, &stream, &lease, authorize, || {
            OffsetDateTime::now_utc().unix_timestamp()
        })?;
        drop(guard);
        // Apply is only a wake-up. After a decision, a disconnect is an
        // uncertain transport outcome recoverable by the exact actor/request.
        send(
            &mut stream,
            &Request::Apply {
                lease_id: lease.lease_id.clone(),
            },
            MAX_REQUEST,
        )
        .map_err(|_| unknown_answer())?;
        match receive(&mut stream, MAX_REPLY).map_err(|_| unknown_answer())? {
            Reply::Receipt(receipt) if receipt == lease.receipt => check_receipt(receipt, &request),
            _ => Err(unknown_answer()),
        }
    }
}

/// Whether the owner closed the connection before the first reply byte. This
/// waits for that byte. A timeout is an error, so a read never waits twice.
fn closed_before_reply(stream: &UnixStream) -> io::Result<bool> {
    use rustix::io::Errno;
    use rustix::net::{RecvFlags, recv};

    let mut byte = [0];
    loop {
        match recv(stream, &mut byte, RecvFlags::PEEK) {
            Err(Errno::INTR) => {}
            Ok((0, _)) | Err(Errno::CONNRESET) => return Ok(true),
            Ok(_) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Send one read. `None` means that the owner closed without any reply.
fn exchange(stream: &mut UnixStream, query: &Request) -> Result<Option<Reply>, PortError> {
    send(stream, query, MAX_REQUEST).map_err(|_| unavailable())?;
    if closed_before_reply(stream).map_err(|_| unavailable())? {
        return Ok(None);
    }
    receive(stream, MAX_REPLY)
        .map(Some)
        .map_err(|_| unavailable())
}

fn commit_prepared(
    decisions: &DecisionLog,
    lock: &File,
    stream: &UnixStream,
    lease: &Lease,
    authorize: impl FnOnce(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError>,
    now: impl Fn() -> i64,
) -> Result<(), PortError> {
    let mut staged = decisions.stage(lock, lease).map_err(|_| unavailable())?;
    authorize(&mut || {
        check_prepared_peer(stream)?;
        if now() > lease.expires_unix {
            return Err(denied());
        }
        staged.rename().map_err(|_| unknown_answer())
    })?;
    // Keep the cross-process journal lock through directory sync, outside the
    // listener/carrier/policy fence. An interrupted sync is reconciled from
    // decision.json under this same lock before applying the checkpoint.
    decisions
        .directory
        .sync_all()
        .map_err(|_| unknown_answer())?;
    decisions.confirm_lock(lock).map_err(|_| unknown_answer())
}

fn check_prepared_peer(stream: &UnixStream) -> Result<(), PortError> {
    use rustix::io::Errno;
    use rustix::net::{RecvFlags, recv};

    // A prepared owner sends nothing until the gateway's Apply. Peek without
    // waiting so EOF, resets and out-of-order replies all fail closed here.
    let mut byte = [0];
    match recv(stream, &mut byte, RecvFlags::DONTWAIT | RecvFlags::PEEK) {
        Err(Errno::AGAIN) => Ok(()),
        Ok((0, _)) | Err(_) => Err(unavailable()),
        Ok(_) => Err(PortError::Protocol(
            "unexpected reply before DoD answer decision".into(),
        )),
    }
}

fn unknown_answer() -> PortError {
    PortError::Busy(
        "DoD answer outcome unknown; retry the exact request or read its receipt".into(),
    )
}

fn check_receipt(
    receipt: wire::AnswerReceipt,
    request: &wire::AnswerRequest,
) -> Result<wire::AnswerReceipt, PortError> {
    receipt.validate()?;
    if &receipt.request != request {
        return Err(PortError::Protocol("DoD answer receipt mismatch".into()));
    }
    Ok(receipt)
}

#[derive(Debug)]
pub(super) struct DecisionLog {
    directory: File,
    path: PathBuf,
}

struct StagedDecision<'a> {
    directory: &'a File,
    renamed: bool,
}

impl StagedDecision<'_> {
    fn rename(&mut self) -> io::Result<()> {
        let dir = self.directory.as_fd();
        // A single rename syscall follows the final clock check. Do not retry
        // an interrupted syscall with a possibly expired lease.
        rustix::fs::renameat(dir, STAGED_DECISION, dir, DECISION)?;
        self.renamed = true;
        Ok(())
    }
}

impl Drop for StagedDecision<'_> {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = unlink_at(self.directory.as_fd(), Path::new(STAGED_DECISION));
        }
    }
}

impl DecisionLog {
    fn open(path: &Path) -> io::Result<Self> {
        let directory = directory(path, 0)?;
        let meta = directory.metadata()?;
        if meta.mode() & 0o7777 != 0o2750
            || meta.gid() == 0
            || (rustix::process::geteuid().as_raw() != 0
                && meta.gid() != rustix::process::getegid().as_raw())
        {
            return Err(refused(
                "DoD owner decision directory requires its protected service group",
            ));
        }
        let log = Self {
            directory,
            path: path.to_path_buf(),
        };
        log.lock_file()?;
        Ok(log)
    }

    fn file(&self, name: &str) -> io::Result<File> {
        let file = open_beneath(
            self.directory.as_fd(),
            Path::new(name),
            OpenMode::read_only(),
        )?;
        let meta = file.metadata()?;
        let directory = self.directory.metadata()?;
        if !meta.is_file()
            || meta.uid() != directory.uid()
            || meta.gid() != directory.gid()
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o640
        {
            return Err(refused("DoD owner decision file is not protected"));
        }
        Ok(file)
    }

    fn lock_file(&self) -> io::Result<File> {
        let lock = self.file(DECISION_LOCK)?;
        if lock.metadata()?.len() != 0 {
            return Err(invalid());
        }
        Ok(lock)
    }

    fn identity(&self) -> io::Result<DecisionIdentity> {
        let directory = self.confirm_directory()?;
        let lock = self.lock_file()?.metadata()?;
        Ok(DecisionIdentity {
            directory_device: directory.dev(),
            directory_inode: directory.ino(),
            lock_inode: lock.ino(),
        })
    }

    fn try_lock(&self) -> io::Result<File> {
        let lock = self.lock_file()?;
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
            fs::TryLockError::Error(error) => error,
        })?;
        self.confirm_lock(&lock)?;
        Ok(lock)
    }

    fn wait_lock(&self) -> io::Result<File> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            match self.try_lock() {
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    fn confirm_lock(&self, lock: &File) -> io::Result<()> {
        self.confirm_directory()?;
        if !same_file_at(self.directory.as_fd(), Path::new(DECISION_LOCK), lock)? {
            return Err(refused("DoD owner decision lock changed"));
        }
        Ok(())
    }

    fn confirm_directory(&self) -> io::Result<fs::Metadata> {
        let expected = self.directory.metadata()?;
        let actual = fs::symlink_metadata(&self.path)?;
        if !actual.is_dir()
            || (actual.dev(), actual.ino()) != (expected.dev(), expected.ino())
            || actual.mode() & 0o7777 != 0o2750
        {
            return Err(refused("DoD owner decision directory changed"));
        }
        Ok(expected)
    }

    fn stage(&self, lock: &File, lease: &Lease) -> io::Result<StagedDecision<'_>> {
        self.confirm_lock(lock)?;
        let bytes = serde_json::to_vec(lease)?;
        let dir = self.directory.as_fd();
        let path = Path::new(STAGED_DECISION);
        // An interrupted gateway can leave only this fixed, unpublished file.
        // The exclusive decision lock also protects reclaiming its name.
        match unlink_at(dir, path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let mut file = open_beneath(dir, path, OpenMode::write_create_new(0o600))?;
        let staged = StagedDecision {
            directory: &self.directory,
            renamed: false,
        };
        file.write_all(&bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        file.sync_all()?;
        if !same_file_at(dir, path, &file)? {
            return Err(invalid());
        }
        self.confirm_lock(lock)?;
        Ok(staged)
    }

    fn read(&self, lock: &File) -> io::Result<Option<Lease>> {
        self.confirm_lock(lock)?;
        let file = match self.file(DECISION) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let lease: Lease = decode(&bounded_read(&file, MAX_REQUEST)?)?;
        if !lease.valid() {
            return Err(invalid());
        }
        // Reconcile an atomic replacement interrupted before directory sync.
        file.sync_all()?;
        self.directory.sync_all()?;
        self.confirm_lock(lock)?;
        Ok(Some(lease))
    }
}

pub(super) fn has_prepared_answer(ns: &Namespace) -> io::Result<bool> {
    Ok(entry_type_at(ns.root.as_fd(), Path::new(PREPARED))?.is_some())
}

fn clear_prepared(ns: &Namespace) -> io::Result<()> {
    ns.confirm()?;
    unlink_at(ns.root.as_fd(), Path::new(PREPARED))?;
    ns.root.sync_all()?;
    ns.confirm()
}

fn stage_answer(ns: &Namespace, lease: &Lease, checkpoint: &[u8]) -> io::Result<()> {
    if !lease.valid() || has_prepared_answer(ns)? {
        return Err(invalid());
    }
    let mut bytes = serde_json::to_vec(lease)?;
    if bytes.len() > MAX_REQUEST || checkpoint.len() > MAX_STATE {
        return Err(invalid());
    }
    bytes.push(b'\n');
    bytes.extend_from_slice(checkpoint);
    ns.save_bytes(PREPARED, &bytes)
}

pub(super) fn recover_answer(
    ns: &Namespace,
    header: &mut Header,
    dispatcher: &mut Dispatcher,
    config: DispatchConfig,
    decisions: &DecisionLog,
) -> io::Result<()> {
    let lock = decisions.wait_lock()?;
    let decision = decisions.read(&lock)?;
    if !has_prepared_answer(ns)? {
        return Ok(());
    }

    ns.confirm()?;
    let file = open_beneath(ns.root.as_fd(), Path::new(PREPARED), OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(invalid());
    }
    let bytes = bounded_read(&file, MAX_STATE + MAX_REQUEST + 1)?;
    let split = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(invalid)?;
    if split > MAX_REQUEST || bytes.len() - split - 1 > MAX_STATE {
        return Err(invalid());
    }
    let lease: Lease = decode(&bytes[..split])?;
    let checkpoint = &bytes[split + 1..];
    if !lease.valid() || lease.checkpoint_digest != ContentDigest::of(checkpoint).to_string() {
        return Err(invalid());
    }

    if decision.as_ref() == Some(&lease) {
        let matches = |row: &super::Receipt| {
            row.actor == lease.actor
                && row.result.request.request_id == lease.receipt.request.request_id
        };
        if let Some(prior) = header.receipts.iter().find(|row| matches(row)) {
            if prior.result != lease.receipt {
                return Err(invalid());
            }
            // State already committed. Only remove the staged record.
        } else {
            let (candidate_header, candidate) =
                Namespace::decode(checkpoint, header.sentinel_uid, config)?;
            if lease.previous_journal_head != header.journal_head
                || candidate_header.journal_head <= header.journal_head
                || candidate_header.epoch != header.epoch
                || candidate_header.source != header.source
                || !candidate_header
                    .receipts
                    .iter()
                    .any(|row| matches(row) && row.result == lease.receipt)
            {
                return Err(invalid());
            }
            ns.save_bytes(STATE, checkpoint)?;
            *header = candidate_header;
            *dispatcher = candidate;
        }
    }
    clear_prepared(ns)
}

fn serve_answer(
    watch: &DodWatch,
    decisions: &DecisionLog,
    stream: &mut UnixStream,
    generation: &str,
    actor: &str,
    request: wire::AnswerRequest,
    source_current: impl FnOnce(&DodWatch, &super::Live, OffsetDateTime) -> bool,
) -> io::Result<()> {
    let mut live = watch.live.lock().map_err(|_| invalid())?;
    let prepared = (|| {
        // The owner can stop after it sent Ready.
        if live.poisoned {
            return Err(unavailable());
        }
        if let Some(receipt) = watch.exact_answer_receipt(&live, actor, &request)? {
            return Ok(Err(receipt));
        }
        let sampled = OffsetDateTime::now_utc();
        if !source_current(watch, &live, sampled) {
            return Err(denied());
        }
        let now = sampled.unix_timestamp();
        let expiry = live
            .dispatcher
            .pending_questions(now)
            .into_iter()
            .find(|question| {
                question.ticket.finding_id == request.ticket.finding_id
                    && question.ticket.record_digest == request.ticket.record_digest
                    && question.ticket.revision == request.ticket.revision
            })
            .map(|question| question.expires_at_unix)
            .ok_or_else(denied)?;
        let (header, candidate, receipt) = DodWatch::answer_candidate(&live, actor, request, now)?;
        let checkpoint = Namespace::encode(&header, &candidate).map_err(|_| unavailable())?;
        let lease = Lease {
            generation: generation.to_owned(),
            lease_id: FindingId::new().to_string(),
            actor: actor.to_owned(),
            expires_unix: expiry.min(now.saturating_add(DECISION_TTL)),
            checkpoint_digest: ContentDigest::of(&checkpoint).to_string(),
            previous_journal_head: live.header.journal_head,
            receipt,
        };
        Ok(Ok((header, candidate, lease, checkpoint)))
    })();
    let (header, candidate, lease, checkpoint) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(receipt)) => {
            let _ = send(stream, &Reply::Receipt(receipt), MAX_REPLY);
            return Ok(());
        }
        Err(error) => {
            let _ = send(stream, &Reply::Error(ServiceError::from(error)), MAX_REPLY);
            return Ok(());
        }
    };

    let mut settle = || -> io::Result<bool> {
        stage_answer(&watch.ns, &lease, &checkpoint)?;
        if send(stream, &Reply::Prepared(lease.clone()), MAX_REPLY).is_ok() {
            // The stream is only a wake-up. Even a malformed or absent Apply
            // cannot reverse a decision already made by the gateway.
            let _ = receive::<Request>(stream, MAX_REQUEST);
        }
        let lock = decisions.wait_lock()?;
        let made = decisions.read(&lock)?.as_ref() == Some(&lease);
        if made {
            watch.ns.save_bytes(STATE, &checkpoint)?;
        }
        clear_prepared(&watch.ns)?;
        Ok(made)
    };
    match settle() {
        Ok(true) => {
            watch.publish_answer(&mut live, header, candidate);
            let _ = send(stream, &Reply::Receipt(lease.receipt), MAX_REPLY);
            Ok(())
        }
        Ok(false) => {
            let _ = send(stream, &Reply::Error(ServiceError::Denied), MAX_REPLY);
            Ok(())
        }
        Err(error) => {
            // Never ingest over a possibly committed stage. Leave its exact
            // bytes for the next process to reconcile before serving.
            live.halt(super::DispatcherStop::StateNotDurable);
            Err(error)
        }
    }
}

fn bind(path: &Path, uid: u32) -> io::Result<UnixListener> {
    socket_parent(path, uid)?;
    match socket_metadata(path, uid) {
        Ok(()) => match connect(path) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                fs::remove_file(path)?
            }
            _ => return Err(refused("DoD owner socket already has a listener")),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    socket_metadata(path, uid)?;
    Ok(listener)
}

fn serve(
    listener: UnixListener,
    watch: &DodWatch,
    decisions: &DecisionLog,
    home: &Path,
    gateway_uid: u32,
    source_current: impl Fn(&DodWatch, &super::Live, OffsetDateTime) -> bool,
) -> io::Result<()> {
    let generation = FindingId::new().to_string();
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if peer(&stream, gateway_uid).is_err() {
            continue;
        }
        watch.ns.confirm()?;
        // A stopped owner still tells readers why it stopped. It decides
        // nothing: `serve_answer` refuses before it stages an answer.
        if watch.live.is_poisoned() {
            return Err(invalid());
        }
        let ready = Ready {
            version: VERSION,
            generation: generation.clone(),
            decisions: decisions.identity()?,
        };
        if send(&mut stream, &ready, MAX_REQUEST).is_err() {
            continue;
        }
        match receive::<Request>(&mut stream, MAX_REQUEST) {
            Ok(Request::Snapshot { request, options }) => {
                let reply = request
                    .validate()
                    .and_then(|()| {
                        if options
                            .actor
                            .as_ref()
                            .is_some_and(|actor| !valid_digest(actor))
                        {
                            return Err(denied());
                        }
                        snapshot::snapshot(home, request, options, Some(watch))
                    })
                    .map_or_else(
                        |error| Reply::Error(error.into()),
                        |snapshot| Reply::Snapshot(Box::new(snapshot)),
                    );
                let _ = send(&mut stream, &reply, MAX_REPLY);
            }
            Ok(Request::Prepare {
                generation: expected,
                actor,
                request,
            }) if expected == generation => {
                serve_answer(
                    watch,
                    decisions,
                    &mut stream,
                    &generation,
                    &actor,
                    request,
                    &source_current,
                )?;
            }
            Ok(_) => {
                let _ = send(
                    &mut stream,
                    &Reply::Error(ServiceError::InvalidRequest),
                    MAX_REPLY,
                );
            }
            Err(_) => (),
        }
    }
    Ok(())
}

/// The uid of the dedicated service account this process must run as.
pub(super) fn service_account() -> io::Result<u32> {
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || rustix::process::getuid().as_raw() != uid {
        return Err(refused(
            "DoD owner requires a dedicated nonroot service account",
        ));
    }
    Ok(uid)
}

/// Run the separate notify-mode owner with its installed state and Sentinel
/// export. Only the root gateway may use the socket. There is no model route.
pub fn serve_notify_owner(socket: &Path, decision_dir: &Path) -> io::Result<()> {
    let uid = service_account()?;
    let decisions = DecisionLog::open(decision_dir)?;
    let mut watch =
        DodWatch::open_inner(None, DodRoute::Notify(NOTIFY), 1, None, Some(&decisions))?;
    let home = Path::new(HOST_PARENT).join(HOST_OWNER);
    if harw_fsutil::mkdir_at(watch.ns.dod.as_fd(), Path::new("telemetry"), 0o700)? {
        watch.ns.dod.sync_all()?;
    }
    let telemetry = harw_fsutil::open_dir_at(watch.ns.dod.as_fd(), Path::new("telemetry"))?;
    private(&telemetry)?;
    let sink =
        FileSink::open(&home.join("telemetry"), 8 * 1024 * 1024).map_err(io::Error::other)?;
    let (routing, metrics) =
        DispatchMetrics::install(RoutingSink::new(Arc::new(sink))).map_err(io::Error::other)?;
    watch.metrics = Some(Arc::new(metrics));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()?;
    let listener = bind(socket, uid)?;
    let watch = Arc::new(watch);
    let cancel = CancelToken::new();
    let worker = runtime.spawn(Arc::clone(&watch).run(cancel.clone()));
    let result = serve(
        listener,
        &watch,
        &decisions,
        &home,
        0,
        DodWatch::answer_source_current,
    );
    cancel.cancel(CancelReason::Shutdown);
    let joined = runtime.block_on(worker);
    routing.flush();
    result.and_then(|()| joined.map_err(io::Error::other))
}

#[cfg(test)]
mod tests;
