//! One private, encrypted recovery file per local enrollment. A selection,
//! cursor or work selector in this file never authorizes a remote operation.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_protocol::uia::MAX_PROFILE_ASSISTANTS;
use harwness_sdk::{
    AssistantCapability, AssistantInstanceKey, AssistantPresentationSnapshot as Snapshot, ThreadId,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{CHANGED, NOT_SELECTED};
use crate::personal_uia_memory::custody;

const PURPOSE: &str = "chat-recovery-v1";
const DIR: &str = "personal-uia-chat";
const FILE: &str = "state.v1";
const LOCK: &str = "lock";
const STORAGE: &str = "Der geschützte UIA-Status ist belegt, beschädigt oder nicht verfügbar.";
// Budget for an encrypted receipt, projection and activity selector per
// assistant, including the serialized envelope's byte representation.
const MAX_BYTES: u64 = (MAX_PROFILE_ASSISTANTS as u64) * 256 * 1024;
/// Conversations of one assistant that may still wait for a receipt.
const MAX_RESTING: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub(super) revision: NonZeroU64,
    pub(super) checkpoint: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Watch {
    pub(super) origin: Snapshot,
    pub(super) document: String,
    pub(super) driver: bool,
    pub(super) last: Option<super::activity::Observation>,
}

/// What waits in a conversation that is not on display.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resting {
    /// `None` is the main conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending: Option<Pending>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Slot {
    pub(super) snapshot: Snapshot,
    /// Last *fetched* message, never represented as a shared read receipt.
    pub(super) anchor: Option<String>,
    pub(super) pending: Option<Pending>,
    pub(super) watch: Option<Watch>,
    /// Active named conversation. `anchor` and `pending` belong to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) resting: Vec<Resting>,
}

