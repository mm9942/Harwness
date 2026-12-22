//! Receives files in sealed parts.
//!
//! A transfer belongs to its ID and exactly one device key, not to a connection.
//! Its parts lie encrypted in the private state directory, beside a map of those
//! that are safely stored. The content key is only in memory: after a restart or
//! a long pause the client begins again with the same ID and key and sends only
//! the parts that are missing. Finishing decrypts the parts into a hidden file
//! beside the target and publishes it as a change. The journal starts only at
//! that commit, so an interrupted decryption is simply repeated.
use crate::{
    boundary::{denied, raw_directory},
    browse::Publisher,
    change::{ChangeHost, Incoming, settle_upload, store_upload, upload_folder, write_error},
    host_session::{
        HostSession, OwnerCheck, PLACE_WAIT, Result, Workers, is_enrolled, lock, unavailable,
    },
    policy::{ChangeState, Recipient, UploadEnd, UploadState},
};
use harw_fsutil::{ensure_private_regular, mkdir_at, read_dir_names, unlink_at};
use harw_protocol::cloud_files_v2::{
    Change, ChangeOp, ChangeResult, Expected, HostRefusal, HostReply, HostRequest,
    MAX_MISSING_RANGES, PartRange, TransferKey, part_len, valid_id,
};
use harw_sealed_files::part::{ContentKey, PartBinding, PartSeal};
use rustix::{
    fs::{
        AtFlags, FallocateFlags, Mode, OFlags, fallocate, fstat, fstatvfs, openat, statat, unlinkat,
    },
    io::{Errno, retry_on_intr},
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Write},
    mem,
    ops::Deref,
    os::{
        fd::AsFd,
        unix::fs::{FileExt, MetadataExt},
    },
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const PARTS: usize = 8;
const FINISHES: usize = 2;
const IDLE: Duration = Duration::from_secs(15 * 60);
/// How often a running transfer tells the policy that it is still wanted.
const REFRESH: Duration = Duration::from_secs(60 * 60);
/// A new file up to this size is finished without a thread.
const DIRECT: u64 = 4 * 1024 * 1024;
/// Decrypted between two questions for the right to go on.
const CHECK_STEP: u64 = 4 * 1024 * 1024;
/// Of a sealed part: 24 bytes of nonce before and 16 of tag after the content.
/// `PartSeal::open_part` checks the exact length.
const SEALED_EXTRA: u64 = 24 + 16;
/// Free space that no upload uses: this much, or a twentieth of the file system
/// if that is less.
const KEEP: u64 = 1024 * 1024 * 1024;

/// In the state directory. It holds one folder for each transfer.
const FOLDER: &str = "uploads";
const DATA: &str = "parts";
/// One byte for each part.
const MAP: &str = "map";
const IS_STORED: u8 = 1;

/// Why the state directory cannot take the parts. The target has nothing to do
/// with it, so this is never a missing right.
fn state_error(error: io::Error) -> HostRefusal {
    match Errno::from_io_error(&error) {
        Some(Errno::NOSPC | Errno::DQUOT) => HostRefusal::NoSpace,
        Some(Errno::FBIG) => HostRefusal::TooLarge,
        _ => HostRefusal::Unavailable,
    }
}

/// One transfer as its device described it.
struct Plan {
    transfer_id: String,
    size: u64,
    part_size: u32,
    parts: u32,
    binding: [u8; 32],
    /// The request itself with a commitment in place of the content key.
    manifest: Vec<u8>,
    incoming: Incoming,
}
impl Plan {
    /// Also returns the content key. It is never stored: the keyed hash in the
    /// manifest only recognises it.
    fn new(mut request: HostRequest) -> Result<(Self, TransferKey)> {
        let HostRequest::BeginUpload { binding, key, .. } = &mut request else {
            return Err(HostRefusal::Unsupported);
        };
        let commitment = blake3::keyed_hash(key.as_bytes(), binding.as_slice());
        let content = mem::replace(key, TransferKey::new(commitment.into()));
        let manifest = request.encode().map_err(unavailable)?;
        Ok((Self::decode(manifest)?, content))
    }
    fn decode(manifest: Vec<u8>) -> Result<Self> {
        let request = HostRequest::decode(&manifest).map_err(unavailable)?;
        let HostRequest::BeginUpload {
            transfer_id,
            binding,
            size,
            part_size,
            parts,
            target,
            expected,
            change_id,
            key: _,
        } = request
        else {
            return Err(HostRefusal::Unavailable);
        };
        Ok(Self {
            transfer_id,
            size,
            part_size,
            parts,
            binding,
            incoming: Incoming {
                change: Change {
                    change_id,
                    origin: target,
                    expected,
                    op: ChangeOp::CreateFile {
                        text: String::new(),
                    },
                },
                digest: blake3::hash(&manifest).into(),
            },
            manifest,
        })
    }
    fn seal(&self, key: &TransferKey) -> Result<PartSeal> {
        let content = ContentKey::from_transfer_key(key);
        let binding = PartBinding::from_bytes(self.binding);
        PartSeal::new(&content, &binding, self.size, self.part_size).map_err(unavailable)
    }
    fn export(&self) -> &str {
        &self.incoming.change.origin.export
    }
    /// Of all sealed parts together.
    fn stored_size(&self) -> u64 {
        self.size + SEALED_EXTRA * u64::from(self.parts)
    }
    /// Where a sealed part begins. Only the last one may be shorter.
    fn place(&self, index: u32) -> u64 {
        u64::from(index) * (u64::from(self.part_size) + SEALED_EXTRA)
    }
}

/// Space of one file system.
struct Room {
    device: u64,
    free: u64,
    total: u64,
}
impl Room {
    fn of(file: &File) -> Result<Self> {
        let space = fstatvfs(file).map_err(unavailable)?;
        Ok(Self {
            device: fstat(file).map_err(unavailable)?.st_dev,
            free: space.f_bavail.saturating_mul(space.f_frsize),
            total: space.f_blocks.saturating_mul(space.f_frsize),
        })
    }
    fn holds(&self, bytes: u64) -> bool {
        bytes.saturating_add(KEEP.min(self.total / 20)) <= self.free
    }
}
/// Whether there is room for the parts and later also for the finished file.
fn fits(state: &Room, target: &Room, parts: u64, file: u64) -> bool {
    if state.device == target.device {
        target.holds(parts.saturating_add(file))
    } else {
        state.holds(parts) && target.holds(file)
    }
}
/// What the finished files of all other transfers may still need. Their parts
/// have their space already. Too much rather than too little: some of them go to
/// another file system.
fn promised(folder: &File, id: &str) -> Result<u64> {
    let mut sum = 0_u64;
    for name in read_dir_names(folder.as_fd()).map_err(unavailable)? {
        if name == id {
            continue;
        }
        match statat(
            folder,
            Path::new(&name).join(DATA),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => {
                let size = u64::try_from(stat.st_size).map_err(unavailable)?;
                sum = sum.saturating_add(size);
            }
            Err(Errno::NOENT) => {}
            Err(errno) => return Err(unavailable(errno)),
        }
    }
    Ok(sum)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Missing,
    /// One request is storing it right now.
    Writing,
    Stored,
}
/// The open files of one transfer.
struct Files {
    data: File,
    map: File,
    marks: Vec<Mark>,
}

