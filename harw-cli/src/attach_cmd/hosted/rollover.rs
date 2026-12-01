use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, open_beneath, write_atomic_at_with_outcome,
};
use harw_protocol::onion_rollover::{Digest, RouteScope, VERSION, digest};
use harw_session_remote::{
    ConnectionProfile, OnionConnector, OnionLocator,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MountedRollover, PinCheckpoint,
        PinMount, RolloverEnrollment, RolloverError,
    },
};
use serde::{Deserialize, Serialize};

use crate::onion_rollover::PrivateDirectory;

use super::{Enrollment, PinnedSource, Route, selected_pin};

const CONFIG_DIR: &str = "onion-rollover-clients";
const CHECKPOINT: &str = "client-checkpoint-v1.json";
const CHECKPOINT_LOCK: &str = "client-checkpoint.lock";
const CONFIG_LIMIT: u64 = 64 * 1024;
const CHECKPOINT_LIMIT: u64 = 2048;

pub(super) struct TargetRole {
    config: Config,
    commitment: Digest,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u16,
    alias: String,
    genesis_locator: String,
    scope: RouteScope,
    authority_public_key_hex: String,
    journal: PathBuf,
    checkpoint_directory: PathBuf,
    #[serde(default)]
    mount: MountSetting,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MountSetting {
    #[default]
    Existing,
    ProvisionIfAbsent,
    ReconcileExisting,
}

impl MountSetting {
    fn policy(self) -> PinMount {
        match self {
            Self::Existing => PinMount::Existing,
            Self::ProvisionIfAbsent => PinMount::ProvisionIfAbsent,
            Self::ReconcileExisting => PinMount::ReconcileExisting,
        }
    }
}

pub(in crate::attach_cmd) fn present(profile: &Path, alias: &str) -> Result<bool, String> {
    Ok(read_config(profile, &config_name(alias))?.is_some())
}

impl TargetRole {
    pub(super) fn load(
        enrollment: &Enrollment,
        alias: &str,
        node: &str,
        route: &Route,
    ) -> Result<Option<Self>, String> {
        let name = config_name(alias);
        let Some(bytes) = read_config(&enrollment.profile_dir, &name)? else {
            return Ok(None);
        };
        let config: Config =
            serde_json::from_slice(&bytes).map_err(|_| "invalid managed Onion target role")?;
        let Route::Onion(locator) = route else {
            return Err("managed Onion rollover cannot select a direct route".into());
        };
        if config.version != VERSION
            || config.alias != alias
            || config.scope.node != node
            || config.genesis_locator != locator.to_string()
            || !config.journal.is_absolute()
            || !config.checkpoint_directory.is_absolute()
            || config
                .journal
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || config
                .checkpoint_directory
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || config.checkpoint_directory.starts_with(&config.journal)
            || config.journal.starts_with(&config.checkpoint_directory)
            || config
                .checkpoint_directory
                .starts_with(&enrollment.profile_dir)
            || enrollment
                .profile_dir
                .starts_with(&config.checkpoint_directory)
        {
            return Err(
                "managed Onion target or independent checkpoint scope differs from enrollment"
                    .into(),
            );
        }
        Ok(Some(Self {
            config,
            commitment: digest(&bytes),
            name,
        }))
    }

    pub(super) fn commitment(&self) -> Digest {
        self.commitment
    }

    pub(super) fn current(&self, root: &Path) -> bool {
        read_config(root, &self.name)
            .ok()
            .flatten()
            .is_some_and(|bytes| digest(&bytes) == self.commitment)
    }

