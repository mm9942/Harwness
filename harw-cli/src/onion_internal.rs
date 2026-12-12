//! Operator-only settings, identity custody and the internal probe publisher.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_config::infrastructure_toml::InfrastructureSection;
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath,
    open_dir_nofollow, write_atomic,
};
use harw_infra_client::KeyRef;
use harw_node_listener::internal::AgentInternalIntake;
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{
    AcceptLimits, OnionAggregateLimits, OnionLocator, OnionPlane, OnionServer, OnionServerConfig,
    OnionServiceId, OnionServiceManager, OnionServiceSpec, OnionSupervisor,
};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const CONFIG_ENV: &str = "HARW_AGENT_INTERNAL_CONFIG";
const NICKNAME: &str = "harw-agent-internal";
const KEY_FILE: &str = "state/keystore/hss/harw-agent-internal/ks_hs_id.ed25519_expanded_private";
const RECORD_FILE: &str = "identity.toml";
const BACKUP_FILE: &str = "identity.backup";
const LOCK_FILE: &str = "identity.lock";
const MAX_KEY: usize = 8192;
const MAX_PINS: usize = 256 * 1024;

pub(crate) const DUAL_LIMITS: OnionAggregateLimits = OnionAggregateLimits {
    circuits: 64,
    streams: 64,
};
pub(crate) const MANAGED_CLIENT_LIMIT: usize = 40;
const INTERNAL_LIMIT: usize = 24;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    service_id: String,
    node_id: NodeId,
    directory: PathBuf,
    peers_file: PathBuf,
}

impl Settings {
    pub(crate) fn load() -> Result<Option<Self>, String> {
        std::env::var_os(CONFIG_ENV)
            .map(|path| Self::read(Path::new(&path)))
            .transpose()
    }

    fn read(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("internal Onion configuration must use an absolute private file".into());
        }
        let parent = path
            .parent()
            .ok_or("internal Onion config needs a private parent directory")?;
        let name = path
            .file_name()
            .ok_or("invalid internal Onion config file name")?;
        let raw = read_private(&private_directory(parent)?, Path::new(name), 4096)
            .map_err(|_| "internal Onion configuration unavailable")?;
        let settings: Self =
            toml::from_str(std::str::from_utf8(&raw).map_err(|_| "invalid internal Onion config")?)
                // Avoid echoing invalid settings and their locators.
                .map_err(|_| "invalid internal Onion configuration")?;
        OnionServiceId::new(&settings.service_id).map_err(|error| error.to_string())?;
        if !settings.directory.is_absolute() || !settings.peers_file.is_absolute() {
            return Err("internal Onion paths must be absolute".into());
        }
        Ok(settings)
    }
}

pub(crate) struct PreparedService {
    pub(crate) spec: OnionServiceSpec,
    intake: AgentInternalIntake,
    identity_lock: Arc<File>,
}

