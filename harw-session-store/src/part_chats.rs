//! Deletes the chats of one isolated part, and nothing else.
//!
//! # What goes and what stays
//! All content of the chats in `<root>/.isolated/<PartId>/` goes: transcripts,
//! sidecars, title indexes, quarantined copies, approvals and unfinished
//! temporary files. These stay:
//! - the part directory and every route, so that a deleted chat never looks
//!   like an ordinary or a new one;
//! - empty lock and lease files, because a lock on a removed file excludes
//!   nobody;
//! - everything outside of the part directory. That includes uploads and media
//!   which the host keeps for a chat, and the folder of the project.
//!
//! # Interruption
//! Every entry is classified before the first one is removed. An entry this
//! module does not know, or a chat that is routed elsewhere, refuses the whole
//! call. An interrupted call has only removed content of this part, and the
//! next call removes the rest. The transcript of a chat goes last.
//!
//! # Privacy
//! Own error texts name neither the part nor a path. The errors for a chat in
//! use carry its session id, so callers must not print them.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};

use harw_fsutil::{
    EntryType, entry_type_at, open_dir_at, open_dir_nofollow, read_dir_names, unlink_at,
};
use harw_types::{SessionId, SystemClock};
use jiff::{SignedDuration, Timestamp};

use crate::approval::{APPROVALS_DIR, ApprovalStore};
use crate::error::{SessionStoreError, SessionStoreResult};
use crate::lease::{HolderKind, LEASE_EXT, SessionLease, peek_holder};
use crate::meta::META_EXTENSION;
use crate::session_route::{PartId, SessionRouteError, part_sessions_root, session_part};
use crate::store::{TRANSCRIPT_EXT, lock_transcript, safe_session_component};
use crate::title_seed::TITLE_SEED_SUFFIX;

/// Marker in the name of a damaged file that was put aside.
const QUARANTINE: &str = ".corrupt-";

/// Name of the lock of one approval directory.
const APPROVAL_LOCK: &str = ".lock";

/// An approval that waits for the owner keeps a chat from being deleted, no
/// matter how old it is. The host keeps them open for the same ten years.
const APPROVAL_TTL: SignedDuration = SignedDuration::from_hours(24 * 365 * 10);

/// Whether all chats of `part` could be deleted now. Changes nothing.
///
/// # Errors
/// - [`SessionStoreError::LeaseHeld`]: a chat runs, or it waits for an
///   approval; the holder is then unknown.
/// - [`SessionRouteError::Unverifiable`]: the part holds something unknown, or
///   an approval cannot be read.
/// - [`SessionStoreError::Io`].
pub fn check_part_chats_idle(root: &Path, part: &PartId) -> SessionStoreResult<()> {
    let Some(path) = part_sessions_root(root, part)? else {
        return Ok(());
    };
    let contents = Contents::read(root, part, &path)?;
    contents.require_free(root)?;
    let approvals = ApprovalStore::with_ttl(root, APPROVAL_TTL);
    for (id, chat) in &contents.chats {
        if chat.approvals.is_empty() {
            continue;
        }
        let session = SessionId::from_str(id);
        let open = approvals
            .pending_for_session(&session, &SystemClock)
            .map_err(|_| unverifiable("an approval of a chat cannot be read"))?;
        if !open.is_empty() {
            return Err(SessionStoreError::LeaseHeld {
                session,
                holder: None,
            });
        }
    }
    Ok(())
}

