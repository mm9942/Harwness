//! Sealed Cloud Files (v2): writing, transfers and commands on one host.
//!
//! [`SealedFilesHome`] keeps the keys of this device and what it learned about
//! each host. [`SealedCarrier`] supplies the pinned connections; the visit on
//! them and all requests are in `harw-sealed-files`. Nothing here repeats a
//! frame: after a lost answer the outcome is unknown.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File},
    io::{self, Read as _},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_owned_directory, ensure_private_regular,
    open_dir_nofollow, open_nofollow, write_atomic,
};
use harw_node_transport::{NodeIdentity, node_key_fingerprint};
use harw_protocol::{
    channel::ClientChannel,
    cloud_files_v2::{
        Change, ChangeResult, FileOrigin, FileRow, HostExport, HostRefusal, RunCommand, RunProfile,
        SealedFileFrame,
    },
    e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES,
    operator_command::Receipt,
};
use harw_sealed_files::{
    client::{
        CarrierError, CarrierFuture, FolderListing, FrameCarrier, FrameLane, HostClient, HostError,
        KnownHost, Lane, Listing, RunOutput, SearchResult, TextPiece, TrashPage,
    },
    keys::{FileEnd, FileKeys, FileRoute},
    store::{KeyWrap, WrapError},
};
use harw_session_remote::rollover::MountedRollover;
use harw_session_store::{SessionStoreError, store::persist_noclobber};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{
    Carrier, ClientCaps, CloudFilesClient, CloudFilesError, ConnectCancellation, ConnectOptions,
    ConnectionProfile, PortError, RPC_TIMEOUT, RemotePort, Result, SessionPort as _,
    connect_failure, features, managed_failure, wire,
};

/// Whether the caller still stands behind this client. Asked for every
/// connection and every frame.
pub(super) type Admission = Arc<dyn Fn() -> bool + Send + Sync>;

const KEY_FILE: &str = "keys.v1";
const KEY_MAGIC: &[u8] = b"HSK1";
const KEY_FILE_LIMIT: u64 = 256;
const ID_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const WRAP_DOMAIN: &[u8] = b"harw:sdk:cloud-files:wrap:v1\0";
const HOST_PREFIX: &str = "h-";
const HOST_FILE_LIMIT: u64 = 16 * 1024;
/// More learned hosts are not read at start. They are learned again.
const MAX_HOSTS: usize = 1024;
/// Browsing and the transfer lanes.
const LANES: usize = harw_sealed_files::client::TRANSFER_LANES as usize + 1;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- Keys and learned values ---------------------------------------------

struct Keys {
    /// Names the wrapping key in everything that it wrapped.
    id: [u8; ID_BYTES],
    wrapping: Zeroizing<[u8; KEY_BYTES]>,
    files: Arc<FileKeys>,
}

impl Keys {
    fn generate() -> io::Result<Self> {
        let mut id = [0; ID_BYTES];
        let mut wrapping = Zeroizing::new([0; KEY_BYTES]);
        aws_lc_rs::rand::fill(&mut id).map_err(|_| unusable())?;
        aws_lc_rs::rand::fill(wrapping.as_mut_slice()).map_err(|_| unusable())?;
        Ok(Self {
            id,
            wrapping,
            files: Arc::new(FileKeys::generate().map_err(|_| unusable())?),
        })
    }

    /// `magic | id | wrapping key | file keys`.
    fn to_secret_bytes(&self) -> Zeroizing<Vec<u8>> {
        let files = self.files.to_secret_bytes();
        let length = KEY_MAGIC.len() + ID_BYTES + KEY_BYTES + files.len();
        let mut bytes = Zeroizing::new(Vec::<u8>::with_capacity(length));
        bytes.extend_from_slice(KEY_MAGIC);
        bytes.extend_from_slice(&self.id);
        bytes.extend_from_slice(self.wrapping.as_slice());
        bytes.extend_from_slice(&files);
        bytes
    }

    fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        let (id, rest) = bytes
            .strip_prefix(KEY_MAGIC)?
            .split_first_chunk::<ID_BYTES>()?;
        let (wrapping, files) = rest.split_first_chunk::<KEY_BYTES>()?;
        Some(Self {
            id: *id,
            wrapping: Zeroizing::new(*wrapping),
            files: Arc::new(FileKeys::from_secret_bytes(files).ok()?),
        })
    }

    /// A damaged, foreign or readable key file is an error and stays as it is.
    fn load_or_create(path: &Path) -> io::Result<Self> {
        match open_nofollow(path, OpenMode::read_only()) {
            Ok(file) => return Self::read(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match persist_noclobber(path, &Self::generate()?.to_secret_bytes()) {
            Ok(()) | Err(SessionStoreError::PersistTargetExists { .. }) => {}
            Err(_) => return Err(unusable()),
        }
        // What is stored counts, also if another process was faster.
        Self::read(open_nofollow(path, OpenMode::read_only())?)
    }

    fn read(file: File) -> io::Result<Self> {
        ensure_private_regular(&file)?;
        if file.metadata()?.nlink() != 1 {
            return Err(unusable());
        }
        // Large enough from the start, so that no copy is left behind by growing.
        let mut bytes = Zeroizing::new(Vec::with_capacity(KEY_FILE_LIMIT as usize));
        file.take(KEY_FILE_LIMIT).read_to_end(&mut bytes)?;
        Self::from_secret_bytes(&bytes).ok_or_else(unusable)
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

fn unusable() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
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

/// One file per host, so that two processes never overwrite each other.
fn host_file(node: &str, fingerprint: &[u8; 32]) -> String {
    let name = [node.as_bytes(), &[0], &fingerprint[..]].concat();
    format!(
        "{HOST_PREFIX}{}",
        hex::encode(ContentDigest::of(&name).as_bytes())
    )
}

/// The private directory with the file keys of this device and the learned
/// values of its hosts. Several processes may use one directory.
pub struct SealedFilesHome {
    dir: PathBuf,
    keys: Keys,
    /// By file name. Never held during a disk access.
    hosts: Mutex<BTreeMap<String, Learned>>,
    writing: Mutex<()>,
}

impl SealedFilesHome {
    /// Opens the directory and creates it and its keys at the first use. Its
    /// parent must exist. This reads files and blocks.
    ///
    /// # Errors
    /// `Integrity` for a directory or key file that is damaged, foreign or open
    /// to others. It is never replaced, because everything that its key wrapped
    /// would be lost. `Unavailable` for other failures of the disk.
    pub fn open(dir: &Path) -> Result<Arc<Self>> {
        Self::open_dir(dir)
            .map(Arc::new)
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied => {
                    CloudFilesError::Integrity
                }
                _ => CloudFilesError::Unavailable,
            })
    }

    fn open_dir(dir: &Path) -> io::Result<Self> {
        match DirBuilder::new().mode(0o700).create(dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let opened = File::from(open_dir_nofollow(dir)?);
        ensure_owned_directory(&opened)?;
        if opened.metadata()?.mode() & 0o077 != 0 {
            return Err(unusable());
        }
        let keys = Keys::load_or_create(&dir.join(KEY_FILE))?;
        let hosts = read_hosts(dir, &keys)?;
        Ok(Self {
            dir: dir.to_owned(),
            keys,
            hosts: Mutex::new(hosts),
            writing: Mutex::default(),
        })
    }

    pub(crate) fn files(&self) -> Arc<FileKeys> {
        Arc::clone(&self.keys.files)
    }

    fn learned(&self, node: &str, fingerprint: &[u8; 32]) -> Option<Learned> {
        lock(&self.hosts)
            .get(&host_file(node, fingerprint))
            .cloned()
    }

    /// The tenant of exactly this host, once a visit has shown it. No disk
    /// access.
    #[doc(hidden)]
    #[must_use]
    pub fn tenant(&self, node: &str, fingerprint: &[u8; 32]) -> Option<String> {
        self.learned(node, fingerprint).map(|known| known.tenant)
    }

    pub(crate) fn known_host(&self, host: FileEnd, own: FileEnd) -> KnownHost {
        let (tenant, issuer) = self
            .learned(host.node.as_str(), &host.fingerprint)
            .and_then(|known| {
                let issuer: [u8; MESSAGE_PUBLIC_KEY_BYTES] =
                    hex::decode(&known.issuer).ok()?.try_into().ok()?;
                Some((known.tenant, issuer))
            })
            .unzip();
        KnownHost {
            route: FileRoute {
                host,
                client: own,
                tenant,
            },
            issuer,
        }
    }

    /// Blocks. `stop` ends the connection that learned this.
    fn remember(
        &self,
        stop: &ConnectCancellation,
        host: &FileEnd,
        tenant: &str,
        issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES],
    ) {
        let entry = Learned {
            node: host.node.as_str().to_owned(),
            fingerprint: hex::encode(host.fingerprint),
            tenant: tenant.to_owned(),
            issuer: hex::encode(issuer),
        };
        let name = host_file(&entry.node, &host.fingerprint);
        let sealed = serde_json::to_vec(&entry)
            .ok()
            .and_then(|clear| self.keys.seal(&clear).ok());
        let _writing = lock(&self.writing);
        if stop.is_cancelled() {
            return;
        }
        // Without the file the values are only learned again after a restart.
        let stored = sealed.is_some_and(|sealed| {
            let path = self.dir.join(&name);
            write_atomic(&path, &sealed, AtomicWriteOptions::private()).is_ok()
        });
        if !stored {
            tracing::debug!("learned Cloud Files values could not be stored");
        }
        lock(&self.hosts).insert(name, entry);
    }
}

/// Unreadable values count as unknown: the next connection learns them again.
fn read_hosts(dir: &Path, keys: &Keys) -> io::Result<BTreeMap<String, Learned>> {
    let mut hosts = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if hosts.len() >= MAX_HOSTS || !name.starts_with(HOST_PREFIX) {
            continue;
        }
        if let Some(known) = read_host(&dir.join(&name), &name, keys) {
            hosts.insert(name, known);
        }
    }
    Ok(hosts)
}

