//! The trash of an account, permanent removal, and what is cleaned up later.
//!
//! `.harw-trash/<id>/<name>` in the account's home holds one deleted item, so
//! deleting is a rename within one file system. The database lists the items.
use super::{
    COMMIT, Found, GONE, NEW, Place, Report, Result, Run, Source, Step, Turn, changed,
    empty_result, identity_at, leaf, lock, missing, unavailable, write_error,
};
use crate::{
    boundary::{Account, denied, holds_mount, raw_directory},
    policy::{ChangeOutcome, Policy, TrashItem},
};
use harw_fsutil::{
    ensure_not_shared_writable, mkdir_at, read_dir_names, rename_noreplace_at, unlink_at,
};
use harw_protocol::{
    cloud_files::EntryKind,
    cloud_files_v2::{Change, ChangeResult, Expected, HostRefusal, TrashEntry, valid_id},
};
use rustix::{
    fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags, chmodat, openat, openat2, statat, unlinkat},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(super) const TRASH: &str = ".harw-trash";
/// A count that takes longer is refused, never shortened.
const COUNT_LIMIT: Duration = Duration::from_secs(10);
const MAX_DEPTH: usize = 256;

/// The existing trash. Nobody else may look into it or put anything there.
fn open_trash(base: &File) -> io::Result<File> {
    let trash = raw_directory(base, Path::new(TRASH))?;
    let meta = trash.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(denied());
    }
    Ok(trash)
}
/// Removes the folder of one item, but only if it is empty.
fn remove_empty_place(base: &File, id: &str) -> io::Result<()> {
    let trash = match raw_directory(base, Path::new(TRASH)) {
        Err(error) if missing(&error) => return Ok(()),
        opened => opened?,
    };
    match unlinkat(&trash, id, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}
/// Holds an item without following it or opening a device.
fn pinned(folder: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(
        folder,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// Removes a file, a link itself, or a whole folder. A missing name is fine.
/// Never follows a link and never enters another mount.
pub(super) fn remove_tree(folder: &File, name: &OsStr) -> io::Result<()> {
    remove_level(folder, name, MAX_DEPTH)
}
fn remove_level(folder: &File, name: &OsStr, depth: usize) -> io::Result<()> {
    let stat = match statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(errno) => return Err(errno.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return unlink_at(folder.as_fd(), Path::new(name));
    }
    let depth = depth
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("the folder is nested too deeply"))?;
    let inner = {
        let held: File = openat2(
            folder,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH
                | ResolveFlags::NO_SYMLINKS
                | ResolveFlags::NO_MAGICLINKS
                | ResolveFlags::NO_XDEV,
        )?
        .into();
        let mode = held.metadata()?.mode() & 0o7777;
        if mode & 0o700 != 0o700 {
            // Through the verified process fd table, so exactly this folder is
            // changed even if its name now leads elsewhere.
            chmodat(
                rustix_linux_procfs::proc_self_fd()?,
                held.as_raw_fd().to_string(),
                Mode::from_raw_mode(mode | 0o700),
                AtFlags::empty(),
            )?;
        }
        raw_directory(&held, Path::new(""))?
    };
    for name in read_dir_names(inner.as_fd())? {
        remove_level(&inner, &name, depth)?;
    }
    unlinkat(folder, name, AtFlags::REMOVEDIR)?;
    Ok(())
}
/// Removes a hidden object of the host. Its row stays if that fails, and
/// `clean_up` tries again.
pub(super) fn destroy(
    policy: &Policy,
    export: &str,
    folder: &File,
    name: &OsStr,
    leftover: &Path,
) {
    if remove_tree(folder, name).is_ok() {
        let _ = policy.forget_leftover(export, leftover);
    }
}

impl Run<'_> {
    pub(super) fn delete(
        &self,
        change: &Change,
        permanent: bool,
        include_hidden: bool,
    ) -> Result<ChangeResult> {
        let Found {
            object,
            metadata,
            known,
            place: from,
        } = self.find(change)?;
        if metadata.is_dir() {
            let path = self.prefix.join(&known.path);
            self.refuse_private(&object, &path)?;
            // It could never be emptied again.
            if holds_mount(&self.account.home.join(&path)).map_err(unavailable)? {
                return Err(HostRefusal::Unsupported);
            }
            if !include_hidden {
                let count = self.hidden_entries(&object, &path, Instant::now() + COUNT_LIMIT)?;
                if count > 0 {
                    return Err(HostRefusal::HiddenContent { count });
                }
            }
        }
        let policy = self.host.policy;
        if permanent {
            let leftover = self.leftover(GONE, &known.path);
            let to = Place {
                folder: from.folder.try_clone().map_err(unavailable)?,
                name: self.hidden_name(GONE),
                source: Source::Export(known.path.clone()),
            };
            policy.note_leftover(&self.export.id, &leftover)?;
            let step = Step {
                object,
                from,
                to,
                known: Some(known),
                replace: false,
                report: Report::Gone,
            };
            return self.carry_out(change, &step, || self.forget(&leftover));
        }
        let folder = self.trash_place()?;
        let inside = Path::new(TRASH).join(&self.tag);
        let deleted_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(unavailable)?;
        let item = TrashItem {
            entry: TrashEntry {
                trash_id: self.tag.clone(),
                origin: change.origin.clone(),
                kind: if metadata.is_dir() {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                size: metadata.is_file().then_some(metadata.len()),
                revision: known.revision.clone(),
                deleted_at_ms: u64::try_from(deleted_at.as_millis()).map_err(unavailable)?,
            },
            place: inside.join(&from.name),
        };
        let undo = || {
            // Without the right the row stays until its time is over.
            let _ = self.discard_trash();
        };
        if let Err(refusal) = policy.record_trash(self.device, (self.owner)(), &item) {
            undo();
            return Err(refusal);
        }
        let step = Step {
            object,
            to: Place {
                folder,
                name: from.name.clone(),
                source: Source::Trash(inside),
            },
            from,
            known: Some(known),
            replace: false,
            report: Report::Trashed,
        };
        self.carry_out(change, &step, undo)
    }
    pub(super) fn restore(&self, change: &Change, trash_id: &str) -> Result<ChangeResult> {
        let item = self.trash_row(trash_id)?;
        if item.entry.origin.export != change.origin.export {
            return Err(HostRefusal::Unsupported);
        }
        let path = change.origin.path.as_str();
        let is_folder = item.entry.kind == EntryKind::Directory;
        self.may_name(path, is_folder)?;
        self.existing_trash()?;
        let inside = item.place.parent().ok_or(HostRefusal::Changed)?;
        let source = Source::Trash(inside.to_owned());
        let from = Place {
            folder: self.open_source(&self.root, &source).map_err(changed)?,
            name: leaf(&item.place)?.to_owned(),
            source,
        };
        let object = pinned(&from.folder, &from.name).map_err(changed)?;
        let metadata = object.metadata().map_err(changed)?;
        let ordinary = metadata.is_dir() || metadata.is_file() && metadata.nlink() == 1;
        if !ordinary || metadata.is_dir() != is_folder {
            return Err(HostRefusal::Changed);
        }
        if is_folder {
            self.refuse_private(&object, &item.place)?;
        }
        let step = Step {
            object,
            from,
            to: self.target(path)?,
            known: None,
            replace: false,
            report: Report::Moved { path: path.into() },
        };
        self.carry_out(change, &step, || {})
    }
    /// Removes one item of the trash for good.
    pub(super) fn purge(&self, change: &Change, trash_id: &str) -> Result<ChangeResult> {
        let Expected::Revision { revision, digest } = &change.expected else {
            return Err(HostRefusal::Unsupported);
        };
        if digest.is_some() {
            return Err(HostRefusal::Unsupported);
        }
        let item = self.trash_row(trash_id)?;
        // The move into the trash changed the ctime, so the recorded revision
        // counts and not the one of the item now.
        if item.entry.origin != change.origin || item.entry.revision != *revision {
            return Err(HostRefusal::Changed);
        }
        let trash = self.existing_trash()?;
        let object = raw_directory(&trash, Path::new(trash_id)).map_err(changed)?;
        let to = Place {
            folder: trash.try_clone().map_err(unavailable)?,
            name: self.hidden_name(GONE),
            source: Source::Trash(TRASH.into()),
        };
        let leftover = Path::new(TRASH).join(&to.name);
        self.host
            .policy
            .note_leftover(&self.export.id, &leftover)?;
        let step = Step {
            object,
            from: Place {
                folder: trash,
                name: trash_id.into(),
                source: Source::Trash(TRASH.into()),
            },
            to,
            known: None,
            replace: false,
            report: Report::Gone,
        };
        self.carry_out(change, &step, || self.forget(&leftover))
    }

    fn trash_row(&self, trash_id: &str) -> Result<TrashItem> {
        self.host
            .policy
            .trash_item(self.device, (self.owner)(), trash_id)?
            .ok_or(HostRefusal::Changed)
    }
    fn existing_trash(&self) -> Result<File> {
        open_trash(self.account.base()).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                HostRefusal::Changed
            } else {
                HostRefusal::NoTrash
            }
        })
    }
    /// A new, empty folder for the item of this change.
    fn trash_place(&self) -> Result<File> {
        let base = self.account.base();
        ensure_not_shared_writable(base.as_fd()).map_err(|error| write_error(&error))?;
        match mkdir_at(base.as_fd(), Path::new(TRASH), 0o700) {
            Ok(true) => base.sync_all().map_err(unavailable)?,
            Ok(false) => {}
            Err(error) => {
                return Err(match write_error(&error) {
                    HostRefusal::NoSpace => HostRefusal::NoSpace,
                    _ => HostRefusal::NoTrash,
                });
            }
        }
        let trash = open_trash(base).map_err(|_| HostRefusal::NoTrash)?;
        // Left by an attempt that ended before its journal entry.
        self.discard_trash()?;
        let name = Path::new(&self.tag);
        let made = mkdir_at(trash.as_fd(), name, 0o700)
            .and_then(|_| trash.sync_all())
            .and_then(|()| raw_directory(&trash, name));
        made.map_err(|error| {
            let _ = remove_empty_place(base, &self.tag);
            write_error(&error)
        })
    }
    /// Undoes `trash_place` and the row of a deletion that did not happen. An
    /// item that lies there keeps both.
    pub(super) fn discard_trash(&self) -> Result<()> {
        remove_empty_place(self.account.base(), &self.tag).map_err(|error| {
            match write_error(&error) {
                HostRefusal::Exists => HostRefusal::Conflict,
                refusal => refusal,
            }
        })?;
        self.host
            .policy
            .take_trash(self.device, (self.owner)(), &self.tag)?;
        Ok(())
    }
    /// After an item has left its place in the trash.
    pub(super) fn empty_trash_place(&self, trash_id: &str) {
        let _ = self
            .host
            .policy
            .take_trash(self.device, (self.owner)(), trash_id);
        let _ = remove_empty_place(self.account.base(), trash_id);
    }

    /// Refuses a folder that is or contains a private object or the root of any
    /// export. Its content would lose the protection of its old path. `path` is
    /// relative to the account's home.
    pub(super) fn refuse_private(&self, folder: &File, path: &Path) -> Result<()> {
        let literal = self.account.home.join(path);
        if self
            .account
            .holds_private(folder, &literal)
            .map_err(unavailable)?
        {
            return Err(HostRefusal::HoldsPrivatePath);
        }
        // Every other export lies in the ordinary account, also while this
        // change runs in the filesystem export.
        let home = &self.host.account.home;
        let roots = self.host.policy.export_roots().map_err(unavailable)?;
        if roots
            .iter()
            .any(|(_, root)| home.join(root).starts_with(&literal))
        {
            return Err(HostRefusal::HoldsPrivatePath);
        }
        Ok(())
    }
    /// How many entries of the folder the device cannot see. What lies inside
    /// such an entry is not counted.
    fn hidden_entries(&self, folder: &File, path: &Path, deadline: Instant) -> Result<u64> {
        let mut count = 0;
        for entry in rustix::fs::Dir::read_from(folder).map_err(changed)? {
            if Instant::now() >= deadline {
                return Err(HostRefusal::TooLarge);
            }
            let entry = entry.map_err(changed)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let name = OsStr::from_bytes(name);
            let path = path.join(name);
            let child = if self.account.allowed(&path) {
                self.account.child(folder, name).ok()
            } else {
                None
            };
            match child {
                None => count += 1,
                Some(child) if child.metadata().map_err(changed)?.is_dir() => {
                    count += self.hidden_entries(&child, &path, deadline)?;
                }
                Some(_) => {}
            }
        }
        Ok(count)
    }
}