/// `name` is a fixed word or a transfer ID, never a path of a client.
fn private_directory(parent: &File, name: &str) -> io::Result<File> {
    let directory = raw_directory(parent, Path::new(name))?;
    let meta = directory.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(denied());
    }
    Ok(directory)
}
/// The folder of all transfers. It is made at the first one.
fn uploads_folder(state: &File) -> io::Result<File> {
    if mkdir_at(state.as_fd(), Path::new(FOLDER), 0o700)? {
        state.sync_all()?;
    }
    private_directory(state, FOLDER)
}
fn private_file(directory: &File, name: &str, create: bool) -> io::Result<File> {
    let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if create {
        flags |= OFlags::CREATE | OFlags::EXCL;
    }
    let file = File::from(openat(directory, name, flags, Mode::from_raw_mode(0o600))?);
    ensure_private_regular(&file)?;
    Ok(file)
}
/// `None` for a missing object.
fn found<T>(opened: io::Result<T>) -> io::Result<Option<T>> {
    match opened {
        Ok(object) => Ok(Some(object)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
/// What an earlier run has stored. `None` if it is not complete: then nothing of
/// it is used.
fn open_files(folder: &File, plan: &Plan) -> io::Result<Option<Files>> {
    let Some(directory) = found(private_directory(folder, &plan.transfer_id))? else {
        return Ok(None);
    };
    let data = found(private_file(&directory, DATA, false))?;
    let map = found(private_file(&directory, MAP, false))?;
    let Some((data, map)) = data.zip(map) else {
        return Ok(None);
    };
    if data.metadata()?.len() != plan.stored_size()
        || map.metadata()?.len() != u64::from(plan.parts)
    {
        return Ok(None);
    }
    let mut stored = vec![0; plan.parts as usize];
    map.read_exact_at(&mut stored, 0)?;
    let marks = stored
        .into_iter()
        .map(|byte| match byte {
            IS_STORED => Mark::Stored,
            _ => Mark::Missing,
        })
        .collect();
    Ok(Some(Files { data, map, marks }))
}
/// Takes the space of all parts at once, so the disk cannot become full in the
/// middle of a transfer.
fn create_files(folder: &File, plan: &Plan) -> Result<Files> {
    let id = plan.transfer_id.as_str();
    if !mkdir_at(folder.as_fd(), Path::new(id), 0o700).map_err(state_error)? {
        return Err(HostRefusal::Unavailable);
    }
    let directory = private_directory(folder, id).map_err(state_error)?;
    let data = private_file(&directory, DATA, true).map_err(state_error)?;
    let size = plan.stored_size();
    // A length of 0 is an error for the kernel.
    if size > 0 {
        retry_on_intr(|| fallocate(&data, FallocateFlags::empty(), 0, size)).map_err(|errno| {
            match errno {
                // This file system cannot promise space.
                Errno::OPNOTSUPP | Errno::NOSYS => HostRefusal::Unsupported,
                errno => state_error(errno.into()),
            }
        })?;
    }
    let map = private_file(&directory, MAP, true).map_err(state_error)?;
    let synced = map
        .set_len(u64::from(plan.parts))
        .and_then(|()| data.sync_all())
        .and_then(|()| map.sync_all())
        .and_then(|()| directory.sync_all())
        .and_then(|()| folder.sync_all());
    synced.map_err(state_error)?;
    Ok(Files {
        data,
        map,
        marks: vec![Mark::Missing; plan.parts as usize],
    })
}
/// Missing files are fine.
fn remove_files(folder: &File, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Err(denied());
    }
    let Some(directory) = found(private_directory(folder, id))? else {
        return Ok(());
    };
    for name in [DATA, MAP] {
        found(unlink_at(directory.as_fd(), Path::new(name)))?;
    }
    match unlinkat(folder, id, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => folder.sync_all(),
        Err(errno) => Err(errno.into()),
    }
}

/// One sync for all parts that were written before it started, because a sync
/// for each part is slow on simple disks.
#[derive(Default)]
struct GroupSync {
    state: Mutex<SyncState>,
    ended: Condvar,
}
#[derive(Default)]
struct SyncState {
    /// Writes that have begun. The first one has the number 1.
    begun: u64,
    /// Writes that have ended, numbered in that order.
    written: u64,
    /// Up to this number of `written`, everything is on the disk.
    synced: u64,
    /// Up to this number of `begun`, a write may be lost.
    lost: u64,
    running: bool,
}
impl GroupSync {
    /// Before the write.
    fn begin(&self) -> u64 {
        let mut state = lock(&self.state);
        state.begun += 1;
        state.begun
    }
    /// After the write with the number `begun`. `sync` runs on one of the
    /// threads that wait here.
    fn wait(&self, begun: u64, sync: impl Fn() -> io::Result<()>) -> Result<()> {
        let mut state = lock(&self.state);
        state.written += 1;
        let written = state.written;
        loop {
            // First: Linux reports a failed write only once, and a later sync
            // would succeed although the data is gone.
            if begun <= state.lost {
                return Err(HostRefusal::Unavailable);
            }
            if written <= state.synced {
                return Ok(());
            }
            if state.running {
                state = self
                    .ended
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            state.running = true;
            let covered = state.written;
            drop(state);
            let result = sync();
            state = lock(&self.state);
            state.running = false;
            match result {
                Ok(()) => state.synced = covered,
                // Also those that wrote while the sync was running.
                Err(_) => state.lost = state.begun,
            }
            self.ended.notify_all();
        }
    }
}

enum Finish {
    Idle,
    Running {
        /// What the client has asked for.
        digest: [u8; 32],
        thread: JoinHandle<Result<ChangeResult>>,
    },
}
struct Upload {
    recipient: Recipient,
    plan: Plan,
    seal: PartSeal,
    data: File,
    map: File,
    /// One for each part. The map on the disk changes only under this lock or
    /// by the request that has marked the part as `Writing`.
    marks: Mutex<Vec<Mark>>,
    sync: GroupSync,
    finish: Mutex<Finish>,
    /// Clear bytes that the current finish has checked.
    done: AtomicU64,
    /// Nothing may use it any more. Also stops the finish.
    ended: AtomicBool,
    used: Mutex<Instant>,
    /// When the policy was last told.
    touched: Mutex<Instant>,
}
impl Upload {
    fn is(&self, recipient: &Recipient, plan: &Plan) -> bool {
        self.recipient == *recipient && self.plan.manifest == plan.manifest
    }
    fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
    /// `None` while another request works on the end of this upload.
    fn try_finish(&self) -> Option<MutexGuard<'_, Finish>> {
        match self.finish.try_lock() {
            Ok(finish) => Some(finish),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
    fn is_finishing(&self) -> bool {
        self.try_finish().is_none_or(
            |finish| matches!(&*finish, Finish::Running { thread, .. } if !thread.is_finished()),
        )
    }
    /// The client begins again, so an old failure means nothing any more.
    fn forget_failure(&self) {
        if let Some(mut finish) = self.try_finish()
            && matches!(&*finish, Finish::Running { thread, .. } if thread.is_finished())
        {
            *finish = Finish::Idle;
        }
    }
    fn progress(&self) -> HostReply {
        HostReply::Pending {
            done: self.done.load(Ordering::Relaxed).min(self.plan.size),
            total: self.plan.size,
        }
    }
    fn is_complete(&self) -> bool {
        lock(&self.marks).iter().all(|mark| *mark == Mark::Stored)
    }
    /// One page of the parts that the client still has to send. A part that is
    /// being written counts as missing.
    fn missing(&self, from: u32) -> Result<HostReply> {
        if from != 0 && from >= self.plan.parts {
            return Err(HostRefusal::Unsupported);
        }
        let mut missing: Vec<PartRange> = Vec::new();
        let mut next = None;
        let marks = lock(&self.marks);
        for (index, mark) in (0_u32..).zip(marks.iter()).skip(from as usize) {
            if *mark == Mark::Stored {
                continue;
            }
            if let Some(range) = missing.last_mut()
                && range.first + range.count == index
            {
                range.count += 1;
                continue;
            }
            if missing.len() == MAX_MISSING_RANGES {
                next = Some(index);
                break;
            }
            missing.push(PartRange {
                first: index,
                count: 1,
            });
        }
        Ok(HostReply::Upload { missing, next })
    }
    fn mark(&self, index: u32) -> Result<Mark> {
        lock(&self.marks)
            .get(index as usize)
            .copied()
            .ok_or(HostRefusal::Unsupported)
    }
    /// The clear content of a stored part. `None` if it cannot be read or is not
    /// authentic: the part then has to come again.
    fn stored_part(&self, index: u32) -> Option<impl Deref<Target = Vec<u8>>> {
        let plan = &self.plan;
        let len = u64::from(part_len(plan.size, plan.part_size, index)?) + SEALED_EXTRA;
        let mut sealed = vec![0; usize::try_from(len).ok()?];
        self.data
            .read_exact_at(&mut sealed, plan.place(index))
            .ok()?;
        self.seal.open_part(index, &sealed).ok()
    }
    /// The stored part is damaged and counts as missing from now on.
    fn forget_part(&self, index: u32) -> Result<()> {
        let mut marks = lock(&self.marks);
        if let Some(mark) = marks.get_mut(index as usize)
            && *mark == Mark::Stored
        {
            *mark = Mark::Missing;
            self.map
                .write_all_at(&[0], u64::from(index))
                .map_err(state_error)?;
        }
        Ok(())
    }
    /// `sealed` has been opened: its content is `clear`.
    fn store_part(&self, index: u32, sealed: &[u8], clear: &[u8]) -> Result<()> {
        if self.mark(index)? == Mark::Stored {
            // The same part sealed again has another nonce, so only the content
            // can be compared.
            if let Some(stored) = self.stored_part(index) {
                return if stored.as_slice() == clear {
                    Ok(())
                } else {
                    Err(HostRefusal::Conflict)
                };
            }
            self.forget_part(index)?;
        }
        let mut writing = Writing::start(self, index)?;
        let begun = self.sync.begin();
        self.data
            .write_all_at(sealed, self.plan.place(index))
            .map_err(state_error)?;
        self.sync.wait(begun, || self.data.sync_data())?;
        // Only now, so that the map never names a part that a crash can take.
        self.map
            .write_all_at(&[IS_STORED], u64::from(index))
            .map_err(state_error)?;
        writing.end = Mark::Stored;
        Ok(())
    }
}
/// The only request that writes this part.
struct Writing<'a> {
    upload: &'a Upload,
    index: u32,
    /// Missing until everything has succeeded.
    end: Mark,
}
impl<'a> Writing<'a> {
    fn start(upload: &'a Upload, index: u32) -> Result<Self> {
        let mut marks = lock(&upload.marks);
        let mark = marks
            .get_mut(index as usize)
            .ok_or(HostRefusal::Unsupported)?;
        if *mark != Mark::Missing {
            return Err(HostRefusal::Busy);
        }
        *mark = Mark::Writing;
        Ok(Self {
            upload,
            index,
            end: Mark::Missing,
        })
    }
}
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if let Some(mark) = lock(&self.upload.marks).get_mut(self.index as usize) {
            *mark = self.end;
        }
    }
}

/// The live transfers. Nothing waits for another lock, a file or the policy
/// while it holds the lock of the map.
pub(crate) struct Uploads {
    open: Mutex<HashMap<String, Arc<Upload>>>,
    /// Held while the files and the row of a transfer are made or removed, so
    /// both always fit together and space is promised only once. The lock of a
    /// change ID is taken before this one, never while it is held.
    opening: Mutex<()>,
    parts: Workers,
    finishes: Workers,
    /// Threads that finish an upload. Each one holds the publisher itself. Not
    /// an atomic: see [`is_abandoned`].
    running: Mutex<usize>,
}
impl Default for Uploads {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            opening: Mutex::default(),
            parts: Workers::new(PARTS),
            finishes: Workers::new(FINISHES),
            running: Mutex::default(),
        }
    }
}
/// Counts a finishing thread. It borrows from the publisher of that thread, so
/// the count goes down before the publisher is let go.
struct Running<'a>(&'a Mutex<usize>);
impl<'a> Running<'a> {
    fn new(publisher: &'a Arc<Publisher>) -> Self {
        let running = &publisher.host.uploads.running;
        *lock(running) += 1;
        Self(running)
    }
}
impl Drop for Running<'_> {
    fn drop(&mut self) {
        *lock(self.0) -= 1;
    }
}
/// Whether only finishing threads still hold the publisher: the host and all
/// sessions are gone, so nobody can ask for a result. While the lock is held
/// every counted thread holds its publisher, so this never says so too early.
fn is_abandoned(publisher: &Arc<Publisher>) -> bool {
    let running = lock(&publisher.host.uploads.running);
    Arc::strong_count(publisher) <= *running
}
/// The key goes, files and row stay.
fn drop_idle(open: &mut HashMap<String, Arc<Upload>>, now: Instant) {
    open.retain(|_, upload| {
        let used = *lock(&upload.used);
        let idle = now.saturating_duration_since(used) >= IDLE && !upload.is_finishing();
        if idle {
            upload.ended.store(true, Ordering::Relaxed);
        }
        !idle
    });
}
impl Uploads {
    pub(crate) fn prune(&self, now: Instant) {
        drop_idle(&mut lock(&self.open), now);
    }
    /// An unknown ID and that of another device key give the same answer. The
    /// client then begins again.
    fn find(&self, id: &str, recipient: &Recipient) -> Result<Arc<Upload>> {
        let now = Instant::now();
        let mut open = lock(&self.open);
        drop_idle(&mut open, now);
        let upload = open
            .get(id)
            .filter(|upload| upload.recipient == *recipient)
            .ok_or(HostRefusal::Reload)?;
        *lock(&upload.used) = now;
        Ok(Arc::clone(upload))
    }
    /// The live transfer of exactly this request.
    fn same(&self, recipient: &Recipient, plan: &Plan) -> Option<Arc<Upload>> {
        self.find(&plan.transfer_id, recipient)
            .ok()
            .filter(|upload| upload.is(recipient, plan))
    }
    fn insert(&self, upload: Upload) -> Arc<Upload> {
        let upload = Arc::new(upload);
        let id = upload.plan.transfer_id.clone();
        let stale = lock(&self.open).insert(id, Arc::clone(&upload));
        if let Some(stale) = stale {
            stale.ended.store(true, Ordering::Relaxed);
        }
        upload
    }
    /// `true` for the one who has ended it.
    fn end(&self, upload: &Arc<Upload>) -> bool {
        let id = &upload.plan.transfer_id;
        let mut open = lock(&self.open);
        // A newer transfer may have the same ID.
        if open.get(id).is_some_and(|open| Arc::ptr_eq(open, upload)) {
            open.remove(id);
        }
        !upload.ended.swap(true, Ordering::Relaxed)
    }
    fn end_id(&self, id: &str) {
        let upload = lock(&self.open).remove(id);
        if let Some(upload) = upload {
            upload.ended.store(true, Ordering::Relaxed);
        }
    }
}