fn read_host(path: &Path, name: &str, keys: &Keys) -> Option<Learned> {
    let file = open_nofollow(path, OpenMode::read_only()).ok()?;
    ensure_private_regular(&file).ok()?;
    let mut sealed = Vec::new();
    file.take(HOST_FILE_LIMIT).read_to_end(&mut sealed).ok()?;
    let known: Learned = serde_json::from_slice(&keys.open(&sealed).ok()?).ok()?;
    let fingerprint: [u8; 32] = hex::decode(&known.fingerprint).ok()?.try_into().ok()?;
    // The name says for which host the caller will ask.
    (host_file(&known.node, &fingerprint) == name).then_some(known)
}

impl KeyWrap for SealedFilesHome {
    fn wrap(&self, clear: &[u8]) -> std::result::Result<Vec<u8>, WrapError> {
        self.keys.seal(clear)
    }

    fn unwrap(&self, wrapped: &[u8]) -> std::result::Result<Zeroizing<Vec<u8>>, WrapError> {
        self.keys.open(wrapped)
    }
}

impl std::fmt::Debug for SealedFilesHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealedFilesHome(..)")
    }
}

// --- Connections ---------------------------------------------------------

fn options() -> ConnectOptions {
    let mut options = ConnectOptions::new("Harwness Cloud Files");
    options.requested_caps = Some(ClientCaps::NONE);
    // The connector itself offers v2 beside it.
    options.features = vec![features::CLOUD_FILES_V1.to_owned()];
    options
}

/// The managed route of a carrier with one purpose per lane.
struct ManagedLanes {
    owner: Arc<MountedRollover>,
    purposes: [[u8; 8]; LANES],
}

/// What ends the connections of one carrier.
struct Ends {
    stop: ConnectCancellation,
    lanes: Mutex<Vec<Weak<SealedLane>>>,
    managed: Option<ManagedLanes>,
}

impl Ends {
    /// Ends the open connections. New ones stay possible.
    fn hang_up(&self) {
        let lanes = std::mem::take(&mut *lock(&self.lanes));
        for lane in lanes.iter().filter_map(Weak::upgrade) {
            lane.retire();
        }
        if let Some(managed) = &self.managed {
            // Exactly the visits of this carrier, never those of another one.
            for purpose in &managed.purposes {
                managed
                    .owner
                    .retire_visit(ClientChannel::Files, purpose, &options());
            }
        }
    }

    fn end(&self) {
        self.stop.cancel();
        self.hang_up();
    }

    fn add(&self, lane: &Arc<SealedLane>) {
        let mut lanes = lock(&self.lanes);
        lanes.retain(|lane| lane.strong_count() > 0);
        lanes.push(Arc::downgrade(lane));
    }
}

/// Ends all connections of one sealed client at once and for good, also those
/// that are still being opened.
#[doc(hidden)]
#[derive(Clone)]
pub struct SealedFilesRetire(Arc<Ends>);

