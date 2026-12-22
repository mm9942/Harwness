//! One atomic snapshot for records, provenance, grants, profiles and
//! receipts. The separately sealed high-water mark detects replacement by
//! older data. It cannot detect a rollback of the entire machine and keys.
//! A change of the key and a restore are published the same way, so at every
//! moment either the old or the new state can be read.

use std::{
    ffi::OsStr,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_at_checked,
    ensure_private_regular, open_beneath, read_dir_names, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_secrets::SecretRecord;

use super::super::{
    custody,
    storage::{open_private_child, same_identity},
};
use super::*;
use crate::personal_uia_provision::private_child;

const DATA: &str = "state.v1";
pub(super) const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_HEAD: usize = 32 * 1024;
// Worst case for JSON ciphertext is four bytes per octet including
// separators. Bound the clear payload before encryption so a fresh nonce
// cannot make an otherwise smaller cleanup frame randomly exceed MAX_FRAME.
const MAX_PLAINTEXT: usize = (MAX_FRAME - 64 * 1024) / 4;
const CLEANUP_RECEIPT_BYTES: usize = 512;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    revision: u64,
    sealed: SecretRecord,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    revision: u64,
    digest: ContentDigest,
}

pub(super) struct Store<'a> {
    instance: &'a File,
    namespace: &'a Namespace,
    directory: Option<File>,
    exclusive: bool,
    head: Option<Head>,
}

