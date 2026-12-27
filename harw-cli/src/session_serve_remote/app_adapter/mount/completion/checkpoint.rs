//! Retained head for a separately enrolled owner budget. Open existing only.
//! An independent owner must pin the expected head and protect this root from
//! rollback with the profile. A second path alone gives no such guarantee.
use crate::onion_rollover::PrivateDirectory;
use harw_app_adapter_worker::{
    ExecutionError as Error,
    execution::owner::{Assignment, Domain, Head, Ledger, OwnerConnection, Write},
};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, open_beneath, write_atomic_at_checked,
};
use std::{
    ffi::OsStr, fs::File, io::Read, os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf}, sync::{RwLock, RwLockReadGuard},
};

const LOCK: &str = "paired-owner.lock";
const RECORD: &str = "paired-owner-head-v1.json";
const LIMIT: u64 = 1024;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    scope: [u8; 32],
    revision: u64,
    digest: [u8; 32],
}

pub(in crate::session_serve_remote) struct Checkpoint {
    domain: Domain,
    scope: [u8; 32],
    database: PathBuf,
    book: (u64, u64),
    runtime: PrivateDirectory,
    retention: PrivateDirectory,
    writer: File,
    active: RwLock<Option<Head>>,
    // Pinned by enrollment. Nonblocking, no file, host or journal re-entry.
    enrolled: Box<dyn Fn(Domain) -> bool + Send + Sync>,
}

