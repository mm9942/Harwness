//! Owner-only SQLite policy. Independent CLI and listener processes observe the
//! same committed grant/generation on every bounded browse operation.
use crate::{admin::LocalCommand, boundary::denied};
use harw_protocol::{
    cloud_files::EntryKind,
    cloud_files_v2::{
        ChangeResult, FileOrigin, HostRefusal, HostReply, MAX_TRASH_ENTRIES, TrashEntry, valid_id,
    },
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use rustix::fs::{Mode, OFlags, openat};
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    fs::MetadataExt,
};
use std::{
    ffi::OsString,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use uuid::Uuid;

const DB: &str = "harw-cloud-files.sqlite3";
const SCHEMA: &str = "
CREATE TABLE publisher(source TEXT PRIMARY KEY);
CREATE TABLE exports(id TEXT PRIMARY KEY, label TEXT NOT NULL, root BLOB NOT NULL UNIQUE,
 identity TEXT NOT NULL, generation TEXT NOT NULL);
CREATE TABLE grants(export_id TEXT NOT NULL, tenant TEXT NOT NULL, device TEXT NOT NULL, fingerprint BLOB NOT NULL,
 PRIMARY KEY(export_id,tenant,device));
CREATE TABLE audit(time INTEGER NOT NULL DEFAULT(unixepoch()), action TEXT NOT NULL, tenant TEXT,
 device TEXT, export_id TEXT, success INTEGER NOT NULL, bytes INTEGER NOT NULL);
CREATE TRIGGER audit_quota AFTER INSERT ON audit BEGIN
 DELETE FROM audit WHERE rowid <= NEW.rowid - 2048;
END;
PRAGMA user_version=1;";
/// Added beside `SCHEMA` on every open. An older binary keeps working with the
/// same file and sees only read grants.
const WRITING_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS writers(export_id TEXT NOT NULL, tenant TEXT NOT NULL, device TEXT NOT NULL,
 fingerprint BLOB NOT NULL, generation TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN('allowed','blocked')),
 basis TEXT NOT NULL CHECK(basis IN('command','owner')), PRIMARY KEY(export_id,tenant,device));
CREATE TABLE IF NOT EXISTS changes(change_id TEXT PRIMARY KEY, tenant TEXT NOT NULL, device TEXT NOT NULL,
 fingerprint BLOB NOT NULL, export_id TEXT NOT NULL, action TEXT NOT NULL, digest BLOB NOT NULL,
 state TEXT NOT NULL CHECK(state IN('started','done','unknown')), temp_identity BLOB, result BLOB,
 time INTEGER NOT NULL DEFAULT(unixepoch()));
CREATE TABLE IF NOT EXISTS trash(id TEXT PRIMARY KEY, export_id TEXT NOT NULL, origin TEXT NOT NULL,
 place BLOB NOT NULL, folder INTEGER NOT NULL, size INTEGER, revision TEXT NOT NULL, time INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS uploads(transfer_id TEXT PRIMARY KEY, tenant TEXT NOT NULL, device TEXT NOT NULL,
 fingerprint BLOB NOT NULL, export_id TEXT NOT NULL, manifest BLOB NOT NULL,
 state TEXT NOT NULL CHECK(state IN('open','done')), time INTEGER NOT NULL DEFAULT(unixepoch()));
CREATE TABLE IF NOT EXISTS leftovers(export_id TEXT NOT NULL, place BLOB NOT NULL,
 time INTEGER NOT NULL DEFAULT(unixepoch()), PRIMARY KEY(export_id,place));";
/// Writer row `w` belongs to the current generation and to a read grant of
/// exactly the same device key.
const WRITER_VALID: &str = "EXISTS(SELECT 1 FROM exports e JOIN grants g ON g.export_id=e.id
 WHERE e.id=w.export_id AND e.generation=w.generation AND g.tenant=w.tenant AND g.device=w.device
 AND g.fingerprint=w.fingerprint)";
