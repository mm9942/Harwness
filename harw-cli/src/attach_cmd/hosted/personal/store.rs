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
use harw_protocol::uia::{DefinitionRef, MAX_PROFILE_ASSISTANTS, is_safe_display_name};
use harw_types::NodeId;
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
const MAX_DESCRIPTION_CHARS: usize = 240;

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

/// The definition of an assistant as its pinned host last confirmed it to this
/// device. It names an identity for local work and never permits a remote one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VerifiedDefinition {
    pub(crate) instance: AssistantInstanceKey,
    pub(crate) host: NodeId,
    pub(crate) host_key: [u8; 32],
    pub(crate) definition: DefinitionRef,
    pub(crate) display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    pub(crate) last_verified_unix: NonZeroU64,
}

impl VerifiedDefinition {
    fn new(live: &Snapshot) -> Self {
        Self {
            instance: live.instance.key.clone(),
            host: live.instance.coordinator.node.clone(),
            host_key: live.instance.coordinator.key_fingerprint,
            definition: live.definition.clone(),
            display_name: live.display_name.clone(),
            description: live.description.clone(),
            last_verified_unix: live.last_verified_unix,
        }
    }

    fn same_assistant(&self, other: &Self) -> bool {
        self.instance == other.instance
            && self.host == other.host
            && self.host_key == other.host_key
    }

    fn is_valid(&self) -> bool {
        self.instance.scope.validate().is_ok()
            && self.host_key != [0; 32]
            && self.definition.validate().is_ok()
            && is_safe_display_name(&self.display_name)
            && self.description.as_deref().is_none_or(|text| {
                text.chars().count() <= MAX_DESCRIPTION_CHARS && !text.chars().any(char::is_control)
            })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    selected: Option<AssistantInstanceKey>,
    slots: Vec<Slot>,
    /// Outlives its slot, so that local work stays possible without the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified: Vec<VerifiedDefinition>,
}

impl State {
    fn validate(&self) -> Result<(), String> {
        if self.slots.len() > MAX_PROFILE_ASSISTANTS
            || self.verified.len() > MAX_PROFILE_ASSISTANTS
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
        for (index, entry) in self.verified.iter().enumerate() {
            if !entry.is_valid()
                || self.verified[..index]
                    .iter()
                    .any(|other| other.same_assistant(entry))
            {
                return Err(STORAGE.into());
            }
        }
        Ok(())
    }

    /// Only for a snapshot that the host confirmed just now. At the limit the
    /// oldest assistant without a slot makes room.
    fn remember(&mut self, live: &Snapshot) {
        let next = VerifiedDefinition::new(live);
        if let Some(entry) = self
            .verified
            .iter_mut()
            .find(|entry| entry.same_assistant(&next))
        {
            *entry = next;
            return;
        }
        if self.verified.len() >= MAX_PROFILE_ASSISTANTS {
            let oldest =
                self.verified
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| {
                        !self.slots.iter().any(|slot| {
                            VerifiedDefinition::new(&slot.snapshot).same_assistant(entry)
                        })
                    })
                    .min_by_key(|(_, entry)| entry.last_verified_unix)
                    .map(|(index, _)| index);
            // There is always one: the new slot is among at most as many slots
            // and has no entry yet.
            if let Some(index) = oldest {
                self.verified.remove(index);
            }
        }
        self.verified.push(next);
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
            if self.slots.len() >= MAX_PROFILE_ASSISTANTS {
                return Err(STORAGE.into());
            }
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
        self.remember(live);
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

fn decode(directory: &File, binding: &str, file: &File) -> Result<State, String> {
    ensure_private_regular(file).map_err(|_| STORAGE)?;
    let mut bytes = vec![];
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| STORAGE)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(STORAGE.into());
    }
    let plain =
        custody::open(directory, PURPOSE, binding.as_bytes(), &bytes).map_err(|_| STORAGE)?;
    let state: State = serde_json::from_slice(&plain).map_err(|_| STORAGE)?;
    state.validate()?;
    Ok(state)
}