impl SealedFilesRetire {
    /// Without waiting. What was under way has an unknown outcome.
    pub fn retire(&self) {
        self.0.end();
    }
}

struct SealedCarrier {
    profile: ConnectionProfile,
    route: Carrier,
    host: FileEnd,
    home: Arc<SealedFilesHome>,
    ends: Arc<Ends>,
    /// The host showed another identity. Nothing is dialed any more.
    changed: AtomicBool,
    admitted: Option<Admission>,
}

impl SealedCarrier {
    fn identity_changed(&self) -> CarrierError {
        self.changed.store(true, Ordering::Release);
        self.ends.hang_up();
        CarrierError::IdentityChanged
    }

    async fn dial(&self, index: usize, number: u8) -> Result<RemotePort> {
        let stop = &self.ends.stop;
        let connector = match &self.route {
            Carrier::Context(context) => context
                .onion_connector()
                .await
                .map_err(|_| CloudFilesError::Unavailable)?,
            #[cfg(feature = "cloud-files-shared-carrier")]
            Carrier::Pinned(connector) => connector,
            Carrier::Managed(owner) => {
                let purpose = self
                    .ends
                    .managed
                    .as_ref()
                    .and_then(|managed| managed.purposes.get(index))
                    .ok_or(CloudFilesError::Unavailable)?;
                let deadline = tokio::time::Instant::now() + RPC_TIMEOUT;
                owner
                    .synchronize_channel_before(deadline, stop)
                    .await
                    .map_err(managed_failure)?;
                let connection = owner
                    .acquire_channel(ClientChannel::Files, purpose, options(), deadline, stop)
                    .await
                    .map_err(managed_failure)?;
                return Ok(RemotePort::from_rollover(connection, Arc::clone(owner)));
            }
        };
        Box::pin(connector.connect_files_lane(&self.profile.0, number, options(), stop))
            .await
            .map(RemotePort::new)
            .map_err(connect_failure)
    }

    async fn open(&self, lane: Lane) -> std::result::Result<Arc<dyn FrameLane>, CarrierError> {
        if self.changed.load(Ordering::Acquire)
            || self.admitted.as_ref().is_some_and(|admitted| !admitted())
        {
            return Err(CarrierError::IdentityChanged);
        }
        let stop = &self.ends.stop;
        if stop.is_cancelled() {
            return Err(CarrierError::Offline);
        }
        let (index, number) = match lane {
            Lane::Browse => (0, 0),
            Lane::Transfer(number) => (usize::from(number) + 1, number),
        };
        if index >= LANES {
            return Err(CarrierError::LaneRefused);
        }
        let dialed = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(CarrierError::Offline),
            dialed = tokio::time::timeout(RPC_TIMEOUT, self.dial(index, number)) => {
                dialed.unwrap_or(Err(CloudFilesError::Unavailable))
            }
        };
        let port = dialed.map_err(|error| match lane_failure(error, number > 0) {
            CarrierError::IdentityChanged => self.identity_changed(),
            error => error,
        })?;
        let connection = port.connection();
        let hello = connection.hello_ack();
        if connection.authenticated_node() != Some(&self.host.node) {
            connection.abort_transport();
            return Err(self.identity_changed());
        }
        if hello.granted != ClientCaps::NONE
            || hello.wire_minor < wire::WIRE_MINOR
            || !connection.cloud_files_v2()
        {
            connection.abort_transport();
            return Err(CarrierError::Unsupported);
        }
        let lane = Arc::new(SealedLane {
            port,
            // The connector accepts only a peer that proved the pinned key.
            peer: self.host.clone(),
            stop: stop.clone(),
            admitted: self.admitted.clone(),
        });
        self.ends.add(&lane);
        if stop.is_cancelled() {
            lane.retire();
            return Err(CarrierError::Offline);
        }
        Ok(lane)
    }
}

impl FrameCarrier for SealedCarrier {
    fn lane(&self, lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
        Box::pin(self.open(lane))
    }