/// Removes an item whose time is over. `true`: it has left its place.
pub(super) fn expire_item(policy: &Policy, account: &Account, item: &TrashItem) -> bool {
    let trash = match open_trash(account.base()) {
        Ok(trash) => trash,
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    let (id, export) = (&item.entry.trash_id, &item.entry.origin.export);
    let gone = format!("{GONE}{id}");
    let leftover = Path::new(TRASH).join(&gone);
    {
        // A restore at the same moment gets the whole item or nothing.
        let _commit = lock(&COMMIT);
        match identity_at(&trash, OsStr::new(id)) {
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(_) => return false,
        }
        if policy.note_leftover(export, &leftover).is_err()
            || rename_noreplace_at(
                trash.as_fd(),
                Path::new(id),
                trash.as_fd(),
                Path::new(&gone),
            )
            .is_err()
        {
            return false;
        }
    }
    destroy(policy, export, &trash, OsStr::new(&gone), &leftover);
    true
}
/// Removes what an interrupted change left behind and ends its journal entry.
/// `true`: the object is gone.
pub(super) fn expire_leftover(policy: &Policy, account: &Account, place: &Path) -> bool {
    let Some(name) = place.file_name().and_then(OsStr::to_str) else {
        return true;
    };
    let (staged, id) = match (name.strip_prefix(NEW), name.strip_prefix(GONE)) {
        (Some(id), _) => (true, id),
        (None, Some(id)) => (false, id),
        // Not a name of the host: nothing is touched, and the row goes.
        (None, None) => return true,
    };
    if !valid_id(id) {
        return true;
    }
    let parent = place.parent().unwrap_or(Path::new(""));
    let folder = match raw_directory(account.base(), parent) {
        Ok(folder) => folder,
        Err(error) => return missing(&error),
    };
    let name = OsStr::new(name);
    let object = match identity_at(&folder, name) {
        Ok(Some(object)) => object,
        Ok(None) => return true,
        Err(_) => return false,
    };
    // As everywhere, the journal ends before the object goes.
    let _turn = match policy.started_by(object, id) {
        Ok(None) => None,
        Ok(Some((device, change_id))) => {
            // The change may be running again at this moment.
            let Ok(turn) = Turn::take(&change_id, Duration::ZERO) else {
                return false;
            };
            let outcome = if staged {
                ChangeOutcome::NotCommitted
            } else {
                ChangeOutcome::Done {
                    result: empty_result(&change_id),
                    bytes: 0,
                }
            };
            if policy.finish_change(&device, &change_id, outcome).is_err() {
                return false;
            }
            Some(turn)
        }
        Err(_) => return false,
    };
    // A change that stages the same name right now then sees that its object is
    // missing before its move, and changes nothing.
    let _commit = staged.then(|| lock(&COMMIT));
    remove_tree(&folder, name).is_ok()
}
