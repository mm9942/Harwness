//! Downloads, uploads and copies that go on after an interruption.
//!
//! The work itself is done by [`TransferEngine`]. This file supplies its hosts, the person's
//! files and the keys, and shows its list. All files of the transfers and all keys belong to
//! one private directory and one keystore slot.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::{fs, io};

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use harw_protocol::cloud_files_v2::MAX_FILE_BYTES;
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_sealed_files::client::{HostClient, KnownHost};
use harw_sealed_files::keys::{FileEnd, FileKeys, FileRoute};
use harw_sealed_files::store::{KeyWrap, StoreError, TransferStore, WrapError};
use harw_sealed_files::transfer::{
    CancelEnd, CopyFile, DownloadFile, EngineError, EngineOptions, FailReason, FileView, Hosts,
    LocalError, LocalFiles, LocalRule, NewCopy, NewDownload, NewUpload, Sink, Source, TargetRule,
    TransferEngine, TransferKind, TransferState, TransferView, UploadFile,
};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use zeroize::Zeroizing;

use super::changes::exact_digest;
use super::{CloudBrowseError, FileCarrier, MobileFilePath, MobileFileSource, SourceRoute};
use crate::ServerProfile;
use crate::core::{Dialer, MobileCore};
use crate::home::{create_private_dir, write_private_atomic};
use crate::secrets::{KeystoreError, PlatformKeystore};

const SLOT: &str = "cloud-files-keys";
const SLOT_MAGIC: &[u8; 4] = b"HCK1";
const WRAP_DOMAIN: &[u8] = b"harw:mobile:cloud-files:wrap:v1\0";
const ID_BYTES: usize = 16;
const KEY_BYTES: usize = 32;

/// Parts of all transfers held in memory at once.
const MEMORY_BYTES: usize = 4 * 1024 * 1024;
/// The stored name also holds two node IDs of at most 128 bytes.
const MAX_LABEL_BYTES: usize = 700;
const COUNT_BYTES: u32 = 256 * 1024;

type Result<T> = std::result::Result<T, MobileTransferError>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fixed sentences: no names, places or hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MobileTransferError {
    #[error("the transfers are already open")]
    InUse,
    #[error("the transfers are already running")]
    AlreadyRunning,
    #[error("no such transfer")]
    Unknown,
    #[error("invalid transfer")]
    Invalid,
    #[error("not possible in the present state")]
    NotPossible,
    #[error("this host is not known")]
    HostUnknown,
    #[error("the known hosts were not set yet")]
    HostsMissing,
    #[error("the keys or files are locked")]
    Locked,
    #[error("the key of the transfers no longer exists")]
    KeyLost,
    #[error("no space left")]
    NoSpace,
    #[error("too many or too large transfers")]
    TooMany,
    #[error("the place is gone")]
    PlaceGone,
    #[error("the file cannot be used")]
    LocalFile,
    #[error("the transfers cannot be stored or read")]
    Storage,
    #[error("the transfers were closed")]
    Closed,
}

impl From<StoreError> for MobileTransferError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NoSpace => Self::NoSpace,
            StoreError::ReadOnly => Self::InUse,
            StoreError::TooMany => Self::TooMany,
            StoreError::Wrap(WrapError::Locked) => Self::Locked,
            StoreError::Wrap(WrapError::Lost) => Self::KeyLost,
            StoreError::Io(_)
            | StoreError::Damaged
            | StoreError::Newer
            | StoreError::Exists
            | StoreError::Wrap(WrapError::Failed) => Self::Storage,
        }
    }
}

impl From<EngineError> for MobileTransferError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::ReadOnly => Self::InUse,
            EngineError::AlreadyRunning => Self::AlreadyRunning,
            EngineError::Unknown => Self::Unknown,
            EngineError::Invalid => Self::Invalid,
            EngineError::NotPossible => Self::NotPossible,
            EngineError::Store(error) => error.into(),
        }
    }
}

impl From<LocalError> for MobileTransferError {
    fn from(error: LocalError) -> Self {
        match error {
            LocalError::Locked => Self::Locked,
            LocalError::Gone => Self::PlaceGone,
            LocalError::NoSpace => Self::NoSpace,
            LocalError::Exists | LocalError::Changed | LocalError::Failed => Self::LocalFile,
        }
    }
}

// --- Keys ----------------------------------------------------------------

/// Content of the keystore slot.
pub(super) struct Keys {
    /// Names the wrapping key in everything that it wrapped.
    id: [u8; ID_BYTES],
    wrapping: Zeroizing<[u8; KEY_BYTES]>,
    files: Arc<FileKeys>,
}

impl Keys {
    fn generate() -> std::result::Result<Self, WrapError> {
        let mut id = [0; ID_BYTES];
        let mut wrapping = Zeroizing::new([0; KEY_BYTES]);
        aws_lc_rs::rand::fill(&mut id).map_err(|_| WrapError::Failed)?;
        aws_lc_rs::rand::fill(wrapping.as_mut_slice()).map_err(|_| WrapError::Failed)?;
        Ok(Self {
            id,
            wrapping,
            files: Arc::new(FileKeys::generate().map_err(|_| WrapError::Failed)?),
        })
    }

    /// `HCK1 | id | wrapping key | file keys`.
    fn to_secret_bytes(&self) -> Zeroizing<Vec<u8>> {
        let files = self.files.to_secret_bytes();
        let length = SLOT_MAGIC.len() + ID_BYTES + KEY_BYTES + files.len();
        let mut bytes = Zeroizing::new(Vec::<u8>::with_capacity(length));
        bytes.extend_from_slice(SLOT_MAGIC);
        bytes.extend_from_slice(&self.id);
        bytes.extend_from_slice(self.wrapping.as_slice());
        bytes.extend_from_slice(&files);
        bytes
    }

    fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        let (id, rest) = bytes
            .strip_prefix(SLOT_MAGIC)?
            .split_first_chunk::<ID_BYTES>()?;
        let (wrapping, files) = rest.split_first_chunk::<KEY_BYTES>()?;
        Some(Self {
            id: *id,
            wrapping: Zeroizing::new(*wrapping),
            files: Arc::new(FileKeys::from_secret_bytes(files).ok()?),
        })
    }

    pub(super) fn files(&self) -> Arc<FileKeys> {
        self.files.clone()
    }

    fn cipher(&self) -> std::result::Result<RandomizedNonceKey, WrapError> {
        RandomizedNonceKey::new(&AES_256_GCM, self.wrapping.as_slice())
            .map_err(|_| WrapError::Failed)
    }

    fn aad(&self) -> Aad<Vec<u8>> {
        Aad::from([WRAP_DOMAIN, &self.id].concat())
    }

    /// `key id | nonce | ciphertext and tag`.
    fn seal(&self, clear: &[u8]) -> std::result::Result<Vec<u8>, WrapError> {
        let length = clear.len() + AES_256_GCM.tag_len();
        let mut sealed = Zeroizing::new(Vec::<u8>::with_capacity(length));
        sealed.extend_from_slice(clear);
        let nonce = self
            .cipher()?
            .seal_in_place_append_tag(self.aad(), &mut *sealed)
            .map_err(|_| WrapError::Failed)?;
        let nonce: &[u8; NONCE_LEN] = nonce.as_ref();
        Ok([&self.id[..], &nonce[..], &sealed[..]].concat())
    }

    /// What another key wrapped, or what was damaged, is lost.
    fn open(&self, wrapped: &[u8]) -> std::result::Result<Zeroizing<Vec<u8>>, WrapError> {
        let (id, rest) = wrapped
            .split_first_chunk::<ID_BYTES>()
            .ok_or(WrapError::Lost)?;
        let (nonce, sealed) = rest
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(WrapError::Lost)?;
        if *id != self.id {
            return Err(WrapError::Lost);
        }
        let mut clear = Zeroizing::new(sealed.to_vec());
        let length = self
            .cipher()?
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                self.aad(),
                clear.as_mut_slice(),
            )
            .map_err(|_| WrapError::Lost)?
            .len();
        clear.truncate(length);
        Ok(clear)
    }
}

/// What a host has proved on a pinned connection. All values are text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Learned {
    node: String,
    fingerprint: String,
    tenant: String,
    issuer: String,
}

/// Keys and learned values of the Cloud Files of this device.
pub(super) struct FilesHome {
    dir: PathBuf,
    keystore: Arc<dyn PlatformKeystore>,
    /// Only for a short look. A call of the keystore never holds it.
    keys: Mutex<Option<Arc<Keys>>>,
    /// Empty until the keys are open.
    hosts: Mutex<Vec<Learned>>,
    /// The hosts whose values may be stored. `None` until the platform has named them.
    allowed: Mutex<Option<Vec<FileEnd>>>,
    /// Held during calls of the keystore and changes of the file `hosts`. True after a reset:
    /// there is no new key any more.
    slot: Mutex<bool>,
}

impl FilesHome {
    fn new(dir: PathBuf, keystore: Arc<dyn PlatformKeystore>) -> Self {
        Self {
            dir,
            keystore,
            keys: Mutex::default(),
            hosts: Mutex::default(),
            allowed: Mutex::default(),
            slot: Mutex::default(),
        }
    }

    /// The keys if they are open already. Never blocks.
    fn loaded(&self) -> Option<Arc<Keys>> {
        lock(&self.keys).clone()
    }