impl Publisher {
    /// Deletes everything that was received for one transfer. The policy keeps
    /// the row as long as this answers `false`.
    pub(crate) fn remove_upload(&self, id: &str) -> bool {
        let uploads = &self.host.uploads;
        let _opening = lock(&uploads.opening);
        uploads.end_id(id);
        self.remove_received(id).is_ok()
    }
    fn remove_received(&self, id: &str) -> Result<()> {
        let state = self.state.as_ref().ok_or(HostRefusal::Unsupported)?;
        match found(private_directory(state, FOLDER)).map_err(state_error)? {
            Some(folder) => remove_files(&folder, id).map_err(state_error),
            None => Ok(()),
        }
    }
    /// Whether the policy still knows exactly this transfer, open or done.
    fn knows(&self, recipient: &Recipient, plan: &Plan) -> Result<bool> {
        let manifest = self.policy.upload_manifest(recipient, &plan.transfer_id)?;
        Ok(manifest.is_some_and(|manifest| manifest == plan.manifest))
    }
    /// The journal holds the outcome, so the parts are not needed any more.
    /// What fails here is left to `clean_up`.
    fn close_upload(&self, recipient: &Recipient, plan: &Plan) {
        let _opening = lock(&self.host.uploads.opening);
        if matches!(self.knows(recipient, plan), Ok(true)) {
            let id = &plan.transfer_id;
            let _ = self.remove_received(id);
            // A conflict only means that it has ended before.
            let _ = self.policy.finish_upload(recipient, id, UploadEnd::Stored);
        }
    }
    /// Forgets a transfer that was certainly not stored.
    fn discard_upload(&self, recipient: &Recipient, plan: &Plan) -> Result<()> {
        let uploads = &self.host.uploads;
        let _opening = lock(&uploads.opening);
        if !self.knows(recipient, plan)? {
            return Ok(());
        }
        let id = &plan.transfer_id;
        uploads.end_id(id);
        self.remove_received(id)?;
        match self
            .policy
            .finish_upload(recipient, id, UploadEnd::Cancelled)
        {
            // The row says that there was an outcome, but the journal has
            // forgotten it.
            Err(HostRefusal::Conflict) => Err(HostRefusal::OutcomeUnknown),
            ended => ended,
        }
    }
    /// Opens the files of a transfer whose row has just been written, or makes
    /// them. The caller holds `opening`. `target` is the folder of the target.
    fn open_received(&self, recipient: &Recipient, plan: &Plan, target: &File) -> Result<Files> {
        let state = self.state.as_ref().ok_or(HostRefusal::Unsupported)?;
        let folder = uploads_folder(state).map_err(state_error)?;
        let id = &plan.transfer_id;
        let needed = || -> Result<u64> { Ok(promised(&folder, id)?.saturating_add(plan.size)) };
        if let Some(files) = open_files(&folder, plan).map_err(state_error)? {
            // The parts have their space already.
            return if Room::of(target)?.holds(needed()?) {
                Ok(files)
            } else {
                Err(HostRefusal::NoSpace)
            };
        }
        let made = remove_files(&folder, id)
            .map_err(state_error)
            .and_then(|()| {
                let (state, target) = (Room::of(&folder)?, Room::of(target)?);
                if !fits(&state, &target, plan.stored_size(), needed()?) {
                    return Err(HostRefusal::NoSpace);
                }
                create_files(&folder, plan)
            });
        // The files go first: a row without files is found by `clean_up`, files
        // without a row are not.
        if made.is_err() && remove_files(&folder, id).is_ok() {
            let _ = self
                .policy
                .finish_upload(recipient, id, UploadEnd::Cancelled);
        }
        made
    }
}