    fn learned(&self, tenant: &str, issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {
        let (home, host) = (Arc::clone(&self.home), self.host.clone());
        let stop = self.ends.stop.clone();
        let (tenant, issuer) = (tenant.to_owned(), Box::new(*issuer));
        tokio::task::spawn_blocking(move || home.remember(&stop, &host, &tenant, &issuer));
    }

    fn retire(&self) {
        self.ends.end();
    }
}

impl Drop for SealedCarrier {
    fn drop(&mut self) {
        self.ends.end();
    }
}

/// `extra`: an additional lane. A host allows few Files connections, so its
/// refusal is normal there and the transfer goes on with the other lanes.
fn lane_failure(error: CloudFilesError, extra: bool) -> CarrierError {
    match error {
        CloudFilesError::IdentityChanged => CarrierError::IdentityChanged,
        CloudFilesError::Unsupported => CarrierError::Unsupported,
        _ if extra => CarrierError::LaneRefused,
        CloudFilesError::Busy => CarrierError::Busy,
        CloudFilesError::NotShared | CloudFilesError::Revoked | CloudFilesError::PeerRevoked => {
            CarrierError::Revoked
        }
        _ => CarrierError::Offline,
    }
}

/// Only `Busy` says that the frame was not processed.
fn frame_failure(error: PortError) -> CarrierError {
    match error {
        PortError::Busy(_) => CarrierError::Busy,
        PortError::Denied(_) => CarrierError::Unsupported,
        PortError::Revoked => CarrierError::Revoked,
        _ => CarrierError::Offline,
    }
}

struct SealedLane {
    port: RemotePort,
    peer: FileEnd,
    stop: ConnectCancellation,
    admitted: Option<Admission>,
}

impl SealedLane {
    /// Never `Revoked`: after sending, the outcome is unknown.
    fn require_live(&self) -> std::result::Result<(), CarrierError> {
        let connection = self.port.connection();
        let live = !self.stop.is_cancelled()
            && !connection.peer_revoked()
            && !connection.route_retired()
            && self.admitted.as_ref().is_none_or(|admitted| admitted());
        live.then_some(()).ok_or(CarrierError::Offline)
    }
}

impl FrameLane for SealedLane {
    fn peer(&self) -> Option<FileEnd> {
        Some(self.peer.clone())
    }

    fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame> {
        Box::pin(async move {
            self.require_live()?;
            let answer = self.port.cloud_files_frame(frame).await;
            self.require_live()?;
            answer.map_err(frame_failure)
        })
    }

    /// The host opens one visit per connection, so the connection really ends.
    fn retire(&self) {
        self.port.connection().abort_transport();
    }
}

// --- Client and visit ----------------------------------------------------

impl CloudFilesClient {
    /// The enrolled identity that the connector of this client signs with.
    #[doc(hidden)]
    #[must_use]
    pub fn with_own_identity(mut self, own: NodeIdentity) -> Self {
        self.own = Some(own);
        self
    }

    /// Asked before each sealed connection and around each sealed frame. It
    /// must not block for long. Without it only the pinned profile counts.
    #[doc(hidden)]
    #[must_use]
    pub fn with_admission(mut self, admitted: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.admitted = Some(admitted);
        self
    }

    /// A sealed client with connections of its own, which it opens on demand.
    ///
    /// # Errors
    /// `Unsupported` without an own identity, `IdentityChanged` if a pinned key
    /// does not fit.
    #[doc(hidden)]
    pub fn sealed_client(
        &self,
        home: &Arc<SealedFilesHome>,
    ) -> Result<(Arc<HostClient>, SealedFilesRetire)> {
        let own = self.own.as_ref().ok_or(CloudFilesError::Unsupported)?;
        let end = |node: &harw_types::NodeId, key: &[u8]| {
            node_key_fingerprint(key)
                .map(|fingerprint| FileEnd {
                    node: node.clone(),
                    fingerprint,
                })
                .ok_or(CloudFilesError::IdentityChanged)
        };
        let host = end(self.profile.0.node_id(), self.profile.public_key())?;
        let known = home.known_host(host.clone(), end(&own.node_id, &own.public_key)?);
        let managed = match &self.carrier {
            Carrier::Managed(owner) => {
                if !owner.matches_recipient(own) {
                    return Err(CloudFilesError::IdentityChanged);
                }
                let mut purposes = [[0; 8]; LANES];
                for purpose in &mut purposes {
                    *purpose = crate::rollover::unique_purpose().map_err(managed_failure)?;
                }
                Some(ManagedLanes {
                    owner: Arc::clone(owner),
                    purposes,
                })
            }
            _ => None,
        };
        let ends = Arc::new(Ends {
            stop: ConnectCancellation::new(),
            lanes: Mutex::default(),
            managed,
        });
        let carrier = SealedCarrier {
            profile: self.profile.clone(),
            route: self.carrier.clone(),
            host,
            home: Arc::clone(home),
            ends: Arc::clone(&ends),
            changed: AtomicBool::new(false),
            admitted: self.admitted.clone(),
        };
        let client = HostClient::new(Arc::new(carrier), home.files(), known);
        Ok((Arc::new(client), SealedFilesRetire(ends)))
    }