    /// Blocks. `create`: something new is to be wrapped, so a missing or unusable key is
    /// replaced. What the old one wrapped stays lost. A locked key is never replaced.
    pub(super) fn open_keys(&self, create: bool) -> std::result::Result<Arc<Keys>, WrapError> {
        if let Some(keys) = self.loaded() {
            return Ok(keys);
        }
        let ended = lock(&self.slot);
        if let Some(keys) = self.loaded() {
            return Ok(keys);
        }
        if *ended {
            return Err(WrapError::Lost);
        }
        let read = || self.keystore.unwrap(SLOT.to_owned()).map(Zeroizing::new);
        let present = match read() {
            Ok(bytes) => match Keys::from_secret_bytes(&bytes) {
                Some(keys) => return Ok(self.publish(keys)),
                None => true,
            },
            Err(KeystoreError::Corrupt) => true,
            Err(KeystoreError::Missing) => false,
            Err(KeystoreError::Unavailable | KeystoreError::InvalidSlot) => {
                return Err(WrapError::Locked);
            }
        };
        if !create {
            return Err(WrapError::Lost);
        }
        let locked = |_| WrapError::Locked;
        if present {
            self.keystore.delete(SLOT.to_owned()).map_err(locked)?;
        }
        let keys = Keys::generate()?;
        let secret = keys.to_secret_bytes();
        self.keystore
            .wrap(SLOT.to_owned(), secret.to_vec())
            .map_err(locked)?;
        // Nothing may depend on a key that cannot be read back.
        if *read().map_err(locked)? != *secret {
            return Err(WrapError::Locked);
        }
        Ok(self.publish(keys))
    }

    /// The caller holds `slot`. Whoever sees the keys also sees the learned values.
    fn publish(&self, keys: Keys) -> Arc<Keys> {
        *lock(&self.hosts) = self.read_hosts(&keys);
        let keys = Arc::new(keys);
        *lock(&self.keys) = Some(keys.clone());
        keys
    }

    fn hosts_file(&self) -> PathBuf {
        self.dir.join("hosts")
    }

    /// Unreadable values count as unknown: the next direct connection learns them again.
    fn read_hosts(&self, keys: &Keys) -> Vec<Learned> {
        fs::read(self.hosts_file())
            .ok()
            .and_then(|sealed| keys.open(&sealed).ok())
            .and_then(|clear| serde_json::from_slice(&clear).ok())
            .unwrap_or_default()
    }

    /// The caller holds `slot`. If the new state cannot be written, the old one is removed.
    fn write_hosts(&self, keys: &Keys, hosts: Vec<Learned>) -> std::result::Result<(), StoreError> {
        let written = if hosts.is_empty() {
            remove_file(&self.hosts_file())
        } else {
            serde_json::to_vec(&hosts)
                .map_err(|_| StoreError::Damaged)
                .and_then(|clear| Ok(keys.seal(&clear)?))
                .and_then(|sealed| {
                    write_private_atomic(&self.hosts_file(), &sealed)
                        .map_err(|_| StoreError::Io(io::ErrorKind::Other))
                })
                .or_else(|_| remove_file(&self.hosts_file()))
        };
        *lock(&self.hosts) = hosts;
        written
    }

    /// The stored tenant and issuer key of exactly this host. Never blocks.
    fn known(&self, host: &FileEnd) -> Option<(String, [u8; MESSAGE_PUBLIC_KEY_BYTES])> {
        let fingerprint = hex::encode(host.fingerprint);
        let hosts = lock(&self.hosts);
        let known = hosts
            .iter()
            .find(|known| known.node == host.node.as_str() && known.fingerprint == fingerprint)?;
        let issuer = hex::decode(&known.issuer).ok()?.try_into().ok()?;
        Some((known.tenant.clone(), issuer))
    }

    pub(super) fn known_host(&self, host: FileEnd, client: FileEnd) -> KnownHost {
        let (tenant, issuer) = self.known(&host).unzip();
        KnownHost {
            route: FileRoute {
                host,
                client,
                tenant,
            },
            issuer,
        }
    }

    /// From now on only values of exactly these hosts are stored. Never blocks.
    fn allow(&self, hosts: Vec<FileEnd>) {
        *lock(&self.allowed) = Some(hosts);
    }

    /// Blocks. `stop` ends the connection that learned this. A browsing visit can outlive its
    /// host, so a host that was forgotten meanwhile is not stored again either.
    pub(super) fn remember(
        &self,
        stop: &CancellationToken,
        host: &FileEnd,
        tenant: &str,
        issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES],
    ) {
        let ended = lock(&self.slot);
        let allowed = lock(&self.allowed)
            .as_ref()
            .is_none_or(|hosts| hosts.contains(host));
        if *ended || !allowed || stop.is_cancelled() {
            return;
        }
        let Some(keys) = self.loaded() else {
            return;
        };
        let entry = Learned {
            node: host.node.as_str().to_owned(),
            fingerprint: hex::encode(host.fingerprint),
            tenant: tenant.to_owned(),
            issuer: hex::encode(issuer),
        };
        let mut hosts = lock(&self.hosts).clone();
        hosts.retain(|known| known.node != entry.node);
        hosts.push(entry);
        // Without the file they are only learned again after a restart.
        let _ = self.write_hosts(&keys, hosts);
    }

    /// Blocks. Removes the learned values of a host. With locked keys those of all hosts go,
    /// because nobody can take out a single one.
    fn forget(&self, node: &str) -> std::result::Result<(), StoreError> {
        // Before the slot is taken: what is being stored now is removed below, and nothing
        // follows it.
        if let Some(hosts) = lock(&self.allowed).as_mut() {
            hosts.retain(|host| host.node.as_str() != node);
        }
        if self.loaded().is_none() && !self.hosts_file().try_exists()? {
            return Ok(());
        }
        let keys = self.open_keys(false);
        let _slot = lock(&self.slot);
        match keys {
            Ok(keys) => self.keep(&keys, |known| known != node),
            Err(_) => remove_file(&self.hosts_file()),
        }
    }

    /// Blocks. Removes what belongs to no known host, if the keys are open.
    fn retain(&self, nodes: &HashSet<String>) -> std::result::Result<(), StoreError> {
        let _slot = lock(&self.slot);
        match self.loaded() {
            Some(keys) => self.keep(&keys, |known| nodes.contains(known)),
            None => Ok(()),
        }
    }

    /// The caller holds `slot`.
    fn keep(
        &self,
        keys: &Keys,
        wanted: impl Fn(&str) -> bool,
    ) -> std::result::Result<(), StoreError> {
        let hosts = lock(&self.hosts).clone();
        let count = hosts.len();
        let kept: Vec<_> = hosts
            .into_iter()
            .filter(|known| wanted(&known.node))
            .collect();
        if kept.len() == count {
            return Ok(());
        }
        self.write_hosts(keys, kept)
    }

    /// Blocks. Deletes the key. Open keys can still be used until [`Self::close`].
    fn delete_slot(&self) -> Result<()> {
        let mut ended = lock(&self.slot);
        *ended = true;
        match self.keystore.delete(SLOT.to_owned()) {
            Ok(()) | Err(KeystoreError::Missing) => Ok(()),
            Err(KeystoreError::Unavailable | KeystoreError::InvalidSlot) => {
                Err(MobileTransferError::Locked)
            }
            Err(KeystoreError::Corrupt) => Err(MobileTransferError::Storage),
        }
    }

    /// Blocks. The last step of a reset.
    fn close(&self) -> Result<()> {
        let mut ended = lock(&self.slot);
        *ended = true;
        *lock(&self.keys) = None;
        lock(&self.hosts).clear();
        Ok(remove_file(&self.hosts_file())?)
    }
}

impl KeyWrap for FilesHome {
    fn wrap(&self, clear: &[u8]) -> std::result::Result<Vec<u8>, WrapError> {
        self.open_keys(true)?.seal(clear)
    }

    fn unwrap(&self, wrapped: &[u8]) -> std::result::Result<Zeroizing<Vec<u8>>, WrapError> {
        self.open_keys(false)?.open(wrapped)
    }
}

fn remove_file(path: &Path) -> std::result::Result<(), StoreError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

// --- The person's files --------------------------------------------------

/// What happens if a download finds a file with its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLocalRule {
    /// Stop with [`MobileTransferFailure::Exists`].
    NewOnly,
    Skip,
    /// The sink chooses another name.
    KeepBoth,
    Replace,
}

impl From<MobileLocalRule> for LocalRule {
    fn from(rule: MobileLocalRule) -> Self {
        match rule {
            MobileLocalRule::NewOnly => Self::NewOnly,
            MobileLocalRule::Skip => Self::Skip,
            MobileLocalRule::KeepBoth => Self::KeepBoth,
            MobileLocalRule::Replace => Self::Replace,
        }
    }
}

impl From<LocalRule> for MobileLocalRule {
    fn from(rule: LocalRule) -> Self {
        match rule {
            LocalRule::NewOnly => Self::NewOnly,
            LocalRule::Skip => Self::Skip,
            LocalRule::KeepBoth => Self::KeepBoth,
            LocalRule::Replace => Self::Replace,
        }
    }
}

/// Problems of the person's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum TransferFileError {
    /// Usable again after the device was unlocked.
    #[error("the file is locked")]
    Locked,
    /// The place or the right to use it is gone.
    #[error("the place is gone")]
    Gone,
    #[error("a file with this name already exists")]
    Exists,
    #[error("no space left")]
    NoSpace,
    #[error("the file has changed")]
    Changed,
    #[error("the file cannot be used")]
    Failed,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for TransferFileError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        // The payload is deliberately ignored: it must never be formatted.
        Self::Failed
    }
}

impl From<TransferFileError> for LocalError {
    fn from(error: TransferFileError) -> Self {
        match error {
            TransferFileError::Locked => Self::Locked,
            TransferFileError::Gone => Self::Gone,
            TransferFileError::Exists => Self::Exists,
            TransferFileError::NoSpace => Self::NoSpace,
            TransferFileError::Changed => Self::Changed,
            TransferFileError::Failed => Self::Failed,
        }
    }
}