impl Slot {
    /// Shows another conversation. A named one keeps only an open receipt, so
    /// that a file without one stays readable for an older harw.
    pub(super) fn enter(&mut self, thread: Option<ThreadId>) {
        if self.thread == thread {
            return;
        }
        let at = self.resting.iter().position(|rest| rest.thread == thread);
        let next = at.map(|at| self.resting.swap_remove(at));
        let (anchor, pending) = next.map_or((None, None), |rest| (rest.anchor, rest.pending));
        let former = Resting {
            thread: std::mem::replace(&mut self.thread, thread),
            anchor: std::mem::replace(&mut self.anchor, anchor),
            pending: std::mem::replace(&mut self.pending, pending),
        };
        if former.pending.is_some() || (former.thread.is_none() && former.anchor.is_some()) {
            self.resting.push(former);
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    selected: Option<AssistantInstanceKey>,
    slots: Vec<Slot>,
}

impl State {
    fn validate(&self) -> Result<(), String> {
        if self.slots.len() > MAX_PROFILE_ASSISTANTS
            || (self.selected.is_some() && self.current().is_err())
        {
            return Err(STORAGE.into());
        }
        for (index, slot) in self.slots.iter().enumerate() {
            let item = &slot.snapshot;
            item.validate().map_err(|_| STORAGE)?;
            if self.slots[..index].iter().any(|other| other.snapshot.instance.key == item.instance.key)
                || slot.anchor.as_ref().is_some_and(|id| id.is_empty() || id.len() > 256)
                || slot.resting.len() > MAX_RESTING
                || slot.resting.iter().enumerate().any(|(at, rest)| {
                    rest.thread == slot.thread
                        || slot.resting[..at].iter().any(|other| other.thread == rest.thread)
                        || rest.anchor.as_ref().is_some_and(|id| id.is_empty() || id.len() > 256)
                })
                || slot.pending.iter().chain(slot.resting.iter().filter_map(|rest| rest.pending.as_ref())).any(|pending| {
                    pending.revision > item.config_revision
                        || pending.checkpoint.is_empty()
                        || pending.checkpoint.len() > harw_session_remote::AssistantReceiptRecoveryScope::MAX_CHECKPOINT_BYTES
                })
                || slot.watch.as_ref().is_some_and(|watch| {
                    watch.origin.validate().is_err()
                        || !is_successor(&watch.origin, item)
                        || watch.origin.config_revision != item.config_revision
                        || watch.document.len() > harwness_sdk::MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES
                })
            {
                return Err(STORAGE.into());
            }
        }
        Ok(())
    }

    pub(super) fn selected(&self) -> Option<&AssistantInstanceKey> {
        self.selected.as_ref()
    }

    pub(super) fn current(&self) -> Result<&Slot, String> {
        self.slots
            .iter()
            .find(|slot| Some(&slot.snapshot.instance.key) == self.selected.as_ref())
            .ok_or_else(|| NOT_SELECTED.to_owned())
    }

    pub(super) fn current_mut(&mut self) -> Result<&mut Slot, String> {
        self.slots
            .iter_mut()
            .find(|slot| Some(&slot.snapshot.instance.key) == self.selected.as_ref())
            .ok_or_else(|| NOT_SELECTED.to_owned())
    }

    pub(super) fn forget(&mut self) {
        self.slots
            .retain(|slot| Some(&slot.snapshot.instance.key) != self.selected.as_ref());
        self.selected = None;
    }

    /// Only call this with a complete authenticated directory. A transient
    /// failure is not an empty directory and must not drop a pending lookup.
    pub(super) fn reconcile(&mut self, authorized: &[Snapshot]) -> Result<(), String> {
        self.slots.retain(|slot| {
            authorized
                .iter()
                .any(|entry| entry.instance.key == slot.snapshot.instance.key)
        });
        if self.current().is_err() {
            self.selected = None;
        }
        // A directory entry contains only Discover. It can withdraw a slot,
        // never clear a pending request or overwrite an exact presentation.
        Ok(())
    }

    pub(super) fn select(&mut self, live: &Snapshot) -> Result<(), String> {
        live.validate().map_err(|_| CHANGED)?;
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.snapshot.instance.key == live.instance.key)
        {
            if !is_successor(&slot.snapshot, live) {
                return Err(CHANGED.into());
            }
            if !live
                .capabilities
                .contains(&AssistantCapability::ReadConversation)
            {
                slot.anchor = None;
                slot.pending = None;
                slot.thread = None;
                slot.resting.clear();
            }
            if slot.snapshot.config_revision != live.config_revision {
                slot.watch = None;
            }
            slot.snapshot = live.clone();
        } else {
            self.slots.push(Slot {
                snapshot: live.clone(),
                anchor: None,
                pending: None,
                watch: None,
                thread: None,
                resting: Vec::new(),
            });
        }
        self.selected = Some(live.instance.key.clone());
        self.validate()
    }
}

pub(super) fn is_successor(old: &Snapshot, next: &Snapshot) -> bool {
    old.instance.key == next.instance.key
        && old.instance.coordinator.node == next.instance.coordinator.node
        && old.instance.coordinator.key_fingerprint == next.instance.coordinator.key_fingerprint
        && old.instance.coordinator.epoch <= next.instance.coordinator.epoch
        && old.config_revision <= next.config_revision
        && old.last_verified_unix <= next.last_verified_unix
        && (old.config_revision != next.config_revision || old.definition == next.definition)
        && (old.definition.id != next.definition.id
            || old.definition.revision != next.definition.revision
            || old.definition.digest == next.definition.digest)
}

pub(super) struct Store {
    profile: PathBuf,
    binding: String,
    directory: File,
    lock: File,
    state: State,
    encrypted: Option<File>,
}

fn private_directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
    let path = Path::new(name);
    if create {
        mkdir_at(parent.as_fd(), path, 0o700)?;
        parent.sync_all()?;
    }
    let file = open_dir_at(parent.as_fd(), path)?;
    ensure_owned_directory(&file)?;
    if file.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::other(STORAGE));
    }
    Ok(file)
}

fn directory(profile: &Path, binding: &str, create: bool) -> io::Result<File> {
    if binding.len() != 64 || !binding.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other(STORAGE));
    }
    let parent = File::from(open_dir_nofollow(profile)?);
    ensure_owned_directory(&parent)?;
    let dir = private_directory(&parent, DIR, create)?;
    private_directory(&dir, binding, create)
}

