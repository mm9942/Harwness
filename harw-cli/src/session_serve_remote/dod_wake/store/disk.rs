//! The only commit point is replacing the active key. A fresh key for
//! every write makes an older ciphertext unreadable after a tombstone.
//! The operator directory and its keys must stay outside exports, profiles
//! and backups. Whole-directory restoration requires a fresh grant epoch.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};

use aws_lc_rs::aead::{AES_256_GCM, Aad, Nonce, RandomizedNonceKey};
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, entry_type_at, open_beneath,
    open_dir_nofollow, read_dir_names, rename_at, same_file_at, unlink_at,
};
use zeroize::Zeroizing;

use super::{
    ContentDigest, DodWakeCommit, EVENT_WINDOW, PortError, State, WakeRequest, changed, gated, now,
    unavailable,
};

const KEY: &str = "active.key";
const NEXT: &str = "staged.key";
const DATA: [&str; 2] = ["registration.0", "registration.1"];
const DOMAIN: &[u8] = b"harw.dod.wake/registration-v1";
const MAX_BYTES: usize = 32 * 1024;
// One slot selector followed by a fresh AES-256 key.
const MATERIAL_LEN: usize = 33;
type Material = Zeroizing<Vec<u8>>;

fn storage<T>(result: std::io::Result<T>) -> Result<T, PortError> {
    result.map_err(|_| unavailable())
}

fn directory(path: &Path) -> Result<File, PortError> {
    let relative = path.strip_prefix("/").map_err(|_| unavailable())?;
    let root = storage(open_dir_nofollow(Path::new("/")))?;
    let dir = storage(open_beneath(root.as_fd(), relative, OpenMode::read_only()))?;
    storage(ensure_owned_directory(&dir))?;
    if storage(dir.metadata())?.mode() & 0o7777 != 0o700 {
        return Err(unavailable());
    }
    Ok(dir)
}

#[derive(PartialEq, Eq)]
struct Generation {
    size: u64,
    seconds: i64,
    nanos: i64,
}

fn private(dir: &File, name: &str, file: &File) -> Result<Generation, PortError> {
    storage(ensure_private_regular(file))?;
    let meta = storage(file.metadata())?;
    if meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || !storage(same_file_at(dir.as_fd(), Path::new(name), file))?
    {
        return Err(unavailable());
    }
    Ok(Generation {
        size: meta.len(),
        seconds: meta.ctime(),
        nanos: meta.ctime_nsec(),
    })
}

fn existing(dir: &File, name: &str) -> Result<Option<File>, PortError> {
    match open_beneath(dir.as_fd(), Path::new(name), OpenMode::read_only()) {
        Ok(file) => {
            private(dir, name, &file)?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unavailable()),
    }
}

fn remove(dir: &File, name: &str, file: &File) -> Result<(), PortError> {
    private(dir, name, file)?;
    storage(unlink_at(dir.as_fd(), Path::new(name)))
}

// Only called for the inactive slot and the unpublished key, under the
// exclusive directory lock. A crash may leave either file incomplete.
fn stage(dir: &File, name: &str, bytes: &[u8]) -> Result<File, PortError> {
    let mut file = storage(open_beneath(
        dir.as_fd(),
        Path::new(name),
        OpenMode::write_create_new(0o600),
    ))?;
    private(dir, name, &file)?;
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        let _ = remove(dir, name, &file);
        return Err(unavailable());
    }
    Ok(file)
}

fn cipher(key: &Material) -> Result<RandomizedNonceKey, PortError> {
    RandomizedNonceKey::new(&AES_256_GCM, &key[1..]).map_err(|_| unavailable())
}

fn seal(state: &State, index: usize) -> Result<(Material, Zeroizing<Vec<u8>>), PortError> {
    let mut key = Zeroizing::new(vec![0_u8; MATERIAL_LEN]);
    key[0] = u8::try_from(index).map_err(|_| unavailable())?;
    getrandom::fill(&mut key[1..]).map_err(|_| unavailable())?;
    // Reserve the entire bounded buffer before serializing the bearer.
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_BYTES));
    serde_json::to_writer(&mut *bytes, state).map_err(|_| unavailable())?;
    if bytes.len() + AES_256_GCM.tag_len() + AES_256_GCM.nonce_len() > MAX_BYTES {
        return Err(unavailable());
    }
    let nonce = cipher(&key)?
        .seal_in_place_append_tag(Aad::from(DOMAIN), &mut *bytes)
        .map_err(|_| unavailable())?;
    bytes.extend_from_slice(nonce.as_ref());
    Ok((key, bytes))
}

fn unseal(key: &Material, mut file: &File) -> Result<State, PortError> {
    let size = usize::try_from(storage(file.metadata())?.len()).map_err(|_| unavailable())?;
    if size > MAX_BYTES || size <= AES_256_GCM.nonce_len() + AES_256_GCM.tag_len() {
        return Err(unavailable());
    }
    let mut bytes = Zeroizing::new(vec![0_u8; size]);
    storage(file.read_exact(&mut bytes))?;
    let (ciphertext, nonce) = bytes.split_at_mut(size - AES_256_GCM.nonce_len());
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| unavailable())?;
    let plaintext = cipher(key)?
        .open_in_place(nonce, Aad::from(DOMAIN), ciphertext)
        .map_err(|_| unavailable())?;
    let state: State = serde_json::from_slice(plaintext).map_err(|_| unavailable())?;
    if state.previous.len() >= EVENT_WINDOW
        || state.last_event.is_some() != state.last_attempt.is_some()
        || state.registration.as_ref().is_some_and(|r| {
            state.revision == 0
                || r.expires_unix <= 0
                || match &r.token {
                    Some(token) => !WakeRequest::valid_token(&token.0),
                    None => r.standing.is_none(),
                }
        })
    {
        return Err(unavailable());
    }
    Ok(state)
}