    /// Opens a sealed visit for changes, searches and commands. Which files and
    /// actions this device may use is decided by the host.
    ///
    /// # Errors
    /// A missing route or own identity, another peer, or a host without sealed
    /// Cloud Files. Nothing falls back to the unsealed version.
    pub async fn connect_sealed(&self, home: &Arc<SealedFilesHome>) -> Result<SealedFilesVisit> {
        let (client, retire) = self.sealed_client(home)?;
        let visit = SealedFilesVisit(client, retire);
        visit.0.open().await.map_err(host_failure)?;
        Ok(visit)
    }
}

fn host_failure(error: HostError) -> CloudFilesError {
    match error {
        HostError::Busy | HostError::Refused(HostRefusal::Busy) => CloudFilesError::Busy,
        HostError::Unsupported => CloudFilesError::Unsupported,
        HostError::Revoked | HostError::Refused(HostRefusal::Revoked) => CloudFilesError::Revoked,
        HostError::IdentityChanged => CloudFilesError::IdentityChanged,
        HostError::VisitRefused | HostError::Invalid | HostError::Protocol => {
            CloudFilesError::Integrity
        }
        HostError::Refused(HostRefusal::NotShared) => CloudFilesError::NotShared,
        HostError::Refused(HostRefusal::Changed) => CloudFilesError::Changed,
        HostError::Refused(HostRefusal::TooLarge) => CloudFilesError::TooLarge,
        _ => CloudFilesError::Unavailable,
    }
}

/// One host over sealed connections. Dropping it ends them.
///
/// There is deliberately no way to allow writing here: that right is given by a
/// person in the user interface or on the host, never by a program.
///
/// Every method reports what the host said. After `HostError::Unanswered` or
/// `HostRefusal::OutcomeUnknown` a change or command may have had its effect and
/// must not be repeated.
pub struct SealedFilesVisit(Arc<HostClient>, SealedFilesRetire);

impl std::fmt::Debug for SealedFilesVisit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealedFilesVisit(..)")
    }
}

type HostResult<T> = std::result::Result<T, HostError>;

#[doc(hidden)]
impl SealedFilesVisit {
    /// The exports that the host shares with this device.
    pub async fn exports(&self) -> HostResult<Vec<HostExport>> {
        self.0.exports().await
    }

    /// One page of a folder. No path means the root of the export.
    pub async fn list(
        &self,
        export: &str,
        path: Option<&str>,
        after: Option<&str>,
    ) -> HostResult<Listing> {
        self.0.list(export, path, after).await
    }

    /// One file or folder with its current revision.
    pub async fn stat(&self, origin: &FileOrigin) -> HostResult<FileRow> {
        self.0.stat(origin).await
    }

    /// A piece of a text from this byte on.
    pub async fn read_text(&self, origin: &FileOrigin, offset: u64) -> HostResult<TextPiece> {
        self.0.read_text(origin, offset).await
    }

    /// Searches names, text or both.
    pub async fn search(
        &self,
        export: &str,
        path: Option<&str>,
        name: Option<&str>,
        text: Option<&str>,
    ) -> HostResult<SearchResult> {
        self.0.search(export, path, name, text).await
    }

    /// Everything below a folder.
    pub async fn folder_files(&self, origin: &FileOrigin) -> HostResult<FolderListing> {
        self.0.folder_files(origin).await
    }

    /// One page of the trash of an export.
    pub async fn trash(&self, export: &str, after: Option<&str>) -> HostResult<TrashPage> {
        self.0.trash(export, after).await
    }

    /// Makes one change at most once.
    pub async fn change(&self, change: &Change) -> HostResult<ChangeResult> {
        self.0.change(change).await
    }

    /// The command profiles that the host allows this device.
    pub async fn run_profiles(&self) -> HostResult<Vec<RunProfile>> {
        self.0.run_profiles().await
    }

