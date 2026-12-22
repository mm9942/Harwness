use crate::{
    boundary::{Account, directory_at, display_name, revision},
    change::ChangeHost,
    host_session::HostState,
    policy::{Export, Policy, Recipient},
};
use harw_protocol::cloud_files::*;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::File,
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::FileExt,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_FILE: u64 = 256 * 1024 * 1024;
const PAGE: usize = 64;
const MAX_VISITS: usize = 4096;
const MAX_REFERENCES: usize = MAX_VISITS + PAGE;
const REFERENCE_TTL: Duration = Duration::from_secs(15 * 60);
const TICKET_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const TICKET_IDLE: Duration = Duration::from_secs(120);

type Result<T> = std::result::Result<T, FilesError>;
fn unavailable<T>(_: T) -> FilesError {
    FilesError::Unavailable
}
fn changed<T>(_: T) -> FilesError {
    FilesError::Changed
}
fn token() -> String {
    Uuid::new_v4().to_string()
}

pub(crate) fn root_identity(file: &File) -> io::Result<String> {
    use rustix::fs::{AtFlags, StatxFlags, statx};
    let flags = StatxFlags::INO | StatxFlags::BTIME;
    let s = statx(file, "", AtFlags::EMPTY_PATH, flags)?;
    if s.stx_mask & flags.bits() != flags.bits() {
        return Err(io::Error::other(
            "filesystem lacks persistent directory identity",
        ));
    }
    Ok(format!(
        "{}:{}:{}:{}:{}",
        s.stx_dev_major, s.stx_dev_minor, s.stx_ino, s.stx_btime.tv_sec, s.stx_btime.tv_nsec
    ))
}