fn disjoint(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

// Do not open and close a second descriptor to an active SQLite file.
// That could release the process's POSIX byte-range locks on this inode.
fn book_id(runtime: &PrivateDirectory, db: &Path) -> Result<(u64, u64), Error> {
    use rustix::fs::{AtFlags, FileType, statat};
    let name = db.file_name().ok_or(Error::Denied)?;
    let stat = statat(runtime.dir.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| Error::Stale)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_nlink != 1 || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o077 != 0
    {
        return Err(Error::Denied);
    }
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

impl Checkpoint {
    pub(in crate::session_serve_remote) fn open_existing(
        profile: &Path, database: &Path, retained: &Path, domain: Domain, expected: Head,
        enrolled: impl Fn(Domain) -> bool + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let parent = database.parent().ok_or(Error::Denied)?;
        if !profile.is_absolute() || !database.is_absolute()
            || profile.components().any(|c| c == std::path::Component::ParentDir)
            || !disjoint(profile, retained) || !disjoint(parent, retained)
            || domain.owner == 0 || domain.incarnation == [0; 32] || domain.generation == 0
            || expected.revision == 0 || expected.digest == [0; 32] || !enrolled(domain)
        {
            return Err(Error::Denied);
        }
        let runtime = PrivateDirectory::open(parent).map_err(|_| Error::Denied)?;
        let book = book_id(&runtime, database)?;
        let retention = PrivateDirectory::open(retained).map_err(|_| Error::Denied)?;
        let identity = |dir: &PrivateDirectory| {
            dir.dir.metadata().map(|m| (m.dev(), m.ino())).map_err(|_| Error::Denied)
        };
        if identity(&runtime)? == identity(&retention)? { return Err(Error::Denied); }
        let writer = open_beneath(retention.dir.as_fd(), Path::new(LOCK), OpenMode::read_write())
            .map_err(|_| Error::Denied)?;
        retention.require_file(&writer).map_err(|_| Error::Denied)?;
        writer.try_lock().map_err(|_| Error::Busy)?;
        let bytes = serde_json::to_vec(&domain).map_err(|_| Error::Invalid)?;
        let scope = blake3::derive_key("harwness.paired.owner.checkpoint.v1", &bytes);
        let floor = Self {
            domain, scope, database: database.into(), book, runtime, retention, writer,
            active: RwLock::new(Some(expected)), enrolled: Box::new(enrolled),
        };
        floor.load_exact(expected)?;
        Ok(floor)
    }

    fn authorize(&self) -> Result<(), Error> {
        if !(self.enrolled)(self.domain) { return Err(Error::Revoked); }
        self.runtime.still_owned().map_err(|_| Error::Stale)?;
        if book_id(&self.runtime, &self.database)? != self.book {
            return Err(Error::Stale);
        }
        self.retention.still_owned().map_err(|_| Error::Stale)?;
        self.retention.require_file(&self.writer).map_err(|_| Error::Stale)?;
        if !self.retention.same_file(LOCK, &self.writer).map_err(|_| Error::Stale)? {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn load_exact(&self, expected: Head) -> Result<(), Error> {
        self.authorize()?;
        let file = self.retention.file(RECORD).map_err(|_| Error::Stale)?.ok_or(Error::Stale)?;
        let mut bytes = Vec::new();
        (&file).take(LIMIT + 1).read_to_end(&mut bytes).map_err(|_| Error::Stale)?;
        if bytes.len() as u64 > LIMIT { return Err(Error::Stale); }
        let row: Record = serde_json::from_slice(&bytes).map_err(|_| Error::Stale)?;
        if row.version != 1 || row.scope != self.scope || row.revision != expected.revision
            || row.digest != expected.digest
        {
            return Err(Error::Stale);
        }
        file.sync_all().map_err(|_| Error::Unknown)?;
        self.retention.dir.sync_all().map_err(|_| Error::Unknown)?;
        self.retention.require_file(&file).map_err(|_| Error::Stale)?;
        if !self.retention.same_file(RECORD, &file).map_err(|_| Error::Stale)? {
            return Err(Error::Stale);
        }
        self.authorize()
    }

    // Use outside all host and job locks, including both readback callbacks.
    pub(in crate::session_serve_remote) fn current(&self, domain: Domain) -> Result<Head, Error> {
        if domain != self.domain { return Err(Error::Stale); }
        let mut live = self.active.try_write().map_err(|_| Error::Busy)?;
        let head = live.take().ok_or(Error::Stale)?;
        self.load_exact(head)?;
        *live = Some(head);
        Ok(head)
    }

    /// The trusted caller holds the original owner authorization and database
    /// custody throughout. No SQL writer is held over the file replacement.
    /// Never repair SQL-ahead state by promoting a head found in the database.
    pub(in crate::session_serve_remote) fn commit(
        &self, ledger: &Ledger<'_>, db: &mut OwnerConnection, assignment: &Assignment<'_>,
        write: Write<'_>, current: impl FnMut() -> Result<u64, Error>,
    ) -> Result<Head, Error> {
        if !db.is_autocommit() || ledger.domain != self.domain { return Err(Error::Denied); }
        let file: String = db.query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'", [], |row| row.get(0),
        ).map_err(|_| Error::Denied)?;
        if Path::new(&file) != self.database.as_path() {
            return Err(Error::Denied);
        }
        let mut live = self.active.try_write().map_err(|_| Error::Busy)?;
        let prior = live.take().ok_or(Error::Stale)?;
        self.load_exact(prior)?;
        let proof = match ledger.commit(db, prior, assignment, write, current) {
            Ok(proof) => proof,
            Err(Error::Unknown) => return Err(Error::Unknown),
            Err(error) => {
                // No commit was attempted. The independently retained head
                // must still be current before allowing further operations.
                self.load_exact(prior)?;
                *live = Some(prior);
                return Err(error);
            }
        };
        // Any error after SQL commit leaves this handle permanently fenced.
        let next = proof.successor(self.domain, prior).map_err(|_| Error::Unknown)?;
        self.advance(prior, next).map_err(|_| Error::Unknown)?;
        *live = Some(next);
        Ok(next)
    }

    fn advance(&self, prior: Head, next: Head) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&Record {
            version: 1, scope: self.scope, revision: next.revision, digest: next.digest,
        }).map_err(|_| Error::Invalid)?;
        if bytes.len() as u64 > LIMIT { return Err(Error::Invalid); }
        let prior_file = self.retention.file(RECORD).map_err(|_| Error::Stale)?.ok_or(Error::Stale)?;
        self.load_exact(prior)?;
        match write_atomic_at_checked(
            self.retention.dir.as_fd(), OsStr::new(RECORD), &bytes, AtomicWriteOptions::private(),
            || {
                if self.authorize().is_err()
                    || self.retention.same_file(RECORD, &prior_file) != Ok(true)
                {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        ) {
            Ok(AtomicWriteOutcome::Committed) => self.load_exact(next),
            _ => Err(Error::Unknown),
        }
    }

    pub(super) fn verify_owner(&self, owner: u64) -> Result<(), Error> {
        if self.domain.owner != owner { return Err(Error::Denied); }
        self.current(self.domain).map(|_| ())
    }

    // Only this nonblocking check may run inside the final job write. Keep
    // the guard until the write actually returns, not just until validation.
    pub(in crate::session_serve_remote::app_adapter::mount) fn pin(&self, domain: Domain, expected: Head)
        -> Option<RwLockReadGuard<'_, Option<Head>>>
    {
        let guard = self.active.try_read().ok()?;
        (domain == self.domain && *guard == Some(expected) && (self.enrolled)(domain))
            .then_some(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write, os::unix::fs::{DirBuilderExt, OpenOptionsExt}};

    #[test]
    fn checkpoint_never_bootstraps_or_trusts_a_replaced_floor() -> Result<(), Error> {
        let root = tempfile::tempdir().map_err(|_| Error::Invalid)?;
        let profile = root.path().join("runtime");
        let retained = root.path().join("retained");
        for dir in [&profile, &retained] {
            fs::DirBuilder::new().mode(0o700).create(dir).map_err(|_| Error::Invalid)?;
        }
        let db = profile.join("owner.db");
        let make = |path: &Path| File::options().write(true).create_new(true)
            .mode(0o600).open(path).map_err(|_| Error::Invalid);
        make(&db)?;
        make(&retained.join(LOCK))?;
        let domain = Domain { owner: 1, incarnation: [3; 32], generation: 4 };
        let head = Head { revision: 5, digest: [6; 32] };
        let open = |scope, expected| Checkpoint::open_existing(
            &profile, &db, &retained, scope, expected, |_| true,
        );
        assert!(open(domain, head).is_err());
        let scope = blake3::derive_key("harwness.paired.owner.checkpoint.v1",
            &serde_json::to_vec(&domain).map_err(|_| Error::Invalid)?);
        let bytes = serde_json::to_vec(&Record {
            version: 1, scope, revision: head.revision, digest: head.digest,
        }).map_err(|_| Error::Invalid)?;
        let record = retained.join(RECORD);
        make(&record)?.write_all(&bytes).map_err(|_| Error::Invalid)?;
        assert!(open(Domain { generation: 5, ..domain }, head).is_err());
        assert!(open(domain, Head { revision: 6, ..head }).is_err());
        let floor = open(domain, head)?;
        assert!(open(domain, head).is_err());
        assert!(floor.current(domain)? == head);
        let pin = floor.pin(domain, head).ok_or(Error::Stale)?;
        assert!(matches!(floor.current(domain), Err(Error::Busy)));
        drop(pin);
        let next = Head { revision: 6, digest: [9; 32] };
        // Exercise only the descriptor-bound file replacement here.
        // Production requires a committed ledger proof before advance.
        floor.advance(head, next)?;
        assert!(floor.advance(head, next).is_err());
        drop(floor);
        let floor = open(domain, next)?;
        fs::write(&record, &bytes).map_err(|_| Error::Invalid)?;
        assert!(floor.current(domain).is_err());
        assert!(floor.pin(domain, next).is_none());
        drop(floor);
        assert!(open(domain, next).is_err());
        Ok(())
    }
}
