//! Exclude every transcript writer while confirming a handover. The normal
//! SessionLease intentionally shares a writer handle within one process.
//! A transfer must also refuse a writer in this process and must never
//! truncate the holder or follow a replaced path.

use harw_fsutil::read_dir_names;
use harw_session_host::uia_catalog::ThreadKey;
use harw_session_store::lease_path;
use harw_types::SessionId;
use std::{collections::BTreeSet, ffi::OsStr, fs::TryLockError, path::PathBuf};

use super::*;

pub(super) struct TransferLease {
    root: PathBuf,
    directory: File,
    lock_name: PathBuf,
    lock: File,
    transcript: PathBuf,
    before: Option<Stamp>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    inode: u64,
    length: u64,
    changed: (i64, i64),
}

fn stamp(dir: &File, name: &Path) -> Result<Option<Stamp>, HostError> {
    let file = match open_beneath(dir.as_fd(), name, OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure_private_regular(&file)?;
    let st = file.metadata()?;
    if st.nlink() != 1 || !same_file_at(dir.as_fd(), name, &file)? {
        return Err(HostError::Revoked);
    }
    Ok(Some(Stamp {
        dev: st.dev(),
        inode: st.ino(),
        length: st.len(),
        changed: (st.ctime(), st.ctime_nsec()),
    }))
}

impl TransferLease {
    /// One lease for each conversation, also for archived threads. A damaged
    /// list of threads refuses this.
    pub(super) fn acquire_all(
        instance: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Self>, HostError> {
        let threads = crate::personal_uia_threads::sessions(&open_private(instance)?, record)?;
        let root = instance.join("transcripts");
        std::iter::once(record.canonical_session.clone())
            .chain(threads)
            .map(|session| Self::acquire(&root, &session))
            .collect()
    }

    /// One lease for the canonical conversation and each thread that has files
    /// here. A restore must not read the list of threads, because it may be
    /// what has to be repaired.
    pub(super) fn acquire_present(
        instance: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Self>, HostError> {
        let root = instance.join("transcripts");
        // A running first message has a lease but no transcript yet. Both files
        // of one thread are one session, and a second lease would be refused.
        let mut names = BTreeSet::new();
        for name in read_dir_names(open_private(&root)?.as_fd())? {
            let path = Path::new(&name);
            if path
                .extension()
                .is_some_and(|kind| kind == "jsonl" || kind == "lease")
                && let Some(stem) = path.file_stem().and_then(OsStr::to_str)
            {
                names.insert(stem.to_owned());
            }
        }
        let threads = names
            .into_iter()
            .map(SessionId::from_str)
            .filter(|session| ThreadKey::from_session(session).is_some());
        std::iter::once(record.canonical_session.clone())
            .chain(threads)
            .map(|session| Self::acquire(&root, &session))
            .collect()
    }

    pub(super) fn acquire(root: &Path, session: &SessionId) -> Result<Self, HostError> {
        let directory = open_private(root)?;
        let name = |path: PathBuf| -> Result<PathBuf, HostError> {
            Ok(PathBuf::from(path.file_name().ok_or(HostError::Revoked)?))
        };
        let lock_name = name(lease_path(root, session)?)?;
        let transcript = name(TranscriptStore::new(root).transcript_path(session)?)?;
        let lock = open_beneath(
            directory.as_fd(),
            &lock_name,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        // Both std and the Linux session writer use an exclusive flock.
        // An independent open never inherits the writer's process registry.
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(HostError::Busy(
                    "Die Unterhaltung wird noch geschrieben.".into(),
                ));
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        let before = stamp(&directory, &transcript)?;
        let lease = Self {
            root: root.into(),
            directory,
            lock_name,
            lock,
            transcript,
            before,
        };
        lease.validate()?;
        Ok(lease)
    }

    pub(super) fn validate(&self) -> Result<(), HostError> {
        let root = open_private(&self.root)?;
        let pinned = self.directory.metadata()?;
        let current = root.metadata()?;
        ensure_private_regular(&self.lock)?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino())
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(root.as_fd(), &self.lock_name, &self.lock)?
            || stamp(&root, &self.transcript)? != self.before
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}
