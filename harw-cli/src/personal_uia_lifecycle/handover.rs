//! Exclude every transcript writer while confirming a handover. The normal
//! SessionLease intentionally shares a writer handle within one process.
//! A transfer must also refuse a writer in this process and must never
//! truncate the holder or follow a replaced path.

use harw_session_host::uia_catalog::ThreadKey;
use harw_session_store::{lease_path, session_part};
use harw_types::SessionId;
use std::{ffi::OsStr, fs::TryLockError};

use super::*;

pub(super) struct TransferLease {
    /// The directory that holds the files of this conversation.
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

/// The sessions with a transcript or a lease in one directory. A running first
/// message has a lease but no transcript yet. Both files of one conversation
/// are one session, and a second lease would be refused.
fn present(directory: &File) -> Result<BTreeSet<String>, HostError> {
    let mut names = BTreeSet::new();
    for name in read_dir_names(directory.as_fd())? {
        let path = Path::new(&name);
        if path
            .extension()
            .is_some_and(|kind| kind == "jsonl" || kind == "lease")
            && let Some(stem) = path.file_stem().and_then(OsStr::to_str)
        {
            names.insert(stem.to_owned());
        }
    }
    Ok(names)
}

/// The isolated part of a conversation. An unverifiable route refuses.
fn part_of(root: &Path, session: &SessionId) -> Result<Option<PartId>, HostError> {
    session_part(root, session).map_err(|_| HostError::Revoked)
}

impl TransferLease {
    /// One lease for each conversation, also for archived threads and those of
    /// isolated projects. A damaged list of threads refuses this.
    pub(super) fn acquire_all(
        instance: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Self>, HostError> {
        let threads = crate::personal_uia_threads::sessions(&open_private(instance)?, record)?;
        Self::acquire_each(&instance.join(TRANSCRIPTS), record, threads)
    }

    /// One lease for the canonical conversation, each thread that has files
    /// here and the conversations of isolated projects. A restore must not read
    /// the list of threads, because it may be what has to be repaired.
    pub(super) fn acquire_present(
        instance: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Self>, HostError> {
        let root = instance.join(TRANSCRIPTS);
        let threads = present(&open_private(&root)?)?
            .into_iter()
            .map(SessionId::from_str)
            .filter(|session| ThreadKey::from_session(session).is_some());
        Self::acquire_each(&root, record, threads)
    }

    /// The canonical conversation and the threads never belong to a project.
    fn acquire_each(
        root: &Path,
        record: &PersonalUiaRecord,
        threads: impl IntoIterator<Item = SessionId>,
    ) -> Result<Vec<Self>, HostError> {
        let mut leases = Vec::new();
        for session in std::iter::once(record.canonical_session.clone()).chain(threads) {
            if part_of(root, &session)?.is_some() {
                return Err(HostError::Revoked);
            }
            leases.push(Self::acquire(root, &session)?);
        }
        leases.extend(Self::acquire_projects(root)?);
        Ok(leases)
    }

    /// One lease for each conversation of an isolated project that has files
    /// here. A route stays after its conversation was deleted. It is checked,
    /// but nothing is created for it.
    pub(super) fn acquire_projects(root: &Path) -> Result<Vec<Self>, HostError> {
        let directory = open_private(root)?;
        let Some(isolated) = real_directory(&directory, ISOLATED)? else {
            return Ok(Vec::new());
        };
        if let Some(routes) = real_directory(&isolated, ROUTES)? {
            for name in read_dir_names(routes.as_fd())? {
                // The temporary file of an unfinished route binds nothing.
                let Some(id) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(ROUTE_SUFFIX))
                else {
                    continue;
                };
                part_of(root, &SessionId::from_str(id))?.ok_or(HostError::Revoked)?;
            }
        }
        let mut leases = Vec::new();
        for part in parts_below(&directory, ISOLATED)? {
            let folder = real_directory(&isolated, part.as_str())?.ok_or(HostError::Revoked)?;
            for id in present(&folder)? {
                let session = SessionId::from_str(id);
                if part_of(root, &session)?.as_ref() != Some(&part) {
                    return Err(HostError::Revoked);
                }
                leases.push(Self::acquire(root, &session)?);
            }
        }
        Ok(leases)
    }

    pub(super) fn acquire(root: &Path, session: &SessionId) -> Result<Self, HostError> {
        let lock = lease_path(root, session)?;
        let transcript = TranscriptStore::new(root).transcript_path(session)?;
        // The route decides about the directory, not the caller.
        let folder = lock.parent().ok_or(HostError::Revoked)?.to_path_buf();
        if transcript.parent() != Some(folder.as_path()) {
            return Err(HostError::Revoked);
        }
        let directory = open_private(&folder)?;
        let name = |path: PathBuf| -> Result<PathBuf, HostError> {
            Ok(PathBuf::from(path.file_name().ok_or(HostError::Revoked)?))
        };
        let lock_name = name(lock)?;
        let transcript = name(transcript)?;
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
            root: folder,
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