/// Deletes all chats of `part` and returns how many this call removed.
///
/// Call it only after the part was closed for new chats. Repeating the call is
/// allowed and completes an interrupted one. It looks at leases and locks, but
/// not at open approvals: those belong to the decision of the owner, which
/// [`check_part_chats_idle`] prepares.
///
/// # Errors
/// - [`SessionStoreError::LeaseHeld`], [`SessionStoreError::LockContended`]: a
///   chat is in use. Nothing further was touched.
/// - [`SessionRouteError::Unverifiable`]: the part holds something unknown, and
///   nothing was removed; or new content appeared meanwhile.
/// - [`SessionStoreError::Io`].
///
/// # Concurrency
/// Each chat is removed under its lease and then its transcript lock, the order
/// of every writer.
pub fn delete_part_chats(root: &Path, part: &PartId) -> SessionStoreResult<usize> {
    let Some(path) = part_sessions_root(root, part)? else {
        return Ok(0);
    };
    let contents = Contents::read(root, part, &path)?;
    contents.require_free(root)?;

    let mut removed = 0;
    for (id, chat) in &contents.chats {
        if !chat.is_empty() && contents.remove(root, &path, id, chat)? {
            removed += 1;
        }
    }
    for name in &contents.leftovers {
        unlink(&contents.directory, name)?;
    }
    contents.directory.sync_all()?;

    let rest = Contents::read(root, part, &path)?;
    if !rest.leftovers.is_empty() || rest.chats.values().any(|chat| !chat.is_empty()) {
        return Err(unverifiable("a chat was written during the deletion"));
    }
    Ok(removed)
}

/// The removable files of one chat. Both lists are empty for a chat of which
/// only locks are left.
#[derive(Default)]
struct Chat {
    files: Vec<String>,
    approvals: Vec<String>,
}

impl Chat {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.approvals.is_empty()
    }
}

/// Everything found in one part. All names are relative to the open directory.
struct Contents {
    directory: File,
    approvals: Option<File>,
    chats: BTreeMap<String, Chat>,
    leftovers: Vec<String>,
}

impl Contents {
    /// Fails on the first entry that is not a known file of a chat of `part`.
    fn read(root: &Path, part: &PartId, path: &Path) -> SessionStoreResult<Self> {
        let mut contents = Self {
            directory: File::from(open_dir_nofollow(path)?),
            approvals: None,
            chats: BTreeMap::new(),
            leftovers: Vec::new(),
        };
        for name in read_dir_names(contents.directory.as_fd())? {
            let name = text(name)?;
            match entry_type_at(contents.directory.as_fd(), Path::new(&name))? {
                // The temporary file of a writer that finished meanwhile.
                None => {}
                Some(EntryType::File) if is_temporary(&name) => contents.leftovers.push(name),
                Some(EntryType::File) => {
                    let (id, content) = classify(&name).ok_or_else(unknown)?;
                    let chat = contents.chat(root, part, id)?;
                    if content {
                        chat.files.push(name);
                    }
                }
                Some(EntryType::Dir) if name == APPROVALS_DIR => {
                    contents.read_approvals(root, part)?;
                }
                Some(_) => return Err(unknown()),
            }
        }
        let transcript = format!(".{TRANSCRIPT_EXT}");
        for chat in contents.chats.values_mut() {
            // Stable, so only the transcript moves to the end.
            chat.files.sort_by_key(|name| name.ends_with(&transcript));
        }
        Ok(contents)
    }

    fn read_approvals(&mut self, root: &Path, part: &PartId) -> SessionStoreResult<()> {
        let approvals = open_dir_at(self.directory.as_fd(), Path::new(APPROVALS_DIR))?;
        for id in read_dir_names(approvals.as_fd())? {
            let id = text(id)?;
            let directory = open_dir_at(approvals.as_fd(), Path::new(&id))?;
            let mut files = Vec::new();
            for name in read_dir_names(directory.as_fd())? {
                let name = text(name)?;
                match entry_type_at(directory.as_fd(), Path::new(&name))? {
                    None => {}
                    Some(EntryType::File) if name == APPROVAL_LOCK => {}
                    Some(EntryType::File) => files.push(name),
                    Some(_) => return Err(unknown()),
                }
            }
            self.chat(root, part, &id)?.approvals = files;
        }
        self.approvals = Some(approvals);
        Ok(())
    }

    /// The entry of `id`, after its route was checked once.
    fn chat(&mut self, root: &Path, part: &PartId, id: &str) -> SessionStoreResult<&mut Chat> {
        if !self.chats.contains_key(id) {
            let session = SessionId::from_str(id);
            safe_session_component(&session).map_err(|_| unknown())?;
            if session_part(root, &session)?.as_ref() != Some(part) {
                return Err(unverifiable("a chat is not routed to its part"));
            }
        }
        Ok(self.chats.entry(id.to_owned()).or_default())
    }