/// The person's files, implemented by the platform. A place is a string that is stored, for
/// example a URI, and still works after a restart. All calls here and of [`TransferSource`]
/// and [`TransferSink`] come from background threads and may block.
#[uniffi::export(with_foreign)]
pub trait TransferFiles: Send + Sync {
    /// Whether a download could be written there, before anything is loaded.
    fn check(
        &self,
        place: String,
        rule: MobileLocalRule,
        size: Option<u64>,
    ) -> std::result::Result<(), TransferFileError>;
    /// An existing folder is a success.
    fn create_folder(&self, place: String) -> std::result::Result<(), TransferFileError>;
    fn open_source(
        &self,
        place: String,
    ) -> std::result::Result<Arc<dyn TransferSource>, TransferFileError>;
    fn open_sink(
        &self,
        place: String,
        rule: MobileLocalRule,
    ) -> std::result::Result<Arc<dyn TransferSink>, TransferFileError>;
}

/// A file that is uploaded. Read once from the start.
#[uniffi::export(with_foreign)]
pub trait TransferSource: Send + Sync {
    /// The exact size in bytes. `None` if the platform does not know it; the file is then read
    /// once more to count it.
    fn size(&self) -> std::result::Result<Option<u64>, TransferFileError>;
    /// At most `max` bytes. No bytes mean the end of the file.
    fn read(&self, max: u32) -> std::result::Result<Vec<u8>, TransferFileError>;
}

/// The destination of a download. Nothing is visible under its final name before
/// [`Self::finish`].
#[uniffi::export(with_foreign)]
pub trait TransferSink: Send + Sync {
    /// Whether an earlier run already published exactly this file here. `digest` is BLAKE3.
    fn holds(&self, size: u64, digest: Vec<u8>) -> std::result::Result<bool, TransferFileError>;
    /// Empty what an earlier attempt left.
    fn restart(&self) -> std::result::Result<(), TransferFileError>;
    fn write(&self, bytes: Vec<u8>) -> std::result::Result<(), TransferFileError>;
    /// Sync the content and make it visible. Another file is replaced only if the rule says so;
    /// otherwise the answer is [`TransferFileError::Exists`].
    fn finish(&self) -> std::result::Result<(), TransferFileError>;
    /// Remove what is unfinished. A published file stays.
    fn discard(&self) -> std::result::Result<(), TransferFileError>;
}

struct PlatformFiles(Arc<dyn TransferFiles>);

impl LocalFiles for PlatformFiles {
    fn check(
        &self,
        place: &str,
        rule: LocalRule,
        size: Option<u64>,
    ) -> std::result::Result<(), LocalError> {
        Ok(self.0.check(place.to_owned(), rule.into(), size)?)
    }

    fn folder(&self, place: &str) -> std::result::Result<(), LocalError> {
        Ok(self.0.create_folder(place.to_owned())?)
    }

    fn source(&self, place: &str) -> std::result::Result<Box<dyn Source>, LocalError> {
        Ok(Box::new(PlatformSource {
            source: self.0.open_source(place.to_owned())?,
            files: self.0.clone(),
            place: place.to_owned(),
        }))
    }

    fn sink(&self, place: &str, rule: LocalRule) -> std::result::Result<Box<dyn Sink>, LocalError> {
        Ok(Box::new(PlatformSink(
            self.0.open_sink(place.to_owned(), rule.into())?,
        )))
    }
}

struct PlatformSource {
    source: Arc<dyn TransferSource>,
    files: Arc<dyn TransferFiles>,
    place: String,
}

/// More bytes than asked for cannot be placed and are an error.
fn read_piece(source: &dyn TransferSource, max: u32) -> std::result::Result<Vec<u8>, LocalError> {
    let bytes = source.read(max)?;
    if bytes.len() as u64 > u64::from(max) {
        return Err(LocalError::Failed);
    }
    Ok(bytes)
}