impl Store {
    pub(super) fn open(profile: &Path, binding: String) -> Result<Self, String> {
        let directory = directory(profile, &binding, true).map_err(|_| STORAGE)?;
        let lock = open_beneath(
            directory.as_fd(),
            Path::new(LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| STORAGE)?;
        ensure_private_regular(&lock).map_err(|_| STORAGE)?;
        lock.try_lock().map_err(|_| STORAGE)?;
        directory.sync_all().map_err(|_| STORAGE)?;
        let (state, encrypted) =
            match open_beneath(directory.as_fd(), Path::new(FILE), OpenMode::read_only()) {
                Ok(file) => {
                    ensure_private_regular(&file).map_err(|_| STORAGE)?;
                    let mut bytes = vec![];
                    (&file)
                        .take(MAX_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|_| STORAGE)?;
                    if bytes.len() as u64 > MAX_BYTES {
                        return Err(STORAGE.into());
                    }
                    let plain = custody::open(&directory, PURPOSE, binding.as_bytes(), &bytes)
                        .map_err(|_| STORAGE)?;
                    let state: State = serde_json::from_slice(&plain).map_err(|_| STORAGE)?;
                    state.validate()?;
                    (state, Some(file))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (State::default(), None),
                Err(_) => return Err(STORAGE.into()),
            };
        let store = Self {
            profile: profile.to_owned(),
            binding,
            directory,
            lock,
            state,
            encrypted,
        };
        store.check()?;
        Ok(store)
    }

    pub(super) fn binding(&self) -> &str {
        &self.binding
    }

    pub(super) fn state(&self) -> &State {
        &self.state
    }

    pub(super) fn check(&self) -> Result<(), String> {
        let live = directory(&self.profile, &self.binding, false).map_err(|_| STORAGE)?;
        let actual = live.metadata().map_err(|_| STORAGE)?;
        let expected = self.directory.metadata().map_err(|_| STORAGE)?;
        let matches = |name: &str, file: &File| {
            ensure_private_regular(file).is_ok()
                && file.metadata().is_ok_and(|meta| meta.nlink() == 1)
                && same_file_at(live.as_fd(), Path::new(name), file).is_ok_and(|ok| ok)
        };
        let unchanged = match &self.encrypted {
            Some(file) => matches(FILE, file),
            None => open_beneath(live.as_fd(), Path::new(FILE), OpenMode::read_only())
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
        };
        if actual.dev() != expected.dev()
            || actual.ino() != expected.ino()
            || !matches(LOCK, &self.lock)
            || !unchanged
        {
            return Err(STORAGE.into());
        }
        Ok(())
    }

    /// Publish an entire replacement only after a private file and directory
    /// sync. Never dispatch a message when this operation is inconclusive.
    pub(super) fn edit(
        &mut self,
        update: impl FnOnce(&mut State) -> Result<(), String>,
    ) -> Result<(), String> {
        self.check()?;
        let mut next = self.state.clone();
        update(&mut next)?;
        next.validate()?;
        let plain = Zeroizing::new(serde_json::to_vec(&next).map_err(|_| STORAGE)?);
        if *plain == *Zeroizing::new(serde_json::to_vec(&self.state).map_err(|_| STORAGE)?) {
            return Ok(());
        }
        let bytes = custody::seal(&self.directory, PURPOSE, self.binding.as_bytes(), &plain)
            .map_err(|_| STORAGE)?;
        self.check()?;
        if bytes.len() as u64 > MAX_BYTES
            || !matches!(
                write_atomic_at_with_outcome(
                    self.directory.as_fd(),
                    OsStr::new(FILE),
                    &bytes,
                    AtomicWriteOptions::private()
                ),
                Ok(AtomicWriteOutcome::Committed)
            )
        {
            return Err(STORAGE.into());
        }
        self.encrypted = Some(
            open_beneath(
                self.directory.as_fd(),
                Path::new(FILE),
                OpenMode::read_only(),
            )
            .map_err(|_| STORAGE)?,
        );
        self.check()?;
        self.state = next;
        Ok(())
    }
}