    /// Fails if this or another process has one of the chats in use.
    fn require_free(&self, root: &Path) -> SessionStoreResult<()> {
        for id in self.chats.keys() {
            let session = SessionId::from_str(id);
            if let Some(holder) = peek_holder(root, &session)? {
                return Err(SessionStoreError::LeaseHeld {
                    session,
                    holder: Some(holder),
                });
            }
        }
        Ok(())
    }

    /// Removes the content of one chat. `false` if it was already gone.
    fn remove(&self, root: &Path, path: &Path, id: &str, chat: &Chat) -> SessionStoreResult<bool> {
        let session = SessionId::from_str(id);
        let _lease = own_lease(root, &session)?;
        let _lock = lock_transcript(&transcript(path, id), &session)?;
        let mut removed = false;
        if let Some(approvals) = &self.approvals
            && !chat.approvals.is_empty()
        {
            let directory = open_dir_at(approvals.as_fd(), Path::new(id))?;
            for name in &chat.approvals {
                removed |= unlink(&directory, name)?;
            }
            directory.sync_all()?;
        }
        for name in &chat.files {
            removed |= unlink(&self.directory, name)?;
        }
        self.directory.sync_all()?;
        Ok(removed)
    }
}

fn transcript(path: &Path, id: &str) -> PathBuf {
    path.join(format!("{id}.{TRANSCRIPT_EXT}"))
}

/// A lease that nobody else in this process shares.
fn own_lease(root: &Path, session: &SessionId) -> SessionStoreResult<SessionLease> {
    let held = |lease: &SessionLease| SessionStoreError::LeaseHeld {
        session: session.clone(),
        holder: Some(lease.holder().clone()),
    };
    if let Some(lease) = SessionLease::held_here(root, session) {
        return Err(held(&lease));
    }
    let before = Timestamp::now();
    let lease = SessionLease::acquire(root, session, HolderKind::Job)?;
    // `acquire` returns the handle of another thread that was faster. That one
    // names the other holder.
    if lease.holder().kind != HolderKind::Job || lease.holder().since < before {
        return Err(held(&lease));
    }
    Ok(lease)
}

/// Session id of a file name, and whether the file has content of the chat.
/// `None` for a name that no writer of this crate uses.
fn classify(name: &str) -> Option<(&str, bool)> {
    let (id, suffix) = name.split_once('.')?;
    let seed = TITLE_SEED_SUFFIX.strip_prefix('.')?;
    let seed_stem = seed.strip_suffix(".json")?;
    let base = suffix
        .split_once(QUARANTINE)
        .map_or(suffix, |(base, _)| base);
    if base == TRANSCRIPT_EXT
        || base == META_EXTENSION
        || base == seed
        || base.strip_prefix(seed_stem) == Some(".revoked")
    {
        return Some((id, true));
    }
    let locks = suffix == LEASE_EXT
        || suffix == "meta.lock"
        || suffix.strip_suffix(".lock").is_some_and(|locked| {
            // The title index is locked like a transcript of its own.
            locked == TRANSCRIPT_EXT
                || locked.strip_suffix(TRANSCRIPT_EXT) == Some(&seed[..=seed_stem.len()])
        });
    locks.then_some((id, false))
}

/// Unfinished atomic write of `tempfile` or of `harw-fsutil`. No session id
/// starts with a dot.
fn is_temporary(name: &str) -> bool {
    name.starts_with(".tmp") || (name.starts_with('.') && name.ends_with(".tmp"))
}

/// `false` if the file is already gone.
fn unlink(directory: &File, name: &str) -> SessionStoreResult<bool> {
    match unlink_at(directory.as_fd(), Path::new(name)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn text(name: std::ffi::OsString) -> SessionStoreResult<String> {
    name.into_string().map_err(|_| unknown())
}

fn unknown() -> SessionStoreError {
    unverifiable("a part holds an unknown entry")
}

fn unverifiable(detail: &'static str) -> SessionStoreError {
    SessionRouteError::Unverifiable { detail }.into()
}

#[cfg(test)]
mod tests;
