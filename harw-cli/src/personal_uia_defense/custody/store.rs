//! The sealed files of one owner. Like the incident records they belong to the
//! owner and outlive a change of assistant. The index names every content file,
//! so a file which it does not name is the rest of an interrupted write or
//! removal. Whatever cannot be read is an error, never an empty store.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, open_dir_at, read_dir_names, same_file_at,
    unlink_at, write_atomic_at_with_outcome,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, NodeId};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{
    CustodyEvent, EvidenceSnapshot, MAX_CONTENT, Principal, Removal, Result, Tombstone, denied,
    digest, now,
};
use crate::{
    personal_uia_defense::state::files, personal_uia_memory::custody as vault,
    personal_uia_provision::private_child,
};

pub(super) const MAX_SNAPSHOTS: usize = 32;
pub(super) const MAX_CUSTODY: usize = 16;
pub(super) const MAX_DISK: u64 = 24 << 20;
const MAX_REMOVED: usize = 64;
const MAX_INDEX: usize = 512 << 10;

const PURPOSE: &str = "dod-evidence";
const INDEX: &str = "index.sealed";
const LOCK: &str = "index";
const SEALED: &str = ".sealed";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    revision: u64,
    node: NodeId,
    snapshots: Vec<EvidenceSnapshot>,
    removed: Vec<Tombstone>,
    /// Older tombstones which no longer fit.
    omitted_removed: u32,
}

pub(super) struct Store {
    directory: File,
    /// Only a store with its writer lock can change anything.
    lock: Option<File>,
    owner: ContentDigest,
    index: Index,
    /// Whether every content file without an entry is gone. None if this
    /// reader did not try to remove them.
    swept: Option<bool>,
}

fn storage() -> HostError {
    HostError::Storage("Der Belegspeicher ist nicht sicher lesbar oder beschreibbar.".into())
}

fn uncertain() -> HostError {
    HostError::Storage(
        "Speicherstatus des Belegspeichers unklar. Vor weiterer Aktion die Übersicht prüfen."
            .into(),
    )
}

fn full() -> HostError {
    denied("Der Belegspeicher ist voll. Zuerst einen Beleg löschen oder den Ablauf abwarten.")
}

/// Upper bound of the envelope, a JSON array with up to four bytes per byte.
const fn sealed_limit(clear: usize) -> u64 {
    clear as u64 * 4 + (64 << 10)
}

fn content_name(id: ContentDigest) -> String {
    format!("{id}{SEALED}")
}

fn index_scope(owner: ContentDigest, node: &NodeId) -> Result<Vec<u8>> {
    serde_json::to_vec(&("harw.dod.evidence.index.v1", owner, node)).map_err(|_| storage())
}

fn content_scope(owner: ContentDigest, snapshot: &EvidenceSnapshot) -> Result<Vec<u8>> {
    serde_json::to_vec(&(
        "harw.dod.evidence.content.v1",
        owner,
        &snapshot.node,
        snapshot.id,
        snapshot.digest,
    ))
    .map_err(|_| storage())
}