pub(super) struct Disk {
    path: PathBuf,
    anchor: File,
}

struct Published {
    index: usize,
    key: File,
    data: File,
    key_generation: Generation,
    data_generation: Generation,
}

impl Published {
    fn check(&self, dir: &File, key_name: &str) -> Result<(), PortError> {
        if private(dir, key_name, &self.key)? != self.key_generation
            || private(dir, DATA[self.index], &self.data)? != self.data_generation
        {
            return Err(unavailable());
        }
        Ok(())
    }
}

pub(super) struct Slot<'a> {
    disk: &'a Disk,
    dir: File,
    active: Option<Published>,
    pub(super) state: State,
}

impl Disk {
    pub(super) fn open(root: &Path) -> Result<Self, PortError> {
        Ok(Self {
            path: root.to_owned(),
            anchor: directory(root)?,
        })
    }

    fn reopen(&self) -> Result<File, PortError> {
        let dir = directory(&self.path)?;
        let pinned = storage(self.anchor.metadata())?;
        let current = storage(dir.metadata())?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return Err(unavailable());
        }
        Ok(dir)
    }

    pub(super) fn lock(&self, initialize: Option<ContentDigest>) -> Result<Slot<'_>, PortError> {
        // Each call opens a distinct file description, also excluding
        // concurrent threads in this process. No lockfile can be swapped.
        let dir = self.reopen()?;
        dir.try_lock().map_err(|_| unavailable())?;
        let Some(mut key) = existing(&dir, KEY)? else {
            let binding = initialize.ok_or_else(unavailable)?;
            if !storage(read_dir_names(dir.as_fd()))?.is_empty() {
                return Err(unavailable());
            }
            return Ok(Slot {
                disk: self,
                dir,
                active: None,
                state: State::empty(binding, 0),
            });
        };
        let mut material = Zeroizing::new(vec![0_u8; MATERIAL_LEN]);
        let key_generation = private(&dir, KEY, &key)?;
        if key_generation.size != MATERIAL_LEN as u64 {
            return Err(unavailable());
        }
        storage(key.read_exact(&mut material))?;
        let index = usize::from(material[0]);
        let data =
            existing(&dir, DATA.get(index).ok_or_else(unavailable)?)?.ok_or_else(unavailable)?;
        let data_generation = private(&dir, DATA[index], &data)?;
        let state = unseal(&material, &data)?;
        drop(material);
        let slot = Slot {
            disk: self,
            dir,
            active: Some(Published {
                index,
                key,
                data,
                key_generation,
                data_generation,
            }),
            state,
        };
        slot.current()?;
        // Only a successful rename activates a staged key. Never adopt it
        // on recovery, even when it authenticates a more recent registration.
        let idle = DATA[1 - index];
        let staged = existing(&slot.dir, NEXT)?;
        let unused = existing(&slot.dir, idle)?;
        if staged.is_some() || unused.is_some() {
            storage(slot.dir.sync_all())?;
            if let Some(file) = staged {
                remove(&slot.dir, NEXT, &file)?;
            }
            if let Some(file) = unused {
                remove(&slot.dir, idle, &file)?;
            }
            storage(slot.dir.sync_all())?;
        }
        Ok(slot)
    }
}

impl Slot<'_> {
    pub(super) fn initial(&self) -> bool {
        self.active.is_none()
    }

    pub(super) fn current(&self) -> Result<(), PortError> {
        self.disk.reopen()?;
        if let Some(active) = &self.active {
            active.check(&self.dir, KEY)
        } else if storage(entry_type_at(self.dir.as_fd(), Path::new(KEY)))?.is_none() {
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    pub(super) fn publish(&mut self, authorize: &mut DodWakeCommit<'_>) -> Result<(), PortError> {
        let index = self.active.as_ref().map_or(0, |p| 1 - p.index);
        let (material, bytes) = seal(&self.state, index)?;
        self.current()?;
        let data = stage(&self.dir, DATA[index], &bytes)?;
        // Before publishing a new key, the ciphertext and its directory
        // entry must already survive a crash. Keep fsync outside the gate.
        storage(self.dir.sync_all())?;
        let key = stage(&self.dir, NEXT, &material)?;
        drop(material);
        let mut next = Published {
            index,
            key_generation: private(&self.dir, NEXT, &key)?,
            data_generation: private(&self.dir, DATA[index], &data)?,
            key,
            data,
        };
        let mut committed = false;
        let result = gated(authorize, || {
            self.current()?;
            next.check(&self.dir, NEXT)?;
            if self
                .state
                .registration
                .as_ref()
                .is_some_and(|r| r.ended(now()))
            {
                return Err(changed());
            }
            storage(rename_at(self.dir.as_fd(), Path::new(NEXT), Path::new(KEY)))?;
            committed = true;
            // Linux updates the renamed inode's ctime. Pin that generation
            // before releasing the commit gate and synchronizing the parent.
            next.key_generation = private(&self.dir, KEY, &next.key)?;
            Ok(())
        });
        if committed {
            let old = self.active.replace(next);
            storage(self.dir.sync_all())?;
            self.current()?;
            // Only retire the previous ciphertext after the new key is
            // durable. Restoring either old file alone must fail closed.
            if let Some(old) = old {
                remove(&self.dir, DATA[old.index], &old.data)?;
                storage(self.dir.sync_all())?;
            }
        } else if private(&self.dir, NEXT, &next.key).is_ok() {
            remove(&self.dir, NEXT, &next.key)?;
            remove(&self.dir, DATA[index], &next.data)?;
            storage(self.dir.sync_all())?;
        }
        result
    }
}
