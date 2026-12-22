//! Requests of one device, answered with the rights that it has right now.
//!
//! Every right and every limit of Cloud Files v2 is checked here or in the
//! modules called from here. The sealed session only adds the seal, and the
//! assistant on the same machine uses a [`HostSession`] without a network.
//! All calls block: they belong on a blocking worker.
use crate::{
    boundary::{display_name, revision},
    browse::{Publisher, Row},
    change::{self, apply_change},
    policy::{Export, Recipient, WriteConsent},
    receive::Uploads,
    send::Downloads,
};
use harw_protocol::{
    cloud_files::{EntryKind, FilesError},
    cloud_files_v2::{
        FileOrigin, FileRow, HostExport, HostRefusal, HostReply, HostRequest, MAX_INLINE_TEXT,
        MAX_LIST_ENTRIES, MAX_PATH_BYTES, RunCommand, RunProfile, valid_component,
    },
    operator_command::Receipt,
};
use harw_sealed_files::{
    change::MAX_TEXT_FILE,
    client::RunOutput,
    keys::{FileEnd, FileKeys},
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

/// How long a request waits for a place to read.
pub(crate) const PLACE_WAIT: Duration = Duration::from_secs(2);
const BROWSING: usize = 8;
const SEARCHES: usize = 2;
/// Of all absolute paths in one answer, so that it fits one frame.
const EXPORT_PATHS: usize = 256 * 1024;

pub(crate) type Result<T, E = HostRefusal> = std::result::Result<T, E>;

pub(crate) fn unavailable<T>(_: T) -> HostRefusal {
    HostRefusal::Unavailable
}
/// The answer for every path that cannot be opened, whatever the reason.
pub(crate) fn changed<T>(_: T) -> HostRefusal {
    HostRefusal::Changed
}
pub(crate) fn refusal(error: FilesError) -> HostRefusal {
    match error {
        FilesError::NotShared => HostRefusal::NotShared,
        FilesError::Revoked => HostRefusal::Revoked,
        FilesError::Changed => HostRefusal::Changed,
        FilesError::TooLarge => HostRefusal::TooLarge,
        FilesError::Busy => HostRefusal::Busy,
        FilesError::Unavailable => HostRefusal::Unavailable,
    }
}
/// The values behind these locks are valid after every single step.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
/// The last character boundary at or before `at`.
pub(crate) fn boundary_before(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Reads the current Owner role of the device or, where an enrolment is bound,
/// whether the device is still enrolled. It is called again for every decision;
/// its result is never stored.
pub type OwnerCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Without a check nothing is known against the device here.
pub(crate) fn is_enrolled(check: Option<&OwnerCheck>) -> bool {
    check.is_none_or(|check| check())
}

/// The device at the other end. Every value comes from the authenticated
/// connection, never from a message.
#[derive(Clone, PartialEq, Eq)]
pub struct HostPeer {
    pub tenant: String,
    pub device: String,
    /// Node and fingerprint of its key.
    pub end: FileEnd,
}
impl HostPeer {
    pub(crate) fn recipient(&self) -> Recipient {
        Recipient {
            tenant: self.tenant.clone(),
            device: self.device.clone(),
            fingerprint: self.end.fingerprint,
        }
    }
}

/// Commands of the existing operator service. Every method checks its own
/// grant, runs on a blocking worker and never starts a receipt twice. `start`
/// recomputes the receipt digest.
pub trait HostCommandPort: Send + Sync {
    fn profiles(&self) -> Result<Vec<RunProfile>, HostRefusal>;
    fn start(
        &self,
        receipt: &Receipt,
        profile: &str,
        folder: &str,
        command: &RunCommand,
    ) -> Result<RunOutput, HostRefusal>;
    fn status(
        &self,
        receipt: &Receipt,
        stdout_from: u64,
        stderr_from: u64,
    ) -> Result<RunOutput, HostRefusal>;
    fn cancel(&self, receipt: &Receipt) -> Result<RunOutput, HostRefusal>;
}

/// Tenant and device.
type Holder = (String, String);
struct Pool {
    capacity: usize,
    held: Mutex<HashMap<Holder, usize>>,
    freed: Condvar,
}
impl Pool {
    /// The last place is always left for a device that holds none.
    fn admits(&self, held: &HashMap<Holder, usize>, holder: &Holder) -> bool {
        let total = held.values().sum::<usize>();
        match held.get(holder) {
            None => total < self.capacity,
            Some(own) => total + 1 < self.capacity && *own < self.capacity / held.len(),
        }
    }
}
/// A bounded number of places, shared fairly between devices.
pub(crate) struct Workers(Arc<Pool>);
impl Workers {
    pub(crate) fn new(capacity: usize) -> Self {
        Self(Arc::new(Pool {
            capacity,
            held: Mutex::default(),
            freed: Condvar::new(),
        }))
    }
    /// `None`: no place became free in time.
    pub(crate) fn take(&self, peer: &HostPeer, wait: Duration) -> Option<Worker> {
        let pool = &self.0;
        let holder = (peer.tenant.clone(), peer.device.clone());
        let (mut held, waited) = pool
            .freed
            .wait_timeout_while(lock(&pool.held), wait, |held| !pool.admits(held, &holder))
            .unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() {
            return None;
        }
        *held.entry(holder.clone()).or_default() += 1;
        drop(held);
        Some(Worker {
            pool: Arc::clone(pool),
            holder,
        })
    }
}
/// One place. It is free again when this is dropped, on whatever thread.
pub(crate) struct Worker {
    pool: Arc<Pool>,
    holder: Holder,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let mut held = lock(&self.pool.held);
        if let Some(own) = held.get_mut(&self.holder) {
            *own -= 1;
            if *own == 0 {
                held.remove(&self.holder);
            }
        }
        drop(held);
        self.pool.freed.notify_all();
    }
}

/// What all sessions of one publisher share.
pub(crate) struct HostState {
    pub downloads: Downloads,
    pub uploads: Uploads,
    pub browsing: Workers,
    pub searches: Workers,
    /// File keys and identity of this host. Without them there is no v2.
    pub sealing: OnceLock<(Arc<FileKeys>, FileEnd)>,
}
impl Default for HostState {
    fn default() -> Self {
        Self {
            downloads: Downloads::default(),
            uploads: Uploads::default(),
            browsing: Workers::new(BROWSING),
            searches: Workers::new(SEARCHES),
            sealing: OnceLock::new(),
        }
    }
}

impl Publisher {
    /// Requests of `peer` without a seal, for the assistant on this machine.
    /// Such a session can never confirm writing: that is the decision of a
    /// person at a device, and only a sealed session carries it.
    pub fn host_session(self: &Arc<Self>, peer: HostPeer, owner: OwnerCheck) -> HostSession {
        HostSession::new(self, peer, owner, false)
    }
    /// Empties the trash after its time and removes what interrupted work left
    /// behind. The host calls it at its start and about once an hour.
    pub fn clean_up(&self) -> io::Result<()> {
        let now = Instant::now();
        self.host.downloads.prune(now);
        self.host.uploads.prune(now);
        change::clean_up(&self.change_host(), |id| self.remove_upload(id))
    }
}

/// Answers the requests of one device. Several may run at once.
pub struct HostSession {
    pub(crate) publisher: Arc<Publisher>,
    pub(crate) peer: HostPeer,
    pub(crate) recipient: Recipient,
    pub(crate) owner: OwnerCheck,
    /// Whether the device is still enrolled, asked again for every decision.
    /// Without it, the caller of a local session checks that itself.
    pub(crate) enrolled: OnceLock<OwnerCheck>,
    /// Whether a person at the device can confirm writing here.
    consent: bool,
    commands: OnceLock<Arc<dyn HostCommandPort>>,
}
impl HostSession {
    pub(crate) fn new(
        publisher: &Arc<Publisher>,
        peer: HostPeer,
        owner: OwnerCheck,
        consent: bool,
    ) -> Self {
        Self {
            publisher: Arc::clone(publisher),
            recipient: peer.recipient(),
            peer,
            owner,
            enrolled: OnceLock::new(),
            consent,
            commands: OnceLock::new(),
        }
    }
    /// Once per session, before its first request.
    pub(crate) fn bind_enrolment(&self, check: OwnerCheck) -> bool {
        self.enrolled.set(check).is_ok()
    }
    /// Once per session. Without a port, commands are not supported.
    pub fn bind_commands(&self, port: Arc<dyn HostCommandPort>) -> bool {
        self.commands.set(port).is_ok()
    }
    pub fn handle(&self, request: HostRequest) -> HostReply {
        self.answer(request).unwrap_or_else(HostReply::from)
    }
    fn answer(&self, request: HostRequest) -> Result<HostReply> {
        // A local caller does not pass through `decode`.
        if !request.is_valid() {
            return Err(HostRefusal::Unsupported);
        }
        if !self.admitted() {
            return Err(HostRefusal::Revoked);
        }
        // No wildcard, so that a new operation cannot pass unnoticed.
        match request {
            HostRequest::Exports => self.exports(),
            HostRequest::List {
                export,
                path,
                after,
            } => self.list(&export, path.as_deref(), after.as_deref()),
            HostRequest::Stat { origin } => self.stat(&origin),
            HostRequest::ReadText { origin, offset } => self.read_text(&origin, offset),
            HostRequest::Search {
                export,
                path,
                name,
                text,
            } => self.search(&export, path.as_deref(), name.as_deref(), text.as_deref()),
            // `apply_change` writes the audit row and asks for every right. A
            // finished change is never turned into a refusal here.
            HostRequest::Change(change) => apply_change(
                &self.publisher.change_host(),
                &self.recipient,
                &*self.owner,
                &change,
            )
            .map(|result| HostReply::Changed { result }),
            HostRequest::ListTrash { export, after } => self.list_trash(&export, after.as_deref()),
            HostRequest::AllowWriting { export } => self.allow_writing(&export),
            HostRequest::BeginDownload {
                transfer_id,
                origin,
                revision,
                part_size,
                key,
            } => self.begin_download(transfer_id, origin, revision, part_size, &key),
            HostRequest::Part { transfer_id, index } => self.send_part(&transfer_id, index),
            HostRequest::FinishDownload { transfer_id } => self.finish_download(&transfer_id),
            HostRequest::CancelTransfer { transfer_id } => {
                if self
                    .publisher
                    .host
                    .downloads
                    .cancel(&transfer_id, &self.peer)
                {
                    Ok(HostReply::Cancelled)
                } else {
                    self.cancel_upload(&transfer_id)
                }
            }
            request @ HostRequest::BeginUpload { .. } => self.begin_upload(request),
            HostRequest::PutPart {
                transfer_id,
                index,
                bytes,
            } => self.put_part(&transfer_id, index, &bytes),
            HostRequest::UploadStatus { transfer_id, from } => {
                self.upload_status(&transfer_id, from)
            }
            HostRequest::FinishUpload {
                transfer_id,
                digest,
            } => self.finish_upload(&transfer_id, digest),
            HostRequest::RunProfiles => {
                let profiles = self.commands()?.profiles()?;
                Some(HostReply::RunProfiles { profiles })
                    .filter(HostReply::is_valid)
                    .ok_or(HostRefusal::Unavailable)
            }
            HostRequest::RunStart {
                receipt,
                profile,
                folder,
                command,
            } => {
                let output = self
                    .commands()?
                    .start(&receipt, &profile, &folder, &command)?;
                run_reply(&receipt, output)
            }
            HostRequest::RunStatus {
                receipt,
                stdout_from,
                stderr_from,
            } => {
                let output = self
                    .commands()?
                    .status(&receipt, stdout_from, stderr_from)?;
                run_reply(&receipt, output)
            }
            HostRequest::RunCancel { receipt } => {
                let output = self.commands()?.cancel(&receipt)?;
                run_reply(&receipt, output)
            }
        }
    }

    /// Whether the device is still enrolled, then the Owner ceiling of a root
    /// publisher, checked with the current role.
    pub(crate) fn admitted(&self) -> bool {
        is_enrolled(self.enrolled.get())
            && (self.publisher.allows_role(false) || self.publisher.allows_role((self.owner)()))
    }
    pub(crate) fn grant(&self, id: &str) -> Result<Export> {
        self.publisher
            .policy
            .authorized(&self.recipient, id)
            .map_err(unavailable)?
            .ok_or(HostRefusal::NotShared)
    }
    /// Ends every operation that only reads: nothing is released on a right
    /// that ended meanwhile. Never after a change, a confirmation or a command,
    /// because a finished effect must not be reported as refused.
    pub(crate) fn confirm(&self, export: &Export) -> Result<()> {
        if !self.admitted() {
            return Err(HostRefusal::Revoked);
        }
        let current = self
            .publisher
            .policy
            .authorized(&self.recipient, &export.id)
            .map_err(unavailable)?
            .ok_or(HostRefusal::Revoked)?;
        if current.generation != export.generation || current.identity != export.identity {
            return Err(HostRefusal::Reload);
        }
        Ok(())
    }
    /// `action` is a fixed word. If the row cannot be written, the caller
    /// releases nothing.
    pub(crate) fn audit(
        &self,
        action: &'static str,
        export: &str,
        ok: bool,
        bytes: u64,
    ) -> Result<()> {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        self.publisher
            .policy
            .audit(&self.recipient, action, Some(export), ok, bytes)
            .map_err(unavailable)
    }
    fn browsing(&self) -> Result<Worker> {
        self.publisher
            .host
            .browsing
            .take(&self.peer, PLACE_WAIT)
            .ok_or(HostRefusal::Busy)
    }
    fn open(&self, export: &Export, path: &str) -> Result<File> {
        self.publisher
            .object(export, Path::new(path))
            .map_err(refusal)
    }

    fn exports(&self) -> Result<HostReply> {
        let policy = &self.publisher.policy;
        let owner = (self.owner)();
        let mut path_bytes = 0;
        let mut exports = Vec::new();
        for export in policy.catalog(&self.recipient).map_err(unavailable)? {
            if self.publisher.scope(&export).is_err() {
                continue;
            }
            let writable = policy
                .may_write(&self.recipient, owner, &export.id)
                .map_err(unavailable)?;
            // Only the local command lifts its own block.
            let may_allow_writing = owner
                && !writable
                && self.consent
                && !policy
                    .writing_blocked(&self.recipient, &export.id)
                    .map_err(unavailable)?;
            let mut absolute_path = None;
            if owner
                && let Some(path) = self.publisher.absolute_path(&export)
                && path.len() <= MAX_PATH_BYTES
                && path_bytes + path.len() <= EXPORT_PATHS
            {
                path_bytes += path.len();
                absolute_path = Some(path);
            }
            exports.push(HostExport {
                id: export.id,
                label: export.label,
                absolute_path,
                writable,
                may_allow_writing,
            });
        }
        if !self.admitted() {
            return Err(HostRefusal::Revoked);
        }
        Ok(HostReply::Exports { exports })
    }
    /// The cursor holds everything that the next page needs, so it is good on
    /// every connection.
    fn list(&self, id: &str, path: Option<&str>, after: Option<&str>) -> Result<HostReply> {
        let export = self.grant(id)?;
        let _place = self.browsing()?;
        let path = Path::new(path.unwrap_or_default());
        let folder = self
            .publisher
            .folder(&export, path, true, None)
            .map_err(refusal)?;
        let fingerprint = folder.fingerprint.to_hex();
        let total = folder.rows.len();
        let offset = match after {
            None => 0,
            Some(cursor) => cursor
                .split_once('-')
                .filter(|(seen, _)| *seen == fingerprint.as_str())
                .and_then(|(_, offset)| offset.parse::<usize>().ok())
                .filter(|offset| (1..total).contains(offset))
                .ok_or(HostRefusal::Reload)?,
        };
        let entries: Vec<_> = folder
            .rows
            .into_iter()
            .skip(offset)
            .take(MAX_LIST_ENTRIES)
            .map(file_row)
            .collect();
        let end = offset + entries.len();
        self.confirm(&export)?;
        Ok(HostReply::List {
            entries,
            next: (end < total).then(|| format!("{fingerprint}-{end}")),
            left_out: folder.left_out,
        })
    }
    fn stat(&self, origin: &FileOrigin) -> Result<HostReply> {
        let export = self.grant(&origin.export)?;
        let metadata = self
            .open(&export, &origin.path)?
            .metadata()
            .map_err(changed)?;
        let name = origin
            .path
            .rsplit_once('/')
            .map_or(origin.path.as_str(), |(_, name)| name);
        self.confirm(&export)?;
        Ok(HostReply::Stat {
            entry: FileRow {
                name: name.to_owned(),
                addressable: true,
                kind: if metadata.is_dir() {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                size: metadata.is_file().then_some(metadata.len()),
                revision: revision(&metadata),
            },
        })
    }
    fn read_text(&self, origin: &FileOrigin, offset: u64) -> Result<HostReply> {
        let result = self.text_piece(origin, offset);
        let bytes = match &result {
            Ok(HostReply::Text { text, .. }) => text.len() as u64,
            _ => 0,
        };
        // A client asks again after `Busy`, which is no decision.
        if !matches!(result, Err(HostRefusal::Busy)) {
            self.audit("read-text", &origin.export, result.is_ok(), bytes)?;
        }
        result
    }
    fn text_piece(&self, origin: &FileOrigin, offset: u64) -> Result<HostReply> {
        let export = self.grant(&origin.export)?;
        let _place = self.browsing()?;
        let file = self.open(&export, &origin.path)?;
        let metadata = file.metadata().map_err(changed)?;
        if !metadata.is_file() {
            return Err(HostRefusal::Unsupported);
        }
        if metadata.len() > MAX_TEXT_FILE as u64 {
            return Err(HostRefusal::TooLarge);
        }
        let mut bytes = Vec::new();
        file.take(MAX_TEXT_FILE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(changed)?;
        let seen = revision(&metadata);
        let after = self
            .open(&export, &origin.path)?
            .metadata()
            .map_err(changed)?;
        if bytes.len() as u64 != metadata.len() || revision(&after) != seen {
            return Err(HostRefusal::Changed);
        }
        let digest = blake3::hash(&bytes).into();
        let text = String::from_utf8(bytes).map_err(|_| HostRefusal::Unsupported)?;
        let from = usize::try_from(offset)
            .ok()
            .filter(|from| *from <= text.len())
            .ok_or(HostRefusal::Changed)?;
        if !text.is_char_boundary(from) {
            return Err(HostRefusal::Unsupported);
        }
        let end = boundary_before(&text, from + MAX_INLINE_TEXT);
        self.confirm(&export)?;
        Ok(HostReply::Text {
            revision: seen,
            digest,
            size: text.len() as u64,
            offset,
            text: text[from..end].to_owned(),
        })
    }
    fn list_trash(&self, id: &str, after: Option<&str>) -> Result<HostReply> {
        let export = self.grant(id)?;
        let (items, next) =
            self.publisher
                .policy
                .list_trash(&self.recipient, (self.owner)(), id, after)?;
        self.confirm(&export)?;
        Ok(HostReply::Trash {
            entries: items.into_iter().map(|item| item.entry).collect(),
            next,
        })
    }
    fn allow_writing(&self, export: &str) -> Result<HostReply> {
        let result = self.consent_to_writing(export);
        // The policy records its own success.
        if result.is_err() {
            self.audit("confirm-write", export, false, 0)?;
        }
        result.map(|()| HostReply::WritingAllowed)
    }
    fn consent_to_writing(&self, export: &str) -> Result<()> {
        if !self.consent {
            return Err(HostRefusal::NotWritable);
        }
        let consent =
            WriteConsent::owner(self.recipient.clone(), export.to_owned(), || (self.owner)())
                .ok_or(HostRefusal::NotWritable)?;
        self.publisher.policy.allow_writing(consent)
    }
    fn commands(&self) -> Result<&dyn HostCommandPort> {
        self.commands
            .get()
            .map(|port| &**port)
            .ok_or(HostRefusal::Unsupported)
    }
}

fn file_row(row: Row) -> FileRow {
    let exact = row
        .name
        .to_str()
        .filter(|name| valid_component(name))
        .map(str::to_owned);
    FileRow {
        addressable: exact.is_some(),
        name: exact.unwrap_or_else(|| display_name(&row.name)),
        kind: row.kind,
        size: row.size,
        revision: row.revision,
    }
}
/// A command may have run although its answer makes no sense, so that is never
/// a refusal after which it could be started again.
fn run_reply(receipt: &Receipt, output: RunOutput) -> Result<HostReply> {
    let RunOutput {
        status,
        stdout,
        stderr,
    } = output;
    if status.receipt != *receipt {
        return Err(HostRefusal::OutcomeUnknown);
    }
    Some(HostReply::Run {
        status,
        stdout,
        stderr,
    })
    .filter(HostReply::is_valid)
    .ok_or(HostRefusal::OutcomeUnknown)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        admin::LocalCommand,
        boundary::{Account, directory_at},
        browse::root_identity,
        policy::{Policy, Revoke},
    };
    use harw_protocol::{
        cloud_files_v2::{Change, ChangeOp, Expected, RunMode},
        operator_command::{CommandState, CommandStatus},
    };
    use std::{
        ffi::OsStr,
        fs,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
    };

    pub(crate) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// `phone` has the key 1 and `tablet` the key 2.
    pub(crate) fn peer(device: &str, key: u8) -> TestResult<HostPeer> {
        Ok(HostPeer {
            tenant: "tenant".into(),
            device: device.into(),
            end: FileEnd {
                node: format!("{device}-1").parse()?,
                fingerprint: [key; 32],
            },
        })
    }

    /// The folder `Documents`, shared with the phone and the tablet.
    pub(crate) struct Fixture {
        _temp: tempfile::TempDir,
        top: PathBuf,
        pub(crate) publisher: Arc<Publisher>,
        /// Another connection, as the local command has it.
        pub(crate) admin: Policy,
        pub(crate) is_owner: Arc<AtomicBool>,
        pub(crate) id: String,
    }
    impl Fixture {
        pub(crate) fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let top = temp.path().canonicalize()?;
            let state = top.join("state");
            fs::create_dir(&state)?;
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(top.join("home/Documents"))?;
            let admin = Policy::initialize(&state, "source")?;
            let publisher = Self::publisher(&top)?;
            let mut fixture = Self {
                _temp: temp,
                top,
                publisher,
                admin,
                is_owner: Arc::default(),
                id: String::new(),
            };
            fixture.id = fixture.share()?;
            Ok(fixture)
        }
        fn account(top: &Path) -> io::Result<Account> {
            Account::at(
                top.join("home"),
                vec![top.join("state")],
                rustix::process::geteuid().as_raw(),
            )
        }
        fn publisher(top: &Path) -> io::Result<Arc<Publisher>> {
            let state = top.join("state");
            let policy = Policy::open(&state, "source")?;
            let mut publisher = Publisher::new(policy, Self::account(top)?);
            publisher.state = Some(directory_at(&state)?);
            Ok(Arc::new(publisher))
        }
        /// Another host process with the same state, as after a restart.
        pub(crate) fn restarted(&self) -> io::Result<Arc<Publisher>> {
            Self::publisher(&self.top)
        }
        /// Shares the folder, or shares it again with a new generation.
        pub(crate) fn share(&self) -> TestResult<String> {
            let root = Self::account(&self.top)?.open_root(Path::new("Documents"))?;
            let export = Export {
                id: String::new(),
                label: "Documents".into(),
                relative: "Documents".into(),
                identity: root_identity(&root)?,
                generation: String::new(),
            };
            let devices = [
                peer("phone", 1)?.recipient(),
                peer("tablet", 2)?.recipient(),
            ];
            Ok(self.admin.share(&export, &devices)?)
        }
        /// As the local command does it.
        pub(crate) fn allow_writing(&self, device: &Recipient) -> TestResult {
            let consent =
                WriteConsent::local(LocalCommand::for_test(), device.clone(), self.id.clone());
            self.admin
                .allow_writing(consent)
                .map_err(|refusal| format!("{refusal:?}").into())
        }
        /// Runs SQL on the policy database, for example to make a row older.
        pub(crate) fn sql(&self, statement: &str) -> TestResult {
            let database = self.state("harw-cloud-files.sqlite3");
            Ok(rusqlite::Connection::open(database)?.execute_batch(statement)?)
        }
        /// A path in the private state directory.
        pub(crate) fn state(&self, path: &str) -> PathBuf {
            self.top.join("state").join(path)
        }
        pub(crate) fn owner(&self) -> OwnerCheck {
            let is_owner = self.is_owner.clone();
            Arc::new(move || is_owner.load(Ordering::SeqCst))
        }
        pub(crate) fn phone(&self) -> TestResult<HostSession> {
            Ok(self.publisher.host_session(peer("phone", 1)?, self.owner()))
        }
        pub(crate) fn tablet(&self) -> TestResult<HostSession> {
            Ok(self
                .publisher
                .host_session(peer("tablet", 2)?, self.owner()))
        }
        pub(crate) fn path(&self, path: &str) -> PathBuf {
            self.top.join("home/Documents").join(path)
        }
        pub(crate) fn origin(&self, path: &str) -> FileOrigin {
            FileOrigin {
                export: self.id.clone(),
                path: path.into(),
            }
        }
        pub(crate) fn audits(&self, action: &str, outcome: &str) -> io::Result<usize> {
            let rows = self.admin.audit_list()?;
            Ok(rows
                .iter()
                .map(|row| row.split(' ').collect::<Vec<_>>())
                .filter(|row| row.get(1) == Some(&action) && row.get(5) == Some(&outcome))
                .count())
        }
        fn list(&self, session: &HostSession, after: Option<String>) -> HostReply {
            session.handle(HostRequest::List {
                export: self.id.clone(),
                path: None,
                after,
            })
        }
        fn text(&self, session: &HostSession, path: &str, offset: u64) -> HostReply {
            session.handle(HostRequest::ReadText {
                origin: self.origin(path),
                offset,
            })
        }
        fn create(&self, path: &str) -> HostRequest {
            HostRequest::Change(Change {
                change_id: "change-1".into(),
                origin: self.origin(path),
                expected: Expected::Absent,
                op: ChangeOp::CreateFile {
                    text: "text".into(),
                },
            })
        }
    }
    pub(crate) fn refused(refusal: HostRefusal) -> HostReply {
        refusal.into()
    }
    fn exports(session: &HostSession) -> TestResult<Vec<HostExport>> {
        match session.handle(HostRequest::Exports) {
            HostReply::Exports { exports } => Ok(exports),
            other => Err(format!("exports expected, not {other:?}").into()),
        }
    }

    #[test]
    fn the_last_place_stays_free_for_another_device() -> TestResult {
        let (phone, tablet) = (peer("phone", 1)?, peer("tablet", 2)?);
        let workers = Workers::new(8);
        let mut held = Vec::new();
        while let Some(worker) = workers.take(&phone, Duration::ZERO) {
            held.push(worker);
            assert!(held.len() < 8);
        }
        assert_eq!(held.len(), 7);
        let other = workers.take(&tablet, Duration::ZERO);
        assert!(other.is_some());
        assert!(workers.take(&tablet, Duration::ZERO).is_none());
        // The phone holds more than its half and has to wait.
        held.truncate(5);
        assert!(workers.take(&phone, Duration::ZERO).is_none());
        assert!(workers.take(&tablet, Duration::ZERO).is_some());

        let pair = Workers::new(2);
        let first = pair.take(&phone, Duration::ZERO).ok_or("place expected")?;
        assert!(pair.take(&phone, Duration::ZERO).is_none());
        assert!(pair.take(&tablet, Duration::ZERO).is_some());
        // A place that is freed on another thread wakes the one who waits.
        let freeing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(first);
        });
        assert!(pair.take(&phone, Duration::from_secs(30)).is_some());
        assert!(freeing.join().is_ok());
        Ok(())
    }

    #[test]
    fn pages_continue_on_another_session_until_the_folder_changes() -> TestResult {
        let f = Fixture::new()?;
        for number in 0..MAX_LIST_ENTRIES + 3 {
            fs::write(f.path(&format!("{number:04}")), b"x")?;
        }
        let HostReply::List {
            entries,
            next: Some(next),
            left_out: false,
        } = f.list(&f.phone()?, None)
        else {
            return Err("first page expected".into());
        };
        assert_eq!(entries.len(), MAX_LIST_ENTRIES);
        let HostReply::List {
            entries,
            next: None,
            ..
        } = f.list(&f.phone()?, Some(next.clone()))
        else {
            return Err("last page expected".into());
        };
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|entry| entry.addressable));

        let (seen, _) = next.split_once('-').ok_or("cursor expected")?;
        for odd in ["odd".into(), format!("{seen}-0"), format!("{seen}-259")] {
            assert_eq!(f.list(&f.phone()?, Some(odd)), refused(HostRefusal::Reload));
        }
        fs::write(f.path("0000"), b"longer")?;
        assert_eq!(
            f.list(&f.phone()?, Some(next)),
            refused(HostRefusal::Reload)
        );
        Ok(())
    }

    #[test]
    fn withheld_and_unreadable_names_are_told_apart() -> TestResult {
        let f = Fixture::new()?;
        fs::write(f.path("note"), b"x")?;
        fs::write(f.path("").join(OsStr::from_bytes(b"a\xff")), b"x")?;
        fs::write(f.path("server.key"), b"x")?;
        std::os::unix::fs::symlink("/etc", f.path("link"))?;
        let session = f.phone()?;
        let HostReply::List {
            entries, left_out, ..
        } = f.list(&session, None)
        else {
            return Err("list expected".into());
        };
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.addressable))
            .collect();
        assert_eq!(rows, [("a\\xff", false), ("note", true)]);
        assert!(left_out);
        // Whether an excluded name exists cannot be found out.
        for path in ["server.key", "other.key", "link", "link/passwd", "missing"] {
            assert_eq!(
                session.handle(HostRequest::Stat {
                    origin: f.origin(path)
                }),
                refused(HostRefusal::Changed),
                "{path}"
            );
        }
        let HostReply::Stat { entry } = session.handle(HostRequest::Stat {
            origin: f.origin("note"),
        }) else {
            return Err("entry expected".into());
        };
        assert_eq!((entry.name.as_str(), entry.size), ("note", Some(1)));
        Ok(())
    }

    #[test]
    fn text_comes_in_pieces_of_whole_characters() -> TestResult {
        let f = Fixture::new()?;
        // The limit of the first piece falls into a character of three bytes.
        let whole = "\u{20ac}".repeat(MAX_INLINE_TEXT / 3 + 10);
        fs::write(f.path("long"), &whole)?;
        let session = f.phone()?;
        let mut read = String::new();
        while read.len() < whole.len() {
            let HostReply::Text {
                digest, size, text, ..
            } = f.text(&session, "long", read.len() as u64)
            else {
                return Err("text expected".into());
            };
            assert_eq!(size, whole.len() as u64);
            assert_eq!(digest, *blake3::hash(whole.as_bytes()).as_bytes());
            assert!(!text.is_empty() && text.len() <= MAX_INLINE_TEXT);
            read.push_str(&text);
        }
        assert_eq!(read, whole);
        assert_eq!(f.audits("read-text", "allow")?, 2);

        fs::write(f.path("binary"), [0xff, 0xfe])?;
        File::create(f.path("large"))?.set_len(MAX_TEXT_FILE as u64 + 1)?;
        for (path, offset, refusal) in [
            ("long", 1, HostRefusal::Unsupported),
            ("long", whole.len() as u64 + 1, HostRefusal::Changed),
            ("binary", 0, HostRefusal::Unsupported),
            ("large", 0, HostRefusal::TooLarge),
            ("missing", 0, HostRefusal::Changed),
        ] {
            assert_eq!(f.text(&session, path, offset), refused(refusal), "{path}");
        }
        assert_eq!(f.audits("read-text", "deny")?, 5);
        Ok(())
    }

    #[test]
    fn waiting_for_a_place_is_no_refused_read() -> TestResult {
        let f = Fixture::new()?;
        fs::write(f.path("note"), "text")?;
        let session = f.phone()?;
        let places = &f.publisher.host.browsing;
        let mut held = Vec::new();
        while let Some(place) = places.take(&session.peer, Duration::ZERO) {
            held.push(place);
            assert!(held.len() < BROWSING);
        }
        assert_eq!(f.text(&session, "note", 0), refused(HostRefusal::Busy));
        assert_eq!(f.audits("read-text", "deny")?, 0);
        drop(held);
        assert!(matches!(
            f.text(&session, "note", 0),
            HostReply::Text { .. }
        ));
        assert_eq!(f.audits("read-text", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn only_an_owner_sees_where_an_export_lies() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        assert_eq!(exports(&session)?[0].absolute_path, None);
        f.is_owner.store(true, Ordering::SeqCst);
        let export = exports(&session)?.remove(0);
        assert_eq!(
            export.absolute_path.as_deref(),
            f.top.join("home/Documents").to_str()
        );
        // Nobody confirms anything in a local session.
        assert!(!export.writable && !export.may_allow_writing);
        Ok(())
    }

    #[test]
    fn a_demoted_owner_loses_a_root_publisher_at_once() -> TestResult {
        let mut f = Fixture::new()?;
        Arc::get_mut(&mut f.publisher)
            .ok_or("no session yet")?
            .owner_only = true;
        f.is_owner.store(true, Ordering::SeqCst);
        let session = f.phone()?;
        assert!(matches!(f.list(&session, None), HostReply::List { .. }));
        f.is_owner.store(false, Ordering::SeqCst);
        assert_eq!(f.list(&session, None), refused(HostRefusal::Revoked));
        assert_eq!(
            session.handle(HostRequest::Exports),
            refused(HostRefusal::Revoked)
        );
        Ok(())
    }

    #[test]
    fn a_role_that_ends_during_a_read_releases_nothing() -> TestResult {
        let mut f = Fixture::new()?;
        Arc::get_mut(&mut f.publisher)
            .ok_or("no session yet")?
            .owner_only = true;
        // Only the first question of each request finds the role.
        let first = AtomicBool::new(false);
        let owner = Arc::new(move || !first.fetch_xor(true, Ordering::SeqCst));
        let session = f.publisher.host_session(peer("phone", 1)?, owner);
        assert_eq!(f.list(&session, None), refused(HostRefusal::Revoked));
        Ok(())
    }

    #[test]
    fn a_removed_device_is_refused_on_every_request() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let enrolled = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&enrolled);
        assert!(session.bind_enrolment(Arc::new(move || check.load(Ordering::SeqCst))));
        assert!(!session.bind_enrolment(Arc::new(|| true)));
        assert!(matches!(f.list(&session, None), HostReply::List { .. }));
        enrolled.store(false, Ordering::SeqCst);
        assert_eq!(f.list(&session, None), refused(HostRefusal::Revoked));
        assert_eq!(
            session.handle(HostRequest::Exports),
            refused(HostRefusal::Revoked)
        );
        // The caller of a session without a check asks itself.
        assert!(matches!(f.list(&f.phone()?, None), HostReply::List { .. }));
        enrolled.store(true, Ordering::SeqCst);
        assert!(matches!(f.list(&session, None), HostReply::List { .. }));

        // Removed while the folder is read: nothing is released.
        let session = f.phone()?;
        let first = AtomicBool::new(false);
        assert!(session.bind_enrolment(Arc::new(move || {
            !first.fetch_xor(true, Ordering::SeqCst)
        })));
        assert_eq!(f.list(&session, None), refused(HostRefusal::Revoked));
        Ok(())
    }

    #[test]
    fn grants_end_with_the_next_request() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        assert!(matches!(f.list(&session, None), HostReply::List { .. }));
        f.admin.revoke(Revoke::Export(&f.id))?;
        assert_eq!(f.list(&session, None), refused(HostRefusal::NotShared));
        assert!(exports(&session)?.is_empty());
        let stranger = f.publisher.host_session(peer("other", 1)?, f.owner());
        assert_eq!(f.list(&stranger, None), refused(HostRefusal::NotShared));
        Ok(())
    }

    #[test]
    fn writing_is_never_allowed_by_a_local_session() -> TestResult {
        let f = Fixture::new()?;
        f.is_owner.store(true, Ordering::SeqCst);
        let session = f.phone()?;
        let allow = HostRequest::AllowWriting {
            export: f.id.clone(),
        };
        assert_eq!(session.handle(allow), refused(HostRefusal::NotWritable));
        assert_eq!(f.audits("confirm-write", "deny")?, 1);
        assert_eq!(
            session.handle(f.create("new")),
            refused(HostRefusal::NotWritable)
        );
        assert!(!f.path("new").exists());
        Ok(())
    }

    #[test]
    fn a_change_writes_one_audit_row_and_its_trash_is_listed() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let trash = || HostRequest::ListTrash {
            export: f.id.clone(),
            after: None,
        };
        assert_eq!(session.handle(trash()), refused(HostRefusal::NotWritable));
        f.allow_writing(&session.recipient)?;
        assert!(exports(&session)?[0].writable);
        let HostReply::Changed { result } = session.handle(f.create("new")) else {
            return Err("change expected".into());
        };
        assert_eq!(fs::read(f.path("new"))?, b"text");
        assert_eq!(f.audits("create", "allow")?, 1);
        // The same request again only returns the stored result.
        assert_eq!(
            session.handle(f.create("new")),
            HostReply::Changed {
                result: result.clone()
            }
        );
        assert_eq!(f.audits("create", "allow")?, 1);

        let delete = HostRequest::Change(Change {
            change_id: "change-2".into(),
            origin: f.origin("new"),
            expected: Expected::Revision {
                revision: result.revision.ok_or("revision expected")?,
                digest: result.digest,
            },
            op: ChangeOp::Delete {
                permanent: false,
                include_hidden: false,
            },
        });
        assert!(matches!(session.handle(delete), HostReply::Changed { .. }));
        let HostReply::Trash {
            entries,
            next: None,
        } = session.handle(trash())
        else {
            return Err("trash expected".into());
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].origin.path, "new");
        f.publisher.clean_up()?;
        assert!(matches!(
            session.handle(trash()),
            HostReply::Trash { entries, .. } if entries.len() == 1
        ));
        Ok(())
    }

    #[test]
    fn a_locally_blocked_owner_is_not_offered_to_allow_writing() -> TestResult {
        let f = Fixture::new()?;
        f.is_owner.store(true, Ordering::SeqCst);
        // As in a sealed session, where a person can confirm.
        let session = HostSession::new(&f.publisher, peer("phone", 1)?, f.owner(), true);
        assert!(exports(&session)?[0].may_allow_writing);
        f.admin.revoke_writing(&session.recipient, &f.id)?;
        let export = exports(&session)?.remove(0);
        assert!(!export.writable && !export.may_allow_writing);
        f.allow_writing(&session.recipient)?;
        assert!(exports(&session)?[0].writable);
        Ok(())
    }

    #[test]
    fn invalid_requests_are_unsupported_and_unknown_uploads_begin_again() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        for request in [
            HostRequest::PutPart {
                transfer_id: "upload-1".into(),
                index: 0,
                bytes: vec![1; 50],
            },
            HostRequest::UploadStatus {
                transfer_id: "upload-1".into(),
                from: 0,
            },
            HostRequest::FinishUpload {
                transfer_id: "upload-1".into(),
                digest: [1; 32],
            },
            HostRequest::CancelTransfer {
                transfer_id: "upload-1".into(),
            },
        ] {
            assert_eq!(session.handle(request), refused(HostRefusal::Reload));
        }
        for request in [
            HostRequest::RunProfiles,
            HostRequest::Stat {
                origin: f.origin("../outside"),
            },
        ] {
            assert_eq!(session.handle(request), refused(HostRefusal::Unsupported));
        }
        Ok(())
    }

    /// Answers every command with the receipt it was made with.
    struct OneCommand(Receipt);
    impl OneCommand {
        fn output(&self) -> RunOutput {
            RunOutput {
                status: CommandStatus {
                    receipt: self.0.clone(),
                    profile: "tools".into(),
                    cwd: "work".into(),
                    state: CommandState::Running,
                    exit_code: None,
                    signal: None,
                    stdout_bytes: 2,
                    stderr_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
                stdout: b"ok".to_vec(),
                stderr: Vec::new(),
            }
        }
    }
    impl HostCommandPort for OneCommand {
        fn profiles(&self) -> Result<Vec<RunProfile>, HostRefusal> {
            Ok(vec![RunProfile {
                id: "tools".into(),
                account: "tools".into(),
                folders: Vec::new(),
                mode: RunMode::Shell,
                interpreter: None,
            }])
        }
        fn start(
            &self,
            _: &Receipt,
            _: &str,
            _: &str,
            _: &RunCommand,
        ) -> Result<RunOutput, HostRefusal> {
            Ok(self.output())
        }
        fn status(&self, _: &Receipt, _: u64, _: u64) -> Result<RunOutput, HostRefusal> {
            Ok(self.output())
        }
        fn cancel(&self, _: &Receipt) -> Result<RunOutput, HostRefusal> {
            Err(HostRefusal::NotShared)
        }
    }

    #[test]
    fn an_answer_for_another_command_leaves_the_outcome_open() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let receipt = |digest| Receipt {
            request_id: "a".repeat(32),
            digest: [digest; 32],
        };
        assert!(session.bind_commands(Arc::new(OneCommand(receipt(1)))));
        assert!(!session.bind_commands(Arc::new(OneCommand(receipt(2)))));
        let start = |receipt| HostRequest::RunStart {
            receipt,
            profile: "tools".into(),
            folder: "work".into(),
            command: RunCommand::Shell { line: "id".into() },
        };
        assert!(matches!(
            session.handle(start(receipt(1))),
            HostReply::Run { .. }
        ));
        assert_eq!(
            session.handle(start(receipt(2))),
            refused(HostRefusal::OutcomeUnknown)
        );
        assert_eq!(
            session.handle(HostRequest::RunCancel {
                receipt: receipt(1)
            }),
            refused(HostRefusal::NotShared)
        );
        // A profile without a folder is invalid.
        assert_eq!(
            session.handle(HostRequest::RunProfiles),
            refused(HostRefusal::Unavailable)
        );
        Ok(())
    }
}