    /// Starts a command at most once. The caller has stored the receipt.
    pub async fn run_start(
        &self,
        receipt: &Receipt,
        profile: &str,
        folder: &str,
        command: RunCommand,
    ) -> HostResult<RunOutput> {
        self.0.run_start(receipt, profile, folder, command).await
    }

    /// State and output of a command from these bytes on.
    pub async fn run_status(
        &self,
        receipt: &Receipt,
        stdout_from: u64,
        stderr_from: u64,
    ) -> HostResult<RunOutput> {
        self.0.run_status(receipt, stdout_from, stderr_from).await
    }

    /// Asks the host to end a command.
    pub async fn run_cancel(&self, receipt: &Receipt) -> HostResult<()> {
        self.0.run_cancel(receipt).await
    }

    /// Ends all connections of this visit for good.
    pub fn retire(&self) {
        self.1.retire();
    }
}

impl Drop for SealedFilesVisit {
    fn drop(&mut self) {
        self.1.retire();
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;
    use crate::{BoxFuture, NodeContext, NodeCredentials, NodeSigner, SigningError};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

    struct OfflineSigner;

    impl NodeSigner for OfflineSigner {
        fn sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFuture<'a, std::result::Result<Vec<u8>, SigningError>> {
            Box::pin(async { Err(SigningError) })
        }
    }

    fn mode(path: &Path) -> TestResult<u32> {
        Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
    }

    fn end(node: &str, key: u8) -> TestResult<FileEnd> {
        Ok(FileEnd {
            node: harw_types::NodeId::try_from_str(node)?,
            fingerprint: [key; 32],
        })
    }

    #[test]
    fn keys_are_made_once_and_stay_private() -> TestResult {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("files");
        let first = SealedFilesHome::open(&dir)?;
        assert_eq!((mode(&dir)?, mode(&dir.join(KEY_FILE))?), (0o700, 0o600));
        let second = SealedFilesHome::open(&dir)?;
        assert!(*first.keys.to_secret_bytes() == *second.keys.to_secret_bytes());
        let wrapped = first.wrap(b"part key").map_err(|_| "wrap")?;
        let clear = second.unwrap(&wrapped).map_err(|_| "unwrap")?;
        assert_eq!(clear.as_slice(), b"part key");
        assert_eq!(format!("{first:?}"), "SealedFilesHome(..)");
        Ok(())
    }