/// The right to go on with an open transfer, as it is at this moment. A device
/// that is not enrolled any more has none, whatever the policy still says.
fn still_allowed(
    publisher: &Publisher,
    upload: &Upload,
    owner: &dyn Fn() -> bool,
    enrolled: Option<&OwnerCheck>,
) -> Result<()> {
    if !is_enrolled(enrolled) {
        return Err(HostRefusal::Revoked);
    }
    if !publisher.allows_role(false) && !publisher.allows_role(owner()) {
        return Err(HostRefusal::Revoked);
    }
    let id = &upload.plan.transfer_id;
    match publisher
        .policy
        .upload_state(&upload.recipient, owner(), id)?
    {
        Some(UploadState::Open) => Ok(()),
        Some(UploadState::Done) | None => Err(HostRefusal::Reload),
    }
}
/// Decrypts, checks and publishes the file. `abandoned`: nobody waits for the
/// result any more.
fn store(
    publisher: &Publisher,
    upload: &Upload,
    owner: &dyn Fn() -> bool,
    enrolled: Option<&OwnerCheck>,
    digest: [u8; 32],
    abandoned: impl Fn() -> bool,
) -> Result<ChangeResult> {
    let plan = &upload.plan;
    let write = |file: &mut File| -> Result<()> {
        // This runs in the turn of the change ID, and a cancel removes the row
        // in the same turn. So nothing is published after it was cancelled.
        still_allowed(publisher, upload, owner, enrolled)?;
        let mut hasher = blake3::Hasher::new();
        let mut unasked = 0;
        for index in 0..plan.parts {
            if upload.has_ended() || abandoned() {
                return Err(HostRefusal::Busy);
            }
            if unasked >= CHECK_STEP {
                still_allowed(publisher, upload, owner, enrolled)?;
                unasked = 0;
            }
            let Some(clear) = upload.stored_part(index) else {
                upload.forget_part(index)?;
                return Err(HostRefusal::Reload);
            };
            hasher.update(clear.as_slice());
            file.write_all(clear.as_slice())
                .map_err(|error| write_error(&error))?;
            let bytes = clear.len() as u64;
            unasked += bytes;
            upload.done.fetch_add(bytes, Ordering::Relaxed);
        }
        if hasher.finalize() != digest {
            return Err(HostRefusal::Unsupported);
        }
        // Before the last question: writing a large file to the disk takes
        // long, and the device can be removed in that time.
        if plan.size > DIRECT {
            file.sync_all().map_err(|error| write_error(&error))?;
        }
        still_allowed(publisher, upload, owner, enrolled)
    };
    upload.done.store(0, Ordering::Relaxed);
    let host = ChangeHost {
        enrolled,
        ..publisher.change_host()
    };
    let stored = store_upload(
        &host,
        &upload.recipient,
        owner,
        &plan.incoming,
        digest,
        write,
    );
    if matches!(stored, Ok(_) | Err(HostRefusal::OutcomeUnknown)) {
        publisher.close_upload(&upload.recipient, plan);
    }
    stored
}

impl HostSession {
    pub(crate) fn begin_upload(&self, request: HostRequest) -> Result<HostReply> {
        let (plan, key) = Plan::new(request)?;
        let export = plan.export().to_owned();
        let result = self.open_upload(plan, &key);
        // Only the commit writes a row for success. `Busy` is no decision, and
        // an unknown outcome is in the journal.
        if let Err(refusal) = &result
            && !matches!(refusal, HostRefusal::Busy | HostRefusal::OutcomeUnknown)
        {
            self.audit("upload", &export, false, 0)?;
        }
        result
    }
    fn open_upload(&self, plan: Plan, key: &TransferKey) -> Result<HostReply> {
        let publisher = &self.publisher;
        let uploads = &publisher.host.uploads;
        if let Some(upload) = uploads.same(&self.recipient, &plan)
            && upload.is_finishing()
        {
            return Ok(upload.progress());
        }
        // Before any look at the target: after a crash it may exist exactly
        // because of this upload.
        if let Some(result) = self.settle_received(&plan, || Ok(()))? {
            return Ok(HostReply::Changed { result });
        }
        // Nothing is recorded before this has succeeded, so the client may ask
        // again with the same ID and another name.
        let target = upload_folder(
            &publisher.change_host(),
            &self.recipient,
            &*self.owner,
            &plan.incoming,
        )?;
        if publisher.state.is_none() {
            return Err(HostRefusal::Unsupported);
        }
        let seal = plan.seal(key)?;

        let _opening = lock(&uploads.opening);
        let policy = &publisher.policy;
        let state = policy.begin_upload(
            &self.recipient,
            (self.owner)(),
            &plan.transfer_id,
            plan.export(),
            &plan.manifest,
        )?;
        if state == UploadState::Done {
            let Incoming { change, digest } = &plan.incoming;
            return match policy.lookup_change(&self.recipient, &change.change_id, digest)? {
                Some(ChangeState::Done(result)) => Ok(HostReply::Changed { result }),
                // There was an outcome, so this never runs again.
                Some(ChangeState::Started { .. }) | None => Err(HostRefusal::OutcomeUnknown),
            };
        }
        if let Some(upload) = uploads.same(&self.recipient, &plan) {
            upload.forget_failure();
            return upload.missing(0);
        }
        let Files { data, map, marks } =
            publisher.open_received(&self.recipient, &plan, &target)?;
        let now = Instant::now();
        let upload = uploads.insert(Upload {
            recipient: self.recipient.clone(),
            plan,
            seal,
            data,
            map,
            marks: Mutex::new(marks),
            sync: GroupSync::default(),
            finish: Mutex::new(Finish::Idle),
            done: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            used: Mutex::new(now),
            touched: Mutex::new(now),
        });
        upload.missing(0)
    }
    /// See [`settle_upload`]. An outcome also ends the transfer.
    fn settle_received(
        &self,
        plan: &Plan,
        nothing: impl FnOnce() -> Result<()>,
    ) -> Result<Option<ChangeResult>> {
        let publisher = &self.publisher;
        let settled = settle_upload(
            &publisher.change_host(),
            &self.recipient,
            &*self.owner,
            &plan.incoming,
            nothing,
        );
        if matches!(settled, Ok(Some(_)) | Err(HostRefusal::OutcomeUnknown)) {
            self.end_received(plan);
        }
        settled
    }
    /// The journal holds the outcome of this transfer.
    fn end_received(&self, plan: &Plan) {
        let uploads = &self.publisher.host.uploads;
        if let Some(upload) = uploads.same(&self.recipient, plan) {
            uploads.end(&upload);
        }
        self.publisher.close_upload(&self.recipient, plan);
    }

    /// Whether the device may go on with this transfer. Its parts are deleted
    /// only if the right itself is gone, not if the Owner role or the enrolment
    /// is missing at one moment.
    fn may_continue(&self, upload: &Arc<Upload>) -> Result<()> {
        let publisher = &self.publisher;
        let uploads = &publisher.host.uploads;
        match still_allowed(publisher, upload, &*self.owner, self.enrolled.get()) {
            Err(HostRefusal::NotWritable) => {}
            Err(HostRefusal::Reload) => {
                uploads.end(upload);
                return Err(HostRefusal::Reload);
            }
            other => return other,
        }
        let export = upload.plan.export();
        let right = publisher
            .policy
            .may_write(&self.recipient, true, export)
            .map_err(unavailable)?;
        if !right && uploads.end(upload) {
            // What fails here is left to `clean_up`.
            let _ = publisher.discard_upload(&self.recipient, &upload.plan);
            self.audit("upload", export, false, 0)?;
        }
        let shared = publisher
            .policy
            .authorized(&self.recipient, export)
            .map_err(unavailable)?
            .is_some();
        Err(if shared {
            HostRefusal::NotWritable
        } else {
            HostRefusal::Revoked
        })
    }
    /// The policy forgets a transfer that it has not heard of for a week, and a
    /// large one can take longer.
    fn refresh_upload(&self, upload: &Upload) -> Result<()> {
        let now = Instant::now();
        {
            let mut touched = lock(&upload.touched);
            if now.saturating_duration_since(*touched) < REFRESH {
                return Ok(());
            }
            *touched = now;
        }
        let publisher = &self.publisher;
        let _opening = lock(&publisher.host.uploads.opening);
        // Whoever removes the row ends the transfer first. Without this check
        // the row could come back after it was cancelled.
        if upload.has_ended() {
            return Err(HostRefusal::Reload);
        }
        let plan = &upload.plan;
        match publisher.policy.begin_upload(
            &self.recipient,
            (self.owner)(),
            &plan.transfer_id,
            plan.export(),
            &plan.manifest,
        )? {
            UploadState::Open => Ok(()),
            UploadState::Done => Err(HostRefusal::Reload),
        }
    }

    pub(crate) fn put_part(&self, id: &str, index: u32, sealed: &[u8]) -> Result<HostReply> {
        let uploads = &self.publisher.host.uploads;
        let _place = uploads
            .parts
            .take(&self.peer, PLACE_WAIT)
            .ok_or(HostRefusal::Busy)?;
        let upload = uploads.find(id, &self.recipient)?;
        self.may_continue(&upload)?;
        self.refresh_upload(&upload)?;
        // Nothing is stored that the holder of the content key has not sealed
        // for exactly this place.
        let clear = upload
            .seal
            .open_part(index, sealed)
            .map_err(|_| HostRefusal::Unsupported)?;
        upload.store_part(index, sealed, clear.as_slice())?;
        Ok(HostReply::PartStored { index })
    }

    pub(crate) fn upload_status(&self, id: &str, from: u32) -> Result<HostReply> {
        let upload = self.publisher.host.uploads.find(id, &self.recipient)?;
        self.may_continue(&upload)?;
        if upload.is_finishing() {
            return Ok(upload.progress());
        }
        upload.missing(from)
    }

