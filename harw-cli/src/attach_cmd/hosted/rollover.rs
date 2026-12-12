//! Desktop mount of an explicitly enrolled Client Onion route.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_fsutil::{OpenMode, open_nofollow};
use harw_node_transport::TranscriptWrappedVerifier;
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::{Digest, RolloverPlane, RouteScope, VERSION, digest};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, ConnectionProfile, OnionClientConfig, OnionConnector,
    OnionLocator, RemotePort,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES,
        MountedRollover, RecoveryBundle, RolloverEnrollment, RolloverStatus,
    },
};
use serde::Deserialize;
use tokio::time::Instant;

use crate::onion_rollover::PrivateDirectory;

use super::super::{NodeRoute, Target, load_node_config, load_node_identity_for_profile, resolve_alias};
use super::dod::selected_pin;

mod checkpoint;
use checkpoint::{FileCheckpointOwner, MountSetting, bounded, independent_layout};

const CONFIG_LIMIT: u64 = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::attach_cmd) enum Mount {
    Configured,
    Preflight,
    Recover,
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

#[derive(Clone, PartialEq, Eq)]
struct Custody {
    node: String,
    auth_socket: Option<PathBuf>,
    token_file: Option<PathBuf>,
}

impl Custody {
    fn read(home: &Path, profile: &str, cwd: &Path) -> Result<Self, String> {
        let config = load_node_config(home, profile, cwd)?;
        let node = config.harness.session_listener.node_id
            .ok_or("The active profile has no enrolled node identity")?;
        let infrastructure = config.infrastructure.ok_or("The active profile has no AuthHub")?;
        Ok(Self {
            node,
            auth_socket: infrastructure.auth_socket,
            token_file: infrastructure.token_file,
        })
    }
}

struct Binding {
    home: PathBuf,
    cwd: PathBuf,
    profile_name: String,
    directory: PathBuf,
    custody: Custody,
    target: Target,
    alias: String,
    node: String,
    key: String,
    role_digest: Digest,
}

impl Binding {
    fn verify(&self) -> Result<(), String> {
        let current = harw_home::active_profile_name(&self.home) == self.profile_name
            && Custody::read(&self.home, &self.profile_name, &self.cwd).as_ref() == Ok(&self.custody)
            && resolve_alias(&self.alias).as_ref() == Ok(&self.target)
            && read_role(&self.directory, &self.alias)?
                .is_some_and(|bytes| digest(&bytes) == self.role_digest);
        if !current {
            return Err("The managed Onion profile or role changed".into());
        }
        let pins = crate::session_serve_remote::read_private_peer_pins(&self.directory)?;
        if selected_pin(&pins, &self.node)? != self.key {
            return Err("The managed Onion peer pin changed".into());
        }
        Ok(())
    }
}

pub(crate) struct ManagedTarget {
    binding: Arc<Binding>,
    profile: ConnectionProfile,
    owner: Arc<MountedRollover>,
}

impl ManagedTarget {
    pub(in crate::attach_cmd) async fn load(
        target: &Target,
        home: PathBuf,
        mount: Mount,
    ) -> Result<Option<Self>, String> {
        let Target::Node { alias, endpoint, expected_node, route } = target else {
            return Ok(None);
        };
        let profile_name = harw_home::active_profile_name(&home);
        let directory = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile_name)?;
        let Some(bytes) = read_role(&directory, alias)? else {
            return Ok(None);
        };
        let config: Config = serde_json::from_slice(&bytes)
            .map_err(|_| "Invalid managed Onion target role")?;
        let profile_root = harw_home::profile_dir(&home, &profile_name)
            .map_err(|_| "Managed Onion profile directory is unavailable")?;
        let locator: OnionLocator = endpoint.parse().map_err(|_| "Invalid managed Onion locator")?;
        if *route != NodeRoute::OnionOnly
            || config.version != VERSION
            || config.alias != *alias
            || config.scope.node != *expected_node
            || config.scope.plane != RolloverPlane::Client
            || config.scope.service != CLIENT_ONION_SERVICE
            || config.genesis_locator != locator.to_string()
            || !independent_layout(&config.journal, &config.checkpoint_directory, &profile_root)
        {
            return Err("Managed Onion target or independent checkpoint differs from enrollment".into());
        }
        let pins = crate::session_serve_remote::read_private_peer_pins(&directory)?;
        let key = selected_pin(&pins, expected_node)?.to_owned();
        let profile = ConnectionProfile::from_json(&serde_json::json!({
            "version": VERSION,
            "label": alias,
            "server_node_id": expected_node,
            "server_public_key_hex": key,
            "onion": config.genesis_locator,
        }).to_string()).map_err(|error| error.to_string())?;
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let custody = Custody::read(&home, &profile_name, &cwd)?;
        let local = load_node_identity_for_profile(&home, &profile_name).await?;
        let binding = Arc::new(Binding {
            home,
            cwd,
            profile_name,
            directory,
            custody,
            target: resolve_alias(alias)?,
            alias: alias.clone(),
            node: expected_node.clone(),
            key,
            role_digest: digest(&bytes),
        });
        if &binding.target != target || local.node_id().as_str() != binding.custody.node {
            return Err("The managed Onion alias or local caller changed".into());
        }
        binding.verify()?;
        let authority = LocatorAuthority::from_trusted_key(
            config.scope.authority_id.clone(),
            config.scope.authority_version,
            crate::session_listener::decode_hex(&config.authority_public_key_hex)
                .ok_or("Invalid independent locator authority key")?,
        ).map_err(|error| error.to_string())?;
        let enrollment = RolloverEnrollment::from_trusted_profile(
            config.scope.clone(), &profile, &local.identity, authority, LocatorGeneration::FIRST,
        ).map_err(|error| error.to_string())?;
        let checkpoint_binding = binding.clone();
        let checkpoints = FileCheckpointOwner::open(
            &config.checkpoint_directory,
            &config.scope,
            mount == Mount::Configured && config.mount == MountSetting::ProvisionIfAbsent,
            move || checkpoint_binding.verify().is_ok(),
        ).map_err(|error| error.to_string())?;
        let mode = match mount {
            Mount::Preflight => MountSetting::Existing,
            Mount::Recover => MountSetting::ReconcileExisting,
            Mount::Configured => {
                if checkpoints.current(&config.scope).map_err(|error| error.to_string())?.is_some() {
                    MountSetting::ReconcileExisting
                } else {
                    config.mount
                }
            }
        };
        let (peers, _) = crate::session_listener::parse_peers(&pins);
        let tor_root = binding.directory.join("attach-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let connector = OnionConnector::launch(
            local, Arc::new(TranscriptWrappedVerifier::new(peers)), &OnionClientConfig::new(state, cache),
        ).map_err(|error| error.to_string())?;
        let owner = connector.mount_rollover(
            &config.journal, enrollment, Arc::new(checkpoints), mode.policy(),
        ).map_err(|error| error.to_string())?;
        let managed = Self { binding, profile, owner: Arc::new(owner) };
        managed.verify().await?;
        Ok(Some(managed))
    }

    pub(crate) fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    pub(super) fn owner(&self) -> &Arc<MountedRollover> {
        &self.owner
    }

    pub(crate) fn verify_profile(&self) -> Result<(), String> {
        self.binding.verify()
    }

    async fn verify(&self) -> Result<(), String> {
        self.verify_profile()?;
        let binding = &self.binding;
        let local = load_node_identity_for_profile(&binding.home, &binding.profile_name).await?;
        if !self.owner.matches_recipient(&local.identity) {
            return Err("The managed Onion caller changed".into());
        }
        self.verify_profile()
    }

    pub(in crate::attach_cmd) async fn connect(&self, options: ConnectOptions) -> Result<RemotePort, String> {
        self.verify().await?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let cancellation = ConnectCancellation::new();
        self.owner.synchronize_channel_before(deadline, &cancellation).await
            .map_err(|error| error.to_string())?;
        self.connect_session_before(options, deadline, &cancellation).await
    }

    pub(in crate::attach_cmd) async fn connect_visit(
        &self,
        options: ConnectOptions,
        newer_than: Option<u64>,
    ) -> Result<Option<(RemotePort, u64)>, String> {
        self.verify().await?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let cancellation = ConnectCancellation::new();
        self.owner
            .synchronize_channel_before(deadline, &cancellation)
            .await
            .map_err(|error| error.to_string())?;
        let generation = self.active_generation_before(deadline).await?;
        if newer_than.is_some_and(|previous| generation <= previous) {
            return Ok(None);
        }
        let port = self.connect_session_before(options, deadline, &cancellation).await?;
        if self.active_generation_before(deadline).await? != generation
            || port.connection().route_retired()
        {
            port.connection().abort_transport();
            return Err("The signed Onion generation changed during attach".into());
        }
        Ok(Some((port, generation)))
    }

    async fn active_generation_before(&self, deadline: Instant) -> Result<u64, String> {
        tokio::time::timeout_at(deadline, self.owner.status())
            .await
            .map_err(|_| "The managed Onion generation could not be checked in time")?
            .map(|status| status.active_generation.get())
            .map_err(|error| error.to_string())
    }

    async fn connect_session_before(
        &self,
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<RemotePort, String> {
        let connection = self.owner.acquire_channel(
            ClientChannel::Session, b"desktop-attach", options, deadline, cancellation,
        ).await.map_err(|error| error.to_string())?;
        if let Err(error) = self.verify().await {
            connection.abort_transport();
            return Err(error);
        }
        if connection.route_retired() {
            return Err("The managed Onion route retired during the attach handshake".into());
        }
        Ok(RemotePort::from_rollover_session(connection, self.owner.clone()))
    }

    #[cfg(feature = "onion-terminal-client")]
    pub(crate) async fn connect_terminal(
        &self,
    ) -> Result<harw_session_remote::terminal::TerminalConnection, String> {
        self.verify().await?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let cancellation = ConnectCancellation::new();
        self.owner.synchronize_channel_before(deadline, &cancellation).await
            .map_err(|error| error.to_string())?;
        let connection = self.owner.connect_monitored_terminal(deadline, &cancellation).await
            .map_err(|error| error.to_string())?;
        self.verify().await?;
        if connection.route_retired() {
            return Err("The managed Onion route retired during the terminal handshake".into());
        }
        Ok(connection)
    }

    #[cfg(feature = "onion-terminal-client")]
    pub(crate) async fn lookup_terminal_open(
        &self,
        origin: Digest,
        request_id: &str,
        profile: &harw_session_remote::terminal::TerminalProfileInfo,
    ) -> Result<Option<harw_session_remote::terminal::TerminalSnapshot>, String> {
        self.verify().await?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let cancellation = ConnectCancellation::new();
        self.owner
            .synchronize_channel_before(deadline, &cancellation)
            .await
            .map_err(|error| error.to_string())?;
        let receipt = self
            .owner
            .lookup_terminal_open(origin, request_id, profile, deadline, &cancellation)
            .await
            .map_err(|error| error.to_string())?;
        self.verify().await?;
        Ok(receipt)
    }

    #[cfg(feature = "onion-terminal-client")]
    pub(crate) async fn terminal_receipt_identity(&self) -> Result<(PathBuf, String, String, String, String), String> {
        self.verify().await?;
        Ok((self.binding.home.clone(), self.binding.profile_name.clone(), self.binding.custody.node.clone(),
            self.owner.recipient_key_digest().to_string(), self.owner.enrollment_digest().to_string()))
    }

    pub(in crate::attach_cmd) async fn preflight(&self) -> Result<RolloverStatus, String> {
        self.verify().await?;
        let status = self.owner.preflight(&ConnectCancellation::new())
            .await.map_err(|error| error.to_string())?;
        self.verify().await?;
        Ok(status)
    }

    pub(in crate::attach_cmd) async fn recover(&self, path: &Path) -> Result<RolloverStatus, String> {
        self.verify().await?;
        let file = open_nofollow(path, OpenMode::read_only())
            .map_err(|_| "The signed recovery bundle is unavailable")?;
        if !file.metadata().map_err(|error| error.to_string())?.is_file() {
            return Err("The signed recovery bundle must be a regular file".into());
        }
        let bytes = bounded(&file, MAX_RECOVERY_BUNDLE_BYTES as u64).map_err(|error| error.to_string())?;
        let bundle = RecoveryBundle::from_json(&bytes).map_err(|error| error.to_string())?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let status = self.owner.recover_from_chain(
            bundle.transitions(), deadline, &ConnectCancellation::new(),
        ).await.map_err(|error| error.to_string())?;
        self.verify().await?;
        Ok(status)
    }
}

pub(in crate::attach_cmd) fn present(directory: &Path, alias: &str) -> Result<bool, String> {
    Ok(read_role(directory, alias)?.is_some())
}

fn read_role(directory: &Path, alias: &str) -> Result<Option<Vec<u8>>, String> {
    let path = directory.join(crate::attach_cmd::MANAGED_ROLE_DIRECTORY);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("The managed Onion role directory is unavailable".into()),
        Ok(_) => {}
    }
    let directory = PrivateDirectory::open(&path)?;
    let name = crate::attach_cmd::managed_role_file_name(alias);
    let Some(file) = directory.file(&name)? else { return Ok(None); };
    let bytes = bounded(&file, CONFIG_LIMIT).map_err(|error| error.to_string())?;
    directory.still_owned()?;
    if !directory.same_file(&name, &file)? {
        return Err("The managed Onion role changed while it was read".into());
    }
    Ok(Some(bytes))
}
