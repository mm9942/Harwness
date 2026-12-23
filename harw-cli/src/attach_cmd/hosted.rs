//! Fixed enrollment and route for the fullscreen hosted chat client.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_transport::{LocalNode, NodeVerifier, TranscriptWrappedVerifier};
use harw_protocol::{ClientCaps, PortError, PortFuture, SessionPort};
use harw_session_remote::{
    ConnectCancellation, ConnectFailure, ConnectOptions, NodeEndpoint, RemotePort,
    connect_pinned_direct,
};
use harw_tui::attach::{AttachError, AttachReconnect, AttachSuccessor};
use harw_tui::hosted::{
    ConnectionRenewal, HostedConnection, HostedConnector, HostedMutation, RenewalWait,
};
use harw_types::NodeId;

use super::{
    NodeCustodyConfig, NodeRoute, Target, alias_store, load_node_identity, target_from_record,
};

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod discovery;
#[cfg(feature = "onion-dod-client")]
mod dod;
#[cfg(feature = "onion-dod-client")]
pub(crate) use dod::AssignmentVisit;
#[cfg(all(unix, feature = "onion-files-client"))]
#[path = "../host_files/enrolled.rs"]
mod enrolled;
#[cfg(all(unix, feature = "onion-files-client"))]
mod files;
#[cfg(all(unix, feature = "onion-files-client"))]
pub(crate) use enrolled::{EnrolledHost, EnrolledHosts, enrolled_aliases};
#[cfg(all(target_os = "linux", feature = "onion-fleet"))]
mod fleet;
pub(super) mod in_process;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod personal;
mod receipts;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod rollover;
#[cfg(all(
    target_os = "linux",
    any(feature = "onion-internal-probe", feature = "onion-fleet")
))]
pub(crate) use rollover::FileCheckpointOwner;
#[cfg(all(test, target_os = "linux", feature = "onion"))]
pub(crate) use rollover::FixtureCheckpoint;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(super) use rollover::present as rollover_present;

pub(crate) struct PinnedSource {
    enrollment: Arc<Enrollment>,
    target: Target,
    alias: String,
    node: NodeId,
    pin: String,
    fingerprint: String,
    route: Route,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    rollover_role: Option<rollover::TargetRole>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    rollover: Arc<ManagedTarget>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    managed_host_epoch: std::sync::OnceLock<u64>,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
type ManagedTarget = tokio::sync::OnceCell<Arc<harw_session_remote::rollover::MountedRollover>>;

struct Enrollment {
    home: PathBuf,
    profile: String,
    profile_dir: PathBuf,
    pins: String,
    fingerprints: std::collections::BTreeMap<String, [u8; 32]>,
    custody: NodeCustodyConfig,
    local: LocalNode,
    caller: receipts::Caller,
    verifier: Arc<dyn NodeVerifier>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    managed_targets: std::sync::Mutex<
        std::collections::BTreeMap<(String, [u8; 32]), std::sync::Weak<ManagedTarget>>,
    >,
    #[cfg(any(
        feature = "onion",
        feature = "eop-client",
        feature = "onion-terminal-client",
        feature = "onion-dod-client",
        feature = "onion-files-client",
        all(unix, feature = "onion-operator-command-client")
    ))]
    onion: tokio::sync::OnceCell<harw_session_remote::OnionConnector>,
}

enum Route {
    Direct(String),
    #[cfg(any(
        feature = "onion",
        feature = "eop-client",
        feature = "onion-terminal-client",
        feature = "onion-dod-client",
        feature = "onion-files-client",
        all(unix, feature = "onion-operator-command-client")
    ))]
    Onion(harw_session_remote::OnionLocator),
}

impl Enrollment {
    fn current_pins(&self) -> Result<String, PortError> {
        if harw_home::active_profile_name(&self.home) != self.profile {
            return Err(PortError::Revoked);
        }
        let custody =
            NodeCustodyConfig::load(&self.home, &self.profile).map_err(|_| PortError::Revoked)?;
        if !custody.same_custody(&self.custody) {
            return Err(PortError::Revoked);
        }
        crate::session_serve_remote::read_private_peer_pins(&self.profile_dir)
            .map_err(|_| PortError::Revoked)
    }