/// None only for a file which does not exist.
fn sealed(directory: &File, name: &str, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let path = Path::new(name);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    let mut bytes = Vec::new();
    if meta.nlink() == 1 && meta.len() <= limit {
        (&file).take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 == meta.len() && same_file_at(directory.as_fd(), path, &file)? {
            return Ok(Some(bytes));
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn unseal(
    directory: &File,
    name: &str,
    scope: &[u8],
    limit: usize,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(bytes) = sealed(directory, name, sealed_limit(limit)).map_err(|_| storage())? else {
        return Ok(None);
    };
    let clear = vault::open(directory, PURPOSE, scope, &bytes).map_err(|_| storage())?;
    (clear.len() <= limit)
        .then_some(Some(clear))
        .ok_or_else(storage)
}

/// Names of all content files and of temporary files of an interrupted write.
fn contents(directory: &File) -> io::Result<Vec<String>> {
    Ok(read_dir_names(directory.as_fd())?
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .filter(|name| {
            (name.ends_with(SEALED) && name != INDEX)
                || (name.starts_with('.') && name.ends_with(".tmp"))
        })
        .collect())
}

fn load(directory: &File, owner: ContentDigest, node: &NodeId) -> Result<Option<Index>> {
    let Some(clear) = unseal(directory, INDEX, &index_scope(owner, node)?, MAX_INDEX)? else {
        // The index is written before the first content. Without it, content
        // files prove a loss and not an empty store.
        let lost = contents(directory)
            .map_err(|_| storage())?
            .iter()
            .any(|name| name.ends_with(SEALED));
        return if lost { Err(storage()) } else { Ok(None) };
    };
    let index: Index = serde_json::from_slice(&clear).map_err(|_| storage())?;
    index.valid(node).then_some(Some(index)).ok_or_else(storage)
}

impl Index {
    fn empty(node: NodeId) -> Self {
        Self {
            version: 1,
            revision: 0,
            node,
            snapshots: Vec::new(),
            removed: Vec::new(),
            omitted_removed: 0,
        }
    }

    fn valid(&self, node: &NodeId) -> bool {
        let ids: Vec<_> = self
            .snapshots
            .iter()
            .map(|row| row.id)
            .chain(self.removed.iter().map(|row| row.id))
            .collect();
        self.version == 1
            && self.revision > 0
            && self.node == *node
            && self.snapshots.len() <= MAX_SNAPSHOTS
            && self.removed.len() <= MAX_REMOVED
            && ids
                .iter()
                .enumerate()
                .all(|(index, id)| !ids[..index].contains(id))
            && self.snapshots.iter().all(|row| row.valid(node))
            && self.removed.iter().all(|row| row.events > 0)
    }

    /// Replaces a snapshot by its tombstone.
    fn bury(&mut self, id: ContentDigest, removal: Removal, at: i64, actor: Option<ContentDigest>) {
        let Some(index) = self.snapshots.iter().position(|row| row.id == id) else {
            return;
        };
        let snapshot = self.snapshots.remove(index);
        self.removed.push(Tombstone {
            id,
            digest: snapshot.digest,
            record: snapshot.record,
            removal,
            at,
            actor,
            events: snapshot.custody.len() as u32,
            last_link: snapshot.last_link(),
        });
        while self.removed.len() > MAX_REMOVED {
            self.removed.remove(0);
            self.omitted_removed = self.omitted_removed.saturating_add(1);
        }
    }
}

impl Store {
    fn named(principal: &Principal) -> Result<(ContentDigest, String)> {
        let scope = &principal.assistant.key.scope;
        let owner = digest(&("harw.dod.evidence-owner.v1", scope))?;
        Ok((owner, format!("dod-evidence-{owner}")))
    }

    /// Takes no lock and creates nothing. None if nothing was ever stored.
    pub fn read(remote: &File, principal: &Principal) -> Result<Option<Self>> {
        let (owner, name) = Self::named(principal)?;
        let directory = match open_dir_at(remote.as_fd(), Path::new(&name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(|_| storage())?,
        };
        ensure_owned_directory(&directory).map_err(|_| storage())?;
        if directory.metadata().map_err(|_| storage())?.mode() & 0o077 != 0 {
            return Err(storage());
        }
        let node = &principal.assistant.coordinator.node;
        Ok(load(&directory, owner, node)?.map(|index| Self {
            directory,
            lock: None,
            owner,
            index,
            swept: None,
        }))
    }

    /// Opens or creates the store for a change and removes what has expired.
    pub fn open(remote: &File, principal: &Principal) -> Result<Self> {
        let (owner, name) = Self::named(principal)?;
        let directory = private_child(remote, &name).map_err(|_| storage())?;
        let lock = files::exclusive(&directory, LOCK).map_err(|error| match error {
            HostError::Busy(_) => HostError::Busy("Belegspeicher ist belegt.".into()),
            _ => storage(),
        })?;
        let node = &principal.assistant.coordinator.node;
        let stored = load(&directory, owner, node)?;
        let fresh = stored.is_none();
        let mut store = Self {
            directory,
            lock: Some(lock),
            owner,
            index: stored.unwrap_or_else(|| Index::empty(node.clone())),
            swept: None,
        };
        let at = now();
        let mut next = store.index.clone();
        for snapshot in store.index.snapshots.iter().filter(|row| row.expired(at)) {
            next.bury(snapshot.id, Removal::Expired, at, None);
        }
        if fresh || next.snapshots.len() != store.index.snapshots.len() {
            store.save(next)?;
        }
        store.sweep();
        Ok(store)
    }

    pub fn snapshots(&self) -> &[EvidenceSnapshot] {
        &self.index.snapshots
    }

    pub fn removed(&self) -> &[Tombstone] {
        &self.index.removed
    }

    pub fn omitted_removed(&self) -> u32 {
        self.index.omitted_removed
    }

    pub fn swept(&self) -> Option<bool> {
        self.swept
    }

    pub fn snapshot(&self, id: ContentDigest) -> Result<&EvidenceSnapshot> {
        self.index
            .snapshots
            .iter()
            .find(|row| row.id == id)
            .ok_or(HostError::NotFound)
    }

    /// The real size of all files, also of those which are not in the index.
    pub fn usage(&self) -> Result<u64> {
        let measure = || -> io::Result<u64> {
            let directory = self.directory.as_fd();
            let mut total = 0_u64;
            for name in read_dir_names(directory)? {
                let path = Path::new(&name);
                if entry_type_at(directory, path)? != Some(EntryType::File) {
                    continue;
                }
                match open_beneath(directory, path, OpenMode::read_only()) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    other => total = total.saturating_add(other?.metadata()?.len()),
                }
            }
            Ok(total)
        };
        measure().map_err(|_| storage())
    }

    /// Refuses before anything is written. A snapshot which has not expired
    /// never makes room for a new one.
    pub fn room(&self, bytes: usize) -> Result<()> {
        if bytes > MAX_CONTENT
            || self.index.snapshots.len() >= MAX_SNAPSHOTS
            || self.usage()?.saturating_add(sealed_limit(bytes)) > MAX_DISK
        {
            return Err(full());
        }
        Ok(())
    }

    pub fn add(&mut self, snapshot: EvidenceSnapshot, content: &[u8]) -> Result<()> {
        self.room(content.len())?;
        if snapshot.digest != ContentDigest::of(content) || snapshot.bytes != content.len() as u64 {
            return Err(storage());
        }
        // An id in use would replace the file of another snapshot.
        if self.snapshot(snapshot.id).is_ok() || !snapshot.valid(&self.index.node) {
            return Err(storage());
        }
        let scope = content_scope(self.owner, &snapshot)?;
        if !self.write(&content_name(snapshot.id), &scope, content, MAX_CONTENT)? {
            return Err(uncertain());
        }
        let mut next = self.index.clone();
        next.snapshots.push(snapshot);
        self.save(next)
    }

    /// Adds one event to each named snapshot, all of them or none.
    pub fn append(
        &mut self,
        events: Vec<(ContentDigest, CustodyEvent)>,
        actor: ContentDigest,
    ) -> Result<()> {
        let at = now();
        let mut next = self.index.clone();
        for (id, event) in events {
            next.snapshots
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(HostError::NotFound)?
                .append(event, at, actor)?;
        }
        self.save(next)
    }

    /// The tombstone comes first. False if the content file may still exist.
    pub fn remove(&mut self, id: ContentDigest, actor: ContentDigest) -> Result<bool> {
        self.snapshot(id)?;
        let mut next = self.index.clone();
        next.bury(id, Removal::Deleted, now(), Some(actor));
        self.save(next)?;
        Ok(self.sweep())
    }

    /// The content is checked again after decryption.
    pub fn open_readonly(
        &self,
        id: ContentDigest,
    ) -> Result<(EvidenceSnapshot, Zeroizing<Vec<u8>>)> {
        let snapshot = self.snapshot(id)?;
        if snapshot.expired(now()) {
            return Err(denied("Die Aufbewahrung dieses Belegs ist abgelaufen."));
        }
        let scope = content_scope(self.owner, snapshot)?;
        let content =
            unseal(&self.directory, &content_name(id), &scope, MAX_CONTENT)?.ok_or_else(storage)?;
        if content.len() as u64 != snapshot.bytes || ContentDigest::of(&content) != snapshot.digest
        {
            return Err(storage());
        }
        Ok((snapshot.clone(), content))
    }

    /// The caller saves the revision after the current one.
    fn save(&mut self, mut next: Index) -> Result<()> {
        next.revision = self.index.revision.checked_add(1).ok_or_else(storage)?;
        if !next.valid(&self.index.node) {
            return Err(storage());
        }
        let clear = Zeroizing::new(serde_json::to_vec(&next).map_err(|_| storage())?);
        if clear.len() > MAX_INDEX {
            return Err(full());
        }
        let scope = index_scope(self.owner, &self.index.node)?;
        let durable = self.write(INDEX, &scope, &clear, MAX_INDEX)?;
        // The new index is visible in both cases.
        self.index = next;
        durable.then_some(()).ok_or_else(uncertain)
    }

    /// False if the file was replaced but may not survive a crash. This is
    /// never repeated.
    fn write(&self, name: &str, scope: &[u8], clear: &[u8], limit: usize) -> Result<bool> {
        let lock = self.lock.as_ref().ok_or_else(storage)?;
        let bytes = vault::seal(&self.directory, PURPOSE, scope, clear).map_err(|_| storage())?;
        let guard = format!("{LOCK}.lock");
        if bytes.len() as u64 > sealed_limit(limit)
            || !same_file_at(self.directory.as_fd(), Path::new(&guard), lock).unwrap_or(false)
        {
            return Err(storage());
        }
        match write_atomic_at_with_outcome(
            self.directory.as_fd(),
            OsStr::new(name),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| storage())?
        {
            AtomicWriteOutcome::Committed => Ok(true),
            AtomicWriteOutcome::DurabilityUncertain(_) => Ok(false),
        }
    }

    /// Removes every content file which the index does not name. The caller
    /// holds the writer lock, so none of them belongs to a running write.
    fn sweep(&mut self) -> bool {
        let clean = || -> io::Result<bool> {
            let mut done = true;
            for name in contents(&self.directory)? {
                let named = |row: &EvidenceSnapshot| content_name(row.id) == name;
                if !self.index.snapshots.iter().any(named) {
                    done &= unlink_at(self.directory.as_fd(), Path::new(&name)).is_ok();
                }
            }
            self.directory.sync_all()?;
            Ok(done)
        };
        let done = clean().unwrap_or(false);
        self.swept = Some(done);
        done
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    use super::super::tests::{TestResult, remote, snapshot, until};
    use super::*;
    use crate::personal_uia_defense::state::fixture::principal;

    fn folder(root: &Path, principal: &Principal) -> TestResult<PathBuf> {
        Ok(root.join(Store::named(principal)?.1))
    }

    #[test]
    fn a_snapshot_is_private_sealed_and_shared_by_the_assistants_of_one_owner() -> TestResult {
        let (root, directory) = remote()?;
        let first = principal("assistant-a", "exec")?;
        assert!(Store::read(&directory, &first)?.is_none());
        assert_eq!(fs::read_dir(root.path())?.count(), 0);

        let content = b"{\"MESSAGE\":\"private journal text\"}\n";
        let row = snapshot(content)?;
        let mut store = Store::open(&directory, &first)?;
        store.add(row.clone(), content)?;
        // The same id never replaces a stored file.
        assert!(store.add(row.clone(), content).is_err());
        assert!(store.add(snapshot(b"other")?, content).is_err());
        assert!(matches!(
            Store::open(&directory, &first),
            Err(HostError::Busy(_))
        ));
        drop(store);

        let second = principal("assistant-b", "network")?;
        let store = Store::read(&directory, &second)?.ok_or("store")?;
        let (stored, read) = store.open_readonly(row.id)?;
        assert!(stored == row);
        assert_eq!(read.as_slice(), content);
        let folder = folder(root.path(), &first)?;
        assert_eq!(fs::metadata(&folder)?.permissions().mode() & 0o7777, 0o700);
        let mut bytes = 0;
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                assert_eq!(entry.metadata()?.permissions().mode() & 0o7777, 0o600);
                let raw = fs::read(entry.path())?;
                assert!(!raw.windows(7).any(|part| part == b"private"));
                bytes += raw.len() as u64;
            }
        }
        assert_eq!(store.usage()?, bytes);

        let mut other = first.clone();
        other.assistant.key.scope.user_id = "another".into();
        assert!(Store::read(&directory, &other)?.is_none());
        // A reader cannot write.
        let mut store = store;
        assert!(store.remove(row.id, first.membership).is_err());
        assert!(store.open_readonly(row.id).is_ok());
        Ok(())
    }

    #[test]
    fn changed_or_lost_files_are_errors_and_never_an_empty_store() -> TestResult {
        let (root, directory) = remote()?;
        let owner = principal("assistant-a", "exec")?;
        let (first, second) = (snapshot(b"{}\n")?, snapshot(b"[]\n")?);
        let mut store = Store::open(&directory, &owner)?;
        store.add(first.clone(), b"{}\n")?;
        store.add(second.clone(), b"[]\n")?;
        drop(store);
        let folder = folder(root.path(), &owner)?;
        fs::copy(
            folder.join(content_name(first.id)),
            folder.join(content_name(second.id)),
        )?;
        let store = Store::read(&directory, &owner)?.ok_or("store")?;
        assert!(store.open_readonly(first.id).is_ok());
        assert!(store.open_readonly(second.id).is_err());
        fs::remove_file(folder.join(content_name(second.id)))?;
        assert!(store.open_readonly(second.id).is_err());

        let index = folder.join(INDEX);
        let original = fs::read(&index)?;
        fs::write(&index, b"{}")?;
        assert!(Store::read(&directory, &owner).is_err());
        assert!(Store::open(&directory, &owner).is_err());
        // Nothing removes content while the index is missing.
        fs::remove_file(&index)?;
        assert!(Store::read(&directory, &owner).is_err());
        assert!(Store::open(&directory, &owner).is_err());
        assert!(folder.join(content_name(first.id)).exists());
        fs::write(&index, original)?;
        fs::set_permissions(&index, fs::Permissions::from_mode(0o600))?;
        assert!(Store::open(&directory, &owner)?.snapshot(first.id).is_ok());
        Ok(())
    }

    #[test]
    fn a_broken_history_is_never_stored() -> TestResult {
        let (_root, directory) = remote()?;
        let owner = principal("assistant-a", "exec")?;
        let row = snapshot(b"{}\n")?;
        let mut store = Store::open(&directory, &owner)?;
        store.add(row.clone(), b"{}\n")?;
        for change in 0..5 {
            let mut next = store.index.clone();
            let held = &mut next.snapshots[0];
            match change {
                0 => held.custody[0].at += 1,
                1 => held.custody[0].actor = ContentDigest::of(b"another"),
                2 => held.custody.clear(),
                3 => held.tool_version.push('x'),
                _ => held.gaps.push(super::super::Gap::Truncated),
            }
            assert!(store.save(next).is_err(), "{change}");
        }
        assert!(store.snapshot(row.id)? == &row);
        Ok(())
    }

    #[test]
    fn a_full_store_refuses_and_keeps_what_it_has() -> TestResult {
        let (root, directory) = remote()?;
        let owner = principal("assistant-a", "exec")?;
        let mut store = Store::open(&directory, &owner)?;
        let folder = folder(root.path(), &owner)?;
        let filler = folder.join("filler");
        File::create(&filler)?.set_len(MAX_DISK)?;
        assert!(store.room(0).is_err());
        assert!(store.add(snapshot(b"0")?, b"0").is_err());
        fs::remove_file(&filler)?;
        assert!(store.room(MAX_CONTENT + 1).is_err());
        assert!(store.room(MAX_CONTENT).is_ok());
        for index in 0..MAX_SNAPSHOTS {
            let content = index.to_string();
            store.add(snapshot(content.as_bytes())?, content.as_bytes())?;
        }
        assert!(store.add(snapshot(b"more")?, b"more").is_err());
        assert_eq!(store.snapshots().len(), MAX_SNAPSHOTS);
        assert!(store.removed().is_empty());
        Ok(())
    }

    #[test]
    fn an_expired_snapshot_leaves_only_its_tombstone() -> TestResult {
        let (root, directory) = remote()?;
        let owner = principal("assistant-a", "exec")?;
        let old = until(b"old", now() - 1)?;
        let current = snapshot(b"current")?;
        let mut store = Store::open(&directory, &owner)?;
        store.add(old.clone(), b"old")?;
        store.add(current.clone(), b"current")?;
        assert!(store.open_readonly(old.id).is_err());
        drop(store);
        let folder = folder(root.path(), &owner)?;
        // Rests of interrupted writes.
        for name in [
            content_name(ContentDigest::of(b"orphan")),
            ".index.sealed.1.0.00.tmp".to_owned(),
        ] {
            fs::write(folder.join(name), b"rest")?;
        }

        let store = Store::open(&directory, &owner)?;
        assert_eq!(store.swept(), Some(true));
        assert!(store.snapshot(old.id).is_err());
        let [stone] = store.removed() else {
            return Err("one tombstone".into());
        };
        assert!(stone.id == old.id && stone.removal == Removal::Expired);
        assert!(stone.actor.is_none() && stone.last_link == old.last_link());
        assert!(contents(&store.directory)? == [content_name(current.id)]);
        assert!(store.open_readonly(current.id).is_ok());
        Ok(())
    }

    #[test]
    fn a_full_history_still_allows_removal() -> TestResult {
        let (root, directory) = remote()?;
        let owner = principal("assistant-a", "exec")?;
        let row = snapshot(b"{}\n")?;
        let mut store = Store::open(&directory, &owner)?;
        store.add(row.clone(), b"{}\n")?;
        let event = || CustodyEvent::Examined {
            plan: ContentDigest::of(b"plan"),
            result: None,
        };
        for _ in 1..MAX_CUSTODY {
            store.append(vec![(row.id, event())], owner.membership)?;
        }
        assert!(
            store
                .append(vec![(row.id, event())], owner.membership)
                .is_err()
        );
        assert!(store.remove(row.id, owner.membership)?);
        assert!(store.remove(row.id, owner.membership).is_err());
        let [stone] = store.removed() else {
            return Err("one tombstone".into());
        };
        assert_eq!(stone.events as usize, MAX_CUSTODY);
        assert!(stone.actor == Some(owner.membership) && stone.removal == Removal::Deleted);
        let path = folder(root.path(), &owner)?.join(content_name(row.id));
        assert!(!path.exists());

        // The oldest tombstones leave first and stay counted.
        let mut index = store.index.clone();
        for number in 0..MAX_REMOVED {
            let content = number.to_string();
            let row = snapshot(content.as_bytes())?;
            let id = row.id;
            index.snapshots.push(row);
            index.bury(id, Removal::Expired, now(), None);
        }
        assert_eq!(
            (index.removed.len(), index.omitted_removed),
            (MAX_REMOVED, 1)
        );
        assert!(index.removed.iter().all(|kept| kept.id != row.id));
        Ok(())
    }
}