pub(super) fn read_file(
    dir: &File,
    name: &str,
    max: usize,
) -> Result<Option<Vec<u8>>, HostError> {
    let path = Path::new(name);
    let mut file = match open_beneath(dir.as_fd(), path, OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > max as u64 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    (&mut file).take((max + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > max || !same_file_at(dir.as_fd(), path, &file)? {
        return Err(unavailable());
    }
    Ok(Some(bytes))
}

fn uncertain() -> HostError {
    HostError::Storage(
        "Speicherbestätigung ungewiss. Mit derselben Änderungs-ID und denselben Daten abgleichen."
            .into(),
    )
}

/// Whether this state is the only one that may follow the durable head. That
/// is the next revision, or a restore that names the revision it replaced.
fn succeeds(before: Option<Head>, state: &State) -> bool {
    let revision = before.map_or(0, |head| head.revision);
    state.previous == before.map(|head| head.digest)
        && match state.follows {
            None => revision.checked_add(1) == Some(state.revision),
            Some(old) => old == revision && state.revision > old,
        }
}

/// Pass every sealed value of the state through `change`, wherever it is, and
/// count them. Values of later fields are found by themselves.
pub(super) fn reseal(
    state: &State,
    change: &mut dyn FnMut(SecretRecord) -> Result<SecretRecord, HostError>,
) -> Result<(State, usize), HostError> {
    fn walk(
        value: &mut Value,
        change: &mut dyn FnMut(SecretRecord) -> Result<SecretRecord, HostError>,
        count: &mut usize,
    ) -> Result<(), HostError> {
        // No name of a space, fact or turn can contain an underscore.
        if value.get("envelope_format").is_some() {
            let sealed = serde_json::from_value(value.take()).map_err(|_| unavailable())?;
            *value = serde_json::to_value(change(sealed)?).map_err(|_| unavailable())?;
            *count += 1;
            return Ok(());
        }
        match value {
            Value::Object(fields) => fields
                .values_mut()
                .try_for_each(|field| walk(field, change, count)),
            Value::Array(items) => items
                .iter_mut()
                .try_for_each(|item| walk(item, change, count)),
            _ => Ok(()),
        }
    }
    let mut value = serde_json::to_value(state).map_err(|_| unavailable())?;
    let mut count = 0;
    walk(&mut value, change, &mut count)?;
    let state = serde_json::from_value(value).map_err(|_| unavailable())?;
    Ok((state, count))
}

impl<'a> Store<'a> {
    pub(super) fn open(
        instance: &'a File,
        namespace: &'a Namespace,
        exclusive: bool,
    ) -> Result<Self, HostError> {
        Self::open_with(instance, namespace, exclusive, exclusive)
    }

    /// Remote review can never bootstrap a new store, even on a write.
    pub(super) fn existing(
        instance: &'a File,
        namespace: &'a Namespace,
        exclusive: bool,
    ) -> Result<Self, HostError> {
        let store = Self::open_with(instance, namespace, exclusive, false)?;
        if store.directory.is_none() {
            return Err(HostError::Revoked);
        }
        Ok(store)
    }

    fn open_with(
        instance: &'a File,
        namespace: &'a Namespace,
        exclusive: bool,
        create: bool,
    ) -> Result<Self, HostError> {
        let name = Self::directory_name(namespace);
        // Linux flock on the directory pins a single generation under both
        // readers and writers. Opening a reader never creates state or keys.
        let directory = if create {
            Some(private_child(instance, &name)?)
        } else {
            match open_private_child(instance, &name) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                result => Some(result?),
            }
        };
        if let Some(dir) = &directory {
            let lock = if exclusive {
                dir.try_lock()
            } else {
                dir.try_lock_shared()
            };
            lock.map_err(|_| HostError::Busy("Speicher wird gerade verwendet.".into()))?;
        }
        let store = Self {
            instance,
            namespace,
            directory,
            exclusive,
            head: None,
        };
        store.current()?;
        Ok(store)
    }

    pub(super) fn directory_name(namespace: &Namespace) -> String {
        format!("memory-spaces-{}", namespace.id)
    }

    pub(super) fn current(&self) -> Result<(), HostError> {
        if let Some(dir) = &self.directory {
            let live = open_private_child(self.instance, &Self::directory_name(self.namespace))?;
            if !same_identity(dir, &live)? {
                return Err(HostError::Revoked);
            }
        }
        Ok(())
    }

    fn floor_name(&self) -> String {
        format!(".memory-floor-{}", self.namespace.id)
    }

    fn floor_scope(&self) -> Result<ContentDigest, HostError> {
        digest(&("uia-space-high-water/v1", self.namespace))
    }

    fn scope(&self, revision: u64) -> Result<ContentDigest, HostError> {
        digest(&("uia-space-snapshot/v1", self.namespace, revision))
    }

    fn floor(&self) -> Result<Option<Head>, HostError> {
        let Some(bytes) = read_file(self.instance, &self.floor_name(), MAX_HEAD)? else {
            return Ok(None);
        };
        let open = custody::open(
            self.instance,
            &self.namespace.purpose(),
            self.floor_scope()?.as_bytes(),
            &bytes,
        )?;
        serde_json::from_slice(&open)
            .map(Some)
            .map_err(|_| unavailable())
    }

    fn advance(&self, head: Head) -> Result<(), HostError> {
        let bytes = serde_json::to_vec(&head).map_err(|_| unavailable())?;
        let sealed = custody::seal(
            self.instance,
            &self.namespace.purpose(),
            self.floor_scope()?.as_bytes(),
            &bytes,
        )?;
        let result = write_atomic_at_with_outcome(
            self.instance.as_fd(),
            OsStr::new(&self.floor_name()),
            &sealed,
            AtomicWriteOptions::private(),
        )?;
        if !matches!(result, AtomicWriteOutcome::Committed) {
            return Err(uncertain());
        }
        Ok(())
    }

    pub(super) fn head(&self) -> Option<ContentDigest> {
        self.head.map(|h| h.digest)
    }

    pub(super) fn read(&mut self) -> Result<State, HostError> {
        let floor = self.floor()?;
        let bytes = self
            .directory
            .as_ref()
            .map(|dir| read_file(dir, DATA, MAX_FRAME))
            .transpose()?
            .flatten();
        let Some(bytes) = bytes else {
            if floor.is_some() {
                return Err(unavailable());
            }
            return Ok(State::new(self.namespace));
        };
        let (head, _, mut state) = self.snapshot(&bytes)?;
        if floor != Some(head) {
            // Recover only the unique successor of the durable floor. Crash
            // after rename but before floor advancement is safe.
            if !succeeds(floor, &state) {
                return Err(unavailable());
            }
            if self.exclusive {
                self.current()?;
                self.advance(head)?;
            }
        }
        self.current()?;
        self.head = Some(head);
        // A restore is settled now. The next change is an ordinary successor.
        state.follows = None;
        Ok(state)
    }

    /// Open and check one frame, also returning the generation of its key.
    fn snapshot(&self, bytes: &[u8]) -> Result<(Head, Option<u32>, State), HostError> {
        let frame: Frame = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
        let head = Head {
            revision: frame.revision,
            digest: ContentDigest::of(bytes),
        };
        let sealed = serde_json::to_vec(&frame.sealed).map_err(|_| unavailable())?;
        let plain = custody::open(
            self.instance,
            &self.namespace.purpose(),
            self.scope(head.revision)?.as_bytes(),
            &sealed,
        )?;
        let state: State = serde_json::from_slice(&plain).map_err(|_| unavailable())?;
        if state.revision != head.revision || !state.valid(self.namespace) {
            return Err(unavailable());
        }
        Ok((head, frame.sealed.key_generation, state))
    }

    pub(super) fn commit(
        &self,
        state: &State,
        deadline: Timestamp,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if state.follows.is_some() {
            return Err(unavailable());
        }
        self.publish(state, deadline, recheck)
    }

    /// Publish a restored state. Its revision is above both the replaced state
    /// and the backup, so neither an old snapshot nor an old approval returns.
    pub(super) fn install_restored(
        &self,
        state: &State,
        deadline: Timestamp,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if state.follows.is_none() {
            return Err(unavailable());
        }
        self.publish(state, deadline, recheck)
    }

    /// The keys of the assistant's own hosted store name no store. Another
    /// store in the same directory could use them too, so it blocks a change.
    fn require_sole(&self) -> Result<(), HostError> {
        if self.namespace.mode != Mode::Hosted || self.namespace.shared {
            return Ok(());
        }
        let own = [Self::directory_name(self.namespace), self.floor_name()];
        let foreign = read_dir_names(self.instance.as_fd())?.iter().any(|name| {
            let name = name.to_string_lossy();
            (name.starts_with("memory-spaces-") || name.starts_with(".memory-floor-"))
                && !own.iter().any(|expected| *expected == name)
        });
        if foreign {
            return Err(HostError::Denied(
                "Neben diesem Speicher liegt ein fremder Speicher. Der Schlüssel bleibt unverändert."
                    .into(),
            ));
        }
        Ok(())
    }

    /// Current and next key generation and the number of sealed values that
    /// would change with it. Creates nothing.
    pub(super) fn review_rotation(&self, state: &State) -> Result<(u32, u32, usize), HostError> {
        if self.head.is_none() {
            return Err(HostError::Denied(
                "Dieser Speicher enthält noch nichts.".into(),
            ));
        }
        self.require_sole()?;
        let keys = custody::generations(self.instance, &self.namespace.purpose())?
            .ok_or_else(unavailable)?;
        let (_, count) = reseal(state, &mut Ok::<SecretRecord, HostError>)?;
        Ok((keys.current, keys.next()?, count))
    }

    /// Commit `state` with everything sealed under the next key. The old key
    /// stays until that is done, so an interrupted run leaves a readable store
    /// and the same confirmation continues it. The answer tells whether the
    /// old key is gone.
    pub(super) fn rotate(
        &self,
        state: &State,
        deadline: Timestamp,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<bool, HostError> {
        if !self.exclusive {
            return Err(unavailable());
        }
        self.review_rotation(state)?;
        let purpose = self.namespace.purpose();
        custody::advance(self.instance, &purpose)?;
        let (renewed, _) = reseal(state, &mut |sealed| {
            custody::renew(self.instance, &purpose, &sealed)
        })?;
        self.commit(&renewed, deadline, recheck)?;
        // The change is done. A failed clean-up is reported and can be
        // repeated, it is no error of the change.
        Ok(self.retire_keys().unwrap_or(false))
    }

    /// Remove older keys once the stored frame, its high-water mark and every
    /// value inside are proved to use the current one. False: still in use.
    pub(super) fn retire_keys(&self) -> Result<bool, HostError> {
        let dir = self.directory.as_ref().ok_or_else(unavailable)?;
        if !self.exclusive {
            return Err(unavailable());
        }
        self.current()?;
        self.require_sole()?;
        let purpose = self.namespace.purpose();
        let keys = custody::generations(self.instance, &purpose)?.ok_or_else(unavailable)?;
        if keys.older.is_empty() {
            return Ok(true);
        }
        let bytes = read_file(dir, DATA, MAX_FRAME)?.ok_or_else(unavailable)?;
        let (head, generation, state) = self.snapshot(&bytes)?;
        let floor = read_file(self.instance, &self.floor_name(), MAX_HEAD)?;
        let floor: SecretRecord =
            serde_json::from_slice(&floor.ok_or_else(unavailable)?).map_err(|_| unavailable())?;
        let current = Some(keys.current);
        let mut unused = generation == current
            && floor.key_generation == current
            && self.floor()? == Some(head);
        reseal(&state, &mut |sealed| {
            unused &= sealed.key_generation == current;
            Ok(sealed)
        })?;
        if unused {
            custody::retire(self.instance, &purpose)?;
        }
        Ok(unused)
    }

    fn publish(
        &self,
        state: &State,
        deadline: Timestamp,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let dir = self.directory.as_ref().ok_or_else(unavailable)?;
        if !self.exclusive || !state.valid(self.namespace) || !succeeds(self.head, state) {
            return Err(unavailable());
        }
        let plain = Zeroizing::new(serde_json::to_vec(state).map_err(|_| unavailable())?);
        if plain.len() + state.cleanup_slots() * CLEANUP_RECEIPT_BYTES > MAX_PLAINTEXT {
            return Err(HostError::Busy("Speicherkontingent ausgeschöpft.".into()));
        }
        let sealed = custody::seal(
            self.instance,
            &self.namespace.purpose(),
            self.scope(state.revision)?.as_bytes(),
            &plain,
        )?;
        let frame = Frame {
            revision: state.revision,
            sealed: serde_json::from_slice(&sealed).map_err(|_| unavailable())?,
        };
        let bytes = serde_json::to_vec(&frame).map_err(|_| unavailable())?;
        if bytes.len() > MAX_FRAME {
            return Err(HostError::Busy("Speicherkontingent ausgeschöpft.".into()));
        }
        let head = Head {
            revision: state.revision,
            digest: ContentDigest::of(&bytes),
        };
        let result = write_atomic_at_checked(
            dir.as_fd(),
            OsStr::new(DATA),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                let denied =
                    || io::Error::new(io::ErrorKind::PermissionDenied, "memory authority changed");
                self.current().map_err(|_| denied())?;
                recheck().map_err(|_| denied())?;
                if Timestamp::now() >= deadline {
                    return Err(denied());
                }
                Ok(())
            },
        )?;
        if !matches!(result, AtomicWriteOutcome::Committed) {
            return Err(uncertain());
        }
        self.advance(head).map_err(|_| uncertain())?;
        self.current().map_err(|_| uncertain())
    }
}
