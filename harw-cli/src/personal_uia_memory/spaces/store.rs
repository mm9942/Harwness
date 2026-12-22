//! One atomic snapshot for records, provenance, grants, profiles and
//! receipts. The separately sealed high-water mark detects replacement by
//! older data. It cannot detect a rollback of the entire machine and keys.

use std::{
    ffi::OsStr,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_at_checked,
    ensure_private_regular, open_beneath, same_file_at, write_atomic_at_with_outcome,
};
use harw_secrets::SecretRecord;

use super::super::{
    custody,
    storage::{open_private_child, same_identity},
};
use super::*;
use crate::personal_uia_provision::private_child;

const DATA: &str = "state.v1";
const MAX_FRAME: usize = 32 * 1024 * 1024;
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

fn read_file(dir: &File, name: &str, max: usize) -> Result<Option<Vec<u8>>, HostError> {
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
        let frame: Frame = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        let head = Head {
            revision: frame.revision,
            digest: ContentDigest::of(&bytes),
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
        if floor != Some(head) {
            // Recover only the unique single-step successor of the durable
            // floor. Crash after rename but before floor advancement is safe.
            if floor.map_or(0, |h| h.revision).checked_add(1) != Some(head.revision)
                || state.previous != floor.map(|h| h.digest)
            {
                return Err(unavailable());
            }
            if self.exclusive {
                self.current()?;
                self.advance(head)?;
            }
        }
        self.current()?;
        self.head = Some(head);
        Ok(state)
    }

    pub(super) fn commit(
        &self,
        state: &State,
        deadline: Timestamp,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let dir = self.directory.as_ref().ok_or_else(unavailable)?;
        if !self.exclusive
            || !state.valid(self.namespace)
            || state.previous != self.head()
            || self.head.map_or(0, |h| h.revision).checked_add(1) != Some(state.revision)
        {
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