impl Source for PlatformSource {
    fn size(&mut self) -> std::result::Result<u64, LocalError> {
        if let Some(size) = self.source.size()? {
            return Ok(size);
        }
        // Counted on a second source, so that this one stays at its start.
        let other = self.files.open_source(self.place.clone())?;
        let mut size = 0_u64;
        loop {
            let read = read_piece(&*other, COUNT_BYTES)?.len() as u64;
            if read == 0 {
                return Ok(size);
            }
            size += read;
            if size > MAX_FILE_BYTES {
                return Err(LocalError::Failed);
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> std::result::Result<usize, LocalError> {
        let max = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let bytes = read_piece(&*self.source, max)?;
        buf.get_mut(..bytes.len())
            .ok_or(LocalError::Failed)?
            .copy_from_slice(&bytes);
        Ok(bytes.len())
    }
}

struct PlatformSink(Arc<dyn TransferSink>);

impl Sink for PlatformSink {
    fn holds(&mut self, size: u64, digest: &[u8; 32]) -> std::result::Result<bool, LocalError> {
        Ok(self.0.holds(size, digest.to_vec())?)
    }

    fn restart(&mut self) -> std::result::Result<(), LocalError> {
        Ok(self.0.restart()?)
    }

    fn write(&mut self, bytes: &[u8]) -> std::result::Result<(), LocalError> {
        Ok(self.0.write(bytes.to_vec())?)
    }

    fn finish(&mut self) -> std::result::Result<(), LocalError> {
        Ok(self.0.finish()?)
    }

    fn discard(&mut self) {
        let _ = self.0.discard();
    }
}

// --- Hosts ---------------------------------------------------------------

/// One pinned host. Both profiles are as for [`MobileCore::cloud_file_source`].
#[derive(Clone, uniffi::Record)]
pub struct MobileTransferHost {
    pub anchor: ServerProfile,
    pub target: ServerProfile,
}

struct HostEntry {
    route: SourceRoute,
    host: FileEnd,
    own: FileEnd,
    /// Made with the first request. Never shared with a browsing visit: leaving the Files
    /// screen must not end transfers.
    client: Option<HostConnection>,
}

#[derive(Clone)]
struct HostConnection {
    client: Arc<HostClient>,
    carrier: Arc<FileCarrier>,
}

impl HostEntry {
    fn new(route: SourceRoute) -> std::result::Result<Self, CloudBrowseError> {
        Ok(Self {
            host: route.host_end()?,
            own: route.client_end()?,
            route,
            client: None,
        })
    }
}

struct TransferHosts {
    /// By node ID. `None` until the platform has named the hosts.
    known: Mutex<Option<HashMap<String, HostEntry>>>,
    home: Arc<FilesHome>,
    runtime: Handle,
    stop: CancellationToken,
}

impl Hosts for TransferHosts {
    /// Called from async code, so this neither asks the keystore nor reads a file. The keys are
    /// open by then: a transfer only runs after its plan was unwrapped.
    fn client(&self, host: &str) -> Option<Arc<HostClient>> {
        let mut known = lock(&self.known);
        let entry = known.as_mut()?.get_mut(host)?;
        if entry.client.is_none() {
            let keys = self.home.loaded()?;
            let carrier = Arc::new(FileCarrier::transfers(
                entry.route.clone(),
                entry.host.clone(),
                self.stop.child_token(),
                self.home.clone(),
                self.runtime.clone(),
            ));
            let known = self.home.known_host(entry.host.clone(), entry.own.clone());
            entry.client = Some(HostConnection {
                client: Arc::new(HostClient::new(carrier.clone(), keys.files(), known)),
                carrier,
            });
        }
        entry.client.as_ref().map(|open| open.client.clone())
    }
}

impl TransferHosts {
    fn are_set(&self) -> bool {
        lock(&self.known).is_some()
    }

    fn knows(&self, hosts: &[&str]) -> bool {
        lock(&self.known)
            .as_ref()
            .is_some_and(|known| hosts.iter().all(|host| known.contains_key(*host)))
    }

    /// Takes over the complete set. Unchanged hosts keep their connections. Returns the hosts
    /// that are gone.
    fn replace(&self, hosts: HashMap<String, HostEntry>) -> Vec<String> {
        let mut retired = Vec::new();
        let removed = {
            let mut known = lock(&self.known);
            let mut old = known.take().unwrap_or_default();
            let hosts: HashMap<String, HostEntry> = hosts
                .into_iter()
                .map(|(id, new)| match old.remove(&id) {
                    Some(entry) if entry.route.same_authority(&new.route) => (id, entry),
                    changed => {
                        retired.extend(changed.and_then(|entry| entry.client));
                        (id, new)
                    }
                })
                .collect();
            self.home
                .allow(hosts.values().map(|entry| entry.host.clone()).collect());
            *known = Some(hosts);
            old
        };
        let gone = removed.keys().cloned().collect();
        retired.extend(removed.into_values().filter_map(|entry| entry.client));
        self.retire(retired);
        gone
    }

    fn remove(&self, host: &str) {
        let removed = lock(&self.known)
            .as_mut()
            .and_then(|known| known.remove(host));
        self.retire(removed.and_then(|entry| entry.client).into_iter().collect());
    }

    /// The hosts stay known, so that a transfer that still stops finds its host offline and not
    /// gone.
    fn retire_all(&self) {
        let open = lock(&self.known)
            .iter()
            .flat_map(HashMap::values)
            .filter_map(|entry| entry.client.clone())
            .collect();
        self.retire(open);
    }

    fn retire(&self, connections: Vec<HostConnection>) {
        for HostConnection { client, carrier } in connections {
            // Dialing ends at once; the open visits end as soon as their lanes are free.
            carrier.end();
            self.runtime.spawn(async move { client.retire().await });
        }
    }
}

// --- Records -------------------------------------------------------------

#[derive(uniffi::Record)]
pub struct MobileDownload {
    /// `server_node_id` of a host from [`MobileTransfers::set_hosts`].
    pub host: String,
    pub name: String,
    /// Places of folders, created in this order.
    pub folders: Vec<String>,
    pub files: Vec<MobileDownloadFile>,
}

#[derive(uniffi::Record)]
pub struct MobileDownloadFile {
    pub origin: MobileFilePath,
    pub revision: String,
    pub size: Option<u64>,
    pub place: String,
    pub rule: MobileLocalRule,
}

/// What happens if an upload or copy finds a file with its name.
#[derive(Clone, uniffi::Enum)]
pub enum MobileTargetRule {
    /// Stop with [`MobileTransferFailure::Exists`].
    NewOnly,
    Skip,
    /// Use the next free name such as `report (2).pdf`.
    KeepBoth,
    /// Replace exactly this revision and no other.
    Replace {
        revision: String,
        digest: Option<Vec<u8>>,
    },
}

impl TryFrom<MobileTargetRule> for TargetRule {
    type Error = MobileTransferError;

    fn try_from(rule: MobileTargetRule) -> Result<Self> {
        Ok(match rule {
            MobileTargetRule::NewOnly => Self::NewOnly,
            MobileTargetRule::Skip => Self::Skip,
            MobileTargetRule::KeepBoth => Self::KeepBoth,
            MobileTargetRule::Replace { revision, digest } => Self::Replace {
                revision,
                digest: exact_digest(digest).map_err(|_| MobileTransferError::Invalid)?,
            },
        })
    }
}

#[derive(uniffi::Record)]
pub struct MobileUpload {
    /// `server_node_id` of a host from [`MobileTransfers::set_hosts`].
    pub host: String,
    pub name: String,
    /// Created in this order.
    pub folders: Vec<MobileFilePath>,
    pub files: Vec<MobileUploadFile>,
}

#[derive(uniffi::Record)]
pub struct MobileUploadFile {
    pub place: String,
    pub target: MobileFilePath,
    pub rule: MobileTargetRule,
}

/// A copy from one host to another. This device only passes sealed parts on.
#[derive(uniffi::Record)]
pub struct MobileCopy {
    pub from: String,
    pub to: String,
    pub name: String,
    /// Created on the target in this order.
    pub folders: Vec<MobileFilePath>,
    pub files: Vec<MobileCopyFile>,
}

#[derive(uniffi::Record)]
pub struct MobileCopyFile {
    pub origin: MobileFilePath,
    pub revision: String,
    pub size: Option<u64>,
    pub target: MobileFilePath,
    pub rule: MobileTargetRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTransferKind {
    Download,
    Upload,
    Copy,
}

impl From<TransferKind> for MobileTransferKind {
    fn from(kind: TransferKind) -> Self {
        match kind {
            TransferKind::Download => Self::Download,
            TransferKind::Upload => Self::Upload,
            TransferKind::Copy => Self::Copy,
        }
    }
}

/// Why a file stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTransferFailure {
    SourceChanged,
    TargetChanged,
    Exists,
    NotShared,
    NotWritable,
    Integrity,
    Damaged,
    NewerStore,
    KeyLost,
    NoSpace,
    HostNoSpace,
    TooLarge,
    /// See [`MobileTransfers::change_place`].
    PlaceGone,
    LocalFile,
    HostGone,
    IdentityChanged,
    VisitRefused,
    Unsupported,
    Conflict,
    /// The host cannot say whether the file was stored. Final: only looking at the target helps.
    OutcomeUnknown,
    HostRefused,
    Protocol,
}

impl From<FailReason> for MobileTransferFailure {
    fn from(reason: FailReason) -> Self {
        match reason {
            FailReason::SourceChanged => Self::SourceChanged,
            FailReason::TargetChanged => Self::TargetChanged,
            FailReason::Exists => Self::Exists,
            FailReason::NotShared => Self::NotShared,
            FailReason::NotWritable => Self::NotWritable,
            FailReason::Integrity => Self::Integrity,
            FailReason::Damaged => Self::Damaged,
            FailReason::NewerStore => Self::NewerStore,
            FailReason::KeyLost => Self::KeyLost,
            FailReason::NoSpace => Self::NoSpace,
            FailReason::HostNoSpace => Self::HostNoSpace,
            FailReason::TooLarge => Self::TooLarge,
            FailReason::PlaceGone => Self::PlaceGone,
            FailReason::LocalFile => Self::LocalFile,
            FailReason::HostGone => Self::HostGone,
            FailReason::IdentityChanged => Self::IdentityChanged,
            FailReason::VisitRefused => Self::VisitRefused,
            FailReason::Unsupported => Self::Unsupported,
            FailReason::Conflict => Self::Conflict,
            FailReason::OutcomeUnknown => Self::OutcomeUnknown,
            FailReason::HostRefused => Self::HostRefused,
            FailReason::Protocol => Self::Protocol,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTransferState {
    Queued,
    Running,
    WaitingNetwork,
    WaitingUnlock,
    Paused,
    /// All parts are there; the whole file is compared with its digest.
    Checking,
    /// The checked file is written to its destination.
    Saving,
    Done,
    /// `can_resume`: the parts are kept, and [`MobileTransfers::resume`] tries again.
    Failed {
        reason: MobileTransferFailure,
        can_resume: bool,
    },
}

impl From<TransferState> for MobileTransferState {
    fn from(state: TransferState) -> Self {
        match state {
            TransferState::Queued => Self::Queued,
            TransferState::Running => Self::Running,
            TransferState::WaitingNetwork => Self::WaitingNetwork,
            TransferState::WaitingUnlock => Self::WaitingUnlock,
            TransferState::Paused => Self::Paused,
            TransferState::Checking => Self::Checking,
            TransferState::Saving => Self::Saving,
            TransferState::Done => Self::Done,
            TransferState::Failed(reason) => Self::Failed {
                reason: reason.into(),
                can_resume: reason.can_resume(),
            },
        }
    }
}

/// One job for display. An absent value is not known, for example because the keys are locked,
/// and must never be shown as zero.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTransfer {
    pub id: String,
    pub kind: Option<MobileTransferKind>,
    pub name: Option<String>,
    /// Source of a download or copy, target of an upload.
    pub host: Option<String>,
    /// Target of a copy.
    pub to: Option<String>,
    pub state: MobileTransferState,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub bytes_per_second: Option<u64>,
    pub files_total: Option<u64>,
    pub files_done: Option<u64>,
    pub files_skipped: Option<u64>,
    pub files_failed: Option<u64>,
    pub folders_failed: Option<u64>,
}

impl From<TransferView> for MobileTransfer {
    fn from(view: TransferView) -> Self {
        let count = |count: Option<usize>| count.map(|count| count as u64);
        let (name, host, to) = match view.name.as_deref().map(JobName::parse) {
            Some(Some(job)) => (
                Some(job.label.to_owned()),
                Some(job.from.to_owned()),
                job.to.map(str::to_owned),
            ),
            Some(None) => (view.name, None, None),
            None => (None, None, None),
        };
        Self {
            id: view.id,
            kind: view.kind.map(Into::into),
            name,
            host,
            to,
            state: view.state.into(),
            bytes_done: view.bytes_done,
            bytes_total: view.bytes_total,
            bytes_per_second: view.bytes_per_second,
            files_total: count(view.files_total),
            files_done: count(view.files_done),
            files_skipped: count(view.files_skipped),
            files_failed: count(view.files_failed),
            folders_failed: count(view.folders_failed),
        }
    }
}

/// One file of a job. An absent value is not known and never zero.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTransferFile {
    /// Path on the host. For uploads and copies the requested target.
    pub name: Option<String>,
    pub state: MobileTransferState,
    /// Finished without a transfer, because the name was taken.
    pub skipped: bool,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
}

impl From<FileView> for MobileTransferFile {
    fn from(view: FileView) -> Self {
        Self {
            name: view.name,
            state: view.state.into(),
            skipped: view.skipped,
            bytes_done: view.bytes_done,
            bytes_total: view.bytes_total,
        }
    }
}

/// What was removed without being asked for since the last run that ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MobileTransferRun {
    /// Unfinished jobs whose key no longer exists.
    pub key_lost: u32,
    /// Jobs that were about to finish a file. It may exist at its destination.
    pub may_exist: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileCancelEnd {
    Cancelled,
    /// A file was about to be finished and may exist at its destination.
    MayExist,
}

impl From<CancelEnd> for MobileCancelEnd {
    fn from(end: CancelEnd) -> Self {
        match end {
            CancelEnd::Cancelled => Self::Cancelled,
            CancelEnd::MayExist => Self::MayExist,
        }
    }
}

/// The engine does not tell the hosts of a job, so they are stored with its name, which is
/// wrapped like the rest of the plan: `from`, `to` or nothing, and the label, one per line.
struct JobName<'a> {
    from: &'a str,
    to: Option<&'a str>,
    label: &'a str,
}

impl<'a> JobName<'a> {
    /// A long label is cut.
    fn stored(&self) -> Result<String> {
        if self.label.trim().is_empty() {
            return Err(MobileTransferError::Invalid);
        }
        let mut end = self.label.len().min(MAX_LABEL_BYTES);
        while !self.label.is_char_boundary(end) {
            end -= 1;
        }
        let to = self.to.unwrap_or_default();
        Ok(format!("{}\n{to}\n{}", self.from, &self.label[..end]))
    }

    fn parse(name: &'a str) -> Option<Self> {
        let node = |id: &str| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        let mut lines = name.splitn(3, '\n');
        let (from, to, label) = (lines.next()?, lines.next()?, lines.next()?);
        let to = (!to.is_empty()).then_some(to);
        (node(from) && to.is_none_or(node)).then_some(Self { from, to, label })
    }
}

// --- Notices -------------------------------------------------------------

/// Learns that the list of transfers changed, and reads it again. Calls come from background
/// threads, one at a time.
#[uniffi::export(with_foreign)]
pub trait TransferListener: Send + Sync {
    fn transfers_changed(&self);
}

#[derive(Default)]
struct Notices {
    listener: Mutex<Option<Arc<dyn TransferListener>>>,
    /// Held for one whole delivery.
    calling: Mutex<()>,
    /// The thread of the present delivery.
    thread: Mutex<Option<ThreadId>>,
    new_listener: Notify,
}

impl Notices {
    /// After this returns the old listener is never called again, except when called from
    /// inside a callback, where it cannot wait for itself.
    fn set(&self, listener: Option<Arc<dyn TransferListener>>) {
        let old = std::mem::replace(&mut *lock(&self.listener), listener);
        self.new_listener.notify_one();
        let inside = *lock(&self.thread) == Some(thread::current().id());
        if !inside {
            drop(lock(&self.calling));
        }
        drop(old);
    }

    fn deliver(&self) {
        let _calling = lock(&self.calling);
        let listener = lock(&self.listener).clone();
        let Some(listener) = listener else {
            return;
        };
        *lock(&self.thread) = Some(thread::current().id());
        // A panicking listener must not end the notices.
        let _ = catch_unwind(AssertUnwindSafe(|| listener.transfers_changed()));
        *lock(&self.thread) = None;
    }

    /// Holds nothing of the engine: its store must be free as soon as the transfers end.
    async fn run(self: Arc<Self>, mut revisions: watch::Receiver<u64>, stop: CancellationToken) {
        loop {
            tokio::select! { biased;
                () = stop.cancelled() => return,
                changed = revisions.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = self.new_listener.notified() => {}
            }
            let notices = self.clone();
            let _ = spawn_blocking(move || notices.deliver()).await;
        }
    }
}

// --- Transfers -----------------------------------------------------------

/// All downloads, uploads and copies of this device.
#[derive(uniffi::Object)]
pub struct MobileTransfers {
    runtime: Handle,
    dialer: Dialer,
    local: harw_node_transport::LocalNode,
    notices: Arc<Notices>,
    inner: Arc<Inner>,
}

struct Inner {
    engine: TransferEngine,
    hosts: Arc<TransferHosts>,
    home: Arc<FilesHome>,
    files: Arc<PlatformFiles>,
    /// Held while the set of hosts and the jobs have to fit together.
    gate: tokio::sync::Mutex<()>,
    /// What the next run reports.
    removed: Mutex<MobileTransferRun>,
    stop: CancellationToken,
}

/// Why a job is removed without being asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stale {
    HostGone,
    KeyLost,
    /// Its key is lost, but everything was finished before.
    Over,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    spawn_blocking(work)
        .await
        .unwrap_or(Err(MobileTransferError::Storage))
}

impl Inner {
    fn require_open(&self) -> Result<()> {
        if self.stop.is_cancelled() {
            return Err(MobileTransferError::Closed);
        }
        Ok(())
    }

    fn require_hosts(&self, hosts: &[&str]) -> Result<()> {
        if self.hosts.knows(hosts) {
            Ok(())
        } else {
            Err(MobileTransferError::HostUnknown)
        }
    }

    /// While the guard lives, these hosts stay known.
    async fn admit(&self, hosts: &[&str]) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let gate = self.gate.lock().await;
        self.require_open()?;
        self.require_hosts(hosts)?;
        Ok(gate)
    }

    fn stale(&self, view: &TransferView) -> Option<Stale> {
        let Some(name) = &view.name else {
            // Locked jobs are looked at again after they can be read.
            if view.state != TransferState::Failed(FailReason::KeyLost) {
                return None;
            }
            let over = match (view.files_total, view.files_done, view.files_skipped) {
                (Some(total), Some(done), Some(skipped)) => done + skipped == total,
                _ => false,
            };
            return Some(if over { Stale::Over } else { Stale::KeyLost });
        };
        let job = JobName::parse(name)?;
        let known =
            self.hosts.knows(&[job.from]) && job.to.is_none_or(|to| self.hosts.knows(&[to]));
        (self.hosts.are_set() && !known).then_some(Stale::HostGone)
    }

    /// Removes jobs of hosts that are not known any more and jobs that nobody can read again.
    /// What cannot be removed now is tried again next time. Returns the first error.
    async fn sweep(&self) -> Result<()> {
        let mut outcome = Ok(());
        for view in self.engine.list() {
            let Some(stale) = self.stale(&view) else {
                continue;
            };
            if self.stop.is_cancelled() {
                break;
            }
            match self.engine.cancel(&view.id).await {
                Ok(end) => {
                    let mut removed = lock(&self.removed);
                    removed.key_lost += u32::from(stale == Stale::KeyLost);
                    removed.may_exist += u32::from(end == CancelEnd::MayExist);
                }
                Err(EngineError::Unknown) => {}
                Err(error) => outcome = outcome.and(Err(error.into())),
            }
        }
        let nodes = lock(&self.hosts.known)
            .as_ref()
            .map(|known| known.keys().cloned().collect::<HashSet<_>>());
        if let Some(nodes) = nodes {
            let home = self.home.clone();
            let retained = blocking(move || Ok(home.retain(&nodes)?)).await;
            outcome = outcome.and(retained);
        }
        outcome
    }

    /// A sweep that also ends if its caller goes away, so that everything removed is counted.
    fn start_sweep(self: &Arc<Self>) -> JoinHandle<()> {
        let inner = self.clone();
        tokio::spawn(async move {
            let _gate = inner.gate.lock().await;
            // A failed sweep stops no transfer. It is repeated with the next one.
            let _ = inner.sweep().await;
        })
    }

    fn has_stale(&self) -> bool {
        self.engine
            .list()
            .iter()
            .any(|view| self.stale(view).is_some())
    }

    async fn run(self: &Arc<Self>) -> Result<MobileTransferRun> {
        let _ = self.start_sweep().await;
        {
            // After an unlock a job may turn out to be stale while others go on.
            let mut revisions = self.engine.subscribe();
            let mut sweep: Option<JoinHandle<()>> = None;
            let run = self.engine.run();
            tokio::pin!(run);
            loop {
                tokio::select! { biased;
                    end = &mut run => {
                        end?;
                        break;
                    }
                    Ok(()) = revisions.changed() => {
                        if sweep.as_ref().is_none_or(JoinHandle::is_finished) && self.has_stale() {
                            sweep = Some(self.start_sweep());
                        }
                    }
                }
            }
        }
        let _ = self.start_sweep().await;
        Ok(std::mem::take(&mut *lock(&self.removed)))
    }

    /// Blocks: the size is bound into every part, so it must be exact before the job is stored.
    fn sized(&self, files: Vec<MobileUploadFile>) -> Result<Vec<UploadFile>> {
        files
            .into_iter()
            .map(|file| {
                self.require_open()?;
                Ok(UploadFile {
                    size: self.files.source(&file.place)?.size()?,
                    place: file.place,
                    target: file.target.into(),
                    rule: file.rule.try_into()?,
                })
            })
            .collect()
    }

    /// Goes on after an error and returns the first one.
    async fn reset(&self) -> Result<()> {
        self.stop.cancel();
        let _gate = self.gate.lock().await;
        self.hosts.replace(HashMap::new());
        let home = self.home.clone();
        let mut outcome = blocking(move || home.delete_slot()).await;
        for view in self.engine.list() {
            match self.engine.cancel(&view.id).await {
                Ok(_) | Err(EngineError::Unknown) => {}
                Err(error) => outcome = outcome.and(Err(error.into())),
            }
        }
        let home = self.home.clone();
        outcome.and(blocking(move || home.close()).await)
    }
}

#[uniffi::export]
impl MobileCore {
    /// Opens the stored transfers. Blocks; call off the main thread. There is one object per
    /// core, a second one is [`MobileTransferError::InUse`]. `directory` is private to the app
    /// and excluded from backups. Locked keys are no error: the transfers then wait for them.
    pub fn cloud_transfers(
        &self,
        directory: String,
        keystore: Arc<dyn PlatformKeystore>,
        files: Arc<dyn TransferFiles>,
    ) -> Result<Arc<MobileTransfers>> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(MobileTransferError::Closed)?
            .handle()
            .clone();
        let dir = PathBuf::from(directory);
        if !dir.is_absolute() {
            return Err(MobileTransferError::Invalid);
        }
        create_private_dir(&dir).map_err(|_| MobileTransferError::Storage)?;
        let stop = CancellationToken::new();
        let home = Arc::new(FilesHome::new(dir.clone(), keystore));
        let store = TransferStore::open(&dir.join("transfers"), home.clone())?;
        if !store.is_writer() {
            return Err(MobileTransferError::InUse);
        }
        let hosts = Arc::new(TransferHosts {
            known: Mutex::default(),
            home: home.clone(),
            runtime: runtime.clone(),
            stop: stop.clone(),
        });
        let files = Arc::new(PlatformFiles(crate::host_tools::with_workspace(files)));
        let engine = TransferEngine::new(
            Arc::new(store),
            hosts.clone(),
            files.clone(),
            EngineOptions {
                memory_bytes: MEMORY_BYTES,
            },
        )?;
        let notices = Arc::new(Notices::default());
        runtime.spawn(notices.clone().run(engine.subscribe(), stop.clone()));
        Ok(Arc::new(MobileTransfers {
            runtime,
            dialer: self.shared.dialer.clone(),
            local: self.local.clone(),
            notices,
            inner: Arc::new(Inner {
                engine,
                hosts,
                home,
                files,
                gate: tokio::sync::Mutex::default(),
                removed: Mutex::default(),
                stop,
            }),
        }))
    }
}

