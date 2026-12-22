//! Explicit operator-only composition for the isolated read-only status route.

use std::fs::{File, Metadata};
use std::io::Read as _;
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::onion_rollover::internal::{AgentProbeRun, AgentProbeTrial, ProbePolicy};
use harw_config::infrastructure_toml::InfrastructureSection;
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_infra_client::KeyRef;
use harw_node_listener::{StreamIntake, internal_probe::InternalProbeIntake};
use harw_node_transport::{AuthHubNodeSigner, NodeIdentity};
use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{
    AcceptLimits, IsolatedOnionPair, IsolatedOnionPlan, IsolatedOnionSpec, OnionLocator,
    OnionPlane, OnionServerConfig, OnionServiceId, PublisherBudget,
};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};

use super::{HubSign, ONION_HANDSHAKE_TIMEOUT, project_onion_locator};

#[cfg(feature = "onion-child-info-broker")]
#[path = "session_listener_internal_probe/child_info_broker.rs"]
mod child_info_broker;
#[path = "session_listener_internal_probe/child_info_local.rs"]
mod child_info_local;
pub(crate) use child_info_local::recipient_journal;
#[path = "session_listener_internal_probe/child_info_recipient.rs"]
mod child_info_recipient;
#[path = "session_listener_internal_probe/peer_work.rs"]
mod peer_work;
pub(crate) use peer_work::{
    Pins as MemoryPins, Route as MemoryRoute, memory_source_pins, open_memory_route,
    open_peer_route, peer_accept,
};