    pub(super) fn mount(
        &self,
        source: &PinnedSource,
        connector: &OnionConnector,
        allow_provision: bool,
    ) -> Result<Arc<MountedRollover>, RolloverError> {
        let config = &self.config;
        let profile = profile(source, &config.genesis_locator)?;
        let key = crate::session_listener::decode_hex(&config.authority_public_key_hex)
            .ok_or(RolloverError::Invalid)?;
        let authority = LocatorAuthority::from_trusted_key(
            config.scope.authority_id.clone(),
            config.scope.authority_version,
            key,
        )?;
        let enrollment = RolloverEnrollment::from_trusted_profile(
            config.scope.clone(),
            &profile,
            &source.enrollment.local.identity,
            authority,
            LocatorGeneration::FIRST,
        )?;
        let mode = if allow_provision {
            config.mount
        } else {
            MountSetting::Existing
        };
        let witness = TargetWitness {
            home: source.enrollment.home.clone(),
            profile: source.enrollment.profile.clone(),
            profile_dir: source.enrollment.profile_dir.clone(),
            custody: source.enrollment.custody.clone(),
            alias: source.alias.clone(),
            role_file: self.name.clone(),
            role_digest: self.commitment,
            node: source.node.as_str().to_owned(),
            host_key: source.pin.clone(),
            genesis: config.genesis_locator.clone(),
        };
        let checkpoints =
            IndependentFile::open(&config.checkpoint_directory, &config.scope, mode, witness)?;
        connector
            .mount_rollover(
                &config.journal,
                enrollment,
                Arc::new(checkpoints),
                mode.policy(),
            )
            .map(Arc::new)
    }
}

fn profile(source: &PinnedSource, locator: &str) -> Result<ConnectionProfile, RolloverError> {
    let locator: OnionLocator = locator.parse().map_err(|_| RolloverError::Invalid)?;
    ConnectionProfile::from_json(
        &serde_json::json!({
            "version": VERSION,
            "label": &source.alias,
            "server_node_id": source.node.as_str(),
            "server_public_key_hex": &source.pin,
            "onion": locator.to_string(),
        })
        .to_string(),
    )
    .map_err(|_| RolloverError::Invalid)
}

fn config_name(alias: &str) -> String {
    // Alias validation is independent of this on-disk role filename.
    format!(
        "{}.json",
        blake3::Hash::from_bytes(digest(alias.as_bytes()))
    )
}

fn read_config(profile: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
    let path = profile.join(CONFIG_DIR);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("managed Onion target roles are unavailable".into()),
        Ok(_) => {}
    }
    let directory = PrivateDirectory::open(&path)?;
    let Some(file) = directory.file(name)? else {
        return Ok(None);
    };
    bounded(&file, CONFIG_LIMIT)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointRecord {
    version: u16,
    scope: Digest,
    floor: PinCheckpoint,
}

struct IndependentFile {
    directory: PrivateDirectory,
    writer: File,
    scope: Digest,
    witness: TargetWitness,
}

struct TargetWitness {
    home: PathBuf,
    profile: String,
    profile_dir: PathBuf,
    custody: crate::attach_cmd::NodeCustodyConfig,
    alias: String,
    role_file: String,
    role_digest: Digest,
    node: String,
    host_key: String,
    genesis: String,
}

impl TargetWitness {
    fn current(&self) -> bool {
        use crate::attach_cmd::{
            NodeCustodyConfig, NodeRoute, Target, alias_store, target_from_record,
        };
        if harw_home::active_profile_name(&self.home) != self.profile
            || !NodeCustodyConfig::load(&self.home, &self.profile)
                .is_ok_and(|current| current.same_custody(&self.custody))
            || !read_config(&self.profile_dir, &self.role_file)
                .ok()
                .flatten()
                .is_some_and(|bytes| digest(&bytes) == self.role_digest)
        {
            return false;
        }
        let route = alias_store()
            .ok()
            .and_then(|store| store.get(&self.alias).ok().flatten())
            .and_then(|record| target_from_record(&record).ok());
        if !matches!(route, Some(Target::Node { endpoint, expected_node, route: NodeRoute::OnionOnly, .. })
            if expected_node == self.node && endpoint.parse::<OnionLocator>().is_ok_and(|locator| locator.to_string() == self.genesis))
        {
            return false;
        }
        crate::session_serve_remote::read_peer_pins(
            &self.profile_dir.join(crate::session_listener::PEERS_FILE),
        )
        .is_ok_and(|pins| selected_pin(&pins, &self.node).ok() == Some(self.host_key.as_str()))
    }
}

impl IndependentFile {
    fn open(
        path: &Path,
        scope: &RouteScope,
        mount: MountSetting,
        witness: TargetWitness,
    ) -> Result<Self, RolloverError> {
        let directory = PrivateDirectory::open(path).map_err(|_| RolloverError::Checkpoint)?;
        let writer = match open_beneath(
            directory.dir.as_fd(),
            Path::new(CHECKPOINT_LOCK),
            OpenMode::read_write(),
        ) {
            Ok(file) => file,
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && mount == MountSetting::ProvisionIfAbsent =>
            {
                open_beneath(
                    directory.dir.as_fd(),
                    Path::new(CHECKPOINT_LOCK),
                    OpenMode {
                        read: true,
                        ..OpenMode::write_create_new(0o600)
                    },
                )
                .map_err(|_| RolloverError::Checkpoint)?
            }
            Err(_) => return Err(RolloverError::Checkpoint),
        };
        directory
            .require_file(&writer)
            .map_err(|_| RolloverError::Checkpoint)?;
        writer.try_lock().map_err(|_| RolloverError::Conflict)?;
        writer.sync_all().map_err(|_| RolloverError::Checkpoint)?;
        directory
            .dir
            .sync_all()
            .map_err(|_| RolloverError::Checkpoint)?;
        Ok(Self {
            directory,
            writer,
            scope: scope.commitment()?,
            witness,
        })
    }