impl MobileTransfers {
    /// Work that is finished even if the caller goes away.
    async fn finish<T, W>(&self, work: impl FnOnce(Arc<Inner>) -> W + Send + 'static) -> Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T>> + Send + 'static,
    {
        self.inner.require_open()?;
        self.runtime
            .spawn(work(self.inner.clone()))
            .await
            .unwrap_or(Err(MobileTransferError::Closed))
    }

    /// Checks all hosts before anything changes.
    fn entries(&self, hosts: Vec<MobileTransferHost>) -> Result<HashMap<String, HostEntry>> {
        let mut entries: HashMap<String, HostEntry> = HashMap::new();
        for host in hosts {
            let entry = SourceRoute::checked(&self.dialer, &self.local, host.anchor, host.target)
                .and_then(HostEntry::new)
                .map_err(|_| MobileTransferError::Invalid)?;
            let id = entry.host.node.as_str().to_owned();
            match entries.get(&id) {
                Some(other) if !other.route.same_authority(&entry.route) => {
                    return Err(MobileTransferError::Invalid);
                }
                Some(_) => {}
                None => {
                    entries.insert(id, entry);
                }
            }
        }
        Ok(entries)
    }
}

#[uniffi::export]
impl MobileTransfers {
    /// Like [`MobileCore::cloud_file_source`], but with the keys for searching and changing.
    /// Its end does not touch the transfers.
    pub fn cloud_file_source(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
    ) -> std::result::Result<Arc<MobileFileSource>, CloudBrowseError> {
        let route = SourceRoute::checked(&self.dialer, &self.local, anchor, target)?;
        MobileFileSource::create(
            self.runtime.clone(),
            route,
            Some(self.inner.home.clone()),
            self.inner.stop.child_token(),
        )
    }