const MAX_CONFIG: u64 = 320 * 1024;
const MAX_PEERS: usize = 64;
const CLIENT_LIMIT: usize = 40;
const INTERNAL_LIMIT: usize = 24;
const PAIR_LIMIT: usize = 64;
const INTERNAL_NICKNAME: &str = "harw-agent-internal";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    service_id: String,
    node: NodeId,
    directory: PathBuf,
    locator: String,
    locator_generation: u64,
    peers: Vec<Peer>,
    #[serde(default)]
    peer_work: Option<peer_work::Settings>,
    #[serde(default)]
    memory: Option<peer_work::Settings>,
    #[serde(default)]
    rollover_probe_policy: Option<ProbePolicy>,
    #[serde(default)]
    capacity: Capacity,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capacity {
    client: Option<LaneCapacity>,
    internal: Option<LaneCapacity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneCapacity {
    circuits: usize,
    streams: usize,
    streams_per_circuit: u32,
}

fn validate_extra_capacity(
    client: AcceptLimits,
    internal: AcceptLimits,
    client_candidate: bool,
    internal_candidate: bool,
    additional: bool,
) -> Result<(), String> {
    // Client and Internal candidates already serialize their physical
    // launches via wait_candidate_turn. A permanent third service, however,
    // would leave neither of them a slot.
    if additional && (client_candidate || internal_candidate) {
        return Err(
            "a configured Onion rollover needs the publisher slot reserved for Fleet or workspace"
                .into(),
        );
    }
    let remaining = crate::onion_internal::MANAGED_CLIENT_LIMIT;
    if additional
        && (client.max_circuits.saturating_add(internal.max_circuits) > remaining
            || client.max_streams.saturating_add(internal.max_streams) > remaining)
    {
        return Err("reserve 24 circuits and 24 streams for Fleet or workspace in the Onion pair capacity settings".into());
    }
    Ok(())
}

impl Capacity {
    fn resolve(self) -> Result<(AcceptLimits, AcceptLimits), String> {
        let client = LaneCapacity::resolve(self.client, CLIENT_LIMIT)?;
        let internal = LaneCapacity::resolve(self.internal, INTERNAL_LIMIT)?;
        // Each value is already bounded, so neither sum can overflow.
        if client.max_circuits + internal.max_circuits > PAIR_LIMIT
            || client.max_streams + internal.max_streams > PAIR_LIMIT
        {
            return Err("isolated Onion pair exceeds the shared capacity ceiling".into());
        }
        Ok((client, internal))
    }
}

impl LaneCapacity {
    fn resolve(value: Option<Self>, default_capacity: usize) -> Result<AcceptLimits, String> {
        let defaults = AcceptLimits::default();
        let value = value.unwrap_or(Self {
            circuits: default_capacity,
            streams: default_capacity,
            streams_per_circuit: defaults.max_streams_per_circuit,
        });
        if !(1..=PAIR_LIMIT).contains(&value.circuits)
            || !(1..=PAIR_LIMIT).contains(&value.streams)
            || !usize::try_from(value.streams_per_circuit)
                .is_ok_and(|per_circuit| (1..=value.streams).contains(&per_circuit))
        {
            return Err("invalid isolated Onion lane capacity".into());
        }
        Ok(AcceptLimits {
            max_circuits: value.circuits,
            max_streams: value.streams,
            max_streams_per_circuit: value.streams_per_circuit,
            ..defaults
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    node: NodeId,
    public_key_hex: String,
}

/// Reuse the installed private settings and the ordered registry commitment
/// without mounting handlers or starting a publisher during key recovery.
pub(crate) fn managed_backup_probe(
    bytes: &[u8],
    scope: &harw_protocol::onion_rollover::RouteScope,
) -> Option<(
    PathBuf,
    harw_protocol::onion_rollover::RouteVersion,
    &'static str,
)> {
    let settings: Settings = toml::from_str(std::str::from_utf8(bytes).ok()?).ok()?;
    let registry =
        harw_protocol::onion_rollover::digest(&serde_json::to_vec(&settings.peers).ok()?);
    let policy = settings.rollover_probe_policy?;
    if settings.node.as_str() != scope.node
        || settings.service_id != scope.service
        || settings.locator_generation != LocatorGeneration::FIRST.get()
        || !(1..=MAX_PEERS).contains(&settings.peers.len())
        || !policy.matches_scope(scope, registry)
    {
        return None;
    }
    let mut matched = false;
    let mut seen = std::collections::HashSet::new();
    for peer in settings.peers {
        let public = super::decode_hex(&peer.public_key_hex)?;
        let pin = harw_node_transport::node_key_fingerprint(&public)?;
        if !seen.insert(peer.node.clone()) || peer.node == settings.node {
            return None;
        }
        if peer.node.as_str() == scope.recipient_node {
            matched = pin == scope.recipient_fingerprint;
        }
    }
    matched.then_some((
        settings.directory,
        harw_protocol::onion_rollover::RouteVersion {
            generation: settings.locator_generation,
            locator: settings.locator,
        },
        INTERNAL_NICKNAME,
    ))
}

struct ConfigPin {
    path: PathBuf,
    file: File,
    revision: FileRevision,
    retired: std::sync::atomic::AtomicBool,
}

impl ConfigPin {
    fn open(path: &Path) -> Result<Self, String> {
        let file = open_config(path)?;
        let revision = file_revision(
            &file
                .metadata()
                .map_err(|_| "internal probe settings unavailable")?,
        );
        Ok(Self {
            path: path.to_owned(),
            file,
            revision,
            retired: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn current(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        if !self.same_revision() {
            self.retired.store(true, Ordering::Release);
            return false;
        }
        !self.retired.load(Ordering::Acquire)
    }

    fn same_revision(&self) -> bool {
        #[cfg(all(
            target_os = "linux",
            any(feature = "eop-client-gateway", feature = "eop-dual-plane")
        ))]
        if !crate::embedded_uia::profiled::current() {
            return false;
        }
        let Ok(current) = open_config(&self.path).and_then(|file| {
            file.metadata()
                .map_err(|_| "internal probe settings unavailable".to_owned())
        }) else {
            return false;
        };
        // Compare against the immutable startup revision, not another live
        // metadata read of the same inode, which would miss in-place edits.
        file_revision(&current) == self.revision
            && self
                .file
                .metadata()
                .is_ok_and(|meta| file_revision(&meta) == self.revision)
    }
}

type FileRevision = (u64, u64, u64, i64, i64, i64, i64);

fn file_revision(m: &Metadata) -> FileRevision {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

fn open_config(path: &Path) -> Result<File, String> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| "internal probe config must be absolute")?;
    let root =
        open_dir_nofollow(Path::new("/")).map_err(|_| "internal probe settings unavailable")?;
    let file = open_beneath(root.as_fd(), relative, OpenMode::read_only())
        .map_err(|_| "internal probe settings unavailable")?;
    ensure_private_regular(&file).map_err(|_| "internal probe config must be owner-only")?;
    let meta = file
        .metadata()
        .map_err(|_| "internal probe settings unavailable")?;
    if meta.nlink() != 1 || meta.len() > MAX_CONFIG {
        return Err("internal probe config shape refused".into());
    }
    Ok(file)
}

fn owned_directory(path: &Path) -> Result<(), String> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| "internal probe directory must be absolute")?;
    let root =
        open_dir_nofollow(Path::new("/")).map_err(|_| "internal probe directory unavailable")?;
    let dir = open_beneath(root.as_fd(), relative, OpenMode::read_only())
        .map_err(|_| "internal probe directory unavailable")?;
    ensure_owned_directory(&dir).map_err(|_| "internal probe directory owner refused")?;
    let meta = dir
        .metadata()
        .map_err(|_| "internal probe directory unavailable")?;
    if meta.mode() & 0o077 != 0 {
        return Err("internal probe directory must be private".into());
    }
    Ok(())
}

fn private_publisher_paths(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let state = dir.join("state");
    let cache = dir.join("cache");
    for path in [dir, state.as_path(), cache.as_path()] {
        owned_directory(path)?;
    }
    Ok((state, cache))
}

pub(super) struct Prepared {
    spec: IsolatedOnionSpec,
    intake: InternalProbeIntake,
    peer_work_device: Option<harw_types::DeviceId>,
    memory_device: Option<harw_types::DeviceId>,
    settings_pin: Arc<ConfigPin>,
    #[cfg(feature = "onion-child-info-broker")]
    child_info_identity: harw_node_transport::LocalNode,
    client_limits: AcceptLimits,
    trial: Option<AgentProbeTrial>,
}

impl Prepared {
    pub(super) fn register_live_attempts(
        &self,
        directory: PathBuf,
        host: harw_session_host::SessionHost,
        core: Arc<harw_session_driver::HarwCoreRuntime>,
    ) -> Result<Box<dyn std::any::Any + Send + Sync>, String> {
        let task = child_info_local::live::start(
            directory,
            self.intake.clone(),
            self.settings_pin.clone(),
            host,
            core,
        )?;
        Ok(Box::new(task))
    }

    pub(super) fn mount_owner_services(
        &mut self,
        home: &Path,
        remote: &Path,
        host: harw_session_host::SessionHost,
        private_writer: bool,
    ) -> Result<(), String> {
        if let Some(device) = self.memory_device.take() {
            if private_writer {
                return Err("Personal memory sharing requires the ordinary coordinator.".into());
            }
            let handler =
                crate::personal_uia_memory::MemorySource::new(home, remote, device, host.clone());
            self.intake = self.intake.clone().with_memory(Arc::new(handler));
        }
        if let Some(device) = self.peer_work_device.take() {
            if private_writer {
                return Err("Personal peer review requires the ordinary coordinator.".into());
            }
            let handler = crate::personal_uia_team::peer::Receiver::new(home, remote, device, host);
            self.intake = self.intake.clone().with_peer_work(Arc::new(handler));
        }
        Ok(())
    }

    #[cfg(feature = "onion-child-info-broker")]
    pub(super) async fn mount_broker(self, path: PathBuf) -> Result<Self, String> {
        let prepared = tokio::task::spawn_blocking(move || child_info_broker::mount(self, &path))
            .await
            .map_err(|_| "ChildInfo broker registration interrupted".to_owned())??;
        prepared.intake.start_child_info_broker_retention();
        Ok(prepared)
    }

    pub(super) async fn register_child_info(
        &self,
        path: PathBuf,
        host: harw_session_host::SessionHost,
        core: Arc<harw_session_driver::HarwCoreRuntime>,
    ) -> Result<child_info_local::Registration, String> {
        let intake = self.intake.clone();
        let settings_pin = Arc::clone(&self.settings_pin);
        let prepared = tokio::task::spawn_blocking(move || {
            child_info_local::prepare(&path, &intake, settings_pin, host, core)
        })
        .await
        .map_err(|_| "ChildInfo grant registration interrupted".to_owned())??;
        match prepared {
            child_info_local::PreparedRegistration::Direct(registration) => {
                Ok(child_info_local::Registration::direct(registration))
            }
            #[cfg(feature = "onion-child-info-broker")]
            child_info_local::PreparedRegistration::Broker(prepared) => {
                let task = prepared.start(self.child_info_identity.clone()).await?;
                Ok(child_info_local::Registration::broker(task))
            }
        }
    }
}

async fn read_settings(path: PathBuf) -> Result<(ConfigPin, Settings), String> {
    tokio::task::spawn_blocking(move || {
        let pin = ConfigPin::open(&path)?;
        let mut raw = Vec::new();
        (&pin.file)
            .take(MAX_CONFIG + 1)
            .read_to_end(&mut raw)
            .map_err(|_| "internal probe config unavailable")?;
        if raw.len() as u64 > MAX_CONFIG || !pin.current() {
            return Err("internal probe config changed while reading".into());
        }
        let settings: Settings =
            toml::from_str(std::str::from_utf8(&raw).map_err(|_| "invalid internal probe config")?)
                .map_err(|_| "invalid internal probe config")?;
        Ok::<_, String>((pin, settings))
    })
    .await
    .map_err(|_| "internal probe settings read interrupted".to_owned())?
}

pub(super) async fn prepare(
    path: &Path,
    infrastructure: &InfrastructureSection,
    client: &NodeIdentity,
) -> Result<Prepared, String> {
    let (pin, settings) = read_settings(path.to_owned()).await?;
    let peer_work_device = peer_work::recipient(&settings)?;
    let memory_device = peer_work::memory_recipient(&settings)?;
    if settings.peers.is_empty() || settings.peers.len() > MAX_PEERS {
        return Err("internal probe peer list out of bounds".into());
    }
    let peer_policy = serde_json::to_vec(&settings.peers)
        .map_err(|_| "internal peer policy cannot be encoded")?;
    let peer_registry = harw_protocol::onion_rollover::digest(&peer_policy);
    let (client_limits, internal_limits) = settings.capacity.resolve()?;
    let service = OnionServiceId::new(settings.service_id).map_err(|e| e.to_string())?;
    let generation =
        LocatorGeneration::new(settings.locator_generation).map_err(|e| e.to_string())?;
    let locator = settings
        .locator
        .parse::<OnionLocator>()
        .map_err(|_| "invalid internal locator pin")?;
    let directory = settings.directory.clone();
    let (state, cache) = tokio::task::spawn_blocking(move || private_publisher_paths(&directory))
        .await
        .map_err(|_| "internal probe directory validation interrupted".to_owned())??;
    let mut publisher = OnionServerConfig::new(state, cache);
    publisher.nickname = INTERNAL_NICKNAME.into();
    publisher.virtual_port = locator.port();
    publisher.expected_locator = Some(locator.clone());
    publisher.limits = internal_limits;
    let enrolled = settings
        .peers
        .iter()
        .map(|peer| peer.node.clone())
        .collect::<Vec<_>>();
    let pins = settings
        .peers
        .into_iter()
        .map(|peer| {
            if peer.public_key_hex.len() != 2 * harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN {
                return Err("invalid internal pinned peer key");
            }
            let key = data_encoding::HEXLOWER_PERMISSIVE
                .decode(peer.public_key_hex.as_bytes())
                .map_err(|_| "invalid internal pinned peer key")?;
            Ok((peer.node, key))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let hub = crate::secret_store::authhub_client(infrastructure)?;
    let ns = AuthHubNodeSigner::service_key_namespace();
    let key =
        KeyRef::latest(ns, settings.node.as_str()).map_err(|_| "invalid internal key reference")?;
    let public_key = hub
        .public_key(&key)
        .await
        .map_err(|_| "internal service key unavailable")?
        .into_vec();
    let identity = NodeIdentity {
        key_ref: format!("{ns}/{}", settings.node.as_str()),
        node_id: settings.node,
        public_key,
    };
    let hub = Arc::new(HubSign(hub));
    #[cfg(feature = "onion-child-info-broker")]
    let child_info_identity = {
        let signer = AuthHubNodeSigner::for_service(hub.clone(), &identity.node_id)
            .and_then(|signer| signer.with_self_check(identity.public_key.clone()))
            .map_err(|_| "ChildInfo recipient transport signer unavailable")?;
        harw_node_transport::LocalNode::new(identity.clone(), Arc::new(signer))
    };
    let client = client.clone();
    let trial_spec = harw_onion::OnionServiceSpec {
        id: service.clone(),
        plane: OnionPlane::Internal,
        locator_generation: generation,
        config: publisher.clone(),
    };
    let settings_pin = Arc::new(pin);
    let probe_pin = Arc::clone(&settings_pin);
    let (intake, trial) = tokio::task::spawn_blocking(move || {
        let intake = InternalProbeIntake::new(
            trial_spec.id.clone(),
            LocatorVersion::new(generation, locator),
            identity,
            hub,
            &client,
            pins,
            move |_, _| probe_pin.current() && crate::embedded_uia::gateway_mounted(),
        )
        .map_err(|e| e.to_string())?;
        let trial = AgentProbeTrial::load(
            settings.rollover_probe_policy.as_ref(),
            peer_registry,
            &intake,
            &trial_spec,
            &settings.directory,
        )?;
        if trial.is_some()
            && let Some(policy) = &settings.rollover_probe_policy
        {
            let optional = enrolled
                .iter()
                .filter(|node| !policy.requires(node))
                .count();
            if optional != 0 {
                tracing::warn!(
                    optional,
                    "enrolled Agent peers outside the rollover policy get no offer and lose the old address at the cutover"
                );
            }
        }
        Ok::<_, String>((intake, trial))
    })
    .await
    .map_err(|_| "internal probe rollover setup interrupted".to_owned())??;
    Ok(Prepared {
        spec: IsolatedOnionSpec {
            id: service,
            locator_generation: generation,
            publisher,
        },
        intake,
        peer_work_device,
        memory_device,
        settings_pin,
        #[cfg(feature = "onion-child-info-broker")]
        child_info_identity,
        client_limits,
        trial,
    })
}

pub(super) async fn launch_pair(
    pin: &crate::onion_identity::client::Prepared,
    intake: StreamIntake,
    probe: Prepared,
) -> Result<IsolatedOnionPair, String> {
    // The existing client must already have an independently pinned identity.
    // Opting in cannot provision a replacement or silently fall back.
    let mut client = pin.config.clone();
    let locator = client
        .expected_locator
        .clone()
        .ok_or("missing verified Client identity")?;
    client.limits = probe.client_limits;
    let client = IsolatedOnionSpec {
        id: OnionServiceId::new("harw-session").map_err(|e| e.to_string())?,
        locator_generation: pin.generation,
        publisher: client,
    };
    let pair = IsolatedOnionPlan::prepare(
        client,
        probe.spec,
        PublisherBudget {
            circuits: PAIR_LIMIT,
            streams: PAIR_LIMIT,
        },
    )
    .map_err(|e| e.to_string())?;
    let pair = pair
        .launch(
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await;
                }
            },
            move |stream| {
                let probe = probe.intake.clone();
                async move {
                    let _ = probe.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await;
                }
            },
        )
        .await
        .map_err(|_| "isolated Onion pair did not start".to_owned())?;
    project_onion_locator(Some(&locator));
    Ok(pair)
}

/// Pair selected through the scoped publisher inventory. The role wrappers
/// keep their independent protocol owners until both publishers are joined.
pub(crate) struct ManagedProbePair {
    client: PairedClient,
    internal: PairedInternal,
}

enum PairedClient {
    Managed(crate::onion_rollover::RunningRollover),
    Legacy(harw_onion::OnionSupervisor),
}

enum PairedInternal {
    Managed(AgentProbeRun),
    Probe(harw_onion::OnionSupervisor),
}

impl PairedInternal {
    fn initial_status(&self) -> super::OnionPublicationStatus {
        match self {
            Self::Managed(owner) => owner.initial_status(),
            Self::Probe(owner) => owner.status(),
        }
    }

    async fn stop_and_join(self) {
        match self {
            Self::Managed(owner) => owner.stop_and_join().await,
            Self::Probe(owner) => owner.stop_and_join().await,
        }
    }
}

impl ManagedProbePair {
    pub(crate) fn initial_statuses(
        &self,
    ) -> (super::OnionPublicationStatus, super::OnionPublicationStatus) {
        let client = match &self.client {
            PairedClient::Managed(rollover) => rollover.initial_status(),
            PairedClient::Legacy(publisher) => publisher.status(),
        };
        (client, self.internal.initial_status())
    }

    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    pub(crate) fn embedded_publications(
        &self,
    ) -> (
        crate::session_serve_remote::EmbeddedPublication,
        crate::session_serve_remote::EmbeddedPublication,
    ) {
        let fixed = |status| crate::session_serve_remote::EmbeddedPublication {
            status,
            managed: None,
        };
        let client = match &self.client {
            PairedClient::Managed(owner) => owner.embedded_publication(),
            PairedClient::Legacy(owner) => fixed(owner.status()),
        };
        let internal = match &self.internal {
            PairedInternal::Managed(owner) => owner.embedded_publication(),
            PairedInternal::Probe(owner) => fixed(owner.status()),
        };
        (client, internal)
    }

    #[cfg(feature = "onion-fleet")]
    pub(crate) fn fleet_binding(
        &self,
    ) -> Option<(OnionLocator, harw_session_host::FleetTurnCurrent, bool)> {
        match &self.client {
            PairedClient::Managed(rollover) => {
                let (logical, current) = rollover.fleet_binding();
                Some((logical, current, true))
            }
            PairedClient::Legacy(publisher) => {
                use harw_onion::OnionPublisherStatus;
                let status = publisher.status();
                let locator = match &*status.borrow() {
                    OnionPublisherStatus::Published(publication) if publication.is_live() => {
                        publication.locator().clone()
                    }
                    _ => return None,
                };
                let expected = locator.clone();
                let current = Arc::new(move || {
                    matches!(&*status.borrow(),
                        OnionPublisherStatus::Published(publication)
                            if publication.is_live() && publication.locator() == &expected
                    )
                });
                Some((locator, current, false))
            }
        }
    }

    pub(crate) async fn stop_and_join(self) {
        let Self { client, internal } = self;
        let stop_client = async move {
            match client {
                PairedClient::Managed(owner) => owner.stop_and_join().await,
                PairedClient::Legacy(owner) => owner.stop_and_join().await,
            }
        };
        tokio::join!(stop_client, internal.stop_and_join());
    }
}

impl Prepared {
    pub(super) fn check_inventory(
        &self,
        client_candidate: bool,
        additional: bool,
    ) -> Result<(), String> {
        validate_extra_capacity(
            self.client_limits,
            self.spec.publisher.limits,
            client_candidate,
            self.trial
                .as_ref()
                .is_some_and(AgentProbeTrial::has_candidate),
            additional,
        )
    }

    pub(super) fn has_trial(&self) -> bool {
        self.trial.is_some()
    }

    fn scoped_spec(&mut self) -> Result<harw_onion::OnionServiceSpec, String> {
        let mut spec = harw_onion::OnionServiceSpec {
            id: self.spec.id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: self.spec.locator_generation,
            config: self.spec.publisher.clone(),
        };
        if let Some(trial) = &mut self.trial {
            let limits = if trial.has_candidate() {
                split_capacity(spec.config.limits, "Internal")?
            } else {
                spec.config.limits
            };
            trial.set_limits(limits);
            spec = trial.primary_spec(&spec)?;
            spec.config.limits = limits;
        }
        Ok(spec)
    }

    fn launch_scoped(
        self,
        manager: &harw_onion::OnionServiceManager,
        internal: harw_onion::OnionServiceSpec,
        gate: super::InitialOnionDispatch,
    ) -> Result<PairedInternal, String> {
        if let Some(trial) = self.trial {
            return Ok(PairedInternal::Managed(trial.launch(
                manager.clone(),
                internal,
                self.intake,
                (),
                gate,
            )?));
        }
        let publisher = manager
            .start(
                &internal.id,
                |_| {},
                move |stream| {
                    let intake = self.intake.clone();
                    let admitted = gate.is_open();
                    async move {
                        if admitted {
                            let _ = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await;
                        }
                    }
                },
            )
            .map_err(|_| "Internal publisher could not start")?;
        Ok(PairedInternal::Probe(publisher))
    }
}

fn split_capacity(mut limits: AcceptLimits, lane: &str) -> Result<AcceptLimits, String> {
    limits.max_circuits /= 2;
    limits.max_streams /= 2;
    if limits.max_circuits == 0 || limits.max_streams == 0 {
        return Err(format!(
            "{lane} capacity cannot accommodate two rollover publishers"
        ));
    }
    let streams =
        u32::try_from(limits.max_streams).map_err(|_| "publisher capacity exceeds its limit")?;
    limits.max_streams_per_circuit = limits.max_streams_per_circuit.min(streams);
    Ok(limits)
}

fn paired_inventory(
    client: harw_onion::OnionServiceSpec,
    internal: harw_onion::OnionServiceSpec,
) -> Result<harw_onion::OnionServiceManager, String> {
    harw_onion::OnionServiceManager::new(
        harw_onion::OnionAggregateLimits {
            circuits: PAIR_LIMIT,
            streams: PAIR_LIMIT,
        },
        [client, internal],
    )
    .map_err(|_| "Client and Internal publication inventory is invalid".into())
}

pub(super) async fn launch_managed_pair(
    mut controller: crate::onion_rollover::ConfiguredRollover,
    intake: StreamIntake,
    mut probe: Prepared,
    remote_dir: &Path,
    startup: super::InitialOnionDispatch,
) -> Result<ManagedProbePair, String> {
    use super::{
        ONION_STARTUP_TIMEOUT, start_client_with_initial_peer, wait_for_initial_onion_pair,
    };

    let limits = if controller.has_candidate_proposal()? {
        split_capacity(probe.client_limits, "Client")?
    } else {
        probe.client_limits
    };
    controller.set_client_limits(limits);
    let active = controller.active_spec()?;
    let internal = probe.scoped_spec()?;
    let manager = paired_inventory(active.clone(), internal.clone())?;
    let (release, gate) = startup.for_probe_pair();
    let internal = probe.launch_scoped(&manager, internal, gate.clone())?;
    let internal_status = internal.initial_status();
    let deadline = tokio::time::Instant::now() + ONION_STARTUP_TIMEOUT;
    let client = match start_client_with_initial_peer(
        controller.launch(manager, intake, active, remote_dir, gate),
        Some(&internal_status),
        deadline,
    )
    .await
    {
        Ok(client) => client,
        Err(error) => {
            internal.stop_and_join().await;
            return Err(error);
        }
    };
    if let Err(error) =
        wait_for_initial_onion_pair(release, client.initial_status(), internal_status, deadline)
            .await
    {
        tokio::join!(client.stop_and_join(), internal.stop_and_join());
        return Err(error);
    }
    Ok(ManagedProbePair {
        client: PairedClient::Managed(client),
        internal,
    })
}

pub(super) async fn launch_managed_internal_pair(
    pin: &crate::onion_identity::client::Prepared,
    intake: StreamIntake,
    mut probe: Prepared,
    startup: super::InitialOnionDispatch,
) -> Result<ManagedProbePair, String> {
    use super::{ONION_STARTUP_TIMEOUT, wait_for_initial_onion_pair};

    let mut config = pin.config.clone();
    config.limits = probe.client_limits;
    let client = harw_onion::OnionServiceSpec {
        id: OnionServiceId::new(harw_protocol::channel::CLIENT_ONION_SERVICE)
            .map_err(|error| error.to_string())?,
        plane: OnionPlane::Client,
        locator_generation: pin.generation,
        config,
    };
    let internal = probe.scoped_spec()?;
    let manager = paired_inventory(client.clone(), internal.clone())?;
    let (release, gate) = startup.for_probe_pair();
    let internal = probe.launch_scoped(&manager, internal, gate.clone())?;
    let client = match manager.start(
        &client.id,
        |_| {},
        move |stream| {
            let intake = intake.clone();
            let admitted = gate.is_open();
            async move {
                if admitted {
                    let _ = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await;
                }
            }
        },
    ) {
        Ok(client) => client,
        Err(_) => {
            internal.stop_and_join().await;
            return Err("Client publisher could not start".into());
        }
    };
    let deadline = tokio::time::Instant::now() + ONION_STARTUP_TIMEOUT;
    if let Err(error) = wait_for_initial_onion_pair(
        release,
        client.status(),
        internal.initial_status(),
        deadline,
    )
    .await
    {
        tokio::join!(client.stop_and_join(), internal.stop_and_join());
        return Err(error);
    }
    Ok(ManagedProbePair {
        client: PairedClient::Legacy(client),
        internal,
    })
}

#[cfg(test)]
mod inventory_tests {
    use super::*;

    #[test]
    fn observed_internal_withdrawal_stays_retired_after_the_original_path_returns()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("selected");
        let retired = dir.path().join("withdrawn");
        std::fs::create_dir(&original)?;
        let path = original.join("internal.toml");
        std::fs::write(&path, "fixture")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let pin = ConfigPin::open(&path)?;
        assert!(pin.current());
        std::fs::rename(&original, &retired)?;
        assert!(!pin.current());
        std::fs::rename(&retired, &original)?;
        assert!(!pin.current());
        assert!(ConfigPin::open(&path)?.current());
        Ok(())
    }

    #[test]
    fn custom_capacity_accounts_for_a_third_publisher_and_both_physical_limits()
    -> Result<(), String> {
        let (mut client, mut internal) = Capacity::default().resolve()?;
        assert_eq!((client.max_circuits, internal.max_streams), (40, 24));
        assert!(validate_extra_capacity(client, internal, false, false, true).is_err());
        validate_extra_capacity(client, internal, true, false, false)?;
        validate_extra_capacity(client, internal, false, true, false)?;
        validate_extra_capacity(client, internal, true, true, false)?;
        client.max_circuits = 24;
        client.max_streams = 24;
        internal.max_circuits = 16;
        internal.max_streams = 16;
        for mask in 0u8..8 {
            assert_eq!(
                validate_extra_capacity(
                    client,
                    internal,
                    mask & 1 != 0,
                    mask & 2 != 0,
                    mask & 4 != 0
                )
                .is_ok(),
                mask <= 0b100,
            );
        }
        client.max_circuits += 1;
        assert!(validate_extra_capacity(client, internal, false, false, true).is_err());
        client.max_circuits -= 1;
        internal.max_streams += 1;
        assert!(validate_extra_capacity(client, internal, false, false, true).is_err());
        Ok(())
    }
}