const TRASH_COLUMNS: &str = "id,export_id,origin,place,folder,size,revision,time";
const DAY_SECONDS: i64 = 24 * 60 * 60;
/// Finished changes are kept while either limit still covers them.
const CHANGE_SECONDS: i64 = 30 * DAY_SECONDS;
const FINISHED_CHANGES: i64 = 4096;
const TRASH_SECONDS: i64 = 30 * DAY_SECONDS;
const UPLOAD_SECONDS: i64 = 7 * DAY_SECONDS;
const LEFTOVER_SECONDS: i64 = DAY_SECONDS;
const OPEN_UPLOADS: i64 = 16;
const MAX_MANIFEST_BYTES: usize = 16 * 1024;
pub(crate) struct Policy {
    db: Mutex<Connection>,
    _dir: File,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Recipient {
    pub tenant: String,
    pub device: String,
    pub fingerprint: [u8; 32],
}
#[derive(Clone)]
pub(crate) struct Export {
    pub id: String,
    pub label: String,
    pub relative: PathBuf,
    pub identity: String,
    pub generation: String,
}
pub(crate) enum Revoke<'a> {
    Home,
    Export(&'a str),
    Device {
        tenant: &'a str,
        device: &'a str,
    },
    Grant {
        export: &'a str,
        tenant: &'a str,
        device: &'a str,
    },
    All,
}
/// One confirmed decision to allow writing, bound to its device and export.
pub(crate) struct WriteConsent {
    recipient: Recipient,
    export: String,
    local: bool,
}
impl WriteConsent {
    pub(crate) fn local(_: LocalCommand, recipient: Recipient, export: String) -> Self {
        Self {
            recipient,
            export,
            local: true,
        }
    }
    /// `owner_is_current` checks the role on the host at this moment.
    #[allow(dead_code)] // Called by the host's change and transfer code.
    pub(crate) fn owner(
        recipient: Recipient,
        export: String,
        owner_is_current: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if !owner_is_current() {
            return None;
        }
        Some(Self {
            recipient,
            export,
            local: false,
        })
    }
}
/// Device and inode of the temporary object that a change will commit.
#[allow(dead_code)] // Called by the host's change and transfer code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
impl FileIdentity {
    /// Device, then inode, both little endian.
    fn to_bytes(self) -> [u8; 16] {
        ((u128::from(self.inode) << 64) | u128::from(self.device)).to_le_bytes()
    }
    fn from_bytes(bytes: [u8; 16]) -> Self {
        let both = u128::from_le_bytes(bytes);
        Self {
            device: both as u64,
            inode: (both >> 64) as u64,
        }
    }
}
#[allow(dead_code)] // Called by the host's change and transfer code.
pub(crate) struct ChangeEntry<'a> {
    pub change_id: &'a str,
    pub export: &'a str,
    /// Fixed audit word such as "edit", "delete" or "upload"; never client text.
    pub action: &'static str,
    /// Over the complete request including its origin.
    pub digest: &'a [u8; 32],
    /// `None`: no object exists to compare later.
    pub temporary: Option<FileIdentity>,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChangeState {
    /// Recorded, but without an outcome. Also returned while another connection
    /// of this host is still committing: the caller must hold its own lock for
    /// this ID before it compares the file or finishes the change.
    Started {
        temporary: Option<FileIdentity>,
    },
    Done(ChangeResult),
}
#[allow(dead_code)] // Called by the host's change and transfer code.
pub(crate) enum ChangeOutcome {
    Done {
        result: ChangeResult,
        bytes: u64,
    },
    /// Certain: nothing was changed. The same ID may run again.
    NotCommitted,
    /// Final. The change is never run again.
    Unknown,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
#[derive(Debug)]
pub(crate) struct TrashItem {
    pub entry: TrashEntry,
    /// Where the item lies now, relative to the account's home.
    pub place: PathBuf,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UploadState {
    Open,
    Done,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
pub(crate) enum UploadEnd {
    /// The journal holds the outcome, also an unknown one. The parts may go and
    /// the transfer never runs again.
    Stored,
    Cancelled,
}
#[allow(dead_code)] // Called by the host's change and transfer code.
pub(crate) enum Expired<'a> {
    Trash(&'a TrashItem),
    /// Transfer ID.
    Upload(&'a str),
    /// See [`Policy::note_leftover`].
    Leftover {
        export: &'a str,
        place: &'a Path,
    },
}
fn unavailable<T>(_: T) -> HostRefusal {
    HostRefusal::Unavailable
}
fn immediate(db: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    db.transaction_with_behavior(TransactionBehavior::Immediate)
}
/// See [`Policy::may_write`] for the meaning of `owner`.
fn writable(db: &Connection, r: &Recipient, owner: bool, id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM writers w WHERE w.export_id=? AND w.tenant=? AND w.device=?
             AND w.fingerprint=? AND w.state='allowed' AND (w.basis='command' OR ?) AND {WRITER_VALID})"
        ),
        params![id, r.tenant, r.device, r.fingerprint.as_slice(), owner],
        |row| row.get(0),
    )
}
/// Must run before a generation rotates: `carry_writers` would otherwise revive
/// a right that the rotation of an older binary has ended.
fn drop_invalid_writers(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        &format!("DELETE FROM writers AS w WHERE w.state='allowed' AND NOT {WRITER_VALID}"),
        [],
    )?;
    Ok(())
}
/// Moves the rights to the new generation, then ends those without a grant.
fn carry_writers(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE writers SET generation=(SELECT generation FROM exports WHERE id=export_id)
         WHERE state='allowed'",
        [],
    )?;
    drop_invalid_writers(db)
}
fn set_writer(
    db: &Connection,
    r: &Recipient,
    id: &str,
    state: &str,
    basis: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO writers(export_id,tenant,device,fingerprint,generation,state,basis)
         VALUES(?1,?2,?3,?4,(SELECT generation FROM exports WHERE id=?1),?5,?6)
         ON CONFLICT(export_id,tenant,device) DO UPDATE SET fingerprint=excluded.fingerprint,
           generation=excluded.generation, state=excluded.state, basis=excluded.basis",
        params![
            id,
            r.tenant,
            r.device,
            r.fingerprint.as_slice(),
            state,
            basis
        ],
    )?;
    Ok(())
}
/// `export` must come from the policy, never directly from a client. `success`
/// is 0 for refused, 1 for done and 2 for an unknown outcome.
fn note(
    db: &Connection,
    action: &str,
    r: &Recipient,
    export: &str,
    success: i64,
    bytes: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO audit(action,tenant,device,export_id,success,bytes) VALUES(?,?,?,?,?,?)",
        params![action, r.tenant, r.device, export, success, bytes],
    )?;
    Ok(())
}
fn change_state(
    db: &Connection,
    r: &Recipient,
    change_id: &str,
    digest: &[u8; 32],
) -> Result<Option<ChangeState>, HostRefusal> {
    let row = db
        .query_row(
            "SELECT tenant=? AND device=? AND fingerprint=? AND digest=?,state,temp_identity,result
             FROM changes WHERE change_id=?",
            params![
                r.tenant,
                r.device,
                r.fingerprint.as_slice(),
                digest.as_slice(),
                change_id
            ],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<[u8; 16]>>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(unavailable)?;
    let Some((same, state, temporary, result)) = row else {
        return Ok(None);
    };
    if !same {
        return Err(HostRefusal::Conflict);
    }
    match (state.as_str(), result) {
        ("started", _) => Ok(Some(ChangeState::Started {
            temporary: temporary.map(FileIdentity::from_bytes),
        })),
        ("done", Some(result)) => match HostReply::decode(&result) {
            Ok(HostReply::Changed { result }) => Ok(Some(ChangeState::Done(result))),
            _ => Err(HostRefusal::OutcomeUnknown),
        },
        _ => Err(HostRefusal::OutcomeUnknown),
    }
}
/// Reads `TRASH_COLUMNS`.
fn trash_row(row: &Row<'_>) -> rusqlite::Result<TrashItem> {
    let size = row
        .get::<_, Option<i64>>(5)?
        .map(|size| {
            u64::try_from(size).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(5, size))
        })
        .transpose()?;
    let time: i64 = row.get(7)?;
    let deleted_at_ms = u64::try_from(time)
        .ok()
        .and_then(|time| time.checked_mul(1000))
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(7, time))?;
    Ok(TrashItem {
        entry: TrashEntry {
            trash_id: row.get(0)?,
            origin: FileOrigin {
                export: row.get(1)?,
                path: row.get(2)?,
            },
            kind: if row.get::<_, bool>(4)? {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            size,
            revision: row.get(6)?,
            deleted_at_ms,
        },
        place: OsString::from_vec(row.get(3)?).into(),
    })
}
/// `None` for an unknown ID and for an export that `r` may not write.
fn writable_trash(
    db: &Connection,
    r: &Recipient,
    owner: bool,
    id: &str,
) -> rusqlite::Result<Option<TrashItem>> {
    let item = db
        .query_row(
            &format!("SELECT {TRASH_COLUMNS} FROM trash WHERE id=?"),
            [id],
            trash_row,
        )
        .optional()?;
    match item {
        Some(item) if writable(db, r, owner, &item.entry.origin.export)? => Ok(Some(item)),
        _ => Ok(None),
    }
}
fn db_err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}
fn export(row: &Row<'_>) -> rusqlite::Result<Export> {
    Ok(Export {
        id: row.get(0)?,
        label: row.get(1)?,
        relative: OsString::from_vec(row.get(2)?).into(),
        identity: row.get(3)?,
        generation: row.get(4)?,
    })
}
pub(crate) fn valid_identity(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:_@".contains(&b))
}
pub(crate) fn valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.len() <= 128
        && harw_untrusted_text::is_clean(label)
        && !label.contains(['/', '\\'])
        && !matches!(label, "." | "..")
}
impl Policy {
    fn private_directory(dir: &Path) -> io::Result<File> {
        let dir_fd = crate::boundary::directory_at(dir)?;
        let m = dir_fd.metadata()?;
        if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o077 != 0 {
            return Err(denied());
        }
        // SQLite opens rollback journals by name. No other account may
        // replace an ancestor between validation and a later transaction.
        let uid = rustix::process::geteuid().as_raw();
        let mut child = dir_fd.try_clone()?;
        let mut child_id = (m.dev(), m.ino());
        for _ in 0..256 {
            let parent: File = openat(
                &child,
                "..",
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into();
            let meta = parent.metadata()?;
            if (meta.uid() != 0 && meta.uid() != uid)
                || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
            {
                return Err(denied());
            }
            let parent_id = (meta.dev(), meta.ino());
            if parent_id == child_id {
                return Ok(dir_fd);
            }
            child = parent;
            child_id = parent_id;
        }
        Err(denied())
    }
    fn anchored(dir: &File) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    }
    fn connect(dir: &Path) -> io::Result<Self> {
        let dir_fd = Self::private_directory(dir)?;
        let anchored = Self::anchored(&dir_fd).join(DB);
        let file: File = openat(
            &dir_fd,
            DB,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        let db_meta = file.metadata()?;
        if !db_meta.is_file()
            || db_meta.nlink() != 1
            || db_meta.uid() != rustix::process::geteuid().as_raw()
            || db_meta.mode() & 0o077 != 0
        {
            return Err(denied());
        }
        let db = Connection::open_with_flags(
            anchored,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(db_err)?;
        Ok(Self {
            db: Mutex::new(db),
            _dir: dir_fd,
        })
    }
    fn lock(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| io::Error::other("policy unavailable"))
    }
    pub(crate) fn initialize(dir: &Path, source: &str) -> io::Result<Self> {
        if !valid_identity(source) {
            return Err(denied());
        }
        let directory = Self::private_directory(dir)?;
        let anchored = Self::anchored(&directory);
        let pending = tempfile::NamedTempFile::new_in(&anchored)?;
        {
            let mut db = Connection::open(pending.path()).map_err(db_err)?;
            let tx = db.transaction().map_err(db_err)?;
            tx.execute_batch(SCHEMA).map_err(db_err)?;
            tx.execute("INSERT INTO publisher VALUES (?)", [source])
                .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
        }
        pending.as_file().sync_all()?;
        pending.persist_noclobber(anchored.join(DB))?;
        directory.sync_all()?;
        Self::open(dir, source)
    }
    pub(crate) fn open(dir: &Path, source: &str) -> io::Result<Self> {
        let store = Self::connect(dir)?;
        let matches = store
            .lock()?
            .query_row(
                "SELECT COUNT(*) FROM publisher WHERE source=?",
                [source],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db_err)?;
        if matches != 1 {
            return Err(denied());
        }
        {
            let mut db = store.lock()?;
            let tx = immediate(&mut db).map_err(db_err)?;
            tx.execute_batch(WRITING_SCHEMA).map_err(db_err)?;
            tx.commit().map_err(db_err)?;
        }
        Ok(store)
    }
    pub(crate) fn share(&self, e: &Export, grants: &[Recipient]) -> io::Result<String> {
        if grants.is_empty()
            || grants.len() > 64
            || grants
                .iter()
                .any(|r| !valid_identity(&r.device) || !valid_identity(&r.tenant))
            || !valid_label(&e.label)
        {
            return Err(denied());
        }
        let mut db = self.lock()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        drop_invalid_writers(&tx).map_err(db_err)?;
        let rel = e.relative.as_os_str().as_bytes();
        let existing: Option<String> = tx
            .query_row("SELECT id FROM exports WHERE root=?", [rel], |r| r.get(0))
            .optional()
            .map_err(db_err)?;
        let id = match existing {
            Some(id) => id,
            None => {
                if tx
                    .query_row("SELECT COUNT(*) FROM exports", [], |r| r.get::<_, i64>(0))
                    .map_err(db_err)?
                    >= 128
                {
                    return Err(io::Error::other("export quota reached"));
                }
                Uuid::new_v4().to_string()
            }
        };
        let generation = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO exports VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET
               label=excluded.label, identity=excluded.identity, generation=excluded.generation",
            params![id, e.label, rel, e.identity, generation],
        )
        .map_err(db_err)?;
        tx.execute("DELETE FROM grants WHERE export_id=?", [&id])
            .map_err(db_err)?;
        for r in grants {
            tx.execute(
                "INSERT INTO grants VALUES(?,?,?,?)",
                params![id, r.tenant, r.device, r.fingerprint.as_slice()],
            )
            .map_err(db_err)?;
            tx.execute(
                "INSERT INTO audit(action,tenant,device,export_id,success,bytes)
                        VALUES('publish',?,?,?,1,0)",
                params![r.tenant, r.device, id],
            )
            .map_err(db_err)?;
        }
        // A listed device with an unchanged key keeps its writing right.
        carry_writers(&tx).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(id)
    }
    pub(crate) fn catalog(&self, r: &Recipient) -> io::Result<Vec<Export>> {
        let db = self.lock()?;
        let mut q=db.prepare(
            "SELECT id,label,root,identity,generation FROM exports JOIN grants ON grants.export_id=exports.id
             WHERE tenant=? AND device=? AND fingerprint=? ORDER BY length(root)!=0,label,id LIMIT 128",
        ).map_err(db_err)?;
        q.query_map(
            params![r.tenant, r.device, r.fingerprint.as_slice()],
            export,
        )
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)
    }
    pub(crate) fn has_filesystem_export(&self) -> io::Result<bool> {
        self.lock()?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM exports WHERE root=?)",
                [b"/".as_slice()],
                |r| r.get(0),
            )
            .map_err(db_err)
    }
    pub(crate) fn authorized(&self, r: &Recipient, id: &str) -> io::Result<Option<Export>> {
        self.lock()?.query_row(
            "SELECT id,label,root,identity,generation FROM exports JOIN grants ON grants.export_id=exports.id
             WHERE id=? AND tenant=? AND device=? AND fingerprint=?",
            params![id,r.tenant,r.device,r.fingerprint.as_slice()],
            export,
        ).optional().map_err(db_err)
    }
    pub(crate) fn revoke(&self, target: Revoke<'_>) -> io::Result<()> {
        let mut db = self.lock()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        drop_invalid_writers(&tx).map_err(db_err)?;
        // Rotate every affected generation even for a single device. Previously
        // issued references cannot revive if the same fingerprint is re-granted.
        let (predicate, args): (&str, Vec<&str>) = match target {
            Revoke::Home => (
                "export_id IN (SELECT id FROM exports WHERE length(root)=0)",
                vec![],
            ),
            Revoke::Export(id) => ("export_id=?", vec![id]),
            Revoke::Device { tenant, device } => ("tenant=? AND device=?", vec![tenant, device]),
            Revoke::Grant {
                export,
                tenant,
                device,
            } => (
                "export_id=? AND tenant=? AND device=?",
                vec![export, tenant, device],
            ),
            Revoke::All => ("1", vec![]),
        };
        tx.execute(
            &format!(
                "UPDATE exports SET generation=lower(hex(randomblob(16)))
                      WHERE id IN (SELECT export_id FROM grants WHERE {predicate})"
            ),
            rusqlite::params_from_iter(&args),
        )
        .map_err(db_err)?;
        tx.execute(
            &format!(
                "INSERT INTO audit(action,tenant,device,export_id,success,bytes)
                      SELECT 'revoke',tenant,device,export_id,1,0 FROM grants WHERE {predicate}"
            ),
            rusqlite::params_from_iter(&args),
        )
        .map_err(db_err)?;
        tx.execute(
            &format!("DELETE FROM grants WHERE {predicate}"),
            rusqlite::params_from_iter(args),
        )
        .map_err(db_err)?;
        carry_writers(&tx).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
    /// Whether `r` may write to this export now. The right has no expiry.
    /// `owner` means that the device holds the Owner role right now, freshly
    /// checked by the caller. Without it a right confirmed on an Owner device is
    /// refused but kept, so a failed role lookup never forces a new confirmation.
    pub(crate) fn may_write(&self, r: &Recipient, owner: bool, id: &str) -> io::Result<bool> {
        let db = self.lock()?;
        writable(&db, r, owner, id).map_err(db_err)
    }
    /// Whether the local command has blocked writing for this device, whatever
    /// key it uses.
    pub(crate) fn writing_blocked(&self, r: &Recipient, id: &str) -> io::Result<bool> {
        self.lock()?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM writers
                 WHERE export_id=? AND tenant=? AND device=? AND state='blocked')",
                params![id, r.tenant, r.device],
                |row| row.get(0),
            )
            .map_err(db_err)
    }
    /// Valid until revoked. Only the local command can lift a local block.
    pub(crate) fn allow_writing(&self, consent: WriteConsent) -> Result<(), HostRefusal> {
        let WriteConsent {
            recipient: r,
            export: id,
            local,
        } = consent;
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        let shared: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM grants
                 WHERE export_id=? AND tenant=? AND device=? AND fingerprint=?)",
                params![id, r.tenant, r.device, r.fingerprint.as_slice()],
                |row| row.get(0),
            )
            .map_err(unavailable)?;
        if !shared {
            return Err(HostRefusal::NotShared);
        }
        // The block names the device, whatever key it uses now.
        let blocked: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM writers
                 WHERE export_id=? AND tenant=? AND device=? AND state='blocked')",
                params![id, r.tenant, r.device],
                |row| row.get(0),
            )
            .map_err(unavailable)?;
        if blocked && !local {
            return Err(HostRefusal::NotWritable);
        }
        // A confirmation never replaces a right given by the local command.
        if writable(&tx, &r, !local, &id).map_err(unavailable)? {
            return Ok(());
        }
        let (basis, action) = if local {
            ("command", "allow-write")
        } else {
            ("owner", "confirm-write")
        };
        set_writer(&tx, &r, &id, "allowed", basis).map_err(unavailable)?;
        note(&tx, action, &r, &id, 1, 0).map_err(unavailable)?;
        tx.commit().map_err(unavailable)
    }
    /// Local command only. Reading stays, and the block outlives every later
    /// share, revocation and key change until the local command allows writing.
    pub(crate) fn revoke_writing(&self, r: &Recipient, id: &str) -> io::Result<()> {
        let mut db = self.lock()?;
        let tx = immediate(&mut db).map_err(db_err)?;
        // The key is not compared: withdrawal must always work.
        let known: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM grants WHERE export_id=?1 AND tenant=?2 AND device=?3)
                 OR EXISTS(SELECT 1 FROM writers WHERE export_id=?1 AND tenant=?2 AND device=?3)",
                params![id, r.tenant, r.device],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if !known {
            return Err(io::Error::other(
                "this device has no access to this export; nothing was changed",
            ));
        }
        set_writer(&tx, r, id, "blocked", "command").map_err(db_err)?;
        note(&tx, "revoke-write", r, id, 1, 0).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
    pub(crate) fn audit(
        &self,
        r: &Recipient,
        action: &str,
        export: Option<&str>,
        ok: bool,
        bytes: usize,
    ) -> io::Result<()> {
        // Resolve the canonical ID in the policy database. A caller can pass a
        // well-formed ticket UUID where an export selector belongs.
        self.lock()?.execute(
            "INSERT INTO audit(action,tenant,device,export_id,success,bytes) VALUES(?,?,?,(SELECT id FROM exports WHERE id=?),?,?)",
            params![action,r.tenant,r.device,export,ok,bytes as i64],
        ).map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn admin_list(&self) -> io::Result<Vec<String>> {
        let db = self.lock()?;
        let mut q=db.prepare(
            "SELECT e.id,e.label,length(e.root)=0,g.tenant,g.device,
               CASE WHEN g.device IS NULL THEN NULL
                    WHEN w.state='blocked' THEN 'read, writing blocked'
                    WHEN w.state='allowed' AND w.fingerprint=g.fingerprint AND w.generation=e.generation
                      THEN CASE w.basis WHEN 'command' THEN 'read, write' ELSE 'read, write while Owner' END
                    ELSE 'read' END
             FROM exports e LEFT JOIN grants g ON g.export_id=e.id
             LEFT JOIN writers w ON w.export_id=e.id AND w.tenant=g.tenant AND w.device=g.device
             ORDER BY length(e.root)!=0,e.label,e.id,g.tenant,g.device",
        ).map_err(db_err)?;
        q.query_map([], |r| {
            let mut line = format!(
                "{}  {}  {}  {}  {}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                if r.get::<_, bool>(2)? {
                    "Home"
                } else {
                    "folder"
                },
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?
                    .unwrap_or_else(|| "disabled".into())
            );
            if let Some(access) = r.get::<_, Option<String>>(5)? {
                line.push_str("  ");
                line.push_str(&access);
            }
            Ok(line)
        })
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)
    }
    pub(crate) fn audit_list(&self) -> io::Result<Vec<String>> {
        let db = self.lock()?;
        let mut q=db.prepare(
            "SELECT time,action,coalesce(tenant,'owner'),coalesce(device,'-'),coalesce(export_id,'-'),success,bytes
             FROM audit ORDER BY rowid DESC LIMIT 2048",
        ).map_err(db_err)?;
        q.query_map([], |r| {
            Ok(format!(
                "{} {} {} {} {} {} {} B",
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                match r.get::<_, i64>(5)? {
                    0 => "deny",
                    1 => "allow",
                    _ => "unknown",
                },
                r.get::<_, i64>(6)?
            ))
        })
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)
    }
}
/// Change journal, trash and uploads. In every method `owner` has the meaning
/// given at [`Policy::may_write`].
#[allow(dead_code)] // Called by the host's change and transfer code.
impl Policy {
    /// ID and root of every export, whoever may read it. `/` is the filesystem
    /// export, and an empty root is Home.
    pub(crate) fn export_roots(&self) -> io::Result<Vec<(String, PathBuf)>> {
        let db = self.lock()?;
        let mut q = db
            .prepare("SELECT id,root FROM exports ORDER BY id")
            .map_err(db_err)?;
        q.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(OsString::from_vec(row.get(1)?)),
            ))
        })
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)
    }
    /// Another device key or another request under the same ID is a conflict.
    pub(crate) fn lookup_change(
        &self,
        r: &Recipient,
        change_id: &str,
        digest: &[u8; 32],
    ) -> Result<Option<ChangeState>, HostRefusal> {
        let db = self.lock().map_err(unavailable)?;
        change_state(&db, r, change_id, digest)
    }
    /// `None`: durably recorded now, the caller may commit the file. An existing
    /// state is returned unchanged and must not be run again.
    pub(crate) fn begin_change(
        &self,
        r: &Recipient,
        owner: bool,
        entry: &ChangeEntry<'_>,
    ) -> Result<Option<ChangeState>, HostRefusal> {
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        if let Some(state) = change_state(&tx, r, entry.change_id, entry.digest)? {
            return Ok(Some(state));
        }
        if !valid_id(entry.change_id) {
            return Err(HostRefusal::Unavailable);
        }
        if !writable(&tx, r, owner, entry.export).map_err(unavailable)? {
            return Err(HostRefusal::NotWritable);
        }
        tx.execute(
            "INSERT INTO changes(change_id,tenant,device,fingerprint,export_id,action,digest,state,temp_identity)
             VALUES(?,?,?,?,?,?,?,'started',?)",
            params![
                entry.change_id,
                r.tenant,
                r.device,
                r.fingerprint.as_slice(),
                entry.export,
                entry.action,
                entry.digest.as_slice(),
                entry.temporary.map(FileIdentity::to_bytes)
            ],
        )
        .map_err(unavailable)?;
        tx.commit().map_err(unavailable)?;
        Ok(None)
    }
    /// Only for a started change of exactly this device key. The writing right
    /// is not checked again, because the effect has already happened.
    pub(crate) fn finish_change(
        &self,
        r: &Recipient,
        change_id: &str,
        outcome: ChangeOutcome,
    ) -> Result<(), HostRefusal> {
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        let (action, export) = tx
            .query_row(
                "SELECT action,export_id FROM changes
                 WHERE change_id=? AND tenant=? AND device=? AND fingerprint=? AND state='started'",
                params![change_id, r.tenant, r.device, r.fingerprint.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(unavailable)?
            .ok_or(HostRefusal::Conflict)?;
        match outcome {
            ChangeOutcome::Done { result, bytes } => {
                if result.change_id != change_id {
                    return Err(HostRefusal::Unavailable);
                }
                let bytes = i64::try_from(bytes).map_err(unavailable)?;
                let result = HostReply::Changed { result }
                    .encode()
                    .map_err(unavailable)?;
                tx.execute(
                    "UPDATE changes SET state='done',result=?,time=unixepoch() WHERE change_id=?",
                    params![result, change_id],
                )
                .map_err(unavailable)?;
                note(&tx, &action, r, &export, 1, bytes).map_err(unavailable)?;
            }
            ChangeOutcome::Unknown => {
                tx.execute(
                    "UPDATE changes SET state='unknown',time=unixepoch() WHERE change_id=?",
                    [change_id],
                )
                .map_err(unavailable)?;
                note(&tx, &action, r, &export, 2, 0).map_err(unavailable)?;
            }
            ChangeOutcome::NotCommitted => {
                tx.execute("DELETE FROM changes WHERE change_id=?", [change_id])
                    .map_err(unavailable)?;
            }
        }
        tx.commit().map_err(unavailable)
    }
    /// Device and ID of the started change whose temporary object this is. An
    /// inode is used again after its file is gone, so the digest of the request
    /// must also start with `digest_start` in hexadecimal.
    pub(crate) fn started_by(
        &self,
        object: FileIdentity,
        digest_start: &str,
    ) -> Result<Option<(Recipient, String)>, HostRefusal> {
        self.lock()
            .map_err(unavailable)?
            .query_row(
                "SELECT tenant,device,fingerprint,change_id FROM changes
                 WHERE state='started' AND temp_identity=?1
                 AND substr(hex(digest),1,length(?2))=upper(?2) ORDER BY rowid DESC LIMIT 1",
                params![object.to_bytes(), digest_start],
                |row| {
                    Ok((
                        Recipient {
                            tenant: row.get(0)?,
                            device: row.get(1)?,
                            fingerprint: row.get(2)?,
                        },
                        row.get(3)?,
                    ))
                },
            )
            .optional()
            .map_err(unavailable)
    }
    /// Remembers a hidden object of the host before it is put beside a target.
    /// `place` is relative to the account's home. Without this row a crash
    /// would leave the object where nothing looks for it.
    pub(crate) fn note_leftover(&self, export: &str, place: &Path) -> Result<(), HostRefusal> {
        self.lock()
            .map_err(unavailable)?
            .execute(
                "INSERT INTO leftovers(export_id,place) VALUES(?,?)
                 ON CONFLICT(export_id,place) DO UPDATE SET time=unixepoch()",
                params![export, place.as_os_str().as_bytes()],
            )
            .map_err(unavailable)?;
        Ok(())
    }
    /// Call it only after the object is gone.
    pub(crate) fn forget_leftover(&self, export: &str, place: &Path) -> Result<(), HostRefusal> {
        self.lock()
            .map_err(unavailable)?
            .execute(
                "DELETE FROM leftovers WHERE export_id=? AND place=?",
                params![export, place.as_os_str().as_bytes()],
            )
            .map_err(unavailable)?;
        Ok(())
    }
    /// Record before the move, and remove the row with `take_trash` if the move
    /// did not happen.
    pub(crate) fn record_trash(
        &self,
        r: &Recipient,
        owner: bool,
        item: &TrashItem,
    ) -> Result<(), HostRefusal> {
        let entry = &item.entry;
        if !entry.is_valid() {
            return Err(HostRefusal::Unavailable);
        }
        let size = entry
            .size
            .map(i64::try_from)
            .transpose()
            .map_err(unavailable)?;
        let time = i64::try_from(entry.deleted_at_ms / 1000).map_err(unavailable)?;
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        if !writable(&tx, r, owner, &entry.origin.export).map_err(unavailable)? {
            return Err(HostRefusal::NotWritable);
        }
        let added = tx
            .execute(
                "INSERT INTO trash(id,export_id,origin,place,folder,size,revision,time)
                 VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING",
                params![
                    entry.trash_id,
                    entry.origin.export,
                    entry.origin.path,
                    item.place.as_os_str().as_bytes(),
                    entry.kind == EntryKind::Directory,
                    size,
                    entry.revision,
                    time
                ],
            )
            .map_err(unavailable)?;
        if added != 1 {
            return Err(HostRefusal::Conflict);
        }
        tx.commit().map_err(unavailable)
    }
    /// Newest first. The cursor is present only if more items follow.
    pub(crate) fn list_trash(
        &self,
        r: &Recipient,
        owner: bool,
        export: &str,
        after: Option<&str>,
    ) -> Result<(Vec<TrashItem>, Option<String>), HostRefusal> {
        let after = after
            .map(str::parse::<i64>)
            .transpose()
            .map_err(|_| HostRefusal::Reload)?;
        let db = self.lock().map_err(unavailable)?;
        if !writable(&db, r, owner, export).map_err(unavailable)? {
            return Err(HostRefusal::NotWritable);
        }
        let mut q = db
            .prepare(&format!(
                "SELECT {TRASH_COLUMNS},rowid FROM trash
                 WHERE export_id=?1 AND (?2 IS NULL OR rowid<?2) ORDER BY rowid DESC LIMIT ?3"
            ))
            .map_err(unavailable)?;
        let mut rows = q
            .query_map(
                params![export, after, MAX_TRASH_ENTRIES as i64 + 1],
                |row| Ok((row.get::<_, i64>(8)?, trash_row(row)?)),
            )
            .map_err(unavailable)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(unavailable)?;
        let more = rows.len() > MAX_TRASH_ENTRIES;
        rows.truncate(MAX_TRASH_ENTRIES);
        let next = rows
            .last()
            .filter(|_| more)
            .map(|(rowid, _)| rowid.to_string());
        Ok((rows.into_iter().map(|(_, item)| item).collect(), next))
    }
    /// `None` for an unknown ID and for an export the caller may not write, so
    /// the two cannot be told apart.
    pub(crate) fn trash_item(
        &self,
        r: &Recipient,
        owner: bool,
        id: &str,
    ) -> Result<Option<TrashItem>, HostRefusal> {
        let db = self.lock().map_err(unavailable)?;
        writable_trash(&db, r, owner, id).map_err(unavailable)
    }
    /// Removes the row; answers like `trash_item`. Call it only after the item
    /// has left its place, so a crash never leaves an unlisted item.
    pub(crate) fn take_trash(
        &self,
        r: &Recipient,
        owner: bool,
        id: &str,
    ) -> Result<Option<TrashItem>, HostRefusal> {
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        let Some(item) = writable_trash(&tx, r, owner, id).map_err(unavailable)? else {
            return Ok(None);
        };
        tx.execute("DELETE FROM trash WHERE id=?", [id])
            .map_err(unavailable)?;
        tx.commit().map_err(unavailable)?;
        Ok(Some(item))
    }
    /// Starts an upload or resumes the same one. `manifest` is an opaque
    /// canonical encoding of binding, sizes, target, expectation and change ID.
    /// It must never contain the content key.
    pub(crate) fn begin_upload(
        &self,
        r: &Recipient,
        owner: bool,
        transfer_id: &str,
        export: &str,
        manifest: &[u8],
    ) -> Result<UploadState, HostRefusal> {
        if manifest.len() > MAX_MANIFEST_BYTES {
            return Err(HostRefusal::TooLarge);
        }
        if !valid_id(transfer_id) {
            return Err(HostRefusal::Unavailable);
        }
        let mut db = self.lock().map_err(unavailable)?;
        let tx = immediate(&mut db).map_err(unavailable)?;
        let existing = tx
            .query_row(
                "SELECT tenant=? AND device=? AND fingerprint=? AND export_id=? AND manifest=?,state='done'
                 FROM uploads WHERE transfer_id=?",
                params![
                    r.tenant,
                    r.device,
                    r.fingerprint.as_slice(),
                    export,
                    manifest,
                    transfer_id
                ],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(unavailable)?;
        match existing {
            Some((false, _)) => return Err(HostRefusal::Conflict),
            Some((true, true)) => return Ok(UploadState::Done),
            _ => {}
        }
        if !writable(&tx, r, owner, export).map_err(unavailable)? {
            return Err(HostRefusal::NotWritable);
        }
        if existing.is_some() {
            tx.execute(
                "UPDATE uploads SET time=unixepoch() WHERE transfer_id=?",
                [transfer_id],
            )
            .map_err(unavailable)?;
        } else {
            let open: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM uploads
                     WHERE tenant=? AND device=? AND fingerprint=? AND state='open'",
                    params![r.tenant, r.device, r.fingerprint.as_slice()],
                    |row| row.get(0),
                )
                .map_err(unavailable)?;
            if open >= OPEN_UPLOADS {
                return Err(HostRefusal::Busy);
            }
            tx.execute(
                "INSERT INTO uploads(transfer_id,tenant,device,fingerprint,export_id,manifest,state)
                 VALUES(?,?,?,?,?,?,'open')",
                params![
                    transfer_id,
                    r.tenant,
                    r.device,
                    r.fingerprint.as_slice(),
                    export,
                    manifest
                ],
            )
            .map_err(unavailable)?;
        }
        tx.commit().map_err(unavailable)?;
        Ok(UploadState::Open)
    }
    /// `None` for an unknown ID and for the upload of another device key.
    pub(crate) fn upload_state(
        &self,
        r: &Recipient,
        owner: bool,
        transfer_id: &str,
    ) -> Result<Option<UploadState>, HostRefusal> {
        let db = self.lock().map_err(unavailable)?;
        let row = db
            .query_row(
                "SELECT export_id,state='done' FROM uploads
                 WHERE transfer_id=? AND tenant=? AND device=? AND fingerprint=?",
                params![transfer_id, r.tenant, r.device, r.fingerprint.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(unavailable)?;
        match row {
            None => Ok(None),
            Some((_, true)) => Ok(Some(UploadState::Done)),
            Some((export, false)) => {
                if writable(&db, r, owner, &export).map_err(unavailable)? {
                    Ok(Some(UploadState::Open))
                } else {
                    Err(HostRefusal::NotWritable)
                }
            }
        }
    }
    /// What `begin_upload` stored, open or done. `None` for an unknown ID and for
    /// another device key.
    pub(crate) fn upload_manifest(
        &self,
        r: &Recipient,
        transfer_id: &str,
    ) -> Result<Option<Vec<u8>>, HostRefusal> {
        self.lock()
            .map_err(unavailable)?
            .query_row(
                "SELECT manifest FROM uploads
                 WHERE transfer_id=? AND tenant=? AND device=? AND fingerprint=?",
                params![transfer_id, r.tenant, r.device, r.fingerprint.as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(unavailable)
    }
    /// Only for an open upload of this device key. `Stored` means that the
    /// journal holds the outcome. Writes no audit row: the commit of an upload
    /// runs through `finish_change` with the action "upload", so each transfer
    /// has exactly one.
    pub(crate) fn finish_upload(
        &self,
        r: &Recipient,
        transfer_id: &str,
        end: UploadEnd,
    ) -> Result<(), HostRefusal> {
        let sql = match end {
            UploadEnd::Stored => {
                "UPDATE uploads SET state='done',time=unixepoch()
                 WHERE transfer_id=? AND tenant=? AND device=? AND fingerprint=? AND state='open'"
            }
            UploadEnd::Cancelled => {
                "DELETE FROM uploads
                 WHERE transfer_id=? AND tenant=? AND device=? AND fingerprint=? AND state='open'"
            }
        };
        let ended = self
            .lock()
            .map_err(unavailable)?
            .execute(
                sql,
                params![transfer_id, r.tenant, r.device, r.fingerprint.as_slice()],
            )
            .map_err(unavailable)?;
        if ended == 1 {
            Ok(())
        } else {
            Err(HostRefusal::Conflict)
        }
    }
    /// Ends what is past its limits. A started change is never removed here.
    /// `remove` deletes the files and answers whether they are gone; otherwise
    /// the row stays for the next run.
    pub(crate) fn expire(&self, mut remove: impl FnMut(Expired<'_>) -> bool) -> io::Result<()> {
        // `remove` may use the policy, so no guard is held while it runs.
        let (trash, uploads, leftovers) = {
            let db = self.lock()?;
            db.execute(
                "DELETE FROM changes WHERE state!='started' AND time<unixepoch()-?
                 AND rowid NOT IN (SELECT rowid FROM changes WHERE state!='started'
                                   ORDER BY time DESC,rowid DESC LIMIT ?)",
                [CHANGE_SECONDS, FINISHED_CHANGES],
            )
            .map_err(db_err)?;
            let trash = db
                .prepare(&format!(
                    "SELECT {TRASH_COLUMNS} FROM trash WHERE time<unixepoch()-?"
                ))
                .map_err(db_err)?
                .query_map([TRASH_SECONDS], trash_row)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let uploads = db
                .prepare(&format!(
                    "SELECT u.transfer_id,u.time FROM uploads u WHERE u.time<unixepoch()-?
                     OR (u.state='open' AND NOT EXISTS(SELECT 1 FROM writers w
                       WHERE w.export_id=u.export_id AND w.tenant=u.tenant AND w.device=u.device
                       AND w.fingerprint=u.fingerprint AND w.state='allowed' AND {WRITER_VALID}))"
                ))
                .map_err(db_err)?
                .query_map([UPLOAD_SECONDS], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let leftovers = db
                .prepare("SELECT export_id,place,time FROM leftovers WHERE time<unixepoch()-?")
                .map_err(db_err)?
                .query_map([LEFTOVER_SECONDS], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PathBuf::from(OsString::from_vec(row.get(1)?)),
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            (trash, uploads, leftovers)
        };
        for item in &trash {
            if remove(Expired::Trash(item)) {
                self.lock()?
                    .execute("DELETE FROM trash WHERE id=?", [&item.entry.trash_id])
                    .map_err(db_err)?;
            }
        }
        for (transfer_id, time) in &uploads {
            if remove(Expired::Upload(transfer_id)) {
                // An upload that was resumed meanwhile has a new time and stays.
                self.lock()?
                    .execute(
                        "DELETE FROM uploads WHERE transfer_id=? AND time=?",
                        params![transfer_id, time],
                    )
                    .map_err(db_err)?;
            }
        }
        for (export, place, time) in &leftovers {
            if remove(Expired::Leftover { export, place }) {
                // The same place may have been noted again meanwhile.
                self.lock()?
                    .execute(
                        "DELETE FROM leftovers WHERE export_id=? AND place=? AND time=?",
                        params![export, place.as_os_str().as_bytes(), time],
                    )
                    .map_err(db_err)?;
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn separate_connection_sees_grants_and_revocation_with_source_and_device_binding()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let writer = Policy::initialize(temp.path(), "source1")?;
        let reader = Policy::open(temp.path(), "source1")?;
        assert!(Policy::open(temp.path(), "source2").is_err());
        let recipient = Recipient {
            tenant: "tenant1".into(),
            device: "device1".into(),
            fingerprint: [1; 32],
        };
        let replaced = Recipient {
            fingerprint: [2; 32],
            ..recipient.clone()
        };
        assert!(reader.catalog(&recipient)?.is_empty());
        for rel in ["", "Documents"] {
            writer.share(
                &Export {
                    id: String::new(),
                    label: "Folder".into(),
                    relative: rel.into(),
                    identity: "fixture".into(),
                    generation: String::new(),
                },
                std::slice::from_ref(&recipient),
            )?;
        }
        assert_eq!(reader.catalog(&recipient)?.len(), 2);
        assert!(reader.catalog(&replaced)?.is_empty());
        writer.revoke(Revoke::Home)?;
        assert_eq!(
            reader.catalog(&recipient)?[0].relative,
            Path::new("Documents")
        );
        writer.revoke(Revoke::Device {
            tenant: "tenant1",
            device: "device1",
        })?;
        assert!(reader.catalog(&recipient)?.is_empty());
        Ok(())
    }

    #[test]
    fn state_directory_below_a_publicly_replaceable_parent_is_refused() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir()?;
        let parent = t.path().join("shared");
        let state = parent.join("policy");
        fs::create_dir_all(&state)?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        assert!(Policy::initialize(&state, "source").is_err());
        assert!(!state.join(DB).exists());
        Ok(())
    }

    fn private_dir() -> io::Result<tempfile::TempDir> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        Ok(temp)
    }
    fn device(name: &str, key: u8) -> Recipient {
        Recipient {
            tenant: "tenant".into(),
            device: name.into(),
            fingerprint: [key; 32],
        }
    }
    fn folder(relative: &str) -> Export {
        Export {
            id: String::new(),
            label: "Folder".into(),
            relative: relative.into(),
            identity: "fixture".into(),
            generation: String::new(),
        }
    }
    fn allow(policy: &Policy, r: &Recipient, id: &str) -> Result<(), HostRefusal> {
        policy.allow_writing(WriteConsent::local(
            LocalCommand::for_test(),
            r.clone(),
            id.into(),
        ))
    }
    fn confirm(policy: &Policy, r: &Recipient, id: &str) -> Result<(), HostRefusal> {
        let consent =
            WriteConsent::owner(r.clone(), id.into(), || true).ok_or(HostRefusal::Unavailable)?;
        policy.allow_writing(consent)
    }
    /// One shared folder whose only recipient may write.
    fn writable_folder() -> io::Result<(tempfile::TempDir, Policy, Recipient, String)> {
        let temp = private_dir()?;
        let policy = Policy::initialize(temp.path(), "source")?;
        let phone = device("phone", 1);
        let id = policy.share(&folder("Documents"), std::slice::from_ref(&phone))?;
        assert_eq!(allow(&policy, &phone, &id), Ok(()));
        Ok((temp, policy, phone, id))
    }
    fn result(change_id: &str) -> ChangeResult {
        ChangeResult {
            change_id: change_id.into(),
            origin: None,
            revision: Some("r2".into()),
            digest: Some([7; 32]),
            trash_id: None,
        }
    }
    fn entry<'a>(change_id: &'a str, export: &'a str, digest: &'a [u8; 32]) -> ChangeEntry<'a> {
        ChangeEntry {
            change_id,
            export,
            action: "edit",
            digest,
            temporary: Some(FileIdentity {
                device: u64::MAX,
                inode: 42,
            }),
        }
    }
    fn trash(id: &str, export: &str) -> TrashItem {
        TrashItem {
            entry: TrashEntry {
                trash_id: id.into(),
                origin: FileOrigin {
                    export: export.into(),
                    path: "old/report.txt".into(),
                },
                kind: EntryKind::File,
                size: None,
                revision: "r1".into(),
                deleted_at_ms: 1_700_000_000_000,
            },
            place: PathBuf::from(".trash").join(id),
        }
    }
    fn rows(policy: &Policy, table: &str) -> io::Result<i64> {
        policy
            .lock()?
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .map_err(db_err)
    }

    #[test]
    fn database_of_an_older_binary_opens_with_read_grants_only() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = private_dir()?;
        let file = temp.path().join(DB);
        let phone = device("phone", 1);
        {
            let db = Connection::open(&file).map_err(db_err)?;
            db.execute_batch(SCHEMA).map_err(db_err)?;
            db.execute("INSERT INTO publisher VALUES('source')", [])
                .map_err(db_err)?;
            db.execute(
                "INSERT INTO exports VALUES('e1','Docs',?,'fixture','g1')",
                [b"Documents".as_slice()],
            )
            .map_err(db_err)?;
            db.execute(
                "INSERT INTO grants VALUES('e1','tenant','phone',?)",
                [phone.fingerprint.as_slice()],
            )
            .map_err(db_err)?;
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        for _ in 0..2 {
            let policy = Policy::open(temp.path(), "source")?;
            assert!(policy.authorized(&phone, "e1")?.is_some());
            assert!(!policy.may_write(&phone, true, "e1")?);
            assert_eq!(
                policy.admin_list()?,
                ["e1  Docs  folder  tenant  phone  read"]
            );
            let version: i64 = policy
                .lock()?
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(db_err)?;
            assert_eq!(version, 1);
        }
        Ok(())
    }

    #[test]
    fn a_read_grant_alone_never_allows_writing() -> io::Result<()> {
        let temp = private_dir()?;
        let policy = Policy::initialize(temp.path(), "source")?;
        let phone = device("phone", 1);
        let id = policy.share(&folder("Documents"), std::slice::from_ref(&phone))?;
        assert!(!policy.may_write(&phone, true, &id)?);
        let refused = Err(HostRefusal::NotWritable);
        assert_eq!(
            policy.begin_change(&phone, true, &entry("c1", &id, &[1; 32])),
            refused
        );
        assert_eq!(rows(&policy, "changes")?, 0);
        assert_eq!(
            policy.begin_upload(&phone, true, "u1", &id, b"m"),
            Err(HostRefusal::NotWritable)
        );
        assert_eq!(
            policy.record_trash(&phone, true, &trash("t1", &id)),
            Err(HostRefusal::NotWritable)
        );
        assert!(matches!(
            policy.list_trash(&phone, true, &id, None),
            Err(HostRefusal::NotWritable)
        ));
        // Neither an unshared device nor another key can be given the right.
        for stranger in [device("tablet", 2), device("phone", 2)] {
            assert_eq!(allow(&policy, &stranger, &id), Err(HostRefusal::NotShared));
        }
        assert!(policy.revoke_writing(&device("tablet", 2), &id).is_err());
        Ok(())
    }

    #[test]
    fn a_right_ended_by_an_older_binary_never_revives() -> io::Result<()> {
        for by_share in [true, false] {
            let temp = private_dir()?;
            let policy = Policy::initialize(temp.path(), "source")?;
            let (phone, tablet) = (device("phone", 1), device("tablet", 2));
            let both = [phone.clone(), tablet.clone()];
            let id = policy.share(&folder("Documents"), &both)?;
            assert_eq!(allow(&policy, &phone, &id), Ok(()));
            // The older binary rotates the generation without knowing writers.
            policy
                .lock()?
                .execute(
                    "UPDATE exports SET generation=lower(hex(randomblob(16)))",
                    [],
                )
                .map_err(db_err)?;
            assert!(!policy.may_write(&phone, true, &id)?);
            if by_share {
                policy.share(&folder("Documents"), &both)?;
            } else {
                policy.revoke(Revoke::Device {
                    tenant: "tenant",
                    device: "tablet",
                })?;
            }
            assert!(policy.authorized(&phone, &id)?.is_some());
            assert!(!policy.may_write(&phone, true, &id)?);
            assert_eq!(allow(&policy, &phone, &id), Ok(()));
            assert!(policy.may_write(&phone, false, &id)?);
        }
        Ok(())
    }

    #[test]
    fn remaining_writers_keep_their_right_and_others_lose_it() -> io::Result<()> {
        let temp = private_dir()?;
        let policy = Policy::initialize(temp.path(), "source")?;
        let (phone, tablet) = (device("phone", 1), device("tablet", 2));
        let laptop = device("laptop", 3);
        let all = [phone.clone(), tablet.clone(), laptop.clone()];
        let id = policy.share(&folder("Documents"), &all)?;
        for r in &all {
            assert_eq!(allow(&policy, r, &id), Ok(()));
        }
        policy.revoke(Revoke::Grant {
            export: &id,
            tenant: "tenant",
            device: "laptop",
        })?;
        assert!(policy.may_write(&phone, false, &id)?);
        assert!(policy.may_write(&tablet, false, &id)?);
        assert!(!policy.may_write(&laptop, false, &id)?);
        // The tablet has a new key now, and the laptop returns for reading.
        let rotated = device("tablet", 9);
        policy.share(
            &folder("Documents"),
            &[phone.clone(), rotated.clone(), laptop.clone()],
        )?;
        assert!(policy.may_write(&phone, false, &id)?);
        for r in [&tablet, &rotated, &laptop] {
            assert!(!policy.may_write(r, true, &id)?);
        }
        policy.share(&folder("Documents"), std::slice::from_ref(&laptop))?;
        policy.share(&folder("Documents"), &all)?;
        assert!(!policy.may_write(&phone, true, &id)?);
        Ok(())
    }

    #[test]
    fn an_owner_confirmation_works_only_while_the_device_is_owner() -> io::Result<()> {
        let temp = private_dir()?;
        let policy = Policy::initialize(temp.path(), "source")?;
        let phone = device("phone", 1);
        let id = policy.share(&folder("Documents"), std::slice::from_ref(&phone))?;
        assert!(WriteConsent::owner(phone.clone(), id.clone(), || false).is_none());
        assert_eq!(confirm(&policy, &phone, &id), Ok(()));
        assert!(policy.may_write(&phone, true, &id)?);
        assert!(!policy.may_write(&phone, false, &id)?);
        assert!(policy.admin_list()?[0].ends_with("  phone  read, write while Owner"));
        // A role that could not be read for a moment costs nothing.
        assert!(policy.may_write(&phone, true, &id)?);
        assert_eq!(allow(&policy, &phone, &id), Ok(()));
        assert!(policy.may_write(&phone, false, &id)?);
        // A later confirmation never makes the local right depend on the role.
        assert_eq!(confirm(&policy, &phone, &id), Ok(()));
        assert!(policy.may_write(&phone, false, &id)?);
        assert!(policy.admin_list()?[0].ends_with("  phone  read, write"));
        Ok(())
    }

    #[test]
    fn only_the_local_command_lifts_a_local_block() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        assert!(!policy.writing_blocked(&phone, &id)?);
        policy.revoke_writing(&phone, &id)?;
        assert!(policy.writing_blocked(&phone, &id)?);
        assert!(policy.writing_blocked(&device("phone", 2), &id)?);
        assert!(!policy.writing_blocked(&device("tablet", 1), &id)?);
        assert!(policy.authorized(&phone, &id)?.is_some());
        assert!(!policy.may_write(&phone, true, &id)?);
        assert!(policy.admin_list()?[0].ends_with("  phone  read, writing blocked"));
        assert_eq!(confirm(&policy, &phone, &id), Err(HostRefusal::NotWritable));
        policy.revoke(Revoke::All)?;
        let rotated = device("phone", 2);
        for r in [&phone, &rotated] {
            policy.share(&folder("Documents"), std::slice::from_ref(r))?;
            assert_eq!(confirm(&policy, r, &id), Err(HostRefusal::NotWritable));
        }
        assert_eq!(allow(&policy, &rotated, &id), Ok(()));
        assert!(!policy.writing_blocked(&rotated, &id)?);
        assert!(policy.may_write(&rotated, false, &id)?);
        // Withdrawal works for the device even with an outdated key.
        policy.revoke_writing(&phone, &id)?;
        assert!(!policy.may_write(&rotated, true, &id)?);
        Ok(())
    }

    #[test]
    fn a_change_runs_once_and_keeps_its_answer() -> io::Result<()> {
        let (temp, policy, phone, id) = writable_folder()?;
        let digest = [1; 32];
        let change = entry("c1", &id, &digest);
        assert_eq!(policy.lookup_change(&phone, "c1", &digest), Ok(None));
        assert_eq!(policy.begin_change(&phone, false, &change), Ok(None));
        // After a restart the temporary file can still be compared.
        let restarted = Policy::open(temp.path(), "source")?;
        let started = || {
            Ok(Some(ChangeState::Started {
                temporary: change.temporary,
            }))
        };
        assert_eq!(restarted.lookup_change(&phone, "c1", &digest), started());
        assert_eq!(restarted.begin_change(&phone, false, &change), started());
        for (r, digest) in [
            (&phone, [2; 32]),
            (&device("tablet", 1), digest),
            (&device("phone", 2), digest),
        ] {
            assert_eq!(
                restarted.lookup_change(r, "c1", &digest),
                Err(HostRefusal::Conflict)
            );
            assert_eq!(
                restarted.begin_change(r, false, &entry("c1", &id, &digest)),
                Err(HostRefusal::Conflict)
            );
        }
        let done = |id: &str| ChangeOutcome::Done {
            result: result(id),
            bytes: 5,
        };
        assert_eq!(
            restarted.finish_change(&device("phone", 2), "c1", done("c1")),
            Err(HostRefusal::Conflict)
        );
        assert_eq!(
            restarted.finish_change(&phone, "c1", done("c2")),
            Err(HostRefusal::Unavailable)
        );
        // The effect has happened, so losing the right does not hide it.
        restarted.revoke_writing(&phone, &id)?;
        assert_eq!(restarted.finish_change(&phone, "c1", done("c1")), Ok(()));
        let stored = || Ok(Some(ChangeState::Done(result("c1"))));
        assert_eq!(policy.lookup_change(&phone, "c1", &digest), stored());
        assert_eq!(policy.begin_change(&phone, false, &change), stored());
        assert_eq!(
            policy.finish_change(&phone, "c1", ChangeOutcome::NotCommitted),
            Err(HostRefusal::Conflict)
        );
        let audit = policy.audit_list()?;
        let edits: Vec<_> = audit.iter().filter(|row| row.contains(" edit ")).collect();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].ends_with(" allow 5 B"));
        assert!(!audit.join("\n").contains(" c1 "));
        Ok(())
    }

    #[test]
    fn an_uncommitted_change_may_run_again_and_an_unknown_one_never() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        let digest = [1; 32];
        let mut change = entry("c1", &id, &digest);
        change.temporary = None;
        assert_eq!(policy.begin_change(&phone, false, &change), Ok(None));
        assert_eq!(
            policy.lookup_change(&phone, "c1", &digest),
            Ok(Some(ChangeState::Started { temporary: None }))
        );
        assert_eq!(
            policy.finish_change(&phone, "c1", ChangeOutcome::NotCommitted),
            Ok(())
        );
        assert!(!policy.audit_list()?.join("\n").contains(" edit "));
        assert_eq!(policy.begin_change(&phone, false, &change), Ok(None));
        assert_eq!(
            policy.finish_change(&phone, "c1", ChangeOutcome::Unknown),
            Ok(())
        );
        assert_eq!(
            policy.lookup_change(&phone, "c1", &digest),
            Err(HostRefusal::OutcomeUnknown)
        );
        assert_eq!(
            policy.begin_change(&phone, false, &change),
            Err(HostRefusal::OutcomeUnknown)
        );
        assert_eq!(
            policy.finish_change(&phone, "c1", ChangeOutcome::NotCommitted),
            Err(HostRefusal::Conflict)
        );
        let audit = policy.audit_list()?;
        let edits: Vec<_> = audit.iter().filter(|row| row.contains(" edit ")).collect();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].ends_with(" unknown 0 B"));
        Ok(())
    }

    #[test]
    fn trash_is_listed_in_pages_and_hidden_without_the_right() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        let tablet = device("tablet", 2);
        let other = policy.share(&folder("Pictures"), &[tablet.clone(), phone.clone()])?;
        assert_eq!(allow(&policy, &tablet, &other), Ok(()));
        for n in 0..=MAX_TRASH_ENTRIES {
            let item = trash(&format!("t{n}"), &id);
            assert_eq!(policy.record_trash(&phone, false, &item), Ok(()));
        }
        assert_eq!(
            policy.record_trash(&phone, false, &trash("t0", &id)),
            Err(HostRefusal::Conflict)
        );
        let page = |after: Option<&str>| {
            policy
                .list_trash(&phone, false, &id, after)
                .map_err(|_| io::Error::other("trash list refused"))
        };
        let (items, next) = page(None)?;
        assert_eq!(items.len(), MAX_TRASH_ENTRIES);
        assert_eq!(items[0].entry.trash_id, "t64");
        assert!(next.is_some());
        let (items, next) = page(next.as_deref())?;
        assert_eq!(items.len(), 1);
        assert!(next.is_none());
        let expected = trash("t0", &id);
        assert!(items[0].entry == expected.entry);
        assert_eq!(items[0].place, expected.place);
        assert!(matches!(
            policy.list_trash(&phone, false, &id, Some("next")),
            Err(HostRefusal::Reload)
        ));
        // Reading the other export is not enough, in either direction.
        assert_eq!(
            policy.record_trash(&tablet, false, &trash("o1", &other)),
            Ok(())
        );
        for (r, id) in [(&phone, "o1"), (&tablet, "t0"), (&phone, "none")] {
            assert!(matches!(policy.trash_item(r, true, id), Ok(None)));
            assert!(matches!(policy.take_trash(r, true, id), Ok(None)));
        }
        assert!(matches!(
            policy.trash_item(&tablet, false, "o1"),
            Ok(Some(_))
        ));
        assert!(matches!(
            policy.take_trash(&tablet, false, "o1"),
            Ok(Some(_))
        ));
        assert!(matches!(policy.take_trash(&tablet, false, "o1"), Ok(None)));
        Ok(())
    }

    #[test]
    fn uploads_are_bound_limited_and_end_with_the_right() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        let begin = |transfer: &str, manifest: &[u8]| {
            policy.begin_upload(&phone, false, transfer, &id, manifest)
        };
        assert_eq!(
            begin("u0", &[0; MAX_MANIFEST_BYTES + 1]),
            Err(HostRefusal::TooLarge)
        );
        for n in 0..OPEN_UPLOADS {
            assert_eq!(begin(&format!("u{n}"), b"m"), Ok(UploadState::Open));
        }
        assert_eq!(begin("u16", b"m"), Err(HostRefusal::Busy));
        assert_eq!(begin("u0", b"m"), Ok(UploadState::Open));
        assert_eq!(begin("u0", b"other"), Err(HostRefusal::Conflict));
        let rotated = device("phone", 2);
        assert_eq!(policy.upload_state(&rotated, true, "u0"), Ok(None));
        assert_eq!(policy.upload_manifest(&rotated, "u0"), Ok(None));
        assert_eq!(policy.upload_manifest(&phone, "u0"), Ok(Some(b"m".to_vec())));
        assert_eq!(
            policy.finish_upload(&rotated, "u0", UploadEnd::Cancelled),
            Err(HostRefusal::Conflict)
        );
        assert_eq!(
            policy.finish_upload(&phone, "u0", UploadEnd::Stored),
            Ok(())
        );
        assert_eq!(begin("u0", b"m"), Ok(UploadState::Done));
        assert_eq!(policy.upload_manifest(&phone, "u0"), Ok(Some(b"m".to_vec())));
        assert_eq!(
            policy.finish_upload(&phone, "u0", UploadEnd::Cancelled),
            Err(HostRefusal::Conflict)
        );
        assert_eq!(
            policy.finish_upload(&phone, "u1", UploadEnd::Cancelled),
            Ok(())
        );
        assert_eq!(policy.upload_state(&phone, false, "u1"), Ok(None));
        assert_eq!(begin("u16", b"m"), Ok(UploadState::Open));
        policy.revoke_writing(&phone, &id)?;
        assert_eq!(begin("u2", b"m"), Err(HostRefusal::NotWritable));
        assert_eq!(
            policy.upload_state(&phone, true, "u2"),
            Err(HostRefusal::NotWritable)
        );
        assert_eq!(
            policy.upload_state(&phone, false, "u0"),
            Ok(Some(UploadState::Done))
        );
        Ok(())
    }

    #[test]
    fn finished_changes_expire_only_past_both_limits() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        for change in ["old", "open"] {
            assert_eq!(
                policy.begin_change(&phone, false, &entry(change, &id, &[1; 32])),
                Ok(None)
            );
        }
        assert_eq!(
            policy.finish_change(&phone, "old", ChangeOutcome::Unknown),
            Ok(())
        );
        policy
            .lock()?
            .execute(
                "UPDATE changes SET time=unixepoch()-?",
                [CHANGE_SECONDS + DAY_SECONDS],
            )
            .map_err(db_err)?;
        policy.expire(|_| true)?;
        assert_eq!(rows(&policy, "changes")?, 2);
        policy
            .lock()?
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?)
                 INSERT INTO changes(change_id,tenant,device,fingerprint,export_id,action,digest,state)
                 SELECT 'new'||i,'tenant','phone',zeroblob(32),'e','edit',zeroblob(32),'done' FROM n",
                [FINISHED_CHANGES + 1],
            )
            .map_err(db_err)?;
        policy.expire(|_| true)?;
        // The recent ones stay although they are more than the newest 4096.
        assert_eq!(rows(&policy, "changes")?, FINISHED_CHANGES + 2);
        assert_eq!(policy.lookup_change(&phone, "old", &[1; 32]), Ok(None));
        assert!(matches!(
            policy.lookup_change(&phone, "open", &[1; 32]),
            Ok(Some(ChangeState::Started { .. }))
        ));
        Ok(())
    }

    #[test]
    fn expired_files_keep_their_row_until_they_are_gone() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        assert_eq!(
            policy.record_trash(&phone, false, &trash("t1", &id)),
            Ok(())
        );
        for transfer in ["old", "new"] {
            assert_eq!(
                policy.begin_upload(&phone, false, transfer, &id, b"m"),
                Ok(UploadState::Open)
            );
        }
        policy
            .lock()?
            .execute(
                "UPDATE uploads SET time=unixepoch()-? WHERE transfer_id='old'",
                [UPLOAD_SECONDS + DAY_SECONDS],
            )
            .map_err(db_err)?;
        let run = |gone: bool| -> io::Result<Vec<String>> {
            let mut seen = Vec::new();
            policy.expire(|expired| {
                // The callback may use the policy itself.
                assert!(policy.authorized(&phone, &id).is_ok());
                seen.push(match expired {
                    Expired::Trash(item) => item.entry.trash_id.clone(),
                    Expired::Upload(transfer) => transfer.to_owned(),
                    Expired::Leftover { export, place } => {
                        format!("{export}:{}", place.display())
                    }
                });
                gone
            })?;
            Ok(seen)
        };
        assert_eq!(run(false)?, ["t1", "old"]);
        assert_eq!(run(true)?, ["t1", "old"]);
        assert!(run(true)?.is_empty());
        // Without the right an open upload ends at once.
        policy.revoke_writing(&phone, &id)?;
        assert_eq!(run(true)?, ["new"]);
        assert_eq!(rows(&policy, "uploads")?, 0);
        assert_eq!(rows(&policy, "trash")?, 0);
        Ok(())
    }

    #[test]
    fn leftovers_expire_after_a_day_and_keep_their_row_until_they_are_gone() -> io::Result<()> {
        let (_temp, policy, _phone, id) = writable_folder()?;
        let places = [Path::new("Documents/old"), Path::new("Documents/new")];
        let note = |place: &Path| assert_eq!(policy.note_leftover(&id, place), Ok(()));
        let run = |gone: bool, again: bool| -> io::Result<Vec<PathBuf>> {
            let mut seen = Vec::new();
            policy.expire(|expired| {
                if let Expired::Leftover { export, place } = expired {
                    assert_eq!(export, id);
                    seen.push(place.to_owned());
                    if again {
                        note(place);
                    }
                }
                gone
            })?;
            Ok(seen)
        };
        let age = |place: &Path| {
            policy
                .lock()?
                .execute(
                    "UPDATE leftovers SET time=unixepoch()-? WHERE place=?",
                    params![LEFTOVER_SECONDS + 60, place.as_os_str().as_bytes()],
                )
                .map_err(db_err)
        };
        for place in places {
            note(place);
        }
        assert!(run(true, false)?.is_empty());
        age(places[0])?;
        assert_eq!(run(false, false)?, [places[0]]);
        // Noted again while it was removed: the new object keeps its row.
        assert_eq!(run(true, true)?, [places[0]]);
        assert_eq!(rows(&policy, "leftovers")?, 2);
        age(places[0])?;
        assert_eq!(run(true, false)?, [places[0]]);
        assert_eq!(rows(&policy, "leftovers")?, 1);
        assert_eq!(policy.forget_leftover("other", places[1]), Ok(()));
        assert_eq!(rows(&policy, "leftovers")?, 1);
        assert_eq!(policy.forget_leftover(&id, places[1]), Ok(()));
        assert_eq!(rows(&policy, "leftovers")?, 0);
        Ok(())
    }

    #[test]
    fn export_roots_include_exports_without_a_grant() -> io::Result<()> {
        let temp = private_dir()?;
        let policy = Policy::initialize(temp.path(), "source")?;
        for root in ["", "/", "Documents"] {
            policy.share(&folder(root), &[device("phone", 1)])?;
        }
        policy.revoke(Revoke::All)?;
        let mut roots: Vec<_> = policy
            .export_roots()?
            .into_iter()
            .map(|(_, root)| root)
            .collect();
        roots.sort();
        assert_eq!(roots, ["", "/", "Documents"].map(PathBuf::from));
        Ok(())
    }

    #[test]
    fn a_started_change_is_found_by_its_object_and_digest() -> io::Result<()> {
        let (_temp, policy, phone, id) = writable_folder()?;
        let digest = [0xab; 32];
        let change = entry("c1", &id, &digest);
        let object = change.temporary.ok_or_else(denied)?;
        assert_eq!(policy.begin_change(&phone, false, &change), Ok(None));
        let found = |object: FileIdentity, start: &str| {
            policy
                .started_by(object, start)
                .map(|found| found.map(|(r, id)| (r.device, r.fingerprint, id)))
        };
        let start = "ab".repeat(16);
        assert_eq!(
            found(object, &start),
            Ok(Some(("phone".into(), [1; 32], "c1".into())))
        );
        assert_eq!(found(object, &"ac".repeat(16)), Ok(None));
        let other = FileIdentity {
            inode: object.inode + 1,
            ..object
        };
        assert_eq!(found(other, &start), Ok(None));
        assert_eq!(
            policy.finish_change(&phone, "c1", ChangeOutcome::Unknown),
            Ok(())
        );
        assert_eq!(found(object, &start), Ok(None));
        Ok(())
    }
}