    /// Names all hosts that this device knows now, by the `server_node_id` of `target`. It is
    /// always the complete set: transfers and learned values of every other host are deleted.
    /// An empty set is valid and deletes all transfers. If deleting fails, the hosts are taken
    /// over anyway, and the next run tries again.
    pub async fn set_hosts(self: Arc<Self>, hosts: Vec<MobileTransferHost>) -> Result<()> {
        let entries = self.entries(hosts)?;
        self.finish(move |inner| async move {
            let _gate = inner.gate.lock().await;
            inner.require_open()?;
            let gone = inner.hosts.replace(entries);
            let home = inner.home.clone();
            let forgotten = blocking(move || {
                gone.iter()
                    .fold(Ok(()), |all, node| all.and(home.forget(node)))
                    .map_err(Into::into)
            })
            .await;
            inner.sweep().await.and(forgotten)
        })
        .await
    }

    /// Forgets one host with its transfers and learned values. Its locked transfers follow as
    /// soon as they can be read. The host itself is not told. An open source of
    /// [`Self::cloud_file_source`] ends only with its own `invalidate`; it stores nothing more.
    pub async fn forget_host(self: Arc<Self>, node_id: String) -> Result<()> {
        self.finish(move |inner| async move {
            let _gate = inner.gate.lock().await;
            inner.require_open()?;
            inner.hosts.remove(&node_id);
            let home = inner.home.clone();
            let forgotten = blocking(move || Ok(home.forget(&node_id)?)).await;
            inner.sweep().await.and(forgotten)
        })
        .await
    }

    /// Stores a download and returns its ID. It begins with [`Self::run_pending`].
    pub async fn enqueue_download(self: Arc<Self>, download: MobileDownload) -> Result<String> {
        self.finish(move |inner| async move {
            let name = JobName {
                from: &download.host,
                to: None,
                label: &download.name,
            }
            .stored()?;
            let _gate = inner.admit(&[&download.host]).await?;
            let files = download.files.into_iter().map(|file| DownloadFile {
                origin: file.origin.into(),
                revision: file.revision,
                size: file.size,
                place: file.place,
                rule: file.rule.into(),
            });
            let new = NewDownload {
                name,
                files: files.collect(),
                folders: download.folders,
                host: download.host,
            };
            Ok(inner.engine.enqueue_download(new).await?)
        })
        .await
    }

    /// Stores an upload and returns its ID. It begins with [`Self::run_pending`]. A source of
    /// unknown size is read once before, which takes a while for a large file.
    pub async fn enqueue_upload(self: Arc<Self>, upload: MobileUpload) -> Result<String> {
        self.finish(move |inner| async move {
            let name = JobName {
                from: &upload.host,
                to: None,
                label: &upload.name,
            }
            .stored()?;
            inner.require_hosts(&[&upload.host])?;
            let (counting, files) = (inner.clone(), upload.files);
            let files = blocking(move || counting.sized(files)).await?;
            let _gate = inner.admit(&[&upload.host]).await?;
            let new = NewUpload {
                name,
                files,
                folders: upload.folders.into_iter().map(Into::into).collect(),
                host: upload.host,
            };
            Ok(inner.engine.enqueue_upload(new).await?)
        })
        .await
    }

    /// Stores a copy between two hosts and returns its ID. It begins with
    /// [`Self::run_pending`].
    pub async fn enqueue_copy(self: Arc<Self>, copy: MobileCopy) -> Result<String> {
        self.finish(move |inner| async move {
            let name = JobName {
                from: &copy.from,
                to: Some(&copy.to),
                label: &copy.name,
            }
            .stored()?;
            let files = copy
                .files
                .into_iter()
                .map(|file| {
                    Ok(CopyFile {
                        origin: file.origin.into(),
                        revision: file.revision,
                        size: file.size,
                        target: file.target.into(),
                        rule: file.rule.try_into()?,
                    })
                })
                .collect::<Result<_>>()?;
            let _gate = inner.admit(&[&copy.from, &copy.to]).await?;
            let new = NewCopy {
                name,
                files,
                folders: copy.folders.into_iter().map(Into::into).collect(),
                from: copy.from,
                to: copy.to,
            };
            Ok(inner.engine.enqueue_copy(new).await?)
        })
        .await
    }

    /// Stops a job until [`Self::resume`], also after a restart.
    pub async fn pause(self: Arc<Self>, id: String) -> Result<()> {
        self.finish(move |inner| async move { Ok(inner.engine.pause(&id).await?) })
            .await
    }

    /// Continues a paused job, and tries again what failed and can resume.
    pub async fn resume(self: Arc<Self>, id: String) -> Result<()> {
        self.finish(move |inner| async move { Ok(inner.engine.resume(&id).await?) })
            .await
    }

    /// Stops a job and deletes its parts and keys, or removes a finished one from the list.
    /// What was completed before stays.
    pub async fn cancel(self: Arc<Self>, id: String) -> Result<MobileCancelEnd> {
        self.finish(move |inner| async move { Ok(inner.engine.cancel(&id).await?.into()) })
            .await
    }

    /// Gives a file that failed with [`MobileTransferFailure::PlaceGone`] another place. `file`
    /// is its position in [`Self::files`].
    pub async fn change_place(self: Arc<Self>, id: String, file: u32, place: String) -> Result<()> {
        self.finish(move |inner| async move {
            let file = usize::try_from(file).map_err(|_| MobileTransferError::Invalid)?;
            Ok(inner.engine.change_place(&id, file, place).await?)
        })
        .await
    }

    /// All jobs in the order in which they were started. Reads only the memory.
    pub fn list(&self) -> Vec<MobileTransfer> {
        self.inner
            .engine
            .list()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// The files of one job. Reads only the memory.
    pub fn files(&self, id: String) -> Option<Vec<MobileTransferFile>> {
        let files = self.inner.engine.files(&id)?;
        Some(files.into_iter().map(Into::into).collect())
    }

    /// Replaces the listener and calls the new one once. After this returns the old one is
    /// never called again, except when this is called from inside its callback. Waits for a
    /// callback that is running, so call it off the main thread if the callback uses that.
    pub fn set_listener(&self, listener: Option<Arc<dyn TransferListener>>) {
        self.notices.set(listener);
    }

    /// The network is back or the device was unlocked: a running [`Self::run_pending`] tries
    /// everything again that waits.
    pub fn network_available(&self) {
        self.inner.engine.network_available();
    }

    /// Works on the transfers. [`Self::set_hosts`] must have been called before. It returns when
    /// nothing can go on by itself, also when everything waits for an unlock; call it again
    /// after an unlock or a new job. Dropping the call is safe at any time.
    pub async fn run_pending(self: Arc<Self>) -> Result<MobileTransferRun> {
        self.inner.require_open()?;
        if !self.inner.hosts.are_set() {
            return Err(MobileTransferError::HostsMissing);
        }
        let inner = self.inner.clone();
        let task = self.runtime.spawn(async move {
            tokio::select! { biased;
                () = inner.stop.cancelled() => Err(MobileTransferError::Closed),
                result = inner.run() => result,
            }
        });
        AbortOnDropHandle::new(task)
            .await
            .unwrap_or(Err(MobileTransferError::Closed))
    }

    /// Deletes all transfers, learned values and keys, for example when the app is reset. It
    /// goes on after an error and reports the first one. Afterwards this object is closed.
    pub async fn reset(self: Arc<Self>) -> Result<()> {
        let inner = self.inner.clone();
        self.runtime
            .spawn(async move { inner.reset().await })
            .await
            .unwrap_or(Err(MobileTransferError::Closed))
    }

    /// Stops all work and keeps everything stored. The store is free for another object as soon
    /// as this one is released.
    pub fn shut_down(&self) {
        self.inner.stop.cancel();
        self.inner.hosts.retire_all();
    }
}

impl Drop for MobileTransfers {
    fn drop(&mut self) {
        self.shut_down();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::super::tests::host_profile;
    use super::*;
    use crate::secrets::test_support::MemoryKeystore;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const TENANT: &str = "tenant-1";
    const ISSUER: [u8; MESSAGE_PUBLIC_KEY_BYTES] = [5; MESSAGE_PUBLIC_KEY_BYTES];

    /// One content for every place. Nothing can be downloaded to here.
    #[derive(Default)]
    struct MemoryFiles {
        content: Vec<u8>,
        size: Option<u64>,
        /// Sources answer with more than they were asked for.
        greedy: bool,
        opened: AtomicUsize,
    }

    struct MemorySource {
        content: Vec<u8>,
        size: Option<u64>,
        greedy: bool,
        next: Mutex<usize>,
    }

    impl TransferFiles for MemoryFiles {
        fn check(
            &self,
            _place: String,
            _rule: MobileLocalRule,
            _size: Option<u64>,
        ) -> std::result::Result<(), TransferFileError> {
            Ok(())
        }

        fn create_folder(&self, _place: String) -> std::result::Result<(), TransferFileError> {
            Ok(())
        }

        fn open_source(
            &self,
            _place: String,
        ) -> std::result::Result<Arc<dyn TransferSource>, TransferFileError> {
            self.opened.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(MemorySource {
                content: self.content.clone(),
                size: self.size,
                greedy: self.greedy,
                next: Mutex::new(0),
            }))
        }

        fn open_sink(
            &self,
            _place: String,
            _rule: MobileLocalRule,
        ) -> std::result::Result<Arc<dyn TransferSink>, TransferFileError> {
            Err(TransferFileError::Failed)
        }
    }