    #[cfg(any(
        feature = "onion",
        feature = "eop-client",
        feature = "onion-terminal-client",
        feature = "onion-dod-client",
        feature = "onion-files-client",
        all(unix, feature = "onion-operator-command-client")
    ))]
    fn onion_storage(&self) -> Result<(PathBuf, PathBuf), PortError> {
        let tor_root = self.profile_dir.join("attach-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path).map_err(PortError::Denied)?;
        }
        Ok((state, cache))
    }

    #[cfg(any(
        feature = "onion",
        feature = "eop-client",
        feature = "onion-terminal-client",
        feature = "onion-dod-client",
        feature = "onion-files-client",
        all(unix, feature = "onion-operator-command-client")
    ))]
    async fn onion(&self) -> Result<&harw_session_remote::OnionConnector, PortError> {
        use harw_session_remote::{OnionClientConfig, OnionConnector};
        self.onion
            .get_or_try_init(|| async {
                let (state, cache) = self.onion_storage()?;
                OnionConnector::launch(
                    self.local.clone(),
                    self.verifier.clone(),
                    &OnionClientConfig::new(state, cache),
                )
                .map_err(|error| PortError::Denied(error.to_string()))
            })
            .await
    }
}

impl PinnedSource {
    pub(crate) async fn load(home: PathBuf, target: Target) -> Result<Self, String> {
        let profile = harw_home::active_profile_name(&home);
        let profile_dir =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
        let pins = crate::session_serve_remote::read_private_peer_pins(&profile_dir)?;
        let (peers, _) = crate::session_listener::parse_peers(&pins);
        let custody = NodeCustodyConfig::load(&home, &profile)?;
        let local = load_node_identity(&home, &profile).await?;
        if local.node_id() != &custody.node {
            return Err("Local enrollment changed while establishing the hosted client".into());
        }
        let enrollment = Arc::new(Enrollment {
            home,
            profile,
            profile_dir,
            fingerprints: crate::session_listener::peer_key_fingerprints(&pins),
            pins,
            custody,
            caller: receipts::Caller {
                node: local.node_id().as_str().to_owned(),
                key_fingerprint: blake3::hash(&local.identity.public_key)
                    .to_hex()
                    .to_string(),
            },
            local,
            verifier: Arc::new(TranscriptWrappedVerifier::new(peers)),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed_targets: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            #[cfg(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                feature = "onion-dod-client",
                feature = "onion-files-client",
                all(unix, feature = "onion-operator-command-client")
            ))]
            onion: tokio::sync::OnceCell::new(),
        });
        let source = Self::from_target(enrollment.clone(), target, &enrollment.pins)?;
        source.verify().map_err(|error| error.to_string())?;
        Ok(source)
    }

    fn from_target(
        enrollment: Arc<Enrollment>,
        target: Target,
        pins: &str,
    ) -> Result<Self, String> {
        #[cfg(all(
            target_os = "linux",
            any(
                feature = "eop-client",
                feature = "eop-client-gateway",
                feature = "eop-dual-plane"
            )
        ))]
        crate::embedded_uia::profiled::client_target(&target, &enrollment.local.identity, pins)?;
        let Target::Node {
            alias,
            endpoint,
            expected_node,
            route,
        } = &target
        else {
            return Err("Fullscreen attach requires a pinned node alias".into());
        };
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        super::require_unmanaged_alias(&enrollment.home, alias)?;
        let pin = selected_pin(pins, expected_node)?.to_owned();
        if selected_pin(&enrollment.pins, expected_node)? != pin {
            return Err("The selected host pin changed during this enrollment".into());
        }
        let node = NodeId::try_from_str(expected_node).map_err(|error| error.to_string())?;
        let fingerprint = enrollment
            .fingerprints
            .get(expected_node)
            .filter(|_| enrollment.verifier.is_known(&node))
            .ok_or_else(|| "The selected host key is absent or invalid".to_owned())?;
        let fingerprint = blake3::Hash::from_bytes(*fingerprint).to_hex().to_string();
        let route = match route {
            NodeRoute::DirectOptIn => Route::Direct(endpoint.clone()),
            #[cfg(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                feature = "onion-dod-client",
                feature = "onion-files-client",
                all(unix, feature = "onion-operator-command-client")
            ))]
            NodeRoute::OnionOnly => Route::Onion(
                endpoint
                    .parse()
                    .map_err(|_| "Invalid v3 Onion locator".to_owned())?,
            ),
            #[cfg(not(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                feature = "onion-dod-client",
                feature = "onion-files-client",
                all(unix, feature = "onion-operator-command-client")
            )))]
            NodeRoute::OnionOnly => {
                return Err("This build has no Onion client for the selected host".into());
            }
        };
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let rollover_role = rollover::TargetRole::load(&enrollment, alias, expected_node, &route)?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let rollover = if let Some(role) = &rollover_role {
            let key = (alias.clone(), role.commitment());
            let mut active = enrollment
                .managed_targets
                .lock()
                .map_err(|_| "Managed target state unavailable")?;
            active.retain(|_, entry| entry.strong_count() > 0);
            match active.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(shared) => shared,
                None => {
                    let shared = Arc::new(ManagedTarget::new());
                    active.insert(key, Arc::downgrade(&shared));
                    shared
                }
            }
        } else {
            Arc::new(ManagedTarget::new())
        };
        Ok(Self {
            enrollment,
            alias: alias.clone(),
            node,
            fingerprint,
            pin,
            target,
            route,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            rollover_role,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            rollover,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed_host_epoch: std::sync::OnceLock::new(),
        })
    }

    #[cfg(all(
        target_os = "linux",
        feature = "onion",
        any(
            feature = "onion-terminal-client",
            feature = "onion-operator-command-client"
        )
    ))]
    pub(crate) fn for_target(&self, target: Target) -> Result<Self, String> {
        let pins = self
            .enrollment
            .current_pins()
            .map_err(|error| error.to_string())?;
        let source = Self::from_target(self.enrollment.clone(), target, &pins)?;
        source.verify().map_err(|error| error.to_string())?;
        Ok(source)
    }

    #[cfg(all(
        target_os = "linux",
        feature = "onion",
        any(
            feature = "onion-terminal-client",
            feature = "onion-operator-command-client"
        )
    ))]
    pub(crate) fn require_managed(&self) -> Result<(), String> {
        if self.rollover_role.is_none() {
            return Err("The managed Onion selection changed.".into());
        }
        self.verify().map_err(|error| error.to_string())
    }

    #[cfg(all(
        target_os = "linux",
        feature = "onion",
        any(
            feature = "onion-terminal-client",
            feature = "onion-operator-command-client",
            feature = "onion-fleet"
        )
    ))]
    pub(crate) async fn managed_owner(
        &self,
    ) -> Result<Option<Arc<harw_session_remote::rollover::MountedRollover>>, String> {
        self.verify_caller()
            .await
            .map_err(|error| error.to_string())?;
        self.verify().map_err(|error| error.to_string())?;
        self.rollover()
            .await
            .map(|owner| owner.cloned())
            .map_err(|error| error.to_string())
    }

    fn journal(&self) -> Result<receipts::Journal, PortError> {
        receipts::Journal::open(&self.enrollment.profile_dir)
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    async fn rollover(
        &self,
    ) -> Result<Option<&Arc<harw_session_remote::rollover::MountedRollover>>, PortError> {
        self.mount_rollover(rollover::Mount::Configured).await
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    async fn mount_rollover(
        &self,
        mode: rollover::Mount,
    ) -> Result<Option<&Arc<harw_session_remote::rollover::MountedRollover>>, PortError> {
        let Some(role) = self.rollover_role.as_ref() else {
            return Ok(None);
        };
        let owner = self
            .rollover
            .get_or_try_init(|| async {
                self.verify()?;
                let connector = self.enrollment.onion().await?;
                role.mount(self, connector, mode).map_err(rollover_failure)
            })
            .await?;
        Ok(Some(owner))
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(super) async fn rollover_preflight(
        &self,
    ) -> Result<harw_session_remote::rollover::RolloverStatus, PortError> {
        self.verify_caller().await?;
        self.verify()?;
        let owner = self
            .mount_rollover(rollover::Mount::Preflight)
            .await?
            .ok_or_else(|| {
                PortError::Denied(
                    "this exact target has no explicitly managed Onion enrollment".into(),
                )
            })?;
        let status = owner
            .preflight(&ConnectCancellation::new())
            .await
            .map_err(rollover_failure)?;
        self.verify_caller().await?;
        Ok(status)
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(super) async fn rollover_recover(
        &self,
        path: &Path,
    ) -> Result<harw_session_remote::rollover::RolloverStatus, PortError> {
        use harw_fsutil::{OpenMode, open_nofollow};
        use harw_session_remote::rollover::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};
        use std::io::Read as _;

        self.verify_caller().await?;
        let file = open_nofollow(path, OpenMode::read_only())
            .map_err(|_| PortError::Denied("The signed recovery bundle is unavailable".into()))?;
        if !file
            .metadata()
            .map_err(|error| PortError::Denied(error.to_string()))?
            .is_file()
        {
            return Err(PortError::Denied(
                "The signed recovery bundle must be a regular file".into(),
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECOVERY_BUNDLE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| PortError::Denied(error.to_string()))?;
        let bundle = RecoveryBundle::from_json(&bytes)
            .map_err(|error| PortError::Denied(error.to_string()))?;
        let owner = self
            .mount_rollover(rollover::Mount::Recovery)
            .await?
            .ok_or_else(|| {
                PortError::Denied(
                    "this exact target has no explicitly managed Onion enrollment".into(),
                )
            })?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        let status = owner
            .recover_from_chain(bundle.transitions(), deadline, &ConnectCancellation::new())
            .await
            .map_err(rollover_failure)?;
        self.verify_caller().await?;
        Ok(status)
    }

    /// Fetch this device's signed history once from its pinned recovery
    /// service. The import checks it exactly like a local bundle.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(super) async fn rollover_fetch(
        &self,
    ) -> Result<harw_session_remote::rollover::RolloverStatus, PortError> {
        use harw_session_remote::rollover::RolloverError;

        const BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

        self.verify_caller().await?;
        self.verify()?;
        let endpoint = rollover::recovery_endpoint(&self.enrollment.profile_dir, &self.alias)
            .map_err(PortError::Denied)?
            .ok_or_else(|| {
                PortError::Denied("this managed Onion target has no pinned recovery service".into())
            })?;
        let owner = self
            .mount_rollover(rollover::Mount::Recovery)
            .await?
            .ok_or_else(|| {
                PortError::Denied(
                    "this exact target has no explicitly managed Onion enrollment".into(),
                )
            })?;
        let connector = self.enrollment.onion().await?;
        let cancellation = ConnectCancellation::new();
        let bundle = owner
            .fetch_recovery(
                connector,
                &self.enrollment.local,
                &endpoint,
                tokio::time::Instant::now() + BUDGET,
                &cancellation,
            )
            .await
            .map_err(|error| match error {
                RolloverError::Unsupported => {
                    PortError::Denied("the recovery service has no history for this device".into())
                }
                RolloverError::Probe => {
                    PortError::Denied("the recovery service gave no valid answer".into())
                }
                error => rollover_failure(error),
            })?;
        // Nothing may be applied for an enrollment withdrawn during the fetch.
        self.verify_caller().await?;
        self.verify()?;
        let status = owner
            .recover_from_chain(
                bundle.transitions(),
                tokio::time::Instant::now() + BUDGET,
                &cancellation,
            )
            .await
            .map_err(rollover_failure)?;
        self.verify_caller().await?;
        Ok(status)
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(super) async fn connect_managed_line_visit(
        &self,
        options: ConnectOptions,
        previous: Option<u64>,
    ) -> Result<Option<(RemotePort, u64)>, PortError> {
        self.verify_caller().await?;
        self.verify()?;
        let owner = self.rollover().await?.ok_or_else(|| {
            PortError::Denied("this exact target has no explicitly managed Onion enrollment".into())
        })?;
        let cancellation = ConnectCancellation::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        owner
            .synchronize_channel_before(deadline, &cancellation)
            .await
            .map_err(rollover_failure)?;
        let generation = owner
            .status()
            .await
            .map_err(rollover_failure)?
            .active_generation;
        if previous.is_some_and(|previous| generation.get() <= previous) {
            return Ok(None);
        }
        let connection = owner
            .acquire_channel(
                harw_protocol::channel::ClientChannel::Session,
                b"cli-line-session",
                options,
                deadline,
                &cancellation,
            )
            .await
            .map_err(rollover_failure)?;
        let checked = async {
            self.verify_caller().await?;
            self.verify()?;
            let current = owner
                .status()
                .await
                .map_err(rollover_failure)?
                .active_generation;
            let hello = connection.hello_ack();
            if generation != current
                || connection.route_retired()
                || connection.authenticated_node() != Some(&self.node)
                || !hello.granted.observe
                || *self.managed_host_epoch.get_or_init(|| hello.host_epoch) != hello.host_epoch
            {
                return Err(PortError::Revoked);
            }
            Ok(())
        }
        .await;
        if let Err(error) = checked {
            connection.abort_transport();
            return Err(error);
        }
        Ok(Some((
            RemotePort::from_rollover_session(connection, owner.clone()),
            generation.get(),
        )))
    }

    pub(super) async fn connect_port(
        &self,
        options: ConnectOptions,
    ) -> Result<RemotePort, PortError> {
        self.verify_caller().await?;
        self.verify()?;
        let cancellation = ConnectCancellation::new();
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(owner) = self.rollover().await? {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
            owner
                .synchronize_channel_before(deadline, &cancellation)
                .await
                .map_err(rollover_failure)?;
            self.verify()?;
            let connection = owner
                .acquire_channel(
                    harw_protocol::channel::ClientChannel::Session,
                    b"cli-hosted-session",
                    options,
                    deadline,
                    &cancellation,
                )
                .await
                .map_err(rollover_failure)?;
            if let Err(error) = self.verify_caller().await {
                connection.abort_transport();
                return Err(error);
            }
            if connection.route_retired() || connection.authenticated_node() != Some(&self.node) {
                connection.abort_transport();
                return Err(PortError::Revoked);
            }
            return Ok(RemotePort::from_rollover_session(connection, owner.clone()));
        }
        let connection = match &self.route {
            Route::Direct(endpoint) => {
                let addr = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    tokio::net::lookup_host(endpoint),
                )
                .await
                .map_err(|_| PortError::Transport("selected endpoint lookup timed out".into()))?
                .map_err(|_| PortError::Transport("selected endpoint lookup failed".into()))?
                .next()
                .ok_or_else(|| PortError::Transport("selected endpoint has no address".into()))?;
                connect_pinned_direct(
                    NodeEndpoint {
                        addr,
                        expected_node: self.node.clone(),
                    },
                    &self.enrollment.local,
                    self.enrollment.verifier.as_ref(),
                    options,
                    &cancellation,
                )
                .await
            }
            #[cfg(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                feature = "onion-dod-client",
                feature = "onion-files-client",
                all(unix, feature = "onion-operator-command-client")
            ))]
            Route::Onion(locator) => {
                self.enrollment
                    .onion()
                    .await?
                    .connect_pinned(locator, &self.node, options, &cancellation)
                    .await
            }
        }
        .map_err(connect_failure)?;
        self.verify()?;
        if connection.authenticated_node() != Some(&self.node) {
            return Err(PortError::Revoked);
        }
        Ok(RemotePort::new(connection))
    }

    /// One connection of the fullscreen client on the pinned path.
    async fn connect_hosted(&self) -> Result<RemotePort, PortError> {
        let mut options = ConnectOptions::new("harw attach (fullscreen)");
        options.requested_caps = Some(ClientCaps::ALL);
        options.features = harw_tui::hosted::chat_features();
        let port = self.connect_port(options).await?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if self.rollover_role.is_some() {
            let hello = port.connection().hello_ack();
            if !hello.granted.observe
                || port.connection().route_retired()
                || *self.managed_host_epoch.get_or_init(|| hello.host_epoch) != hello.host_epoch
            {
                port.connection().abort_transport();
                return Err(PortError::Revoked);
            }
        }
        Ok(port)
    }

    /// Open one line attachment. `previous` asks for a newer signed route
    /// after a loss, which only a managed target has. `None` always performs a
    /// fresh acquisition, also when the current connection is due for renewal.
    async fn line_visit(
        &self,
        options: ConnectOptions,
        previous: Option<u64>,
    ) -> Result<Option<AttachSuccessor>, PortError> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if self.rollover_role.is_some() {
            return Ok(self
                .connect_managed_line_visit(options, previous)
                .await?
                .map(|(port, generation)| AttachSuccessor {
                    connection: renewable(port),
                    generation,
                }));
        }
        if previous.is_some() {
            return Ok(None);
        }
        Ok(Some(AttachSuccessor {
            connection: renewable(self.connect_port(options).await?),
            generation: 0,
        }))
    }

    /// Open the first line attachment together with the selector that renews
    /// it on the same pinned path.
    pub(super) async fn open_line(
        self: &Arc<Self>,
        options: ConnectOptions,
    ) -> Result<(Arc<dyn SessionPort>, AttachReconnect), PortError> {
        let AttachSuccessor {
            connection: HostedConnection { port, renewal },
            generation,
        } = self
            .line_visit(options.clone(), None)
            .await?
            .ok_or_else(|| PortError::Transport("the enrolled connection is unavailable".into()))?;
        let source = Arc::clone(self);
        let reconnect = AttachReconnect::renewable(generation, renewal, move |previous| {
            let source = Arc::clone(&source);
            let options = options.clone();
            Box::pin(async move {
                source
                    .line_visit(options, previous)
                    .await
                    .map_err(AttachError::from)
            })
        });
        Ok((port, reconnect))
    }
}