/// Source-local policy and aggregate transfer limits, shared by all connections.
pub struct Publisher {
    pub(crate) policy: Policy,
    account: Account,
    filesystem: Option<Account>,
    roots: Mutex<HashMap<String, (String, Arc<File>)>>,
    active: Mutex<HashMap<String, Instant>>,
    browsing: AtomicUsize,
    pub(crate) owner_only: bool,
    /// Work of sealed sessions, shared by all connections.
    pub(crate) host: HostState,
    #[allow(dead_code)] // Parts of uploads are stored here.
    pub(crate) state: Option<File>,
}
impl Publisher {
    /// Opens an existing owner-initialized store. No shares or storage are created.
    pub fn open(state_dir: &Path, source: &str) -> io::Result<Self> {
        let account = Account::current(state_dir)?;
        root_identity(&account.open_root(Path::new(""))?)?;
        let mut publisher = Self::new(Policy::open(state_dir, source)?, account);
        publisher.state = Some(directory_at(state_dir)?);
        Ok(publisher)
    }
    /// Explicit root publication. The listener must enforce current Owner membership.
    pub fn open_owner_root(state_dir: &Path, source: &str) -> io::Result<Self> {
        let account = Account::owner_root(state_dir)?;
        root_identity(&account.open_root(Path::new(""))?)?;
        let mut publisher = Self::new(Policy::open(state_dir, source)?, account);
        publisher.owner_only = true;
        publisher.state = Some(directory_at(state_dir)?);
        if publisher.policy.has_filesystem_export()? {
            publisher.filesystem = Some(publisher.account.owner_filesystem()?);
        }
        Ok(publisher)
    }
    /// Root publication adds an Owner ceiling to the per-device export grants.
    pub fn allows_role(&self, is_owner: bool) -> bool {
        !self.owner_only || is_owner
    }
    pub(crate) fn new(policy: Policy, account: Account) -> Self {
        Self {
            policy,
            account,
            filesystem: None,
            roots: Mutex::default(),
            active: Mutex::default(),
            browsing: AtomicUsize::new(0),
            owner_only: false,
            host: HostState::default(),
            state: None,
        }
    }
    /// Listener supplies the enrolled device principal and verified key for this connection.
    pub fn session(
        self: &Arc<Self>,
        tenant: &str,
        device: &str,
        fingerprint: [u8; 32],
    ) -> BrowseSession {
        BrowseSession {
            publisher: self.clone(),
            recipient: Recipient {
                tenant: tenant.into(),
                device: device.into(),
                fingerprint,
            },
            occupies_browser_slot: false,
            seen: HashSet::new(),
            refs: HashMap::new(),
            cursors: HashMap::new(),
            tickets: HashMap::new(),
        }
    }
    pub(crate) fn scope<'a>(&'a self, e: &'a Export) -> Result<(&'a Account, &'a Path)> {
        if e.relative == Path::new("/") {
            let account = self.filesystem.as_ref().ok_or(FilesError::NotShared)?;
            Ok((account, Path::new("")))
        } else {
            Ok((&self.account, &e.relative))
        }
    }

    fn root(&self, e: &Export) -> Result<Arc<File>> {
        // Re-resolve the registered location, including all private-path checks.
        // A rename/replacement must not retarget an old grant or a pinned handle.
        let (account, relative) = self.scope(e)?;
        let current = account.open_root(relative).map_err(changed)?;
        if root_identity(&current).map_err(changed)? != e.identity {
            return Err(FilesError::Changed);
        }
        let mut roots = self.roots.lock().map_err(unavailable)?;
        if let Some((identity, pin)) = roots.get(&e.id)
            && identity == &e.identity
        {
            return Ok(pin.clone());
        }
        let pin = Arc::new(current);
        roots.insert(e.id.clone(), (e.identity.clone(), pin.clone()));
        Ok(pin)
    }
    pub(crate) fn object(&self, e: &Export, rel: &Path) -> Result<File> {
        let (account, relative) = self.scope(e)?;
        if !account.allowed(&relative.join(rel)) {
            return Err(FilesError::Changed);
        }
        account
            .open_entry(self.root(e)?.as_ref(), rel)
            .map_err(changed)
    }
    /// Where the export lies on this host. Only for Owner devices. `None` for a
    /// path that cannot be shown as text.
    pub(crate) fn absolute_path(&self, e: &Export) -> Option<String> {
        let (account, relative) = self.scope(e).ok()?;
        let path = if relative.as_os_str().is_empty() {
            account.home.clone()
        } else {
            account.home.join(relative)
        };
        path.to_str()
            .filter(|value| !value.chars().any(char::is_control))
            .map(str::to_owned)
    }
    /// Every permitted entry of one folder in its fixed order. `expected` is
    /// the revision of the folder that the client has seen, if any.
    pub(crate) fn folder(
        &self,
        e: &Export,
        rel: &Path,
        hidden: bool,
        expected: Option<&str>,
    ) -> Result<Folder> {
        let (account, export_relative) = self.scope(e)?;
        let dir = self.object(e, rel)?;
        let metadata = dir.metadata().map_err(changed)?;
        if !metadata.is_dir() {
            return Err(FilesError::Changed);
        }
        let start_revision = revision(&metadata);
        if expected.is_some_and(|expected| expected != start_revision) {
            return Err(FilesError::Changed);
        }
        let mut rows = Vec::new();
        let mut left_out = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        for (i, entry) in rustix::fs::Dir::read_from(&dir)
            .map_err(changed)?
            .enumerate()
        {
            if i >= MAX_VISITS + 2 {
                return Err(FilesError::TooLarge);
            }
            if Instant::now() >= deadline {
                return Err(FilesError::Busy);
            }
            let entry = entry.map_err(changed)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." || (!hidden && bytes.starts_with(b".")) {
                continue;
            }
            let name = OsString::from_vec(bytes.to_vec());
            let child = rel.join(&name);
            if !account.allowed(&export_relative.join(&child)) {
                left_out = true;
                continue;
            }
            let Ok(f) = account.child(&dir, &name) else {
                left_out = true;
                continue;
            };
            let m = f.metadata().map_err(changed)?;
            rows.push(Row {
                name,
                kind: if m.is_dir() {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                size: m.is_file().then_some(m.len()),
                revision: revision(&m),
            });
        }
        if revision(&self.object(e, rel)?.metadata().map_err(changed)?) != start_revision {
            return Err(FilesError::Changed);
        }
        rows.sort_unstable_by(|a, b| {
            (a.kind == EntryKind::File, &a.name).cmp(&(b.kind == EntryKind::File, &b.name))
        });
        let mut h = blake3::Hasher::new();
        h.update(start_revision.as_bytes());
        for row in &rows {
            h.update(&(row.name.len() as u64).to_le_bytes());
            h.update(row.name.as_bytes());
            h.update(row.revision.as_bytes());
        }
        Ok(Folder {
            rows,
            fingerprint: h.finalize(),
            left_out,
        })
    }
    pub(crate) fn change_host(&self) -> ChangeHost<'_> {
        ChangeHost {
            policy: &self.policy,
            account: &self.account,
            filesystem: self.filesystem.as_ref(),
        }
    }
}
#[derive(Clone)]
struct Reference {
    export: String,
    generation: String,
    relative: PathBuf,
    revision: String,
    kind: EntryKind,
    expires: Instant,
}
struct Cursor {
    export: String,
    generation: String,
    directory: Option<String>,
    hidden: bool,
    fingerprint: blake3::Hash,
    offset: usize,
    expires: Instant,
}
struct Ticket {
    entry: Reference,
    size: u64,
    offset: u64,
    hash: Sha256,
    deadline: Instant,
    idle: Instant,
}
pub(crate) struct Row {
    pub name: OsString,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub revision: String,
}
pub(crate) struct Folder {
    pub rows: Vec<Row>,
    /// Over the folder and all rows, so a page never continues another order.
    pub fingerprint: blake3::Hash,
    /// Names were withheld that the client did not ask to hide.
    pub left_out: bool,
}
/// Connection-private selectors and sequential transfer state. No file descriptor is
/// held by an idle ticket, even if its peer never sends a cancellation frame.
pub struct BrowseSession {
    publisher: Arc<Publisher>,
    recipient: Recipient,
    occupies_browser_slot: bool,
    seen: HashSet<String>,
    refs: HashMap<String, Reference>,
    cursors: HashMap<String, Cursor>,
    tickets: HashMap<String, Ticket>,
}
impl Drop for BrowseSession {
    fn drop(&mut self) {
        if self.occupies_browser_slot {
            self.publisher.browsing.fetch_sub(1, Ordering::Relaxed);
        }
        if let Ok(mut active) = self.publisher.active.lock() {
            for id in self.tickets.keys() {
                active.remove(id);
            }
        }
    }
}
impl BrowseSession {
    fn grant(&self, id: &str) -> Result<Export> {
        self.publisher
            .policy
            .authorized(&self.recipient, id)
            .map_err(unavailable)?
            .ok_or(if self.seen.contains(id) {
                FilesError::Revoked
            } else {
                FilesError::NotShared
            })
    }
    fn check_generation(&self, e: &Export) -> Result<()> {
        if self.grant(&e.id)?.generation != e.generation {
            return Err(FilesError::Revoked);
        }
        Ok(())
    }
    fn get_ref(&self, id: &str, e: &Export, kind: EntryKind) -> Result<Reference> {
        let r = self.refs.get(id).ok_or(FilesError::Revoked)?;
        if r.export != e.id
            || r.generation != e.generation
            || r.kind != kind
            || r.expires <= Instant::now()
        {
            return Err(FilesError::Revoked);
        }
        Ok(r.clone())
    }
    fn verified_file(&self, r: &Reference, e: &Export) -> Result<File> {
        if e.generation != r.generation {
            return Err(FilesError::Revoked);
        }
        let f = self.publisher.object(e, &r.relative)?;
        let m = f.metadata().map_err(changed)?;
        if !m.is_file() || revision(&m) != r.revision {
            return Err(FilesError::Changed);
        }
        Ok(f)
    }
    pub fn command(&mut self, c: FilesCommand) -> FilesReply {
        let now = Instant::now();
        self.refs.retain(|_, r| r.expires > now);
        self.cursors.retain(|_, r| r.expires > now);
        self.tickets.retain(|_, t| t.deadline > now && t.idle > now);
        let (action, export, result) = match c {
            FilesCommand::ListExports => ("catalog", None, self.catalog()),
            FilesCommand::ListDirectory {
                export_id,
                directory,
                hidden,
                cursor,
            } => {
                let r = self.list(&export_id, directory, hidden, cursor);
                ("list", Some(export_id), r)
            }
            FilesCommand::OpenFile {
                export_id,
                entry,
                expected_revision,
            } => {
                let r = self.open(&export_id, &entry, &expected_revision);
                ("open", Some(export_id), r)
            }
            FilesCommand::Cancel { ticket } => {
                let state = self.tickets.remove(&ticket);
                let export = state.as_ref().map(|t| t.entry.export.clone());
                let result = state.ok_or(FilesError::Revoked).and_then(|t| {
                    self.release(&ticket);
                    let current = self.grant(&t.entry.export)?;
                    if current.generation != t.entry.generation {
                        return Err(FilesError::Revoked);
                    }
                    Ok(FilesReply::Cancelled)
                });
                ("cancel", export, result)
            }
        };
        match self.publisher.policy.audit(
            &self.recipient,
            action,
            export.as_deref(),
            result.is_ok(),
            0,
        ) {
            Ok(()) => result.unwrap_or_else(|error| FilesReply::Failed { error }),
            Err(_) => FilesReply::Failed {
                error: FilesError::Unavailable,
            },
        }
    }
    fn catalog(&mut self) -> Result<FilesReply> {
        let records = self
            .publisher
            .policy
            .catalog(&self.recipient)
            .map_err(unavailable)?;
        let mut exports = Vec::new();
        for e in records {
            if self.publisher.scope(&e).is_err() {
                continue;
            }
            let absolute_path = self
                .publisher
                .owner_only
                .then(|| self.publisher.absolute_path(&e))
                .flatten();
            self.seen.insert(e.id.clone());
            exports.push(FileExport {
                id: e.id,
                label: e.label,
                absolute_path,
            });
        }
        Ok(FilesReply::Exports { exports })
    }
    fn list(
        &mut self,
        id: &str,
        directory: Option<String>,
        hidden: bool,
        cursor: Option<String>,
    ) -> Result<FilesReply> {
        let e = self.grant(id)?;
        self.publisher.scope(&e)?;
        // Catalog-only and unauthorized connections consume no listing slots.
        // Keep the reservation until drop so idle references count toward the
        // source's aggregate memory budget.
        if !self.occupies_browser_slot {
            self.publisher
                .browsing
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < 16).then_some(n + 1)
                })
                .map_err(|_| FilesError::Busy)?;
            self.occupies_browser_slot = true;
        }
        self.seen.insert(e.id.clone());
        let reference = directory
            .as_deref()
            .map(|id| self.get_ref(id, &e, EntryKind::Directory))
            .transpose()?;
        let rel = reference
            .as_ref()
            .map(|r| r.relative.clone())
            .unwrap_or_default();
        let expected = reference.as_ref().map(|r| r.revision.as_str());
        let Folder {
            rows, fingerprint, ..
        } = self.publisher.folder(&e, &rel, hidden, expected)?;
        let offset = if let Some(token) = cursor {
            let c = self.cursors.get(&token).ok_or(FilesError::Revoked)?;
            if c.export != id
                || c.directory != directory
                || c.hidden != hidden
                || c.generation != e.generation
            {
                return Err(FilesError::Revoked);
            }
            if c.fingerprint != fingerprint {
                return Err(FilesError::Changed);
            }
            c.offset
        } else {
            0
        };
        let total = rows.len();
        let end = (offset + PAGE).min(total);
        let expires = Instant::now() + REFERENCE_TTL;
        let mut entries = Vec::new();
        for row in rows.into_iter().skip(offset).take(PAGE) {
            let reference = Reference {
                export: e.id.clone(),
                generation: e.generation.clone(),
                relative: rel.join(&row.name),
                revision: row.revision.clone(),
                kind: row.kind,
                expires,
            };
            // Reuse selectors across refreshes. Evict the oldest when the session
            // navigates beyond its memory budget; an evicted selector fails closed.
            let existing = self
                .refs
                .iter()
                .find(|(_, r)| {
                    r.export == e.id
                        && r.generation == e.generation
                        && r.relative == reference.relative
                        && r.revision == reference.revision
                })
                .map(|(id, _)| id.clone());
            let key = existing.unwrap_or_else(token);
            if !self.refs.contains_key(&key)
                && self.refs.len() >= MAX_REFERENCES
                && let Some(oldest) = self
                    .refs
                    .iter()
                    .min_by_key(|(_, r)| r.expires)
                    .map(|(id, _)| id.clone())
            {
                self.refs.remove(&oldest);
            }
            self.refs.insert(key.clone(), reference);
            entries.push(FileEntry {
                id: key,
                name: display_name(&row.name),
                kind: row.kind,
                size: row.size,
                revision: row.revision,
            });
        }
        let next_cursor = if end < total {
            if self.cursors.len() >= 128
                && let Some(oldest) = self
                    .cursors
                    .iter()
                    .min_by_key(|(_, r)| r.expires)
                    .map(|(id, _)| id.clone())
            {
                self.cursors.remove(&oldest);
            }
            let key = token();
            self.cursors.insert(
                key.clone(),
                Cursor {
                    export: id.into(),
                    generation: e.generation.clone(),
                    directory,
                    hidden,
                    fingerprint,
                    offset: end,
                    expires,
                },
            );
            Some(key)
        } else {
            None
        };
        self.check_generation(&e)?;
        Ok(FilesReply::Directory {
            entries,
            next_cursor,
        })
    }
    fn open(&mut self, id: &str, selector: &str, expected: &str) -> Result<FilesReply> {
        let e = self.grant(id)?;
        let entry = self.get_ref(selector, &e, EntryKind::File)?;
        if entry.revision != expected {
            return Err(FilesError::Changed);
        }
        let size = self
            .verified_file(&entry, &e)?
            .metadata()
            .map_err(changed)?
            .len();
        if size > MAX_FILE {
            return Err(FilesError::TooLarge);
        }
        if self.tickets.len() >= 2 {
            return Err(FilesError::Busy);
        }
        self.check_generation(&e)?;
        let now = Instant::now();
        let idle = now + TICKET_IDLE;
        let id = token();
        let mut active = self.publisher.active.lock().map_err(unavailable)?;
        active.retain(|_, expires| *expires > now);
        if active.len() >= 16 {
            return Err(FilesError::Busy);
        }
        active.insert(id.clone(), idle);
        self.tickets.insert(
            id.clone(),
            Ticket {
                entry,
                size,
                offset: 0,
                hash: Sha256::new(),
                deadline: now + TICKET_TTL,
                idle,
            },
        );
        Ok(FilesReply::Opened { ticket: id, size })
    }
    fn release(&self, id: &str) {
        if let Ok(mut active) = self.publisher.active.lock() {
            active.remove(id);
        }
    }
    pub fn chunk(&mut self, r: ChunkRequest) -> Result<FileChunk> {
        let mut ticket = self.tickets.remove(&r.ticket);
        let result = match ticket.as_mut() {
            Some(t) => self.read(t, &r),
            None => Err(FilesError::Revoked),
        };
        let export = ticket.as_ref().map(|t| t.entry.export.as_str());
        let audit = self.publisher.policy.audit(
            &self.recipient,
            "read",
            export,
            result.is_ok(),
            result.as_ref().map_or(0, |c| c.bytes.len()),
        );
        if audit.is_err() {
            if ticket.is_some() {
                self.release(&r.ticket);
            }
            return Err(FilesError::Unavailable);
        }
        match (&result, ticket) {
            (Ok(c), Some(t)) if c.final_sha256.is_none() => {
                self.tickets.insert(r.ticket, t);
            }
            (_, Some(_)) => self.release(&r.ticket),
            (_, None) => {}
        }
        result
    }
    fn read(&self, t: &mut Ticket, r: &ChunkRequest) -> Result<FileChunk> {
        let now = Instant::now();
        if t.deadline <= now || t.idle <= now {
            return Err(FilesError::Revoked);
        }
        if t.offset != r.offset {
            return Err(FilesError::Changed);
        }
        let e = self.grant(&t.entry.export)?;
        let f = self.verified_file(&t.entry, &e)?;
        let count = (t.size - t.offset).min(MAX_CHUNK_BYTES as u64) as usize;
        let mut bytes = vec![0; count];
        f.read_exact_at(&mut bytes, t.offset).map_err(changed)?;
        // A re-open checks pathname, confinement, hard links, identity and file
        // revision again after reading. Discard the entire chunk on change.
        self.verified_file(&t.entry, &e)?;
        self.check_generation(&e)?;
        t.offset += count as u64;
        t.hash.update(&bytes);
        let final_sha256 = (t.offset == t.size).then(|| t.hash.clone().finalize().into());
        t.idle = (Instant::now() + TICKET_IDLE).min(t.deadline);
        let mut active = self.publisher.active.lock().map_err(unavailable)?;
        let expiry = active.get_mut(&r.ticket).ok_or(FilesError::Revoked)?;
        *expiry = t.idle;
        Ok(FileChunk {
            offset: r.offset,
            bytes,
            final_sha256,
        })
    }
}

#[cfg(test)]
mod tests;