    fn authorize(&self, scope: &RouteScope) -> Result<(), RolloverError> {
        if !self.witness.current() {
            return Err(RolloverError::Scope);
        }
        self.directory
            .still_owned()
            .map_err(|_| RolloverError::Checkpoint)?;
        if scope.commitment()? != self.scope
            || !self
                .directory
                .same_file(CHECKPOINT_LOCK, &self.writer)
                .map_err(|_| RolloverError::Checkpoint)?
        {
            return Err(RolloverError::Checkpoint);
        }
        Ok(())
    }
}

impl CheckpointOwner for IndependentFile {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>, RolloverError> {
        self.authorize(scope)?;
        let Some(file) = self
            .directory
            .file(CHECKPOINT)
            .map_err(|_| RolloverError::Checkpoint)?
        else {
            return Ok(None);
        };
        let data = bounded(&file, CHECKPOINT_LIMIT)?;
        let record: CheckpointRecord =
            serde_json::from_slice(&data).map_err(|_| RolloverError::Checkpoint)?;
        if record.scope != self.scope
            || record.version != VERSION
            || !self
                .directory
                .same_file(CHECKPOINT, &file)
                .map_err(|_| RolloverError::Checkpoint)?
        {
            return Err(RolloverError::Checkpoint);
        }
        // A prior rename that lost its sync result must become durable before
        // this independent floor authorizes a send or acquisition.
        file.sync_all().map_err(|_| RolloverError::Checkpoint)?;
        self.directory
            .dir
            .sync_all()
            .map_err(|_| RolloverError::Checkpoint)?;
        Ok(Some(record.floor))
    }

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        floor: PinCheckpoint,
    ) -> Result<(), RolloverError> {
        if self.current(scope)? != expected {
            return Err(RolloverError::Checkpoint);
        }
        let record = CheckpointRecord {
            version: VERSION,
            scope: self.scope,
            floor,
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| RolloverError::Checkpoint)?;
        match write_atomic_at_with_outcome(
            self.directory.dir.as_fd(),
            OsStr::new(CHECKPOINT),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            _ => Err(RolloverError::Checkpoint),
        }
    }
}

fn bounded(file: &File, limit: u64) -> Result<Vec<u8>, RolloverError> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RolloverError::Storage)?;
    if bytes.len() as u64 > limit {
        return Err(RolloverError::Capacity);
    }
    Ok(bytes)
}