    pub(crate) fn finish_upload(&self, id: &str, digest: [u8; 32]) -> Result<HostReply> {
        let uploads = &self.publisher.host.uploads;
        let upload = uploads.find(id, &self.recipient)?;
        let Some(mut finish) = upload.try_finish() else {
            return Ok(upload.progress());
        };
        if let Finish::Running {
            digest: asked,
            thread,
        } = &*finish
            && !thread.is_finished()
        {
            return if *asked == digest {
                Ok(upload.progress())
            } else {
                Err(HostRefusal::Conflict)
            };
        }
        // Before any right is checked: a finished effect is never reported as
        // refused.
        let stored = match mem::replace(&mut *finish, Finish::Idle) {
            Finish::Running { thread, .. } => {
                thread.join().unwrap_or(Err(HostRefusal::Unavailable))
            }
            Finish::Idle => {
                let started = self.start_finish(&upload, digest, &mut finish);
                let Some(stored) = started.transpose() else {
                    return Ok(upload.progress());
                };
                stored
            }
        };
        drop(finish);
        if matches!(stored, Ok(_) | Err(HostRefusal::OutcomeUnknown)) {
            // Its two files stay open no longer than needed: a folder may bring
            // thousands of them.
            uploads.end(&upload);
        }
        let result = stored?;
        if result.digest.is_some_and(|stored| stored != digest) {
            return Err(HostRefusal::Conflict);
        }
        Ok(HostReply::Changed { result })
    }
    /// `None`: a thread works on it, or none is free yet.
    fn start_finish(
        &self,
        upload: &Arc<Upload>,
        digest: [u8; 32],
        finish: &mut Finish,
    ) -> Result<Option<ChangeResult>> {
        let plan = &upload.plan;
        match self.check_finish(upload) {
            Ok(None) => {}
            Ok(Some(result)) => {
                self.end_received(plan);
                return Ok(Some(result));
            }
            Err(refusal) => {
                match refusal {
                    HostRefusal::OutcomeUnknown => self.end_received(plan),
                    HostRefusal::Busy | HostRefusal::Reload => {}
                    // The end of the right has its row already.
                    _ if upload.has_ended() => {}
                    _ => self.audit("upload", plan.export(), false, 0)?,
                }
                return Err(refusal);
            }
        }
        upload.done.store(0, Ordering::Relaxed);
        let uploads = &self.publisher.host.uploads;
        // A known digest means that a file of any size is read first.
        let direct = plan.size <= DIRECT
            && !matches!(
                plan.incoming.change.expected,
                Expected::Revision {
                    digest: Some(_),
                    ..
                }
            );
        if direct {
            let _place = uploads
                .parts
                .take(&self.peer, PLACE_WAIT)
                .ok_or(HostRefusal::Busy)?;
            let enrolled = self.enrolled.get();
            let owner = &*self.owner;
            return store(&self.publisher, upload, owner, enrolled, digest, || false).map(Some);
        }
        let Some(place) = uploads.finishes.take(&self.peer, Duration::ZERO) else {
            return Ok(None);
        };
        let publisher = Arc::clone(&self.publisher);
        let owner = Arc::clone(&self.owner);
        let enrolled = self.enrolled.get().cloned();
        let upload = Arc::clone(upload);
        let thread = std::thread::Builder::new()
            .name("files-upload".into())
            .spawn(move || {
                let _place = place;
                let _running = Running::new(&publisher);
                store(
                    &publisher,
                    &upload,
                    &*owner,
                    enrolled.as_ref(),
                    digest,
                    || is_abandoned(&publisher),
                )
            })
            .map_err(unavailable)?;
        *finish = Finish::Running { digest, thread };
        Ok(None)
    }
    /// Everything that can be refused before the file is decrypted. `Some`: the
    /// journal has the result already.
    fn check_finish(&self, upload: &Arc<Upload>) -> Result<Option<ChangeResult>> {
        if upload.has_ended() {
            return Err(HostRefusal::Reload);
        }
        self.may_continue(upload)?;
        let publisher = &self.publisher;
        let plan = &upload.plan;
        let Incoming { change, digest } = &plan.incoming;
        match publisher
            .policy
            .lookup_change(&self.recipient, &change.change_id, digest)?
        {
            Some(ChangeState::Done(result)) => return Ok(Some(result)),
            // `store_upload` finds out what happened. The target says nothing
            // before that.
            Some(ChangeState::Started { .. }) => return Ok(None),
            None => {}
        }
        if !upload.is_complete() {
            return Err(HostRefusal::Reload);
        }
        let target = upload_folder(
            &publisher.change_host(),
            &self.recipient,
            &*self.owner,
            &plan.incoming,
        )?;
        if !Room::of(&target)?.holds(plan.size) {
            return Err(HostRefusal::NoSpace);
        }
        Ok(None)
    }

    /// Needs no writing right. `Cancelled` is a promise: the file does not exist
    /// because of this transfer, and never will.
    pub(crate) fn cancel_upload(&self, id: &str) -> Result<HostReply> {
        let publisher = &self.publisher;
        let manifest = publisher
            .policy
            .upload_manifest(&self.recipient, id)?
            .ok_or(HostRefusal::Reload)?;
        let plan = Plan::decode(manifest)?;
        let uploads = &publisher.host.uploads;
        // Stops a finish at its next part, so that its turn ends soon.
        if let Some(upload) = uploads.same(&self.recipient, &plan) {
            uploads.end(&upload);
        }
        let discard = || publisher.discard_upload(&self.recipient, &plan);
        Ok(match self.settle_received(&plan, discard)? {
            Some(result) => HostReply::Changed { result },
            None => HostReply::Cancelled,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host_session::tests::{Fixture, TestResult, peer, refused},
        policy::{ChangeEntry, FileIdentity, WriteConsent},
    };
    use std::{fs, os::unix::fs::PermissionsExt};

    const PART: u32 = 64 * 1024;
    const BINDING: [u8; 32] = [3; 32];
    const WEEK: i64 = 7 * 24 * 60 * 60;

    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    /// One upload as its client knows it.
    #[derive(Clone)]
    struct Sent {
        id: String,
        path: String,
        expected: Expected,
        key: [u8; 32],
        data: Vec<u8>,
    }
    impl Sent {
        fn new(id: &str, path: &str, data: Vec<u8>) -> Self {
            Self {
                id: id.into(),
                path: path.into(),
                expected: Expected::Absent,
                key: [7; 32],
                data,
            }
        }
        fn request(&self, f: &Fixture) -> HostRequest {
            let size = self.data.len() as u64;
            HostRequest::BeginUpload {
                transfer_id: self.id.clone(),
                binding: BINDING,
                size,
                part_size: PART,
                parts: size.div_ceil(u64::from(PART)) as u32,
                target: f.origin(&self.path),
                expected: self.expected.clone(),
                change_id: format!("{}-change", self.id),
                key: TransferKey::new(self.key),
            }
        }
        fn plan(&self, f: &Fixture) -> TestResult<Plan> {
            Plan::new(self.request(f))
                .map(|(plan, _)| plan)
                .map_err(|refusal| format!("{refusal:?}").into())
        }
        fn begin(&self, f: &Fixture, session: &HostSession) -> HostReply {
            session.handle(self.request(f))
        }
        fn sealed(&self, index: u32) -> TestResult<Vec<u8>> {
            let key = ContentKey::from_transfer_key(&TransferKey::new(self.key));
            let binding = PartBinding::from_bytes(BINDING);
            let seal = PartSeal::new(&key, &binding, self.data.len() as u64, PART)?;
            let clear = self
                .data
                .chunks(PART as usize)
                .nth(index as usize)
                .ok_or("part expected")?;
            Ok(seal.seal_part(index, clear)?)
        }
        fn put(&self, session: &HostSession, index: u32) -> TestResult<HostReply> {
            Ok(put(session, &self.id, index, self.sealed(index)?))
        }
        fn digest(&self) -> [u8; 32] {
            blake3::hash(&self.data).into()
        }
        fn finish(&self, session: &HostSession) -> HostReply {
            finish(session, &self.id, self.digest())
        }
        fn cancel(&self, session: &HostSession) -> HostReply {
            session.handle(HostRequest::CancelTransfer {
                transfer_id: self.id.clone(),
            })
        }
        /// Begins and sends every part.
        fn send(&self, f: &Fixture, session: &HostSession) -> TestResult {
            for (first, count) in missing(self.begin(f, session))? {
                for index in first..first + count {
                    assert_eq!(self.put(session, index)?, HostReply::PartStored { index });
                }
            }
            Ok(())
        }
        fn has_files(&self, f: &Fixture) -> bool {
            f.state("uploads").join(&self.id).exists()
        }
        fn has_row(&self, f: &Fixture) -> TestResult<bool> {
            f.admin
                .upload_manifest(&peer("phone", 1)?.recipient(), &self.id)
                .map(|manifest| manifest.is_some())
                .map_err(|refusal| format!("{refusal:?}").into())
        }
    }
    fn put(session: &HostSession, id: &str, index: u32, bytes: Vec<u8>) -> HostReply {
        session.handle(HostRequest::PutPart {
            transfer_id: id.into(),
            index,
            bytes,
        })
    }
    fn finish(session: &HostSession, id: &str, digest: [u8; 32]) -> HostReply {
        session.handle(HostRequest::FinishUpload {
            transfer_id: id.into(),
            digest,
        })
    }
    fn missing(reply: HostReply) -> TestResult<Vec<(u32, u32)>> {
        match reply {
            HostReply::Upload {
                missing,
                next: None,
            } => Ok(missing
                .into_iter()
                .map(|range| (range.first, range.count))
                .collect()),
            other => Err(format!("missing parts expected, not {other:?}").into()),
        }
    }
    fn changed(reply: HostReply) -> TestResult<ChangeResult> {
        match reply {
            HostReply::Changed { result } => Ok(result),
            other => Err(format!("a result expected, not {other:?}").into()),
        }
    }
    /// A folder that the phone may write to.
    fn writable() -> TestResult<(Fixture, HostSession)> {
        let f = Fixture::new()?;
        let session = f.phone()?;
        f.allow_writing(&session.recipient)?;
        Ok((f, session))
    }
    fn after_restart(f: &Fixture) -> TestResult<HostSession> {
        Ok(f.restarted()?.host_session(peer("phone", 1)?, f.owner()))
    }
    fn existing(path: &Path, digest: Option<[u8; 32]>) -> TestResult<Expected> {
        Ok(Expected::Revision {
            revision: crate::boundary::revision(&fs::symlink_metadata(path)?),
            digest,
        })
    }
    /// No hidden object of the host lies beside the targets.
    fn assert_tidy(f: &Fixture) -> TestResult {
        for entry in fs::read_dir(f.path(""))? {
            let name = entry?.file_name();
            assert!(!name.to_string_lossy().starts_with(".harw-"), "{name:?}");
        }
        Ok(())
    }

    #[test]
    fn parts_come_in_any_order_over_several_sessions() -> TestResult {
        let (f, first) = writable()?;
        let second = f.phone()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize + 10));
        assert_eq!(missing(sent.begin(&f, &first))?, [(0, 3)]);
        for (session, index) in [(&second, 2), (&first, 0)] {
            assert_eq!(sent.put(session, index)?, HostReply::PartStored { index });
        }
        assert_eq!(sent.finish(&first), refused(HostRefusal::Reload));
        let status = |from| HostRequest::UploadStatus {
            transfer_id: "u-1".into(),
            from,
        };
        assert_eq!(missing(second.handle(status(0)))?, [(1, 1)]);
        assert!(missing(second.handle(status(2)))?.is_empty());
        assert_eq!(second.handle(status(3)), refused(HostRefusal::Unsupported));
        assert_eq!(sent.put(&second, 1)?, HostReply::PartStored { index: 1 });
        let result = changed(sent.finish(&second))?;
        assert_eq!(result.change_id, "u-1-change");
        assert_eq!(result.digest, Some(sent.digest()));
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        assert!(!sent.has_files(&f));
        assert!(lock(&f.publisher.host.uploads.open).is_empty());
        assert_eq!(f.audits("upload", "allow")?, 1);
        assert_eq!(f.audits("upload", "deny")?, 0);

        // Asked again, also after a restart, it only repeats the result.
        assert_eq!(sent.finish(&first), refused(HostRefusal::Reload));
        fs::remove_file(f.path("new.bin"))?;
        for session in [first, after_restart(&f)?] {
            assert!(changed(sent.begin(&f, &session))? == result);
        }
        assert!(!f.path("new.bin").exists());
        assert_eq!(f.audits("upload", "allow")?, 1);
        assert_tidy(&f)
    }

