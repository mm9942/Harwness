//! Changes of files and folders in an export that the device may write to.
//!
//! Every change moves exactly one object from one place to another: a finished
//! hidden file to its target, an item into the trash, and so on. The journal
//! names this object directly before the move, so after a crash its place tells
//! whether the change happened. A change whose outcome cannot be told is never
//! run again. An uploaded file goes the same way, once all of it is here.
//!
//! Only emptying the trash removes several items, one after the other. The
//! journal then names no object, so an interrupted run has an unknown outcome.
//!
//! One limit remains: a local program can still write between the last check
//! and the move. The locks here hold only within one process, so only one host
//! process may serve a state directory.
use crate::{
    boundary::{Account, raw_directory, revision},
    browse::root_identity,
    policy::{
        ChangeEntry, ChangeOutcome, ChangeState, Expired, Export, FileIdentity, Policy, Recipient,
        TrashItem,
    },
};
use harw_fsutil::{
    StageError, ensure_not_shared_writable, mkdir_at, read_dir_names, rename_at,
    rename_noreplace_at, stage_file_at,
};
use harw_protocol::cloud_files_v2::{
    Change, ChangeOp, ChangeResult, Expected, FileOrigin, HostRefusal, HostRequest, TextChange,
};
use harw_sealed_files::change::{MAX_TEXT_FILE, apply_text_change};
use rustix::{
    fs::{Access, AtFlags, accessat, fstat, statat},
    io::Errno,
};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::{
        fd::AsFd,
        unix::fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

mod trash;
use trash::{TRASH, destroy, expire_item, expire_leftover, remove_tree};

/// Names of the host's own objects, followed by an ID. The leading dot keeps
/// them out of every listing and out of reach of a client path.
const NEW: &str = ".harw-new-";
const GONE: &str = ".harw-gone-";
/// How long a second request waits for the same change.
const TURN: Duration = Duration::from_secs(10);

/// IDs of the running changes. Static, because two publishers may use one store.
static RUNNING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static ENDED: Condvar = Condvar::new();
/// Held from the last checks until the move is recorded, so of two devices with
/// the same file the second one sees the change of the first.
static COMMIT: Mutex<()> = Mutex::new(());

type Result<T> = std::result::Result<T, HostRefusal>;

fn unavailable<T>(_: T) -> HostRefusal {
    HostRefusal::Unavailable
}
/// The answer for every client path that cannot be opened, whatever the reason.
fn changed<T>(_: T) -> HostRefusal {
    HostRefusal::Changed
}
/// Why a step that writes was not possible.
pub(crate) fn write_error(error: &io::Error) -> HostRefusal {
    let Some(errno) = Errno::from_io_error(error) else {
        // A folder that everybody may write to is refused without an errno.
        return if error.kind() == io::ErrorKind::PermissionDenied {
            HostRefusal::Unsupported
        } else {
            HostRefusal::Unavailable
        };
    };
    match errno {
        Errno::NOSPC | Errno::DQUOT => HostRefusal::NoSpace,
        Errno::FBIG => HostRefusal::TooLarge,
        Errno::EXIST | Errno::NOTEMPTY => HostRefusal::Exists,
        Errno::NOENT | Errno::NOTDIR | Errno::LOOP => HostRefusal::Changed,
        Errno::ACCESS | Errno::PERM | Errno::ROFS => HostRefusal::NotWritable,
        Errno::XDEV | Errno::BUSY | Errno::INVAL | Errno::NAMETOOLONG => HostRefusal::Unsupported,
        _ => HostRefusal::Unavailable,
    }
}
/// The path no longer leads to a folder.
fn missing(error: &io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::NOENT | Errno::NOTDIR | Errno::LOOP)
    )
}
/// The values behind both locks are valid after every single step.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The right to work on one change ID in this process.
struct Turn(String);
impl Turn {
    fn take(change_id: &str, wait: Duration) -> Result<Self> {
        let (mut running, waited) = ENDED
            .wait_timeout_while(lock(&RUNNING), wait, |running| running.contains(change_id))
            .unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() {
            return Err(HostRefusal::Busy);
        }
        running.insert(change_id.to_owned());
        Ok(Self(change_id.to_owned()))
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        lock(&RUNNING).remove(&self.0);
        ENDED.notify_all();
    }
}

fn identity_of(file: &File) -> io::Result<FileIdentity> {
    let stat = fstat(file)?;
    Ok(FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}
/// `None` for a free name. A link is looked at itself.
fn identity_at(folder: &File, name: &OsStr) -> io::Result<Option<FileIdentity>> {
    match statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(FileIdentity {
            device: stat.st_dev,
            inode: stat.st_ino,
        })),
        Err(Errno::NOENT) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}
