use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{Digest, RolloverPlane, RouteScope, VERSION, digest};
use harw_session_remote::{
    ConnectionProfile, OnionConnector, OnionLocator,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MountedRollover, RolloverEnrollment,
        RolloverError,
    },
};
use serde::Deserialize;

use crate::onion_rollover::PrivateDirectory;

use super::{Enrollment, PinnedSource, Route, selected_pin};

mod checkpoint;
#[cfg(test)]
pub(crate) use checkpoint::FileCheckpointOwner as FixtureCheckpoint;
pub(crate) use checkpoint::FileCheckpointOwner;
use checkpoint::{MountSetting, independent_layout};

const CONFIG_DIR: &str = "onion-rollover-clients";
const CONFIG_LIMIT: u64 = 64 * 1024;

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
    /// Absent in original generation-one enrollments.
    genesis_generation: Option<u64>,
    genesis_high_water: Option<u64>,
    scope: RouteScope,
    authority_public_key_hex: String,
    journal: PathBuf,
    checkpoint_directory: PathBuf,
    #[serde(default)]
    mount: MountSetting,
}

#[derive(Clone, Copy)]
pub(super) enum Mount {
    Configured,
    Preflight,
    Recovery,
}

pub(in crate::attach_cmd) fn present(profile: &Path, alias: &str) -> Result<bool, String> {
    Ok(read_config(profile, &config_name(alias))?.is_some())
}

/// The independently pinned recovery service of this alias, if the owner
/// stored one. It has its own file, because the role file is bound into
/// pairings and local records that a later addition must not invalidate.
pub(super) fn recovery_endpoint(
    profile: &Path,
    alias: &str,
) -> Result<Option<ConnectionProfile>, String> {
    let Some(bytes) = read_config(profile, &recovery_name(alias))? else {
        return Ok(None);
    };
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| ConnectionProfile::from_json(text).ok())
        .map(Some)
        .ok_or_else(|| "the pinned recovery service file is invalid".into())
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
        let profile_root = harw_home::profile_dir(&enrollment.home, &enrollment.profile)
            .map_err(|_| "Managed Onion profile directory is unavailable")?;
        if config.version != VERSION
            || config.alias != alias
            || config.scope.node != node
            || config.scope.plane != RolloverPlane::Client
            || config.scope.service != CLIENT_ONION_SERVICE
            || config.genesis_locator != locator.to_string()
            || config.genesis_generation == Some(0)
            || config
                .genesis_high_water
                .is_some_and(|floor| floor < config.genesis_generation.unwrap_or(1))
            || !independent_layout(&config.journal, &config.checkpoint_directory, &profile_root)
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
        mount: Mount,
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
        let genesis = LocatorGeneration::new(config.genesis_generation.unwrap_or(1))
            .map_err(|_| RolloverError::Scope)?;
        let high_water = LocatorGeneration::new(config.genesis_high_water.unwrap_or(genesis.get()))
            .map_err(|_| RolloverError::Scope)?;
        let enrollment = RolloverEnrollment::from_trusted_profile_at_floor(
            config.scope.clone(),
            &profile,
            &source.enrollment.local.identity,
            authority,
            genesis,
            high_water,
            genesis,
        )?;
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
        let checkpoints = FileCheckpointOwner::open(
            &config.checkpoint_directory,
            &config.scope,
            matches!(mount, Mount::Configured) && config.mount == MountSetting::ProvisionIfAbsent,
            move || witness.current(),
        )?;
        let mode = match mount {
            Mount::Preflight => MountSetting::Existing,
            Mount::Recovery => MountSetting::ReconcileExisting,
            Mount::Configured if checkpoints.current(&config.scope)?.is_some() => {
                MountSetting::ReconcileExisting
            }
            Mount::Configured => config.mount,
        };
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
    format!("{}.json", alias_digest(alias))
}

fn recovery_name(alias: &str) -> String {
    format!("{}.recovery.json", alias_digest(alias))
}

/// Alias validation is independent of these on-disk filenames.
fn alias_digest(alias: &str) -> blake3::Hash {
    blake3::Hash::from_bytes(digest(alias.as_bytes()))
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
    let bytes = bounded(&file, CONFIG_LIMIT).map_err(|error| error.to_string())?;
    directory.still_owned()?;
    if !directory.same_file(name, &file)? {
        return Err("The managed Onion role changed while it was read".into());
    }
    Ok(Some(bytes))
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
        crate::session_serve_remote::read_private_peer_pins(&self.profile_dir)
            .is_ok_and(|pins| selected_pin(&pins, &self.node).ok() == Some(self.host_key.as_str()))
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

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ALIAS: &str = "cloud";
    const ONION: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";

    fn write(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
        std::fs::write(path, bytes)?;
        std::fs::set_permissions(path, Permissions::from_mode(mode))
    }

    #[test]
    fn a_pinned_recovery_service_never_touches_the_role_file() -> TestResult {
        let root = tempfile::tempdir()?;
        // Private directories are opened without following links.
        let profile = root.path().canonicalize()?;
        std::fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
        assert!(recovery_endpoint(&profile, ALIAS)?.is_none());
        let directory = profile.join(CONFIG_DIR);
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, Permissions::from_mode(0o700))?;
        assert!(recovery_endpoint(&profile, ALIAS)?.is_none());

        let key = [1_u8; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let document = serde_json::json!({
            "version": 1,
            "label": "recovery",
            "server_node_id": "recovery-node",
            "server_public_key_hex": data_encoding::HEXLOWER.encode(&key),
            "onion": ONION,
        })
        .to_string();
        let pinned = directory.join(recovery_name(ALIAS));
        write(&pinned, document.as_bytes(), 0o600)?;
        let endpoint = recovery_endpoint(&profile, ALIAS)?.ok_or("no recovery service")?;
        assert_eq!(endpoint.node_id().as_str(), "recovery-node");
        assert_eq!(
            endpoint.onion().map(ToString::to_string).as_deref(),
            Some(ONION)
        );
        assert!(recovery_endpoint(&profile, "other")?.is_none());
        // It is no role, and a role beside it keeps its exact bytes.
        assert!(!present(&profile, ALIAS)?);
        let role = directory.join(config_name(ALIAS));
        write(&role, b"role bytes", 0o600)?;
        assert!(recovery_endpoint(&profile, ALIAS)?.is_some());
        assert_eq!(std::fs::read(&role)?, b"role bytes");

        // A damaged or readable file fails only the fetch.
        write(&pinned, document.as_bytes(), 0o644)?;
        assert!(recovery_endpoint(&profile, ALIAS).is_err());
        for damaged in [&b"{\"private\":"[..], &[0xff]] {
            write(&pinned, damaged, 0o600)?;
            assert_eq!(
                recovery_endpoint(&profile, ALIAS).err().as_deref(),
                Some("the pinned recovery service file is invalid")
            );
        }
        assert!(present(&profile, ALIAS)?);
        Ok(())
    }
}