/// Renewal schedule of the connection behind one opened port.
struct PortRenewal(Arc<RemotePort>);

impl ConnectionRenewal for PortRenewal {
    fn connection(&self) -> usize {
        std::ptr::from_ref(self.0.connection()).addr()
    }

    fn due(&self) -> RenewalWait<'_> {
        Box::pin(self.0.connection().wait_for_renewal())
    }

    fn failed(&self) {
        // The channel manager may have counted this failure already. One more
        // backoff step is harmless; without any, a superseded connection
        // would be due again at once.
        self.0.connection().renewal_failed();
    }
}

fn renewable(port: RemotePort) -> HostedConnection {
    let port = Arc::new(port);
    HostedConnection {
        port: port.clone(),
        renewal: Some(Arc::new(PortRenewal(port))),
    }
}

impl HostedConnector for PinnedSource {
    fn alias(&self) -> &str {
        &self.alias
    }

    fn node(&self) -> &str {
        self.node.as_str()
    }

    fn verify(&self) -> Result<(), PortError> {
        #[cfg(all(
            target_os = "linux",
            any(
                feature = "eop-client",
                feature = "eop-client-gateway",
                feature = "eop-dual-plane"
            )
        ))]
        if !crate::embedded_uia::profiled::current() {
            return Err(PortError::Revoked);
        }
        let record = alias_store()
            .ok()
            .and_then(|store| store.get(&self.alias).ok().flatten())
            .ok_or(PortError::Revoked)?;
        if target_from_record(&record).ok().as_ref() != Some(&self.target) {
            return Err(PortError::Revoked);
        }
        let pins = self.enrollment.current_pins()?;
        if selected_pin(&pins, self.node()).ok() != Some(self.pin.as_str()) {
            return Err(PortError::Revoked);
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        match self.rollover_role.as_ref() {
            Some(role) if role.current(&self.enrollment.profile_dir) => {}
            None if matches!(
                rollover_present(&self.enrollment.profile_dir, &self.alias),
                Ok(false)
            ) => {}
            _ => return Err(PortError::Revoked),
        }
        Ok(())
    }

    fn workers(&self) -> Result<Vec<Arc<dyn HostedConnector>>, PortError> {
        let pins = self.enrollment.current_pins()?;
        let records = alias_store()
            .and_then(|store| store.list().map_err(|error| error.to_string()))
            .map_err(PortError::Denied)?;
        Ok(records
            .iter()
            .filter_map(|record| target_from_record(record).ok())
            .filter(|target| target != &self.target)
            .filter_map(|target| Self::from_target(self.enrollment.clone(), target, &pins).ok())
            .map(|source| Arc::new(source) as Arc<dyn HostedConnector>)
            .collect())
    }

    fn verify_caller(&self) -> PortFuture<'_, ()> {
        Box::pin(async move {
            let enrollment = &self.enrollment;
            let _ = enrollment.current_pins()?;
            let custody = &enrollment.custody;
            let key = custody
                .public_key(&custody.authhub().map_err(|_| PortError::Revoked)?)
                .await
                .map_err(|_| PortError::Revoked)?;
            if key != enrollment.local.identity.public_key {
                return Err(PortError::Revoked);
            }
            Ok(())
        })
    }

    fn begin_mutation(
        &self,
        id: &str,
        operation: &str,
        session: Option<&str>,
    ) -> Result<Box<dyn HostedMutation>, PortError> {
        self.journal()?.begin(receipts::Entry {
            id: id.into(),
            operation: operation.into(),
            session: session.map(str::to_owned),
            alias: self.alias.clone(),
            node: self.node().into(),
            pin: self.fingerprint.clone(),
            caller: Some(self.enrollment.caller.clone()),
        })
    }

    fn receipts(&self) -> Result<Vec<String>, PortError> {
        self.journal()
            .map(|journal| journal.labels(&self.enrollment.caller))
    }

    fn review(&self, id: &str) -> Result<(), PortError> {
        self.verify()?;
        self.journal()?
            .review(id, self.node(), &self.fingerprint, &self.enrollment.caller)
    }

    #[cfg(feature = "onion-dod-client")]
    fn dod(
        self: Arc<Self>,
    ) -> harw_tui::hosted::DodFuture<'static, Arc<dyn harw_tui::hosted::HostedDodSource>> {
        Box::pin(async move { dod::Source::from_pinned(self).await })
    }

    #[cfg(all(unix, feature = "onion-files-client"))]
    fn files(
        self: Arc<Self>,
    ) -> harw_tui::hosted::FilesFuture<'static, Arc<dyn harw_tui::hosted::HostedFilesSource>> {
        Box::pin(async move { files::Source::from_pinned(self).await })
    }

    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    fn fleet(
        self: Arc<Self>,
    ) -> harw_tui::hosted::FleetFuture<'static, Arc<dyn harw_tui::hosted::HostedFleetSource>> {
        Box::pin(async move { fleet::Source::from_pinned(self).await })
    }

    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
        Box::pin(async move { Ok(Arc::new(self.connect_hosted().await?) as Arc<dyn SessionPort>) })
    }

    fn connect_renewable(&self) -> PortFuture<'_, HostedConnection> {
        Box::pin(async move { Ok(renewable(self.connect_hosted().await?)) })
    }
}