fn content_digest(file: &File) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    loop {
        match file.read_at(&mut buffer, offset) {
            Ok(0) => return Ok(hasher.finalize()),
            Ok(count) => {
                hasher.update(&buffer[..count]);
                offset += count as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
/// One byte more than `limit` at most, so that a longer file is noticed.
fn read_limited(file: &File, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}
fn leaf(path: &Path) -> Result<&OsStr> {
    path.file_name().ok_or(HostRefusal::Unsupported)
}
fn vacant(folder: &File, name: &OsStr) -> Result<()> {
    match identity_at(folder, name).map_err(|error| write_error(&error))? {
        Some(_) => Err(HostRefusal::Exists),
        None => Ok(()),
    }
}
fn renamed(path: &str, name: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{name}"),
        None => name.to_owned(),
    }
}
/// Over the complete request, so the same ID with other content is a conflict.
fn request_digest(change: &Change) -> Result<[u8; 32]> {
    let mut request = HostRequest::Change(change.clone())
        .encode()
        .map_err(|_| HostRefusal::Unsupported)?;
    let digest = blake3::hash(&request).into();
    // The encoded request holds the text, so it is wiped (best effort).
    // `black_box` keeps the optimizer from dropping writes that nobody reads.
    request.fill(0);
    let _ = std::hint::black_box(request.as_slice());
    Ok(digest)
}
/// Audit words. They never contain anything from the client.
fn action(op: &ChangeOp) -> &'static str {
    match op {
        ChangeOp::CreateFile { .. } => "create",
        ChangeOp::CreateFolder => "create-folder",
        ChangeOp::EditText(_) => "edit",
        ChangeOp::Rename { .. } => "rename",
        ChangeOp::Move { .. } => "move",
        ChangeOp::Delete {
            permanent: false, ..
        } => "delete",
        ChangeOp::Delete {
            permanent: true, ..
        } => "delete-permanently",
        ChangeOp::Restore { .. } => "restore",
        ChangeOp::Purge { .. } => "purge",
        ChangeOp::EmptyTrash { .. } => "empty-trash",
    }
}
fn empty_result(change_id: &str) -> ChangeResult {
    ChangeResult {
        change_id: change_id.to_owned(),
        origin: None,
        revision: None,
        digest: None,
        trash_id: None,
    }
}
/// The text that the file holds after the change, if the request alone tells.
fn complete_text(op: &ChangeOp) -> Option<&str> {
    match op {
        ChangeOp::CreateFile { text } | ChangeOp::EditText(TextChange::Full { text }) => Some(text),
        _ => None,
    }
}
fn open_root(account: &Account, prefix: &Path, identity: &str) -> Result<File> {
    let root = account.open_root(prefix).map_err(changed)?;
    if root_identity(&root).map_err(changed)? != identity {
        return Err(HostRefusal::Changed);
    }
    Ok(root)
}

/// What the changes of one publisher work on.
pub(crate) struct ChangeHost<'a> {
    pub policy: &'a Policy,
    pub account: &'a Account,
    /// Only with a filesystem export.
    pub filesystem: Option<&'a Account>,
    /// Asked once more directly before a change is made.
    pub enrolled: Option<&'a crate::host_session::OwnerCheck>,
}
impl<'a> ChangeHost<'a> {
    fn account_of(&self, root: &Path) -> Option<&'a Account> {
        if root == Path::new("/") {
            self.filesystem
        } else {
            Some(self.account)
        }
    }
}

/// Audit word of a received file.
const UPLOAD: &str = "upload";

/// Where the requested content of a change is known from.
#[derive(Clone, Copy)]
enum Content {
    /// The request holds it, if it is complete.
    Request,
    /// BLAKE3 of the uploaded file, if the device has stated it.
    Upload(Option<[u8; 32]>),
}
/// One request as the journal and the audit know it.
#[derive(Clone, Copy)]
struct Request<'a> {
    change: &'a Change,
    action: &'static str,
    digest: [u8; 32],
    content: Content,
}
/// A received file as a change. `change.op` is only a stand-in: an upload moves
/// a finished file like `CreateFile`, also over an existing one, and its content
/// comes from the parts. Never passed to `apply_change`.
pub(crate) struct Incoming {
    pub change: Change,
    /// Over the complete request of the upload.
    pub digest: [u8; 32],
}
impl Incoming {
    fn request(&self, content: Option<[u8; 32]>) -> Request<'_> {
        Request {
            change: &self.change,
            action: UPLOAD,
            digest: self.digest,
            content: Content::Upload(content),
        }
    }
}

