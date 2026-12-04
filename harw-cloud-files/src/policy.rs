//! Owner-only SQLite policy. Independent CLI and listener processes observe the
//! same committed grant/generation on every bounded browse operation.
use crate::boundary::denied;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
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
pub(crate) struct Policy {
    db: Mutex<Connection>,
    _dir: File,
}
#[derive(Clone, Debug)]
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
            "SELECT id,label,length(root)=0,tenant,device FROM exports LEFT JOIN grants ON id=export_id
             ORDER BY length(root)!=0,label,id,tenant,device",
        ).map_err(db_err)?;
        q.query_map([], |r| {
            Ok(format!(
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
            ))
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
                if r.get::<_, bool>(5)? {
                    "allow"
                } else {
                    "deny"
                },
                r.get::<_, i64>(6)?
            ))
        })
        .map_err(db_err)?
        .collect::<Result<_, _>>()
        .map_err(db_err)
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
}