    #[test]
    fn an_unusable_key_file_is_never_replaced() -> TestResult {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("files");
        SealedFilesHome::open(&dir)?;
        let path = dir.join(KEY_FILE);
        let stored = fs::read(&path)?;

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(SealedFilesHome::open(&dir).is_err());
        assert!(fs::read(&path)? == stored && mode(&path)? == 0o644);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        fs::write(&path, b"damaged")?;
        assert_eq!(
            SealedFilesHome::open(&dir).err(),
            Some(CloudFilesError::Integrity)
        );
        assert_eq!(fs::read(&path)?, b"damaged");

        let elsewhere = temp.path().join("elsewhere");
        fs::write(&elsewhere, &stored)?;
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600))?;
        fs::remove_file(&path)?;
        symlink(&elsewhere, &path)?;
        assert!(SealedFilesHome::open(&dir).is_err());
        assert!(fs::symlink_metadata(&path)?.is_symlink());
        assert!(fs::read(&elsewhere)? == stored);
        Ok(())
    }

    #[test]
    fn a_directory_open_to_others_is_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("files");
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        assert!(SealedFilesHome::open(&dir).is_err());
        assert!(!dir.join(KEY_FILE).exists());
        Ok(())
    }

    #[test]
    fn a_foreign_or_damaged_wrap_is_lost() -> TestResult {
        let temp = tempfile::tempdir()?;
        let own = SealedFilesHome::open(&temp.path().join("own"))?;
        let other = SealedFilesHome::open(&temp.path().join("other"))?;
        let mut wrapped = own.wrap(b"key").map_err(|_| "wrap")?;
        assert!(matches!(other.unwrap(&wrapped), Err(WrapError::Lost)));
        assert!(matches!(own.unwrap(b"short"), Err(WrapError::Lost)));
        if let Some(last) = wrapped.last_mut() {
            *last ^= 1;
        }
        assert!(matches!(own.unwrap(&wrapped), Err(WrapError::Lost)));
        Ok(())
    }

    #[test]
    fn learned_values_belong_to_one_exact_host() -> TestResult {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("files");
        let home = SealedFilesHome::open(&dir)?;
        let (host, own) = (end("worker", 1)?, end("desk", 9)?);
        let issuer = [7; MESSAGE_PUBLIC_KEY_BYTES];
        let stop = ConnectCancellation::new();
        home.remember(&stop, &host, "tenant", &issuer);

        let again = SealedFilesHome::open(&dir)?;
        let known = again.known_host(host.clone(), own.clone());
        assert_eq!(known.route.tenant.as_deref(), Some("tenant"));
        assert!(known.issuer == Some(issuer));
        assert_eq!(again.tenant("worker", &[1; 32]).as_deref(), Some("tenant"));
        // Another key or node is another host.
        for other in [end("worker", 2)?, end("other", 1)?] {
            let unknown = again.known_host(other, own.clone());
            assert!(unknown.route.tenant.is_none() && unknown.issuer.is_none());
        }

        // The values of one host under the name of another count as unknown.
        let stored = dir.join(host_file("worker", &[1; 32]));
        assert_eq!(mode(&stored)?, 0o600);
        let foreign = dir.join(host_file("worker", &[2; 32]));
        fs::rename(&stored, &foreign)?;
        let moved = SealedFilesHome::open(&dir)?;
        assert!(moved.tenant("worker", &[1; 32]).is_none());
        assert!(moved.tenant("worker", &[2; 32]).is_none());

        // A connection that was ended stores nothing.
        stop.cancel();
        moved.remember(&stop, &host, "late", &issuer);
        assert!(moved.tenant("worker", &[1; 32]).is_none() && !stored.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_client_without_an_own_identity_is_refused_before_a_dial() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = SealedFilesHome::open(&temp.path().join("files"))?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1, "label": "fixture", "server_node_id": "worker",
                "server_public_key_hex": "11".repeat(1952),
                "onion": "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
            })
            .to_string(),
        )?;
        let context = NodeContext::new(
            NodeCredentials::new("desk", vec![3; 1952], OfflineSigner)?,
            std::slice::from_ref(&profile),
        )?;
        let own = context.rollover_identity().clone();
        let mut client = context.cloud_files(&profile)?;
        // As a client on a pinned connector or managed route starts.
        client.own = None;
        assert_eq!(
            client.sealed_client(&home).err(),
            Some(CloudFilesError::Unsupported)
        );
        // Without an Onion storage a dial would be `Unavailable`.
        assert_eq!(
            client.connect_sealed(&home).await.err(),
            Some(CloudFilesError::Unsupported)
        );
        let client = client.with_own_identity(own);
        assert!(client.sealed_client(&home).is_ok());
        assert_eq!(
            client.connect_sealed(&home).await.err(),
            Some(CloudFilesError::Unavailable)
        );
        Ok(())
    }

    #[test]
    fn only_a_busy_port_says_that_nothing_was_processed() {
        let busy = frame_failure(PortError::Busy("busy".into()));
        assert_eq!(busy, CarrierError::Busy);
        for (error, expected) in [
            (PortError::Denied("no".into()), CarrierError::Unsupported),
            (PortError::Revoked, CarrierError::Revoked),
            (PortError::Transport("gone".into()), CarrierError::Offline),
            (PortError::Protocol("odd".into()), CarrierError::Offline),
        ] {
            assert_eq!(frame_failure(error), expected);
        }
    }

    #[test]
    fn a_refused_extra_lane_is_normal() {
        for error in [
            CloudFilesError::Unavailable,
            CloudFilesError::NotShared,
            CloudFilesError::Busy,
        ] {
            assert_eq!(lane_failure(error, true), CarrierError::LaneRefused);
        }
        assert_eq!(
            lane_failure(CloudFilesError::NotShared, false),
            CarrierError::Revoked
        );
        assert_eq!(
            lane_failure(CloudFilesError::Unavailable, false),
            CarrierError::Offline
        );
        // Another peer is never only a refused lane.
        assert_eq!(
            lane_failure(CloudFilesError::IdentityChanged, true),
            CarrierError::IdentityChanged
        );
    }

    #[test]
    fn offers_the_first_version_and_no_session_right() {
        let options = options();
        assert_eq!(options.requested_caps, Some(ClientCaps::NONE));
        assert_eq!(options.features, [features::CLOUD_FILES_V1]);
    }
}