fn connect_failure(error: ConnectFailure) -> PortError {
    if error.is_retryable() {
        PortError::Transport(error.to_string())
    } else {
        PortError::Denied(error.to_string())
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn rollover_failure(error: harw_session_remote::rollover::RolloverError) -> PortError {
    match error {
        harw_session_remote::rollover::RolloverError::Connect(error) => connect_failure(error),
        error => PortError::Denied(error.to_string()),
    }
}

fn selected_pin<'a>(pins: &'a str, node: &str) -> Result<&'a str, String> {
    let mut matching = pins
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('|'))
        .filter(|(candidate, _)| candidate.trim() == node)
        .map(|(_, key)| key.trim());
    let pin = matching
        .next()
        .ok_or_else(|| "The selected node has no enrolled peer pin".to_owned())?;
    if matching.next().is_some() {
        return Err("The selected node has more than one enrolled peer pin".into());
    }
    Ok(pin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_redial_requires_one_exact_pin_for_the_selected_node() {
        assert_eq!(
            selected_pin("# comment\nother|different\n node | exact ", "node").ok(),
            Some("exact")
        );
        assert!(selected_pin("node|first\nnode|second", "node").is_err());
        assert!(selected_pin("node|same\n node |same", "node").is_err());
        assert!(selected_pin("other|key", "node").is_err());
    }
}