/// The published state without the lock, because an open conversation holds it
/// for its whole life. Creates nothing. `None` if nothing was ever saved.
fn published(profile: &Path, binding: &str) -> Result<Option<State>, String> {
    // A save replaces the file, and one can happen during the read.
    for _ in 0..2 {
        let directory = match directory(profile, binding, false) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(STORAGE.into()),
        };
        let file = match open_beneath(directory.as_fd(), Path::new(FILE), OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(STORAGE.into()),
        };
        let state = decode(&directory, binding, &file);
        if same_file_at(directory.as_fd(), Path::new(FILE), &file).map_err(|_| STORAGE)? {
            if file.metadata().map_err(|_| STORAGE)?.nlink() != 1 {
                return Err(STORAGE.into());
            }
            return state.map(Some);
        }
    }
    Err(STORAGE.into())
}

/// One verified assistant together with the enrollment that confirmed it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VerifiedSelection {
    pub(crate) alias: String,
    pub(crate) profile: String,
    /// This device, as its own key service confirmed it just now.
    pub(crate) node: NodeId,
    pub(crate) key: [u8; 32],
    /// Hex digest of the enrollment, its route and the pinned host key.
    pub(crate) binding: String,
    pub(crate) verified: VerifiedDefinition,
}

/// Every assistant that a still pinned host of the active profile confirmed to
/// this device. Works offline, takes no lock and changes nothing. A host that
/// cannot be checked is an error if nothing else is found, never an empty list.
pub(crate) async fn verified_selections(home: &Path) -> Result<Vec<VerifiedSelection>, String> {
    use crate::attach_cmd::{NodeRoute, Target, alias_store, target_from_record};
    let profile = harw_home::active_profile_name(home);
    let records = alias_store()?.list().map_err(|_| STORAGE)?;
    let mut found = Vec::new();
    let mut failed = false;
    for record in &records {
        match target_from_record(record) {
            Ok(Target::Node {
                route: NodeRoute::OnionOnly,
                ..
            }) => {}
            // Local sockets and direct routes never carry an assistant.
            Ok(_) => continue,
            Err(_) => {
                failed = true;
                continue;
            }
        }
        let Ok((source, binding)) =
            super::super::discovery::scoped_source(home, &record.alias, super::DOMAIN).await
        else {
            failed = true;
            continue;
        };
        let enrollment = &source.enrollment;
        if enrollment.profile != profile {
            failed = true;
            continue;
        }
        let state = match published(&enrollment.profile_dir, &binding) {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(_) => {
                failed = true;
                continue;
            }
        };
        let key = *blake3::hash(&enrollment.local.identity.public_key).as_bytes();
        found.extend(
            state
                .verified
                .into_iter()
                .filter(|entry| {
                    entry.host == source.node
                        && blake3::Hash::from_bytes(entry.host_key).to_hex().as_str()
                            == source.fingerprint
                })
                .map(|verified| VerifiedSelection {
                    alias: source.alias.clone(),
                    profile: profile.clone(),
                    node: enrollment.local.node_id().clone(),
                    key,
                    binding: binding.clone(),
                    verified,
                }),
        );
    }
    if found.is_empty() && failed {
        return Err(STORAGE.into());
    }
    Ok(found)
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
                Ok(file) => (decode(&directory, &binding, &file)?, Some(file)),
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

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::super::tests::row;
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn profile() -> TestResult<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?)
    }

    fn checked_at(id: &str, seconds: u64) -> TestResult<Snapshot> {
        let mut live = row(id)?;
        live.last_verified_unix = NonZeroU64::new(seconds).ok_or("zero")?;
        Ok(live)
    }

    fn names(state: &State) -> Vec<&str> {
        state
            .verified
            .iter()
            .map(|entry| entry.instance.instance_id.as_str())
            .collect()
    }

    #[test]
    fn a_verified_definition_outlives_its_slot() -> TestResult {
        let profile = profile()?;
        let binding = "cd".repeat(32);
        {
            let mut store = Store::open(profile.path(), binding.clone())?;
            store.edit(|state| {
                state.select(&checked_at("first", 5).map_err(|err| err.to_string())?)?;
                state.forget();
                state.select(&checked_at("second", 6).map_err(|err| err.to_string())?)?;
                // The host lists nothing for this device any more.
                state.reconcile(&[])
            })?;
        }
        let store = Store::open(profile.path(), binding)?;
        assert!(store.state().slots.is_empty());
        assert!(store.state().selected().is_none());
        assert_eq!(names(store.state()), ["first", "second"]);

        // A newer check replaces its own entry only.
        let mut state = store.state().clone();
        let mut live = checked_at("first", 9)?;
        live.display_name = "Luna".into();
        state.select(&live)?;
        assert_eq!(names(&state), ["first", "second"]);
        let entry = state.verified.first().ok_or("missing entry")?;
        assert_eq!(entry.display_name, "Luna");
        assert_eq!(entry.last_verified_unix.get(), 9);
        Ok(())
    }

    #[test]
    fn an_older_file_keeps_its_form() -> TestResult {
        let mut state = State::default();
        state.select(&row("first")?)?;
        state.verified.clear();
        let old = serde_json::to_vec(&state)?;
        assert!(!String::from_utf8(old.clone())?.contains("verified\":["));
        let read: State = serde_json::from_slice(&old)?;
        read.validate()?;
        assert_eq!(serde_json::to_vec(&read)?, old);
        Ok(())
    }

    #[test]
    fn only_the_oldest_unselected_definition_makes_room() -> TestResult {
        let mut state = State::default();
        for index in 0..MAX_PROFILE_ASSISTANTS {
            // The first one is the oldest and stays selected at the host.
            state.select(&checked_at(&format!("row-{index}"), index as u64 + 1)?)?;
            if index > 0 {
                state.forget();
            }
        }
        assert_eq!(state.verified.len(), MAX_PROFILE_ASSISTANTS);
        state.select(&checked_at("new", 1000)?)?;
        let known = names(&state);
        assert_eq!(known.len(), MAX_PROFILE_ASSISTANTS);
        assert!(known.contains(&"row-0") && known.contains(&"new"));
        assert!(!known.contains(&"row-1") && known.contains(&"row-2"));
        Ok(())
    }

    #[test]
    fn a_selection_beyond_the_limit_changes_nothing() -> TestResult {
        let mut state = State::default();
        for index in 0..MAX_PROFILE_ASSISTANTS {
            state.select(&row(&format!("row-{index}"))?)?;
        }
        let before = serde_json::to_vec(&state)?;
        assert!(state.select(&row("beyond")?).is_err());
        assert_eq!(serde_json::to_vec(&state)?, before);
        Ok(())
    }

    #[test]
    fn a_damaged_definition_makes_the_state_invalid() -> TestResult {
        let mut valid = State::default();
        valid.select(&row("first")?)?;
        let entry = valid.verified.first().ok_or("missing entry")?.clone();
        let broken = |change: fn(&mut VerifiedDefinition)| {
            let mut state = valid.clone();
            state.verified.iter_mut().for_each(change);
            state.validate().is_err()
        };
        assert!(broken(|entry| entry.host_key = [0; 32]));
        assert!(broken(|entry| entry.display_name = "\u{202e}Sol".into()));
        assert!(broken(|entry| entry.description = Some("a\nb".into())));
        assert!(!broken(|_| {}));
        let mut twice = valid.clone();
        twice.verified.push(entry);
        assert!(twice.validate().is_err());
        Ok(())
    }

    #[test]
    fn reading_needs_no_lock_and_creates_nothing() -> TestResult {
        let profile = profile()?;
        let binding = "cd".repeat(32);
        assert!(published(profile.path(), &binding)?.is_none());
        assert_eq!(fs::read_dir(profile.path())?.count(), 0);

        // An open conversation holds the store for its whole life.
        let mut store = Store::open(profile.path(), binding.clone())?;
        assert!(published(profile.path(), &binding)?.is_none());
        let live = row("first")?;
        store.edit(|state| state.select(&live))?;
        let seen = published(profile.path(), &binding)?.ok_or("nothing saved")?;
        assert_eq!(names(&seen), ["first"]);
        assert!(Store::open(profile.path(), binding.clone()).is_err());

        let file = profile.path().join(DIR).join(&binding).join(FILE);
        fs::write(&file, b"{}")?;
        assert!(published(profile.path(), &binding).is_err());
        Ok(())
    }
}