    #[test]
    fn after_a_restart_only_missing_parts_come_again() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        sent.put(&session, 0)?;
        let session = after_restart(&f)?;
        assert_eq!(sent.put(&session, 1)?, refused(HostRefusal::Reload));
        assert_eq!(missing(sent.begin(&f, &session))?, [(1, 1)]);
        sent.put(&session, 1)?;
        // A long pause ends only what is in memory.
        let uploads = &session.publisher.host.uploads;
        uploads.prune(Instant::now() + IDLE);
        assert_eq!(sent.finish(&session), refused(HostRefusal::Reload));
        assert!(missing(sent.begin(&f, &session))?.is_empty());
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        Ok(())
    }

    #[test]
    fn incomplete_files_of_an_earlier_run_are_not_used() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        sent.put(&session, 0)?;
        fs::write(f.state("uploads/u-1/map"), [1_u8])?;
        let session = after_restart(&f)?;
        assert_eq!(missing(sent.begin(&f, &session))?, [(0, 2)]);
        sent.send(&f, &session)?;
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        Ok(())
    }

    #[test]
    fn a_crash_after_the_move_does_not_look_like_another_file() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        sent.send(&f, &session)?;
        fs::write(f.path("new.bin"), &sent.data)?;
        let meta = fs::metadata(f.path("new.bin"))?;
        let plan = sent.plan(&f)?;
        let begun = f.publisher.policy.begin_change(
            &session.recipient,
            false,
            &ChangeEntry {
                change_id: &plan.incoming.change.change_id,
                export: &f.id,
                action: "upload",
                digest: &plan.incoming.digest,
                temporary: Some(FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                }),
            },
        );
        assert_eq!(begun, Ok(None));
        let session = after_restart(&f)?;
        let result = changed(sent.begin(&f, &session))?;
        // The content was not compared, so nothing is claimed about it.
        assert!(result.origin.is_some());
        assert!(result.revision.is_none() && result.digest.is_none());
        assert!(!sent.has_files(&f));
        assert_eq!(f.audits("upload", "allow")?, 1);
        assert_eq!(f.audits("upload", "deny")?, 0);
        Ok(())
    }

    #[test]
    fn a_stopped_finish_can_be_repeated() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(PART as usize + 1));
        sent.send(&f, &session)?;
        let tag = hex::encode(&sent.plan(&f)?.incoming.digest[..16]);
        fs::write(f.path(&format!(".harw-new-{tag}")), b"half")?;
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        assert_tidy(&f)
    }

    #[test]
    fn another_file_at_the_target_is_never_replaced() -> TestResult {
        let (f, session) = writable()?;
        let new = Sent::new("u-1", "new.bin", content(10));
        new.send(&f, &session)?;
        fs::write(f.path("new.bin"), b"mine")?;
        assert_eq!(new.finish(&session), refused(HostRefusal::Exists));
        assert_eq!(new.begin(&f, &session), refused(HostRefusal::Exists));
        assert_eq!(fs::read(f.path("new.bin"))?, b"mine");

        fs::write(f.path("old.bin"), b"old")?;
        let mut old = Sent::new("u-2", "old.bin", content(10));
        old.expected = existing(&f.path("old.bin"), None)?;
        old.send(&f, &session)?;
        fs::write(f.path("old.bin"), b"written meanwhile")?;
        assert_eq!(old.finish(&session), refused(HostRefusal::Changed));
        assert_eq!(old.begin(&f, &session), refused(HostRefusal::Changed));
        assert_eq!(fs::read(f.path("old.bin"))?, b"written meanwhile");
        assert_eq!(f.audits("upload", "deny")?, 4);
        assert_eq!(f.audits("upload", "allow")?, 0);
        assert_tidy(&f)
    }

    #[test]
    fn a_name_that_is_taken_may_be_changed_under_the_same_id() -> TestResult {
        let (f, session) = writable()?;
        fs::write(f.path("a.bin"), b"mine")?;
        let mut sent = Sent::new("u-1", "a.bin", content(10));
        assert_eq!(sent.begin(&f, &session), refused(HostRefusal::Exists));
        assert!(!sent.has_row(&f)? && !sent.has_files(&f));
        sent.path = "a (2).bin".into();
        sent.send(&f, &session)?;
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("a (2).bin"))?, sent.data);
        assert_eq!(fs::read(f.path("a.bin"))?, b"mine");
        Ok(())
    }

    #[test]
    fn a_replaced_file_keeps_its_mode() -> TestResult {
        let (f, session) = writable()?;
        fs::write(f.path("old.bin"), b"old")?;
        fs::set_permissions(f.path("old.bin"), fs::Permissions::from_mode(0o640))?;
        let mut sent = Sent::new("u-1", "old.bin", content(10));
        sent.expected = existing(&f.path("old.bin"), None)?;
        sent.send(&f, &session)?;
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("old.bin"))?, sent.data);
        let mode = fs::metadata(f.path("old.bin"))?.permissions().mode();
        assert_eq!(mode & 0o7777, 0o640);

        // The revision fits, but the device has seen other content.
        let mut other = Sent::new("u-2", "old.bin", content(20));
        other.expected = existing(&f.path("old.bin"), Some([9; 32]))?;
        other.send(&f, &session)?;
        assert_eq!(finished(&other, &session)?, refused(HostRefusal::Changed));
        assert_eq!(fs::read(f.path("old.bin"))?, sent.data);
        assert_tidy(&f)
    }

    /// Asks until the host is done.
    fn finished(sent: &Sent, session: &HostSession) -> TestResult<HostReply> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match sent.finish(session) {
                HostReply::Pending { done, total } => assert!(done <= total),
                reply => return Ok(reply),
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_large_file_is_finished_in_the_background() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "large.bin", content(DIRECT as usize + 5));
        sent.send(&f, &session)?;
        assert!(matches!(
            sent.finish(&session),
            HostReply::Pending { total, .. } if total == sent.data.len() as u64
        ));
        changed(finished(&sent, &session)?)?;
        assert_eq!(fs::read(f.path("large.bin"))?, sent.data);
        assert_eq!(f.audits("upload", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn a_device_removed_during_the_finish_publishes_nothing() -> TestResult {
        let (f, session) = writable()?;
        // How many questions of the finishing thread still find the device.
        let left = Arc::new(AtomicU64::new(0));
        let budget = Arc::clone(&left);
        assert!(session.bind_enrolment(Arc::new(move || {
            std::thread::current().name() != Some("files-upload")
                || budget
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
        })));
        let sent = Sent::new("u-1", "large.bin", content(DIRECT as usize + 5));
        sent.send(&f, &session)?;
        // It asks at the start, after `CHECK_STEP` and before it publishes.
        for allowed in 0..3 {
            left.store(allowed, Ordering::SeqCst);
            assert_eq!(finished(&sent, &session)?, refused(HostRefusal::Revoked));
            assert_eq!(left.load(Ordering::SeqCst), 0);
            assert!(!f.path("large.bin").exists());
            assert_tidy(&f)?;
            assert!(sent.has_files(&f) && sent.has_row(&f)?);
            assert_eq!(f.audits("upload", "deny")? as u64, allowed + 1);
        }
        left.store(u64::MAX, Ordering::SeqCst);
        changed(finished(&sent, &session)?)?;
        assert_eq!(fs::read(f.path("large.bin"))?, sent.data);
        assert_eq!(f.audits("upload", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn a_removed_device_keeps_its_parts_but_sends_no_more() -> TestResult {
        let (f, session) = writable()?;
        let enrolled = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&enrolled);
        assert!(session.bind_enrolment(Arc::new(move || check.load(Ordering::SeqCst))));
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        sent.put(&session, 0)?;
        enrolled.store(false, Ordering::SeqCst);
        for reply in [
            sent.put(&session, 1)?,
            sent.finish(&session),
            sent.begin(&f, &session),
        ] {
            assert_eq!(reply, refused(HostRefusal::Revoked));
        }
        assert!(sent.has_files(&f) && sent.has_row(&f)?);
        assert!(!f.path("new.bin").exists());
        enrolled.store(true, Ordering::SeqCst);
        assert_eq!(missing(sent.begin(&f, &session))?, [(1, 1)]);
        assert_eq!(sent.put(&session, 1)?, HostReply::PartStored { index: 1 });
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        Ok(())
    }

    #[test]
    fn finishing_threads_do_not_keep_each_other_running() -> TestResult {
        let (f, session) = writable()?;
        let held = [Arc::clone(&f.publisher), Arc::clone(&f.publisher)];
        let first = Running::new(&held[0]);
        let second = Running::new(&held[1]);
        drop(f);
        // The session can still ask.
        assert!(!is_abandoned(&held[0]));
        drop(session);
        assert!(held.iter().all(is_abandoned));
        // A thread that has just ended may hold the publisher a moment longer.
        drop(second);
        assert!(!is_abandoned(&held[0]));
        drop(first);
        Ok(())
    }

    #[test]
    fn wrong_content_never_becomes_visible() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(PART as usize + 1));
        sent.send(&f, &session)?;
        assert_eq!(
            finish(&session, "u-1", [9; 32]),
            refused(HostRefusal::Unsupported)
        );
        assert!(!f.path("new.bin").exists());
        assert_eq!(f.audits("upload", "deny")?, 1);
        assert_tidy(&f)?;
        // The parts themselves were right.
        changed(sent.finish(&session))?;
        Ok(())
    }

    #[test]
    fn a_part_counts_only_with_its_own_content() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        let stored = HostReply::PartStored { index: 0 };
        assert_eq!(sent.put(&session, 0)?, stored);
        // Sealed again, it has another nonce.
        assert_eq!(sent.put(&session, 0)?, stored);
        let mut other = sent.clone();
        other.data[0] ^= 1;
        assert_eq!(other.put(&session, 0)?, refused(HostRefusal::Conflict));
        let mut tampered = sent.sealed(1)?;
        tampered[30] ^= 1;
        for (index, bytes) in [(1, tampered), (1, sent.sealed(0)?), (2, sent.sealed(1)?)] {
            assert_eq!(
                put(&session, "u-1", index, bytes),
                refused(HostRefusal::Unsupported)
            );
        }
        assert_eq!(missing(sent.begin(&f, &session))?, [(1, 1)]);
        Ok(())
    }

    #[test]
    fn a_damaged_part_has_to_come_again() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.send(&f, &session)?;
        let parts = fs::OpenOptions::new()
            .write(true)
            .open(f.state("uploads/u-1/parts"))?;
        parts.write_all_at(&[0; 16], 100)?;
        assert_eq!(sent.finish(&session), refused(HostRefusal::Reload));
        assert!(!f.path("new.bin").exists());
        assert_eq!(missing(sent.begin(&f, &session))?, [(0, 1)]);
        assert_eq!(fs::read(f.state("uploads/u-1/map"))?, [0, 1]);
        sent.send(&f, &session)?;
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        assert_tidy(&f)
    }

    #[test]
    fn two_requests_to_finish_publish_once() -> TestResult {
        let (f, first) = writable()?;
        let second = f.phone()?;
        let sent = Sent::new("u-1", "new.bin", content(PART as usize * 4));
        sent.send(&f, &first)?;
        let sent = &sent;
        std::thread::scope(|scope| {
            for session in [&first, &second] {
                scope.spawn(move || sent.finish(session));
            }
        });
        assert!(changed(sent.begin(&f, &first))?.origin.is_some());
        assert_eq!(fs::read(f.path("new.bin"))?, sent.data);
        assert_eq!(f.audits("upload", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn an_id_belongs_to_one_device_key_and_one_request() -> TestResult {
        let (f, phone) = writable()?;
        let tablet = f.tablet()?;
        f.allow_writing(&tablet.recipient)?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        sent.send(&f, &phone)?;
        assert_eq!(sent.put(&tablet, 0)?, refused(HostRefusal::Reload));
        assert_eq!(sent.finish(&tablet), refused(HostRefusal::Reload));
        assert_eq!(sent.cancel(&tablet), refused(HostRefusal::Reload));
        assert_eq!(sent.begin(&f, &tablet), refused(HostRefusal::Conflict));
        let rotated = f.publisher.host_session(peer("phone", 9)?, f.owner());
        assert_eq!(sent.put(&rotated, 0)?, refused(HostRefusal::Reload));
        assert_eq!(sent.begin(&f, &rotated), refused(HostRefusal::NotShared));

        let (mut size, mut path, mut key) = (sent.clone(), sent.clone(), sent.clone());
        size.data.push(1);
        path.path = "other.bin".into();
        key.key = [8; 32];
        for other in [size, path, key] {
            assert_eq!(other.begin(&f, &phone), refused(HostRefusal::Conflict));
        }
        changed(sent.finish(&phone))?;
        Ok(())
    }

    #[test]
    fn an_empty_file_needs_no_part() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "empty", Vec::new());
        assert!(missing(sent.begin(&f, &session))?.is_empty());
        assert_eq!(
            put(&session, "u-1", 0, vec![0; 40]),
            refused(HostRefusal::Unsupported)
        );
        changed(sent.finish(&session))?;
        assert_eq!(fs::read(f.path("empty"))?, b"");
        Ok(())
    }

    #[test]
    fn a_withdrawn_right_deletes_what_was_received() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        sent.put(&session, 0)?;
        f.admin.revoke_writing(&session.recipient, &f.id)?;
        assert_eq!(sent.put(&session, 1)?, refused(HostRefusal::NotWritable));
        assert!(!sent.has_files(&f) && !sent.has_row(&f)?);
        assert_eq!(sent.put(&session, 1)?, refused(HostRefusal::Reload));
        assert_eq!(f.audits("upload", "deny")?, 1);
        assert_eq!(sent.begin(&f, &session), refused(HostRefusal::NotWritable));
        assert!(!sent.has_files(&f) && !sent.has_row(&f)?);
        Ok(())
    }

    #[test]
    fn a_missing_owner_role_keeps_the_parts() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let consent = WriteConsent::owner(session.recipient.clone(), f.id.clone(), || true)
            .ok_or("consent expected")?;
        assert_eq!(f.admin.allow_writing(consent), Ok(()));
        f.is_owner.store(true, Ordering::SeqCst);
        let sent = Sent::new("u-1", "new.bin", content(2 * PART as usize));
        sent.begin(&f, &session);
        sent.put(&session, 0)?;
        f.is_owner.store(false, Ordering::SeqCst);
        assert_eq!(sent.put(&session, 1)?, refused(HostRefusal::NotWritable));
        assert!(sent.has_files(&f) && sent.has_row(&f)?);
        f.is_owner.store(true, Ordering::SeqCst);
        assert_eq!(sent.put(&session, 1)?, HostReply::PartStored { index: 1 });
        changed(sent.finish(&session))?;
        Ok(())
    }

    #[test]
    fn cancelled_means_that_nothing_was_stored() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        sent.send(&f, &session)?;
        assert_eq!(sent.cancel(&session), HostReply::Cancelled);
        assert!(!sent.has_files(&f) && !sent.has_row(&f)?);
        assert_eq!(sent.finish(&session), refused(HostRefusal::Reload));
        assert_eq!(sent.cancel(&session), refused(HostRefusal::Reload));

        // The host has forgotten the live transfer, and the right is gone.
        sent.send(&f, &session)?;
        let restarted = after_restart(&f)?;
        f.admin.revoke_writing(&session.recipient, &f.id)?;
        assert_eq!(sent.cancel(&restarted), HostReply::Cancelled);
        assert!(!sent.has_files(&f) && !sent.has_row(&f)?);
        assert!(!f.path("new.bin").exists());

        f.allow_writing(&session.recipient)?;
        let stored = Sent::new("u-2", "new.bin", content(10));
        stored.send(&f, &session)?;
        let result = changed(stored.finish(&session))?;
        assert!(changed(stored.cancel(&session))? == result);
        // The journal has forgotten the outcome.
        f.sql("DELETE FROM changes")?;
        for _ in 0..2 {
            assert_eq!(
                stored.cancel(&session),
                refused(HostRefusal::OutcomeUnknown)
            );
        }
        assert_eq!(fs::read(f.path("new.bin"))?, stored.data);
        Ok(())
    }

    #[test]
    fn unfinished_uploads_are_removed_after_a_week() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        sent.send(&f, &session)?;
        f.sql(&format!(
            "UPDATE uploads SET time=unixepoch()-{}",
            WEEK - 60
        ))?;
        f.publisher.clean_up()?;
        assert!(sent.has_files(&f) && sent.has_row(&f)?);
        f.sql(&format!(
            "UPDATE uploads SET time=unixepoch()-{}",
            WEEK + 60
        ))?;
        f.publisher.clean_up()?;
        assert!(!sent.has_files(&f) && !sent.has_row(&f)?);
        assert_eq!(sent.finish(&session), refused(HostRefusal::Reload));
        Ok(())
    }

    #[test]
    fn a_running_transfer_does_not_become_old() -> TestResult {
        let (f, session) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        sent.begin(&f, &session);
        f.sql(&format!(
            "UPDATE uploads SET time=unixepoch()-{}",
            WEEK + 60
        ))?;
        let upload = lock(&f.publisher.host.uploads.open)
            .get("u-1")
            .cloned()
            .ok_or("live transfer expected")?;
        let Some(long_ago) = Instant::now().checked_sub(REFRESH) else {
            // The machine has just been started.
            return Ok(());
        };
        *lock(&upload.touched) = long_ago;
        sent.put(&session, 0)?;
        f.publisher.clean_up()?;
        assert!(sent.has_files(&f) && sent.has_row(&f)?);
        // Whoever has cancelled it does not get its row back.
        assert_eq!(sent.cancel(&session), HostReply::Cancelled);
        *lock(&upload.touched) = long_ago;
        assert_eq!(session.refresh_upload(&upload), Err(HostRefusal::Reload));
        assert!(!sent.has_row(&f)?);
        Ok(())
    }

    #[test]
    fn no_name_leads_out_of_the_folder_or_to_a_secret() -> TestResult {
        let (f, session) = writable()?;
        let outside = f.state("../outside");
        fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, f.path("link"))?;
        for (path, refusal) in [
            (".ssh/x", HostRefusal::Unsupported),
            ("server.key", HostRefusal::Unsupported),
            ("../x", HostRefusal::Unsupported),
            ("link/x", HostRefusal::Changed),
            ("link", HostRefusal::Exists),
            ("missing/x", HostRefusal::Changed),
        ] {
            let sent = Sent::new("u-1", path, content(10));
            assert_eq!(sent.begin(&f, &session), refused(refusal), "{path}");
            assert!(!sent.has_row(&f)?);
        }
        assert!(!f.state("uploads").exists() && !f.path("missing").exists());
        assert_eq!(fs::read_dir(&outside)?.count(), 0);
        Ok(())
    }

    #[test]
    fn without_the_right_nothing_is_recorded() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        assert_eq!(sent.begin(&f, &session), refused(HostRefusal::NotWritable));
        assert!(!f.state("uploads").exists() && !sent.has_row(&f)?);
        assert_eq!(f.audits("upload", "deny")?, 1);
        Ok(())
    }

    #[test]
    fn the_content_key_is_never_stored() -> TestResult {
        let (f, _) = writable()?;
        let sent = Sent::new("u-1", "new.bin", content(10));
        let plan = sent.plan(&f)?;
        let Ok(HostRequest::BeginUpload { key, .. }) = HostRequest::decode(&plan.manifest) else {
            return Err("the request expected".into());
        };
        assert_ne!(key.as_bytes(), &sent.key);
        let mut other = sent;
        other.key = [8; 32];
        assert!(other.plan(&f)?.manifest != plan.manifest);
        Ok(())
    }

    #[test]
    fn many_gaps_are_listed_in_pages() -> TestResult {
        let (f, session) = writable()?;
        let parts = 2 * MAX_MISSING_RANGES + 11;
        let request = HostRequest::BeginUpload {
            transfer_id: "u-1".into(),
            binding: BINDING,
            size: parts as u64 * u64::from(PART),
            part_size: PART,
            parts: parts as u32,
            target: f.origin("new.bin"),
            expected: Expected::Absent,
            change_id: "c-1".into(),
            key: TransferKey::new([7; 32]),
        };
        let (plan, key) = Plan::new(request).map_err(|refusal| format!("{refusal:?}"))?;
        let marks: Vec<_> = (0..parts)
            .map(|index| match index % 2 {
                0 => Mark::Missing,
                _ => Mark::Stored,
            })
            .collect();
        // Without files, because only the list is read.
        let upload = Upload {
            recipient: session.recipient.clone(),
            seal: plan.seal(&key).map_err(|refusal| format!("{refusal:?}"))?,
            plan,
            data: tempfile::tempfile()?,
            map: tempfile::tempfile()?,
            marks: Mutex::new(marks),
            sync: GroupSync::default(),
            finish: Mutex::new(Finish::Idle),
            done: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            used: Mutex::new(Instant::now()),
            touched: Mutex::new(Instant::now()),
        };
        let (mut from, mut pages, mut listed) = (0, 0, Vec::new());
        loop {
            let reply = upload
                .missing(from)
                .map_err(|refusal| format!("{refusal:?}"))?;
            assert!(reply.is_valid());
            let HostReply::Upload { missing, next } = reply else {
                return Err("missing parts expected".into());
            };
            pages += 1;
            for range in missing {
                listed.extend(range.first..range.first + range.count);
            }
            let Some(next) = next else { break };
            assert!(next > from && listed.last().is_some_and(|last| *last < next));
            from = next;
        }
        assert_eq!(pages, 2);
        let expected: Vec<_> = (0..parts as u32).step_by(2).collect();
        assert_eq!(listed, expected);
        Ok(())
    }

    #[test]
    fn space_is_needed_for_the_parts_and_for_the_file() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let room = |device, free| Room {
            device,
            free,
            total: 100 * GIB,
        };
        // One file system: both together, and the reserve is 1 GiB.
        assert!(fits(
            &room(1, 21 * GIB),
            &room(1, 21 * GIB),
            10 * GIB,
            10 * GIB
        ));
        assert!(!fits(
            &room(1, 21 * GIB - 1),
            &room(1, 21 * GIB - 1),
            10 * GIB,
            10 * GIB
        ));
        // Two file systems: each for itself.
        assert!(fits(
            &room(1, 11 * GIB),
            &room(2, 11 * GIB),
            10 * GIB,
            10 * GIB
        ));
        for (state, target) in [(11 * GIB - 1, 50 * GIB), (50 * GIB, 11 * GIB - 1)] {
            assert!(!fits(&room(1, state), &room(2, target), 10 * GIB, 10 * GIB));
        }
        // On a small one the reserve is a twentieth.
        let small = Room {
            device: 1,
            free: 100,
            total: 1000,
        };
        assert!(small.holds(50) && !small.holds(51));
        assert!(!room(1, u64::MAX - 1).holds(u64::MAX));
        assert!(!fits(
            &room(1, 50 * GIB),
            &room(1, 50 * GIB),
            u64::MAX,
            u64::MAX
        ));
    }

    #[test]
    fn space_that_others_still_need_is_counted() -> TestResult {
        let (f, session) = writable()?;
        let first = Sent::new("u-1", "one.bin", content(PART as usize));
        first.begin(&f, &session);
        fs::create_dir(f.state("uploads/u-2"))?;
        let folder = File::open(f.state("uploads"))?;
        let one = u64::from(PART) + SEALED_EXTRA;
        assert_eq!(promised(&folder, "u-3"), Ok(one));
        assert_eq!(promised(&folder, "u-1"), Ok(0));
        // The whole space is taken before the first part.
        let parts = fs::metadata(f.state("uploads/u-1/parts"))?;
        assert_eq!(parts.len(), one);
        assert!(parts.blocks() * 512 >= one);
        assert_eq!(parts.mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn a_failed_sync_fails_every_write_that_it_may_have_lost() {
        let sync = GroupSync::default();
        let (first, second) = (sync.begin(), sync.begin());
        let failing = || Err(io::Error::other("no disk"));
        assert_eq!(sync.wait(first, failing), Err(HostRefusal::Unavailable));
        // It had begun before the failure, and a new sync proves nothing.
        assert_eq!(sync.wait(second, || Ok(())), Err(HostRefusal::Unavailable));
        let third = sync.begin();
        assert_eq!(sync.wait(third, || Ok(())), Ok(()));
    }
}