    impl TransferSource for MemorySource {
        fn size(&self) -> std::result::Result<Option<u64>, TransferFileError> {
            Ok(self.size)
        }

        fn read(&self, max: u32) -> std::result::Result<Vec<u8>, TransferFileError> {
            if self.greedy {
                return Ok(vec![0; max as usize + 1]);
            }
            let mut next = lock(&self.next);
            let end = self.content.len().min(*next + max as usize);
            let bytes = self.content[*next..end].to_vec();
            *next = end;
            Ok(bytes)
        }
    }

    struct Setup {
        core: Arc<MobileCore>,
        keystore: Arc<MemoryKeystore>,
        files: Arc<MemoryFiles>,
        dir: tempfile::TempDir,
    }

    impl Setup {
        fn new() -> TestResult<Self> {
            Self::with_files(MemoryFiles::default())
        }

        fn with_files(files: MemoryFiles) -> TestResult<Self> {
            Ok(Self {
                core: MobileCore::new(vec![3; 32], "Phone".into())?,
                keystore: MemoryKeystore::new(),
                files: Arc::new(files),
                dir: tempfile::tempdir()?,
            })
        }

        /// Work that still ends may hold the store for a moment.
        async fn open(&self) -> TestResult<Arc<MobileTransfers>> {
            let mut tries = 0;
            loop {
                match self.try_open() {
                    Err(MobileTransferError::InUse) if tries < 250 => tries += 1,
                    opened => return Ok(opened?),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn try_open(&self) -> Result<Arc<MobileTransfers>> {
            let directory = self.dir.path().to_string_lossy().into_owned();
            self.core
                .cloud_transfers(directory, self.keystore.clone(), self.files.clone())
        }

        fn break_key(&self) {
            lock(&self.keystore.slots).insert(SLOT.into(), b"garbage".to_vec());
        }
    }

    fn host(second: bool) -> TestResult<MobileTransferHost> {
        Ok(MobileTransferHost {
            anchor: host_profile(false)?,
            target: host_profile(second)?,
        })
    }

    fn node(second: bool) -> TestResult<String> {
        Ok(host_profile(second)?.server_node_id)
    }

    fn end(second: bool) -> TestResult<FileEnd> {
        let key = hex::decode(host_profile(second)?.server_public_key_hex)?;
        Ok(FileEnd {
            node: node(second)?.parse()?,
            fingerprint: harw_node_transport::node_key_fingerprint(&key).ok_or("no fingerprint")?,
        })
    }

    fn target(path: &str) -> MobileFilePath {
        MobileFilePath {
            export: "home".into(),
            path: path.into(),
        }
    }

    fn download(second: bool, name: &str) -> TestResult<MobileDownload> {
        Ok(MobileDownload {
            host: node(second)?,
            name: name.into(),
            folders: Vec::new(),
            files: vec![MobileDownloadFile {
                origin: target("docs/a.txt"),
                revision: "r-1".into(),
                size: Some(10),
                place: "memory:a".into(),
                rule: MobileLocalRule::NewOnly,
            }],
        })
    }

    fn upload() -> TestResult<MobileUpload> {
        Ok(MobileUpload {
            host: node(false)?,
            name: "a.txt".into(),
            folders: Vec::new(),
            files: vec![MobileUploadFile {
                place: "memory:a".into(),
                target: target("docs/a.txt"),
                rule: MobileTargetRule::NewOnly,
            }],
        })
    }

    async fn until(done: impl Fn() -> bool) -> TestResult {
        for _ in 0..500 {
            if done() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err("the expected state was not reached".into())
    }

    fn learn(transfers: &MobileTransfers, second: bool) -> TestResult {
        let stop = CancellationToken::new();
        let home = &transfers.inner.home;
        home.remember(&stop, &end(second)?, TENANT, &ISSUER);
        assert!(home.known(&end(second)?).is_some());
        Ok(())
    }

    #[test]
    fn wrapped_records_open_only_with_their_own_key() -> TestResult {
        let keys = Keys::generate()?;
        let same = Keys::from_secret_bytes(&keys.to_secret_bytes()).ok_or("not readable")?;
        let sealed = keys.seal(b"record")?;
        assert_eq!(same.open(&sealed)?.as_slice(), b"record");
        for index in [0, ID_BYTES, sealed.len() - 1] {
            let mut damaged = sealed.clone();
            damaged[index] ^= 1;
            assert_eq!(same.open(&damaged).err(), Some(WrapError::Lost));
        }
        assert_eq!(same.open(&sealed[..20]).err(), Some(WrapError::Lost));
        assert_eq!(Keys::generate()?.open(&sealed).err(), Some(WrapError::Lost));
        assert!(Keys::from_secret_bytes(b"garbage").is_none());
        Ok(())
    }

    #[test]
    fn stored_names_keep_their_hosts_and_cut_long_labels() -> TestResult {
        let long = "\u{e4}".repeat(MAX_LABEL_BYTES);
        let stored = JobName {
            from: "node-a",
            to: Some("node-b"),
            label: &long,
        }
        .stored()?;
        let job = JobName::parse(&stored).ok_or("not readable")?;
        assert_eq!((job.from, job.to), ("node-a", Some("node-b")));
        assert_eq!(job.label.len(), MAX_LABEL_BYTES);

        let stored = JobName {
            from: "node-a",
            to: None,
            label: "a\nb",
        }
        .stored()?;
        let job = JobName::parse(&stored).ok_or("not readable")?;
        assert_eq!((job.from, job.to, job.label), ("node-a", None, "a\nb"));

        assert!(JobName::parse("photo.jpg").is_none());
        assert!(JobName::parse("not a node\n\nphoto.jpg").is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transfers_and_learned_values_survive_a_restart() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        assert_eq!(setup.try_open().err(), Some(MobileTransferError::InUse));
        assert_eq!(
            transfers.clone().run_pending().await.err(),
            Some(MobileTransferError::HostsMissing)
        );
        assert_eq!(
            transfers
                .clone()
                .enqueue_download(download(false, "a.txt")?)
                .await
                .err(),
            Some(MobileTransferError::HostUnknown)
        );
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        let id = transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        learn(&transfers, false)?;
        transfers.shut_down();
        assert_eq!(
            transfers.clone().pause(id.clone()).await.err(),
            Some(MobileTransferError::Closed)
        );
        drop(transfers);

        let transfers = setup.open().await?;
        let list = transfers.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert_eq!(list[0].kind, Some(MobileTransferKind::Download));
        assert_eq!(list[0].name.as_deref(), Some("a.txt"));
        assert_eq!(list[0].host, Some(node(false)?));
        assert_eq!(list[0].to, None);
        assert_eq!(list[0].bytes_total, Some(10));
        let (tenant, issuer) = transfers
            .inner
            .home
            .known(&end(false)?)
            .ok_or("the host was not learned")?;
        assert!(tenant == TENANT && issuer == ISSUER);
        // Another key is another host.
        let mut other = end(false)?;
        other.fingerprint[0] ^= 1;
        assert!(transfers.inner.home.known(&other).is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn locked_transfers_wait_and_go_on_after_the_unlock() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        drop(transfers);
        let slot = setup.keystore.stored(SLOT);
        assert!(slot.is_some());

        setup.keystore.fail_next(KeystoreError::Unavailable);
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        let list = transfers.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, MobileTransferState::WaitingUnlock);
        assert!(list[0].name.is_none() && list[0].host.is_none());
        let run = transfers.clone().run_pending().await?;
        assert_eq!(run, MobileTransferRun::default());
        assert_eq!(setup.keystore.stored(SLOT), slot);

        setup.keystore.clear_failure();
        let run = tokio::spawn(transfers.clone().run_pending());
        until(|| {
            transfers.list().first().is_some_and(|job| {
                job.name.is_some() && job.state != MobileTransferState::WaitingUnlock
            })
        })
        .await?;
        transfers.shut_down();
        assert_eq!(run.await?.err(), Some(MobileTransferError::Closed));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_slot_never_gets_a_new_key() -> TestResult {
        let setup = Setup::new()?;
        setup.keystore.fail_next(KeystoreError::Unavailable);
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        let refused = transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await;
        assert_eq!(refused.err(), Some(MobileTransferError::Locked));
        setup.keystore.clear_failure();
        assert!(setup.keystore.stored(SLOT).is_none());
        transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        assert!(setup.keystore.stored(SLOT).is_some());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transfers_with_a_lost_key_are_removed_and_counted_once() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        drop(transfers);
        setup.break_key();

        let transfers = setup.open().await?;
        assert_eq!(transfers.list().len(), 1);
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        assert!(transfers.list().is_empty());
        assert_eq!(setup.keystore.stored(SLOT), Some(b"garbage".to_vec()));
        assert_eq!(transfers.clone().run_pending().await?.key_lost, 1);
        assert_eq!(
            transfers.clone().run_pending().await?,
            MobileTransferRun::default()
        );

        transfers
            .clone()
            .enqueue_download(download(false, "b.txt")?)
            .await?;
        assert_eq!(transfers.list()[0].name.as_deref(), Some("b.txt"));
        let slot = setup.keystore.stored(SLOT).ok_or("no new key")?;
        assert!(Keys::from_secret_bytes(&slot).is_some());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forgotten_host_takes_only_its_own_transfers_along() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers
            .clone()
            .set_hosts(vec![host(false)?, host(true)?])
            .await?;
        for second in [false, true] {
            transfers
                .clone()
                .enqueue_download(download(second, "a.txt")?)
                .await?;
            learn(&transfers, second)?;
        }
        transfers.clone().forget_host(node(false)?).await?;
        let list = transfers.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].host, Some(node(true)?));
        assert!(transfers.inner.home.known(&end(false)?).is_none());
        assert!(transfers.inner.home.known(&end(true)?).is_some());
        // A browsing visit that is still open brings nothing back, and neither does one that
        // was pinned to another key.
        let mut other = end(true)?;
        other.fingerprint[0] ^= 1;
        for late in [end(false)?, other] {
            let stop = CancellationToken::new();
            transfers.inner.home.remember(&stop, &late, TENANT, &ISSUER);
            assert!(transfers.inner.home.known(&late).is_none());
        }
        assert!(transfers.inner.home.known(&end(true)?).is_some());
        assert_eq!(
            transfers
                .clone()
                .enqueue_download(download(false, "a.txt")?)
                .await
                .err(),
            Some(MobileTransferError::HostUnknown)
        );

        // The empty set is a choice of its own.
        transfers.clone().set_hosts(Vec::new()).await?;
        assert!(transfers.list().is_empty());
        assert!(!transfers.inner.home.hosts_file().exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_forgotten_while_locked_goes_after_the_unlock() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers
            .clone()
            .set_hosts(vec![host(false)?, host(true)?])
            .await?;
        for second in [false, true] {
            transfers
                .clone()
                .enqueue_download(download(second, "a.txt")?)
                .await?;
            learn(&transfers, second)?;
        }
        drop(transfers);

        setup.keystore.fail_next(KeystoreError::Unavailable);
        let transfers = setup.open().await?;
        transfers.clone().forget_host(node(false)?).await?;
        // Nobody can take a single host out of the sealed file.
        assert!(!transfers.inner.home.hosts_file().exists());
        transfers.clone().set_hosts(vec![host(true)?]).await?;
        assert_eq!(transfers.list().len(), 2);

        setup.keystore.clear_failure();
        let run = tokio::spawn(transfers.clone().run_pending());
        until(|| transfers.list().len() == 1).await?;
        assert_eq!(transfers.list()[0].host, Some(node(true)?));
        transfers.shut_down();
        assert_eq!(run.await?.err(), Some(MobileTransferError::Closed));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_hosts_change_nothing() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        let mut direct = host(true)?;
        direct.target.onion = None;
        direct.target.endpoint = "127.0.0.1:9".into();
        let mut twice = host(false)?;
        twice.target.onion = host_profile(true)?.onion;
        for hosts in [vec![host(false)?, direct], vec![host(false)?, twice]] {
            assert_eq!(
                transfers.clone().set_hosts(hosts).await.err(),
                Some(MobileTransferError::Invalid)
            );
            assert!(!transfers.inner.hosts.are_set());
        }
        // Named twice in the same way is one host.
        transfers
            .clone()
            .set_hosts(vec![host(false)?, host(false)?])
            .await?;
        assert!(transfers.inner.hosts.knows(&[&node(false)?]));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn browsing_visits_are_independent_of_each_other() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        let source = || -> TestResult<Arc<MobileFileSource>> {
            Ok(transfers.cloud_file_source(host_profile(false)?, host_profile(false)?)?)
        };
        let (first, second) = (source()?, source()?);
        assert_ne!(first.scope, second.scope);
        first.invalidate();
        assert!(first.stop.is_cancelled());
        assert!(!second.stop.is_cancelled() && !transfers.inner.stop.is_cancelled());
        transfers.shut_down();
        assert!(second.stop.is_cancelled());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_of_unknown_size_is_counted_before_its_upload() -> TestResult {
        let setup = Setup::with_files(MemoryFiles {
            content: vec![7; 600_000],
            ..MemoryFiles::default()
        })?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        transfers.clone().enqueue_upload(upload()?).await?;
        assert_eq!(transfers.list()[0].bytes_total, Some(600_000));
        // One to ask for the size and one to count.
        assert_eq!(setup.files.opened.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_gives_too_much_is_refused() -> TestResult {
        let setup = Setup::with_files(MemoryFiles {
            greedy: true,
            ..MemoryFiles::default()
        })?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        assert_eq!(
            transfers.clone().enqueue_upload(upload()?).await.err(),
            Some(MobileTransferError::LocalFile)
        );
        assert!(transfers.list().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_leaves_no_transfer_key_or_host() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        learn(&transfers, false)?;
        transfers.clone().reset().await?;
        assert!(transfers.list().is_empty());
        assert!(setup.keystore.stored(SLOT).is_none());
        assert!(!transfers.inner.home.hosts_file().exists());
        assert_eq!(
            transfers.inner.home.open_keys(true).err(),
            Some(WrapError::Lost)
        );
        assert_eq!(
            transfers.clone().set_hosts(Vec::new()).await.err(),
            Some(MobileTransferError::Closed)
        );
        drop(transfers);
        assert!(setup.open().await?.list().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_with_a_locked_slot_reports_it_and_deletes_the_rest() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        transfers.clone().set_hosts(vec![host(false)?]).await?;
        transfers
            .clone()
            .enqueue_download(download(false, "a.txt")?)
            .await?;
        setup.keystore.fail_next(KeystoreError::Unavailable);
        assert_eq!(
            transfers.clone().reset().await.err(),
            Some(MobileTransferError::Locked)
        );
        assert!(transfers.list().is_empty());
        Ok(())
    }

    struct Announcing(Mutex<mpsc::Sender<()>>);

    impl TransferListener for Announcing {
        fn transfers_changed(&self) {
            let _ = lock(&self.0).send(());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_listener_is_called_at_once() -> TestResult {
        let setup = Setup::new()?;
        let transfers = setup.open().await?;
        let (sender, called) = mpsc::channel();
        transfers.set_listener(Some(Arc::new(Announcing(Mutex::new(sender)))));
        called.recv_timeout(Duration::from_secs(10))?;
        Ok(())
    }

    /// Takes itself away while it is called.
    #[derive(Default)]
    struct Leaving {
        notices: OnceLock<Arc<Notices>>,
        calls: AtomicUsize,
    }

    impl TransferListener for Leaving {
        fn transfers_changed(&self) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Some(notices) = self.notices.get() {
                notices.set(None);
            }
        }
    }

    #[test]
    fn a_listener_can_be_removed_inside_its_own_call() {
        let notices = Arc::new(Notices::default());
        let listener = Arc::new(Leaving::default());
        assert!(listener.notices.set(notices.clone()).is_ok());
        notices.set(Some(listener.clone()));
        notices.deliver();
        notices.deliver();
        assert_eq!(listener.calls.load(Ordering::Relaxed), 1);
    }

    /// Stays in its call until it is let go.
    struct Lingering {
        entered: Mutex<mpsc::Sender<()>>,
        leave: Mutex<mpsc::Receiver<()>>,
        calls: AtomicUsize,
    }

    impl TransferListener for Lingering {
        fn transfers_changed(&self) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let _ = lock(&self.entered).send(());
            let _ = lock(&self.leave).recv_timeout(Duration::from_secs(10));
        }
    }

    #[test]
    fn removing_a_listener_waits_for_a_running_call() -> TestResult {
        let notices = Arc::new(Notices::default());
        let (entered, has_entered) = mpsc::channel();
        let (let_go, leave) = mpsc::channel();
        let listener = Arc::new(Lingering {
            entered: Mutex::new(entered),
            leave: Mutex::new(leave),
            calls: AtomicUsize::new(0),
        });
        notices.set(Some(listener.clone()));
        let delivery = thread::spawn({
            let notices = notices.clone();
            move || notices.deliver()
        });
        has_entered.recv_timeout(Duration::from_secs(10))?;
        let removal = thread::spawn({
            let notices = notices.clone();
            move || notices.set(None)
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!removal.is_finished());
        let_go.send(())?;
        assert!(delivery.join().is_ok() && removal.join().is_ok());
        notices.deliver();
        assert_eq!(listener.calls.load(Ordering::Relaxed), 1);
        Ok(())
    }
}