/// Carries out `change` once. The same request with the same ID returns the
/// stored result. `owner` reads the current Owner role of the device and is
/// asked again for every decision.
pub(crate) fn apply_change(
    host: &ChangeHost<'_>,
    device: &Recipient,
    owner: &dyn Fn() -> bool,
    change: &Change,
) -> Result<ChangeResult> {
    if !change.is_valid() {
        return Err(HostRefusal::Unsupported);
    }
    let request = Request {
        change,
        action: action(&change.op),
        digest: request_digest(change)?,
        content: Content::Request,
    };
    run_once(host, device, owner, &request, |run| run.perform(change))
}
/// `perform` runs only if the journal does not know the request, or knows for
/// certain that it changed nothing.
fn run_once(
    host: &ChangeHost<'_>,
    device: &Recipient,
    owner: &dyn Fn() -> bool,
    request: &Request<'_>,
    perform: impl FnOnce(&Run<'_>) -> Result<ChangeResult>,
) -> Result<ChangeResult> {
    let Request {
        change,
        action,
        digest,
        ..
    } = *request;
    let _turn = Turn::take(&change.change_id, TURN)?;
    let started = match host
        .policy
        .lookup_change(device, &change.change_id, &digest)?
    {
        Some(ChangeState::Done(result)) => return Ok(result),
        Some(ChangeState::Started { temporary }) => Some(temporary),
        None => None,
    };
    let attempt = || {
        let run = Run::start(host, device, owner, request)?;
        if let Some(temporary) = started
            && let Some(result) = run.recover(change, temporary)?
        {
            return Ok(result);
        }
        run.may_write()?;
        perform(&run)
    };
    let outcome = attempt();
    // The journal records success and an unknown outcome itself.
    if let Err(refusal) = &outcome
        && !matches!(refusal, HostRefusal::OutcomeUnknown | HostRefusal::Busy)
    {
        host.policy
            .audit(device, action, Some(&change.origin.export), false, 0)
            .map_err(unavailable)?;
    }
    outcome
}

/// The folder of the target, if the upload could be stored there now. Writes
/// nothing and no audit row.
pub(crate) fn upload_folder(
    host: &ChangeHost<'_>,
    device: &Recipient,
    owner: &dyn Fn() -> bool,
    upload: &Incoming,
) -> Result<File> {
    let run = Run::start(host, device, owner, &upload.request(None))?;
    run.may_write()?;
    let folder = run.upload_target(&upload.change)?;
    ensure_not_shared_writable(folder.as_fd()).map_err(|error| write_error(&error))?;
    // Otherwise a large file would arrive for nothing.
    let access = Access::WRITE_OK | Access::EXEC_OK;
    accessat(&folder, ".", access, AtFlags::empty()).map_err(|errno| write_error(&errno.into()))?;
    Ok(folder)
}
/// Writes, checks and publishes the file once. `write` gets the staged hidden
/// file and must verify the whole content before it returns. `content` is the
/// BLAKE3 that the device has stated.
pub(crate) fn store_upload(
    host: &ChangeHost<'_>,
    device: &Recipient,
    owner: &dyn Fn() -> bool,
    upload: &Incoming,
    content: [u8; 32],
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<ChangeResult> {
    let request = upload.request(Some(content));
    run_once(host, device, owner, &request, |run| {
        run.store(&upload.change, content, write)
    })
}
/// Finds out whether the upload was stored. If certainly not, `nothing` runs
/// while no other request can store it. Writes no refusal into the audit.
pub(crate) fn settle_upload(
    host: &ChangeHost<'_>,
    device: &Recipient,
    owner: &dyn Fn() -> bool,
    upload: &Incoming,
    nothing: impl FnOnce() -> Result<()>,
) -> Result<Option<ChangeResult>> {
    let change = &upload.change;
    let _turn = Turn::take(&change.change_id, TURN)?;
    match host
        .policy
        .lookup_change(device, &change.change_id, &upload.digest)?
    {
        Some(ChangeState::Done(result)) => return Ok(Some(result)),
        Some(ChangeState::Started { temporary }) => {
            let run = Run::start(host, device, owner, &upload.request(None))?;
            if let Some(result) = run.recover(change, temporary)? {
                return Ok(Some(result));
            }
        }
        None => {}
    }
    nothing()?;
    Ok(None)
}

/// Empties the trash after its time and removes what an interrupted change left
/// behind. `remove_upload` deletes the parts of one transfer and answers
/// whether they are gone.
pub(crate) fn clean_up(
    host: &ChangeHost<'_>,
    mut remove_upload: impl FnMut(&str) -> bool,
) -> io::Result<()> {
    let roots: HashMap<String, PathBuf> = host.policy.export_roots()?.into_iter().collect();
    // Nothing is removed for an export whose files are out of reach.
    let account = |export: &str| host.account_of(roots.get(export)?);
    host.policy.expire(|expired| match expired {
        Expired::Trash(item) => account(&item.entry.origin.export)
            .is_some_and(|account| expire_item(host.policy, account, item)),
        Expired::Leftover { export, place } => {
            account(export).is_some_and(|account| expire_leftover(host.policy, account, place))
        }
        Expired::Upload(transfer) => remove_upload(transfer),
    })
}

/// Which folder a [`Place`] is in, to open it again.
enum Source {
    /// The folder that holds this path of the export.
    Export(PathBuf),
    /// A folder of the host's own trash, relative to the account's home.
    Trash(PathBuf),
}
/// One name in an open folder.
struct Place {
    folder: File,
    name: OsString,
    source: Source,
}
impl Place {
    fn holds(&self, object: FileIdentity) -> io::Result<bool> {
        Ok(identity_at(&self.folder, &self.name)? == Some(object))
    }
}
/// The state the device made its change for.
struct Known {
    path: PathBuf,
    identity: FileIdentity,
    revision: String,
    /// Content from which an edit was computed.
    content: Option<blake3::Hash>,
}
struct Found {
    object: File,
    metadata: Metadata,
    known: Known,
    place: Place,
}
/// What the device is told after the move.
enum Report {
    Stored { path: String, content: [u8; 32] },
    Moved { path: String },
    Trashed,
    Gone,
}
/// The one move that makes a change visible.
struct Step {
    object: File,
    from: Place,
    to: Place,
    known: Option<Known>,
    /// Only for an edit or upload: the target exists and is `known`.
    replace: bool,
    report: Report,
}
impl Step {
    fn rename(&self) -> io::Result<()> {
        let (from, to) = (Path::new(&self.from.name), Path::new(&self.to.name));
        if self.replace {
            rename_at(self.to.folder.as_fd(), from, to)
        } else {
            rename_noreplace_at(self.from.folder.as_fd(), from, self.to.folder.as_fd(), to)
        }
    }
    fn refusal(&self, error: &io::Error) -> HostRefusal {
        if matches!(self.to.source, Source::Trash(_))
            && Errno::from_io_error(error) == Some(Errno::XDEV)
        {
            return HostRefusal::NoTrash;
        }
        write_error(error)
    }
    fn sync(&self) -> io::Result<()> {
        self.from.folder.sync_all()?;
        self.to.folder.sync_all()
    }
}
/// Why a commit has no result.
enum NotDone {
    /// Certain: nothing was moved, and the journal does not say otherwise. The
    /// objects of this change may be removed.
    Nothing(HostRefusal),
    /// The journal still holds the change. Its objects must stay, because their
    /// place decides about the outcome.
    Open(HostRefusal),
}
struct Done {
    result: ChangeResult,
    /// `false`: only the last journal write failed. A repeat finds the result
    /// by the place of the object, which therefore must stay.
    recorded: bool,
}
/// A free hidden name beside the target of a file or folder.
struct Staging {
    from: Place,
    to: Place,
    leftover: PathBuf,
}

/// One change with everything that was looked up for it.
struct Run<'a> {
    host: &'a ChangeHost<'a>,
    device: &'a Recipient,
    owner: &'a dyn Fn() -> bool,
    change_id: &'a str,
    action: &'static str,
    digest: [u8; 32],
    content: Content,
    /// Start of `digest`. It names the hidden objects of this change, so they
    /// are found again after a crash.
    tag: String,
    export: Export,
    account: &'a Account,
    /// The export's folder, relative to the account's home.
    prefix: PathBuf,
    root: File,
}
impl<'a> Run<'a> {
    fn start(
        host: &'a ChangeHost<'a>,
        device: &'a Recipient,
        owner: &'a dyn Fn() -> bool,
        request: &Request<'a>,
    ) -> Result<Self> {
        let Request {
            change,
            action,
            digest,
            content,
        } = *request;
        let export = host
            .policy
            .authorized(device, &change.origin.export)
            .map_err(unavailable)?
            .ok_or(HostRefusal::NotShared)?;
        let account = host
            .account_of(&export.relative)
            .ok_or(HostRefusal::NotShared)?;
        let prefix = if export.relative == Path::new("/") {
            PathBuf::new()
        } else {
            export.relative.clone()
        };
        let root = open_root(account, &prefix, &export.identity)?;
        Ok(Self {
            host,
            device,
            owner,
            change_id: &change.change_id,
            action,
            digest,
            content,
            tag: hex::encode(&digest[..16]),
            export,
            account,
            prefix,
            root,
        })
    }
    fn may_write(&self) -> Result<()> {
        let policy = self.host.policy;
        match policy.may_write(self.device, (self.owner)(), &self.export.id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(HostRefusal::NotWritable),
            Err(error) => Err(unavailable(error)),
        }
    }
    fn perform(&self, change: &Change) -> Result<ChangeResult> {
        let path = change.origin.path.as_str();
        match &change.op {
            ChangeOp::CreateFile { text } => {
                self.may_name(path, false)?;
                let content = blake3::hash(text.as_bytes()).into();
                self.put_file(path, None, content, |file| file.write_all(text.as_bytes()))
            }
            ChangeOp::CreateFolder => self.create_folder(path),
            ChangeOp::EditText(text) => self.edit(change, text),
            ChangeOp::Rename { name } => self.relocate(change, renamed(path, name)),
            ChangeOp::Move { to } => self.relocate(change, to.clone()),
            ChangeOp::Delete {
                permanent,
                include_hidden,
            } => self.delete(change, *permanent, *include_hidden),
            ChangeOp::Restore { trash_id } => self.restore(change, trash_id),
            ChangeOp::Purge { trash_id } => self.purge(change, trash_id),
            ChangeOp::EmptyTrash { trash_id, count } => self.empty_trash(change, trash_id, *count),
        }
    }

    fn may_name(&self, path: &str, folder: bool) -> Result<()> {
        if self.account.may_name(&self.prefix.join(path), folder) {
            Ok(())
        } else {
            Err(HostRefusal::Unsupported)
        }
    }
    fn hidden_name(&self, mark: &str) -> OsString {
        format!("{mark}{}", self.tag).into()
    }
    /// The hidden object beside `path`, as `Policy::note_leftover` wants it.
    fn leftover(&self, mark: &str, path: &Path) -> PathBuf {
        self.prefix
            .join(path)
            .with_file_name(self.hidden_name(mark))
    }
    fn open_source(&self, root: &File, source: &Source) -> io::Result<File> {
        match source {
            Source::Export(path) => self.account.open_parent(root, path),
            Source::Trash(path) => raw_directory(self.account.base(), path),
        }
    }
    /// A new name for a file or folder. Its folder must exist.
    fn target(&self, path: &str) -> Result<Place> {
        let path = Path::new(path);
        let source = Source::Export(path.to_owned());
        let place = Place {
            folder: self.open_source(&self.root, &source).map_err(changed)?,
            name: leaf(path)?.to_owned(),
            source,
        };
        vacant(&place.folder, &place.name)?;
        Ok(place)
    }
    /// The file or folder that the change names, in the expected state.
    fn find(&self, change: &Change) -> Result<Found> {
        let Expected::Revision {
            revision: expected,
            digest,
        } = &change.expected
        else {
            return Err(HostRefusal::Unsupported);
        };
        let path = Path::new(&change.origin.path);
        if !self.account.allowed(&self.prefix.join(path)) {
            return Err(HostRefusal::Changed);
        }
        let folder = self
            .account
            .open_parent(&self.root, path)
            .map_err(changed)?;
        let object = self.account.open_entry(&self.root, path).map_err(changed)?;
        let metadata = object.metadata().map_err(changed)?;
        if revision(&metadata) != *expected {
            return Err(HostRefusal::Changed);
        }
        // The revision covers only metadata.
        if let Some(digest) = digest
            && (!metadata.is_file() || content_digest(&object).map_err(changed)? != *digest)
        {
            return Err(HostRefusal::Changed);
        }
        Ok(Found {
            known: Known {
                path: path.to_owned(),
                identity: identity_of(&object).map_err(changed)?,
                revision: expected.clone(),
                content: None,
            },
            place: Place {
                folder,
                name: leaf(path)?.to_owned(),
                source: Source::Export(path.to_owned()),
            },
            object,
            metadata,
        })
    }

    fn create_folder(&self, path: &str) -> Result<ChangeResult> {
        self.may_name(path, true)?;
        let staging = self.staging(path, false)?;
        let folder = &staging.from.folder;
        let name = Path::new(&staging.from.name);
        let made = mkdir_at(folder.as_fd(), name, 0o777).and_then(|new| {
            if !new {
                return Err(io::Error::other("the hidden name is in use"));
            }
            let object = raw_directory(folder, name)?;
            object.sync_all()?;
            Ok(object)
        });
        match made {
            Ok(object) => {
                let report = Report::Moved { path: path.into() };
                self.publish(staging, object, None, report)
            }
            Err(error) => {
                self.discard(&staging);
                Err(write_error(&error))
            }
        }
    }
    fn edit(&self, change: &Change, text: &TextChange) -> Result<ChangeResult> {
        let Found {
            object,
            metadata,
            mut known,
            ..
        } = self.find(change)?;
        if !metadata.is_file() {
            return Err(HostRefusal::Unsupported);
        }
        let current = read_limited(&object, MAX_TEXT_FILE).map_err(changed)?;
        if current.len() > MAX_TEXT_FILE {
            return Err(HostRefusal::TooLarge);
        }
        if revision(&object.metadata().map_err(changed)?) != known.revision {
            return Err(HostRefusal::Changed);
        }
        known.content = Some(blake3::hash(&current));
        let new = apply_text_change(&current, text)?;
        let content = blake3::hash(&new).into();
        let path = change.origin.path.as_str();
        self.put_file(path, Some((&object, known)), content, |file| {
            file.write_all(&new)
        })
    }
    /// The folder that an upload goes to. Never creates one.
    fn upload_target(&self, change: &Change) -> Result<File> {
        if change.expected == Expected::Absent {
            self.may_name(&change.origin.path, false)?;
            return Ok(self.target(&change.origin.path)?.folder);
        }
        // Reading a large file here would take longer than the device waits.
        // `store` compares the digest.
        let mut change = change.clone();
        if let Expected::Revision { digest, .. } = &mut change.expected {
            *digest = None;
        }
        let found = self.find(&change)?;
        if !found.metadata.is_file() {
            return Err(HostRefusal::Unsupported);
        }
        Ok(found.place.folder)
    }
    /// See [`store_upload`].
    fn store(
        &self,
        change: &Change,
        content: [u8; 32],
        write: impl FnOnce(&mut File) -> Result<()>,
    ) -> Result<ChangeResult> {
        let path = change.origin.path.as_str();
        let (replaced, known) = match &change.expected {
            Expected::Absent => {
                self.may_name(path, false)?;
                (None, None)
            }
            Expected::Revision { digest, .. } => {
                let Found {
                    object,
                    metadata,
                    mut known,
                    ..
                } = self.find(change)?;
                if !metadata.is_file() {
                    return Err(HostRefusal::Unsupported);
                }
                // A commit reads known content twice while every other change
                // waits, so for a large file only its revision is compared
                // again there.
                if metadata.len() <= MAX_TEXT_FILE as u64 {
                    known.content = digest.map(blake3::Hash::from);
                }
                (Some(object), Some(known))
            }
        };
        let mut refused = None;
        let stored = self.put_file(path, replaced.as_ref().zip(known), content, |file| {
            write(file).map_err(|refusal| {
                refused = Some(refusal);
                io::Error::other("the upload was refused")
            })
        });
        stored.map_err(|refusal| refused.unwrap_or(refusal))
    }
    /// Rename and move, always within the same export.
    fn relocate(&self, change: &Change, to: String) -> Result<ChangeResult> {
        let found = self.find(change)?;
        let folder = found.metadata.is_dir();
        self.may_name(&to, folder)?;
        if folder {
            if Path::new(&to).starts_with(&change.origin.path) {
                return Err(if to == change.origin.path {
                    HostRefusal::Exists
                } else {
                    HostRefusal::Unsupported
                });
            }
            self.refuse_private(&found.object, &self.prefix.join(&change.origin.path))?;
        }
        let step = Step {
            object: found.object,
            from: found.place,
            to: self.target(&to)?,
            known: Some(found.known),
            replace: false,
            report: Report::Moved { path: to },
        };
        self.carry_out(change, &step, || {})
    }

    /// Notes the hidden object before it exists and clears its name.
    fn staging(&self, path: &str, replace: bool) -> Result<Staging> {
        let to = if replace {
            let path = Path::new(path);
            Place {
                folder: self
                    .account
                    .open_parent(&self.root, path)
                    .map_err(changed)?,
                name: leaf(path)?.to_owned(),
                source: Source::Export(path.to_owned()),
            }
        } else {
            self.target(path)?
        };
        ensure_not_shared_writable(to.folder.as_fd()).map_err(|error| write_error(&error))?;
        let staging = Staging {
            from: Place {
                folder: to.folder.try_clone().map_err(unavailable)?,
                name: self.hidden_name(NEW),
                source: Source::Export(path.into()),
            },
            to,
            leftover: self.leftover(NEW, Path::new(path)),
        };
        self.host
            .policy
            .note_leftover(&self.export.id, &staging.leftover)?;
        // The journal says that an older object of this change was never moved.
        remove_tree(&staging.from.folder, &staging.from.name)
            .map_err(|error| write_error(&error))?;
        Ok(staging)
    }
    fn discard(&self, staging: &Staging) {
        let from = &staging.from;
        destroy(
            self.host.policy,
            &self.export.id,
            &from.folder,
            &from.name,
            &staging.leftover,
        );
    }
    /// Writes a whole file beside `path` and moves it there in one step.
    /// `replaced` is the open file that an edit or upload replaces, `content`
    /// the BLAKE3 of what `write` writes.
    fn put_file(
        &self,
        path: &str,
        replaced: Option<(&File, Known)>,
        content: [u8; 32],
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> Result<ChangeResult> {
        let staging = self.staging(path, replaced.is_some())?;
        let (like, known) = replaced.unzip();
        let folder = staging.from.folder.as_fd();
        match stage_file_at(folder, &staging.from.name, like, write) {
            Ok(object) => {
                let path = path.into();
                self.publish(staging, object, known, Report::Stored { path, content })
            }
            Err(error) => {
                self.discard(&staging);
                Err(match error {
                    StageError::Attributes => HostRefusal::CannotKeepAttributes,
                    StageError::Io(error) => write_error(&error),
                })
            }
        }
    }
    /// `known` is the file that the staged object replaces.
    fn publish(
        &self,
        staging: Staging,
        object: File,
        known: Option<Known>,
        report: Report,
    ) -> Result<ChangeResult> {
        let Staging { from, to, leftover } = staging;
        let step = Step {
            object,
            from,
            to,
            replace: known.is_some(),
            known,
            report,
        };
        match self.commit(&step) {
            Ok(done) => {
                self.forget(&leftover);
                Ok(done.result)
            }
            Err(NotDone::Nothing(refusal)) => {
                destroy(
                    self.host.policy,
                    &self.export.id,
                    &step.from.folder,
                    &step.from.name,
                    &leftover,
                );
                Err(refusal)
            }
            Err(NotDone::Open(refusal)) => Err(refusal),
        }
    }
    /// A row that cannot be deleted only makes `clean_up` look once more.
    fn forget(&self, leftover: &Path) {
        let _ = self.host.policy.forget_leftover(&self.export.id, leftover);
    }
    /// Commits a move of an existing object. `undo` runs only if nothing moved.
    fn carry_out(&self, change: &Change, step: &Step, undo: impl FnOnce()) -> Result<ChangeResult> {
        match self.commit(step) {
            Ok(done) => {
                self.settle(change, &step.to, done.recorded);
                Ok(done.result)
            }
            Err(NotDone::Nothing(refusal)) => {
                undo();
                Err(refusal)
            }
            Err(NotDone::Open(refusal)) => Err(refusal),
        }
    }

    /// Removes the entry `newest` and every older one of the export for good,
    /// if these are still exactly the `count` entries that the person saw.
    fn empty_trash(&self, change: &Change, newest: &str, count: u64) -> Result<ChangeResult> {
        let Expected::Revision {
            revision: expected,
            digest: None,
        } = &change.expected
        else {
            return Err(HostRefusal::Unsupported);
        };
        let policy = self.host.policy;
        let mut items: Vec<TrashItem> = Vec::new();
        let mut after = None;
        loop {
            let (page, next) = policy.list_trash(
                self.device,
                (self.owner)(),
                &self.export.id,
                after.as_deref(),
            )?;
            for item in page {
                let entry = &item.entry;
                if items.is_empty() {
                    if entry.trash_id != newest {
                        continue;
                    }
                    // As with `purge`, the recorded revision counts.
                    if entry.origin != change.origin || entry.revision != *expected {
                        return Err(HostRefusal::Changed);
                    }
                }
                items.push(item);
            }
            if next.is_none() {
                break;
            }
            after = next;
        }
        if items.is_empty() || u64::try_from(items.len()) != Ok(count) {
            return Err(HostRefusal::Changed);
        }
        self.still_writable()?;
        let entry = ChangeEntry {
            change_id: self.change_id,
            export: &self.export.id,
            action: self.action,
            digest: &self.digest,
            // There is no single object whose place could tell the outcome.
            temporary: None,
        };
        match policy.begin_change(self.device, (self.owner)(), &entry)? {
            None => {}
            // Another process works on this change.
            Some(_) => return Err(HostRefusal::Busy),
        }
        let mut removed = false;
        for item in &items {
            if let Err(refusal) = self.remove_item(item, &mut removed) {
                if removed {
                    return Err(self.give_up());
                }
                // If this is not stored, a repeat has an unknown outcome.
                let _ =
                    policy.finish_change(self.device, self.change_id, ChangeOutcome::NotCommitted);
                return Err(refusal);
            }
        }
        let result = empty_result(self.change_id);
        let outcome = ChangeOutcome::Done {
            result: result.clone(),
            bytes: 0,
        };
        policy
            .finish_change(self.device, self.change_id, outcome)
            .map_err(unavailable)?;
        Ok(result)
    }
    /// `removed` is set as soon as the item has left its place, also if a later
    /// step fails.
    fn remove_item(&self, item: &TrashItem, removed: &mut bool) -> Result<()> {
        self.still_writable()?;
        // Takes `COMMIT` itself.
        if !expire_item(self.host.policy, self.account, item) {
            return Err(HostRefusal::Unavailable);
        }
        *removed = true;
        self.host
            .policy
            .take_trash(self.device, (self.owner)(), &item.entry.trash_id)?
            .map(|_| ())
            .ok_or(HostRefusal::Changed)
    }

    /// Whether the device still has the grant that the change started with.
    fn still_shared(&self) -> Result<()> {
        if self.host.enrolled.is_some_and(|enrolled| !enrolled()) {
            return Err(HostRefusal::Revoked);
        }
        let export = self
            .host
            .policy
            .authorized(self.device, &self.export.id)
            .map_err(unavailable)?
            .ok_or(HostRefusal::Revoked)?;
        // Any grant of this export was changed. Nothing is lost by that.
        if export.generation != self.export.generation {
            return Err(HostRefusal::Reload);
        }
        Ok(())
    }
    fn still_writable(&self) -> Result<()> {
        self.still_shared()?;
        self.may_write()
    }
    /// Whether everything is still as it was when the step was prepared.
    fn unchanged(&self, step: &Step, object: FileIdentity) -> Result<()> {
        self.still_shared()?;
        let root = open_root(self.account, &self.prefix, &self.export.identity)?;
        for place in [&step.from, &step.to] {
            let folder = self.open_source(&root, &place.source).map_err(changed)?;
            if identity_of(&folder).map_err(changed)?
                != identity_of(&place.folder).map_err(changed)?
            {
                return Err(HostRefusal::Changed);
            }
        }
        if !step.from.holds(object).map_err(changed)? {
            return Err(HostRefusal::Changed);
        }
        let Some(known) = &step.known else {
            return Ok(());
        };
        let current = self
            .account
            .open_entry(&root, &known.path)
            .map_err(changed)?;
        if identity_of(&current).map_err(changed)? != known.identity
            || revision(&current.metadata().map_err(changed)?) != known.revision
        {
            return Err(HostRefusal::Changed);
        }
        if let Some(content) = known.content
            && content_digest(&current).map_err(changed)? != content
        {
            return Err(HostRefusal::Changed);
        }
        Ok(())
    }
    /// The only place where a change becomes visible.
    fn commit(&self, step: &Step) -> std::result::Result<Done, NotDone> {
        let policy = self.host.policy;
        let nothing = |error: io::Error| NotDone::Nothing(write_error(&error));
        let object = identity_of(&step.object).map_err(nothing)?;
        let before = step.object.metadata().map_err(nothing)?;
        for place in [&step.from, &step.to] {
            ensure_not_shared_writable(place.folder.as_fd()).map_err(nothing)?;
        }
        let _commit = lock(&COMMIT);
        self.unchanged(step, object).map_err(NotDone::Nothing)?;
        let entry = ChangeEntry {
            change_id: self.change_id,
            export: &self.export.id,
            action: self.action,
            digest: &self.digest,
            temporary: Some(object),
        };
        match policy.begin_change(self.device, (self.owner)(), &entry) {
            Ok(None) => {}
            // Another process works on this change.
            Ok(Some(_)) => return Err(NotDone::Open(HostRefusal::Busy)),
            // The entry may have been written all the same.
            Err(HostRefusal::Unavailable) => {
                return Err(NotDone::Open(HostRefusal::Unavailable));
            }
            Err(refusal) => return Err(NotDone::Nothing(refusal)),
        }
        // Writing the journal took time.
        let refused = match self.unchanged(step, object) {
            Err(refusal) => Some(refusal),
            Ok(()) => match step.rename() {
                Ok(()) => None,
                Err(error) if matches!(step.from.holds(object), Ok(true)) => {
                    Some(step.refusal(&error))
                }
                Err(_) => return Err(NotDone::Open(self.give_up())),
            },
        };
        if let Some(refusal) = refused {
            // The staged object may go only after the journal has ended. In the
            // other order a crash would turn this certain result into an
            // unknown one.
            let ended =
                policy.finish_change(self.device, self.change_id, ChangeOutcome::NotCommitted);
            return Err(match ended {
                Ok(()) => NotDone::Nothing(refusal),
                Err(_) => NotDone::Open(refusal),
            });
        }
        if step.sync().is_err() {
            return Err(NotDone::Open(self.give_up()));
        }
        let result = self.result(step, &before);
        let outcome = ChangeOutcome::Done {
            result: result.clone(),
            bytes: match step.report {
                Report::Stored { .. } => before.len(),
                _ => 0,
            },
        };
        let recorded = policy
            .finish_change(self.device, self.change_id, outcome)
            .is_ok();
        Ok(Done { result, recorded })
    }
    /// Ends the change for good. It is never run again.
    fn give_up(&self) -> HostRefusal {
        match self
            .host
            .policy
            .finish_change(self.device, self.change_id, ChangeOutcome::Unknown)
        {
            Ok(()) => HostRefusal::OutcomeUnknown,
            Err(_) => HostRefusal::Unavailable,
        }
    }
    fn result(&self, step: &Step, before: &Metadata) -> ChangeResult {
        let mut result = empty_result(self.change_id);
        let (path, content) = match &step.report {
            Report::Stored { path, content } => (path, Some(*content)),
            Report::Moved { path } => (path, None),
            Report::Trashed => {
                result.trash_id = Some(self.tag.clone());
                return result;
            }
            Report::Gone => return result,
        };
        result.origin = Some(self.origin(path.clone()));
        // The move changed the ctime and with it the revision. Another length or
        // mtime means that somebody has already written: that state must not
        // become the base of the device's next edit.
        if let Ok(after) = step.object.metadata()
            && (after.len(), after.mtime(), after.mtime_nsec())
                == (before.len(), before.mtime(), before.mtime_nsec())
        {
            result.revision = Some(revision(&after));
            result.digest = content;
        }
        result
    }
    fn origin(&self, path: String) -> FileOrigin {
        FileOrigin {
            export: self.export.id.clone(),
            path,
        }
    }
    /// What follows a commit. If a step fails, `clean_up` does it later.
    fn settle(&self, change: &Change, to: &Place, recorded: bool) {
        let path = Path::new(&change.origin.path);
        match &change.op {
            ChangeOp::CreateFile { .. } | ChangeOp::CreateFolder | ChangeOp::EditText(_) => {
                self.forget(&self.leftover(NEW, path));
            }
            ChangeOp::Rename { .. }
            | ChangeOp::Move { .. }
            | ChangeOp::Delete {
                permanent: false, ..
            }
            | ChangeOp::EmptyTrash { .. } => {}
            ChangeOp::Delete {
                permanent: true, ..
            } => {
                if recorded {
                    self.destroy_gone(to, &self.leftover(GONE, path));
                }
            }
            ChangeOp::Restore { trash_id } => self.empty_trash_place(trash_id),
            ChangeOp::Purge { trash_id } => {
                self.empty_trash_place(trash_id);
                if recorded {
                    self.destroy_gone(to, &Path::new(TRASH).join(&to.name));
                }
            }
        }
    }
    fn destroy_gone(&self, gone: &Place, leftover: &Path) {
        destroy(
            self.host.policy,
            &self.export.id,
            &gone.folder,
            &gone.name,
            leftover,
        );
    }

    /// Finds out how a change ended that was started before. `None`: certainly
    /// nothing happened and it may run now.
    fn recover(
        &self,
        change: &Change,
        temporary: Option<FileIdentity>,
    ) -> Result<Option<ChangeResult>> {
        let policy = self.host.policy;
        let Some(object) = temporary else {
            return Err(self.give_up());
        };
        let (from, to) = self.places(change, object)?;
        if let Some(to) = to
            && to.holds(object).map_err(unavailable)?
        {
            for place in from.iter().chain([&to]) {
                place.folder.sync_all().map_err(unavailable)?;
            }
            let (result, bytes) = self.recovered(change, object);
            let outcome = ChangeOutcome::Done {
                result: result.clone(),
                bytes,
            };
            policy
                .finish_change(self.device, self.change_id, outcome)
                .map_err(unavailable)?;
            self.settle(change, &to, true);
            return Ok(Some(result));
        }
        let Some(from) = from else {
            return Err(self.give_up());
        };
        if !from.holds(object).map_err(unavailable)? {
            return Err(self.give_up());
        }
        policy
            .finish_change(self.device, self.change_id, ChangeOutcome::NotCommitted)
            .map_err(unavailable)?;
        match &change.op {
            ChangeOp::CreateFile { .. } | ChangeOp::CreateFolder | ChangeOp::EditText(_) => {
                let leftover = self.leftover(NEW, Path::new(&change.origin.path));
                self.destroy_gone(&from, &leftover);
            }
            ChangeOp::Delete {
                permanent: false, ..
            } => {
                let _ = self.discard_trash();
            }
            _ => {}
        }
        Ok(None)
    }
    /// Where the object of a change was and where it goes. `None`: that folder
    /// no longer exists, so the object is not there.
    fn places(
        &self,
        change: &Change,
        object: FileIdentity,
    ) -> Result<(Option<Place>, Option<Place>)> {
        let path = Path::new(&change.origin.path);
        let entry = |path: &Path| self.place(Source::Export(path.to_owned()), leaf(path)?);
        let beside = |mark| self.place(Source::Export(path.to_owned()), &self.hidden_name(mark));
        let trash = |name: &OsStr| self.place(Source::Trash(TRASH.into()), name);
        let item =
            |id: &str, name: &OsStr| self.place(Source::Trash(Path::new(TRASH).join(id)), name);
        Ok(match &change.op {
            ChangeOp::CreateFile { .. } | ChangeOp::CreateFolder | ChangeOp::EditText(_) => {
                (beside(NEW)?, entry(path)?)
            }
            ChangeOp::Rename { name } => (
                entry(path)?,
                entry(Path::new(&renamed(&change.origin.path, name)))?,
            ),
            ChangeOp::Move { to } => (entry(path)?, entry(Path::new(to))?),
            ChangeOp::Delete {
                permanent: false, ..
            } => (entry(path)?, item(&self.tag, leaf(path)?)?),
            ChangeOp::Delete {
                permanent: true, ..
            } => (entry(path)?, beside(GONE)?),
            ChangeOp::Restore { trash_id } => {
                // The row may be gone, so the item is looked for in its folder.
                let mut from = item(trash_id, OsStr::new(""))?;
                if let Some(place) = &mut from {
                    let names = read_dir_names(place.folder.as_fd()).map_err(unavailable)?;
                    for name in names {
                        if identity_at(&place.folder, &name).map_err(unavailable)? == Some(object) {
                            place.name = name;
                            break;
                        }
                    }
                }
                (from.filter(|place| !place.name.is_empty()), entry(path)?)
            }
            ChangeOp::Purge { trash_id } => (
                trash(OsStr::new(trash_id))?,
                trash(&self.hidden_name(GONE))?,
            ),
            ChangeOp::EmptyTrash { .. } => (None, None),
        })
    }
    fn place(&self, source: Source, name: &OsStr) -> Result<Option<Place>> {
        match self.open_source(&self.root, &source) {
            Ok(folder) => Ok(Some(Place {
                folder,
                name: name.to_owned(),
                source,
            })),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(unavailable(error)),
        }
    }
    /// The result of a change that a crash interrupted after its move, and its
    /// length for the audit. Anybody may have written since then. Revision and
    /// digest are therefore given only for content that is certainly the
    /// requested one; otherwise the device has to read again.
    fn recovered(&self, change: &Change, object: FileIdentity) -> (ChangeResult, u64) {
        let mut result = empty_result(self.change_id);
        let path = match &change.op {
            ChangeOp::Delete { permanent, .. } => {
                result.trash_id = (!permanent).then(|| self.tag.clone());
                return (result, 0);
            }
            ChangeOp::Purge { .. } | ChangeOp::EmptyTrash { .. } => return (result, 0),
            ChangeOp::Rename { name } => renamed(&change.origin.path, name),
            ChangeOp::Move { to } => to.clone(),
            ChangeOp::CreateFile { .. }
            | ChangeOp::CreateFolder
            | ChangeOp::EditText(_)
            | ChangeOp::Restore { .. } => change.origin.path.clone(),
        };
        let file = self
            .account
            .open_entry(&self.root, Path::new(&path))
            .ok()
            .filter(|file| identity_of(file).is_ok_and(|identity| identity == object));
        result.origin = Some(self.origin(path));
        let mut bytes = 0;
        if let Some(file) = file
            && matches!(
                change.op,
                ChangeOp::CreateFile { .. } | ChangeOp::EditText(_)
            )
            && let Ok(metadata) = file.metadata()
        {
            bytes = metadata.len();
            let current = revision(&metadata);
            let requested = match self.content {
                Content::Request => complete_text(&change.op)
                    .filter(|text| {
                        read_limited(&file, text.len()).is_ok_and(|read| read == text.as_bytes())
                    })
                    .map(|text| blake3::hash(text.as_bytes())),
                // The text of the stand-in says nothing about an upload.
                Content::Upload(content) => content
                    .map(blake3::Hash::from)
                    .filter(|content| content_digest(&file).is_ok_and(|read| read == *content)),
            };
            if let Some(content) = requested
                && file
                    .metadata()
                    .is_ok_and(|after| revision(&after) == current)
            {
                result.revision = Some(current);
                result.digest = Some(content.into());
            }
        }
        (result, bytes)
    }
}

#[cfg(test)]
mod tests;