impl PreparedService {
    pub(crate) async fn prepare(
        settings: Settings,
        infrastructure: Option<&InfrastructureSection>,
        client: Option<&NodeIdentity>,
    ) -> Result<Self, String> {
        let local = private_directory(&settings.directory)?;
        let lock = Arc::new(identity_lock(&local)?);
        let record = read_record(&local)?;
        let config = verify_identity(&settings.directory, &local, &record)?;
        let service =
            OnionServiceId::new(settings.service_id).map_err(|error| error.to_string())?;
        let locator = record.locator()?;
        let client_key = client.and_then(|client| node_key_fingerprint(&client.public_key));
        if client.is_some_and(|client| client.node_id == settings.node_id) {
            return Err("client and internal Onion NodeTransport IDs overlap".into());
        }
        let client = crate::secret_store::authhub_client(
            infrastructure.ok_or("internal Onion service needs AuthHub configuration")?,
        )?;
        let namespace = AuthHubNodeSigner::service_key_namespace();
        let key = KeyRef::latest(namespace, settings.node_id.as_str())
            .map_err(|_| "invalid internal service key reference")?;
        let public_key = client
            .public_key(&key)
            .await
            .map_err(|_| "internal AuthHub service key unavailable")?
            .into_vec();
        let signer = AuthHubNodeSigner::for_service(
            Arc::new(crate::session_listener::HubSign(client)),
            &settings.node_id,
        )
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|_| "internal AuthHub service signer unavailable")?;
        let local = LocalNode::new(
            NodeIdentity {
                key_ref: format!("{namespace}/{}", settings.node_id),
                node_id: settings.node_id,
                public_key,
            },
            Arc::new(signer),
        );
        let pins = PeerFile::open(settings.peers_file)?;
        let intake = AgentInternalIntake::new(
            service.clone(),
            locator.clone(),
            local,
            client_key,
            pins.pins()?,
            move |_, _| pins.current(),
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            spec: OnionServiceSpec {
                id: service,
                plane: OnionPlane::Internal,
                locator_generation: locator.generation(),
                config,
            },
            intake,
            identity_lock: lock,
        })
    }

    #[allow(
        dead_code,
        reason = "the internal application validates its actual processing endpoint"
    )]
    pub(crate) fn local_node_id(&self) -> &NodeId {
        self.intake.local_node_id()
    }

    #[allow(
        dead_code,
        reason = "the internal application validates its actual processing key"
    )]
    pub(crate) fn local_key_fingerprint(&self) -> [u8; 32] {
        self.intake.local_key_fingerprint()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn admits_peer_pin(&self, node: &NodeId, fingerprint: [u8; 32]) -> bool {
        self.intake.admits_peer_pin(node, fingerprint)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_remote_tools(
        mut self,
        route: Arc<dyn harw_node_listener::internal::InternalRemoteToolsHandler>,
    ) -> Self {
        self.intake = self.intake.with_remote_tools(route);
        self
    }

    pub(crate) fn start(self, manager: &OnionServiceManager) -> Result<OnionSupervisor, String> {
        self.start_with_gate(manager, || true)
    }

    pub(crate) fn start_with_gate(
        self,
        manager: &OnionServiceManager,
        initial_dispatch_open: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> Result<OnionSupervisor, String> {
        let Self {
            spec,
            intake,
            identity_lock,
        } = self;
        // The supervisor owns this stable lock across every recovery attempt.
        manager
            .start(
                &spec.id,
                |_| {},
                move |stream| {
                    let intake = intake.clone();
                    let identity_lock = identity_lock.clone();
                    let accepting = initial_dispatch_open();
                    async move {
                        if !accepting { return; }
                        let _lock = identity_lock;
                        if intake
                            .serve_onion(stream, Duration::from_secs(8))
                            .await
                            .is_err()
                        {
                            tracing::debug!("internal Onion connection ended without admission");
                        }
                    }
                },
            )
            .map_err(|error| error.to_string())
    }
}

struct PeerFile {
    directory: File,
    name: PathBuf,
    identity: (u64, u64),
    digest: blake3::Hash,
    parent: PathBuf,
    withdrawn: AtomicBool,
}

impl PeerFile {
    fn open(path: PathBuf) -> Result<Self, String> {
        let parent = path
            .parent()
            .ok_or("internal peer pins need a private parent")?
            .to_path_buf();
        let name = PathBuf::from(path.file_name().ok_or("invalid internal peer file")?);
        let directory = private_directory(&parent)?;
        let identity = directory
            .metadata()
            .map(|meta| file_identity(&meta))
            .map_err(|_| "internal peer pin directory unavailable")?;
        let data = read_private(&directory, &name, MAX_PINS)
            .map_err(|_| "internal peer pins unavailable")?;
        Ok(Self {
            directory,
            name,
            identity,
            digest: blake3::hash(&data),
            parent,
            withdrawn: AtomicBool::new(false),
        })
    }

    fn current(&self) -> bool {
        if self.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let same = private_directory(&self.parent)
            .ok()
            .and_then(|directory| directory.metadata().ok())
            .is_some_and(|metadata| file_identity(&metadata) == self.identity);
        if !same
            || !read_private(&self.directory, &self.name, MAX_PINS)
                .is_ok_and(|bytes| blake3::hash(&bytes) == self.digest)
        {
            self.withdrawn.store(true, Ordering::Release);
        }
        !self.withdrawn.load(Ordering::Acquire)
    }

    fn pins(&self) -> Result<Vec<(NodeId, Vec<u8>)>, String> {
        let data = read_private(&self.directory, &self.name, MAX_PINS)
            .map_err(|_| "internal peer pins unavailable")?;
        if blake3::hash(&data) != self.digest {
            return Err("internal peer pins changed during activation".into());
        }
        let text = std::str::from_utf8(&data).map_err(|_| "invalid internal peer pins")?;
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let (node, key) = line.split_once('|').ok_or("invalid internal peer pin")?;
                let node = NodeId::try_from_str(node).map_err(|_| "invalid internal peer node")?;
                let key = crate::session_listener::decode_hex(key)
                    .ok_or("invalid internal peer public key")?;
                Ok((node, key))
            })
            .collect()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IdentityRecord {
    version: u8,
    locator: String,
    locator_generation: u64,
    key_digest: String,
}

impl IdentityRecord {
    fn locator(&self) -> Result<LocatorVersion, String> {
        if self.version != 1 {
            return Err("unknown internal Onion identity record version".into());
        }
        let generation =
            LocatorGeneration::new(self.locator_generation).map_err(|error| error.to_string())?;
        let locator = self
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| "invalid recorded internal Onion locator")?;
        Ok(LocatorVersion::new(generation, locator))
    }

    fn matches_key(&self, key: &[u8]) -> bool {
        !key.is_empty() && blake3::hash(key).to_hex().as_str() == self.key_digest
    }
}

pub(crate) enum IdentityOperation {
    Provision,
    Backup,
    Restore,
}

pub(crate) fn identity(
    config: &Path,
    client_directory: &Path,
    operation: IdentityOperation,
) -> Result<(), String> {
    let settings = Settings::read(config)?;
    if matches!(operation, IdentityOperation::Provision) {
        create_private_directory(&settings.directory)?;
    }
    let path = settings
        .directory
        .canonicalize()
        .map_err(|_| "internal Onion directory unavailable")?;
    let client = client_directory
        .canonicalize()
        .unwrap_or_else(|_| client_directory.to_owned());
    if path.starts_with(&client) || client.starts_with(&path) {
        return Err("client and internal Onion directories overlap".into());
    }
    let dir = private_directory(&settings.directory)?;
    let _lock = identity_lock(&dir)?;
    match operation {
        IdentityOperation::Provision => provision(&path, &dir),
        IdentityOperation::Backup => {
            let record = read_record(&dir)?;
            verify_identity(&path, &dir, &record)?;
            let key = secret_key(&dir, KEY_FILE)?;
            write_private(&path.join(BACKUP_FILE), &key)
        }
        IdentityOperation::Restore => restore(&path, &dir),
    }
}

fn provision(path: &Path, dir: &File) -> Result<(), String> {
    match read_private(dir, Path::new(RECORD_FILE), 4096) {
        Ok(_) => return Err("internal Onion identity already recorded".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("internal Onion identity record cannot be read".into()),
    }
    for child in ["state", "cache"] {
        create_private_directory(&path.join(child))?;
    }
    let config = server_config(path);
    let locator = match OnionServer::stored_identity(&config).map_err(|error| error.to_string())? {
        Some(existing) => existing,
        None => {
            // An orphaned backup might record an earlier provisioning attempt.
            match read_private(dir, Path::new(BACKUP_FILE), MAX_KEY) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err("internal Onion backup exists without a recorded live key".into()),
            }
            OnionServer::provision_identity(&config).map_err(|error| error.to_string())?
        }
    };
    let key = secret_key(dir, KEY_FILE)?;
    let record = IdentityRecord {
        version: 1,
        locator: locator.to_string(),
        locator_generation: 1,
        key_digest: blake3::hash(&key).to_hex().to_string(),
    };
    write_private(&path.join(BACKUP_FILE), &key)?;
    let encoded =
        toml::to_string(&record).map_err(|_| "cannot encode internal Onion identity record")?;
    write_private(&path.join(RECORD_FILE), encoded.as_bytes())?;
    println!("{}", locator);
    Ok(())
}

fn restore(path: &Path, dir: &File) -> Result<(), String> {
    let record = read_record(dir)?;
    match read_private(dir, Path::new(KEY_FILE), MAX_KEY) {
        Ok(key) => {
            let key = Zeroizing::new(key);
            if !record.matches_key(&key) {
                return Err("live internal Onion key differs from the identity record".into());
            }
            verify_identity(path, dir, &record)?;
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("live internal Onion key cannot be read".into()),
    }
    let backup = secret_key(dir, BACKUP_FILE)?;
    if !record.matches_key(&backup) {
        return Err("internal Onion backup differs from its identity record".into());
    }
    for relative in [
        "state",
        "cache",
        "state/keystore",
        "state/keystore/hss",
        "state/keystore/hss/harw-agent-internal",
    ] {
        create_private_directory(&path.join(relative))?;
    }
    write_private(&path.join(KEY_FILE), &backup)?;
    verify_identity(path, dir, &record)?;
    Ok(())
}

fn read_record(dir: &File) -> Result<IdentityRecord, String> {
    let bytes = read_private(dir, Path::new(RECORD_FILE), 4096)
        .map_err(|_| "recorded internal Onion identity unavailable")?;
    toml::from_str(
        std::str::from_utf8(&bytes).map_err(|_| "invalid internal Onion identity record")?,
    )
    .map_err(|_| "invalid internal Onion identity record".into())
}

fn verify_identity(
    path: &Path,
    dir: &File,
    record: &IdentityRecord,
) -> Result<OnionServerConfig, String> {
    let locator = record.locator()?;
    if !record.matches_key(&secret_key(dir, KEY_FILE)?) {
        return Err("recorded internal Onion key differs from the live key".into());
    }
    let mut config = server_config(path);
    config.virtual_port = locator.locator().port();
    config.expected_locator = Some(locator.locator().clone());
    let actual = OnionServer::stored_identity(&config).map_err(|error| error.to_string())?;
    if actual.as_ref() != config.expected_locator.as_ref() {
        return Err("recorded internal Onion locator differs from its Arti identity".into());
    }
    Ok(config)
}

fn server_config(path: &Path) -> OnionServerConfig {
    let mut config = OnionServerConfig::new(path.join("state"), path.join("cache"));
    config.nickname = NICKNAME.into();
    config.limits = AcceptLimits {
        max_circuits: INTERNAL_LIMIT,
        max_streams: INTERNAL_LIMIT,
        ..AcceptLimits::default()
    };
    config
}

fn secret_key(dir: &File, name: &str) -> Result<Zeroizing<Vec<u8>>, String> {
    read_private(dir, Path::new(name), MAX_KEY)
        .map(Zeroizing::new)
        .map_err(|_| "internal Onion key unavailable".into())
}

fn identity_lock(dir: &File) -> Result<File, String> {
    let file = open_beneath(
        dir.as_fd(),
        Path::new(LOCK_FILE),
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )
    .map_err(|_| "internal Onion identity lock unavailable")?;
    ensure_private_regular(&file).map_err(|_| "invalid internal Onion identity lock")?;
    if file
        .metadata()
        .map_err(|_| "invalid internal Onion identity lock")?
        .nlink()
        != 1
    {
        return Err("invalid internal Onion identity lock".into());
    }
    file.try_lock()
        .map_err(|_| "internal Onion identity is in use")?;
    Ok(file)
}

fn create_private_directory(path: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("cannot create internal Onion identity directory".into()),
    }
    private_directory(path).map(|_| ())
}

fn private_directory(path: &Path) -> Result<File, String> {
    let dir = File::from(
        open_dir_nofollow(path).map_err(|_| "private internal Onion directory unavailable")?,
    );
    ensure_owned_directory(&dir).map_err(|_| "invalid owner of internal Onion directory")?;
    if dir
        .metadata()
        .map_err(|_| "internal Onion directory metadata unavailable")?
        .mode()
        & 0o077
        != 0
    {
        return Err("internal Onion directory is not private".into());
    }
    Ok(dir)
}

fn read_private(dir: &File, path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let file = open_beneath(dir.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let metadata = file.metadata()?;
    if metadata.nlink() != 1 || metadata.len() > max as u64 {
        return Err(io::Error::other(
            "invalid private Onion file size or link count",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::Error::other("private Onion file exceeds byte limit"));
    }
    Ok(bytes)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic(path, bytes, AtomicWriteOptions::private())
        .map_err(|_| "internal Onion identity could not be stored".into())
}

fn file_identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}
