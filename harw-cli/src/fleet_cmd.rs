//! Explicit Linux composition for the provisioned Onion fleet control plane.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::Arc;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use harw_cloud_gateway::fleet::{
    FleetDialer, FleetError, FleetRuntime, FleetTrust, HubBinding, HubJournal, HubStore, Member,
    PeerBinding, Role, SURRENDER_KEY_NAMESPACE, SurrenderSignFuture, SurrenderSigner,
    SurrenderTranscript, SurrenderVerifier, WorkerJournal, WorkerStore, serve_fleet_onion,
};
use harw_cloud_gateway::owner_liveness::ActiveOwnerLifecycle;
use harw_cloud_gateway::owner_netsec::NetsecOwnerLifecycle;
use harw_infra_client::{AuthHubClient, BearerToken, ClientOptions, KeyRef, OwnerEpochClient};
use harw_node_transport::{
    AuthHubNodeSigner, LocalNode, NodeIdentity, OwnerProcessChannelBinding,
    TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator, OnionServer, OnionServerConfig};
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_types::{DeviceId, NodeId, TenantId};
use serde::Deserialize;

use crate::admin::membership::Registry;
use crate::cli::CloudFleetAction;
use crate::owner_hub::{
    fixed_pin, plain_absolute, private_directory, read_exact_peers, read_private,
};
use crate::session_listener::{HubSign, NODE_IDENTITY_NAMESPACE, PEERS_FILE, decode_hex};

const CONFIG_LIMIT: u64 = 256 * 1024;
const MAX_PEERS: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u8,
    profile: String,
    fleet: String,
    journal: PathBuf,
    local: Service,
    genesis_owner_device: Option<String>,
    preparation_owner_device: Option<String>,
    tenant: Option<String>,
    hosted_session_instance: Option<String>,
    #[serde(default)]
    enable_fixed_processes: bool,
    #[cfg(feature = "onion-fleet-compile")]
    compile_registration: Option<PathBuf>,
    predecessor: Option<ExpectedHub>,
    service_peers: Vec<Service>,
    auth_socket: PathBuf,
    auth_peer_uid: u32,
    auth_token_file: Option<PathBuf>,
    netsec_socket: PathBuf,
    netsec_peer_uid: u32,
    service_state: PathBuf,
    service_cache: PathBuf,
    outbound_state: PathBuf,
    outbound_cache: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    role: Role,
    node: String,
    key_blake3: String,
    onion: String,
    surrender_key: Option<SurrenderKey>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SurrenderKey {
    version: NonZeroU32,
    public_key_hex: String,
}

impl Service {
    fn surrender_verifier(&self) -> Result<Option<SurrenderVerifier>, String> {
        match (self.role, &self.surrender_key) {
            (Role::Worker, None) => Ok(None),
            (Role::HubCandidate, Some(key)) => {
                let bytes = decode_hex(&key.public_key_hex)
                    .ok_or("invalid fleet surrender verification key")?;
                SurrenderVerifier::new(key.version, bytes)
                    .map(Some)
                    .map_err(|error| error.to_string())
            }
            _ => Err(
                "every fleet hub role requires one versioned ML-DSA-87 surrender key pin".into(),
            ),
        }
    }

    fn binding(&self) -> Result<PeerBinding, String> {
        let locator: OnionLocator = self
            .onion
            .parse()
            .map_err(|_| "invalid fleet Onion endpoint")?;
        if locator.to_string() != self.onion {
            return Err("non-canonical fleet Onion endpoint".into());
        }
        let node = NodeId::try_from_str(&self.node).map_err(|_| "invalid fleet node identity")?;
        let fingerprint =
            fixed_pin(&self.key_blake3).ok_or("invalid fleet service identity pin")?;
        Ok(PeerBinding {
            node: node.as_str().to_owned(),
            fingerprint,
            onion: self.onion.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedHub {
    node: String,
    generation: u64,
    revision: u64,
}

struct TrustedService {
    role: Role,
    binding: PeerBinding,
    surrender_verifier: Option<SurrenderVerifier>,
}

struct AuthHubSurrender {
    auth: AuthHubClient,
    key: KeyRef,
    version: NonZeroU32,
}

impl SurrenderSigner for AuthHubSurrender {
    fn key_version(&self) -> NonZeroU32 {
        self.version
    }

    fn sign<'a>(&'a self, transcript: &'a SurrenderTranscript) -> SurrenderSignFuture<'a> {
        Box::pin(async move {
            self.auth
                .sign(&self.key, transcript.as_bytes())
                .await
                .map_err(|_| FleetError::Unavailable)
        })
    }
}

struct Trust {
    registry: Registry,
    peers_path: PathBuf,
    local: NodeIdentity,
    local_binding: PeerBinding,
    local_role: Role,
    local_surrender: Option<SurrenderVerifier>,
    services: BTreeMap<String, TrustedService>,
    netsec: NetsecOwnerLifecycle,
}

impl FleetTrust for Trust {
    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member> {
        if witness.is_dialer() || !witness.is_live() {
            return None;
        }
        self.registry.fleet_owner(
            &witness.peer().node_id,
            witness.verified_peer_key_fingerprint()?,
        )
    }

    fn owner_is_current(&self, member: &Member) -> bool {
        NodeId::try_from_str(&member.node)
            .ok()
            .and_then(|node| self.registry.fleet_owner(&node, member.fingerprint))
            .as_ref()
            == Some(member)
    }

    fn command_owner(&self, origin: &harw_protocol::fleet_process::C1Origin) -> Option<Member> {
        self.registry
            .fleet_owner(&origin.node, origin.fingerprint)
            .filter(|member| {
                member.tenant == origin.tenant.as_str() && member.device == origin.device.as_str()
            })
    }

    fn member_is_current(&self, member: &Member) -> bool {
        let Ok(device) = DeviceId::try_from_str(&member.device) else {
            return false;
        };
        let Ok(node) = NodeId::try_from_str(&member.node) else {
            return false;
        };
        let Ok(tenant) = TenantId::try_from_str(&member.tenant) else {
            return false;
        };
        let binding = VerifiedUserMembership {
            user_id: member.user.clone(),
            tenant,
            device,
            node,
            key_fingerprint: member.fingerprint,
            issued_revision: member.issued_revision,
        };
        self.registry.binding_is_current(&binding).unwrap_or(false)
    }

    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
        let expected = self.services.get(node)?;
        let binding = &expected.binding;
        if expected.role != role || binding.fingerprint != fingerprint {
            return None;
        }
        self.service_identity(binding, role)?;
        Some(binding.clone())
    }

    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity> {
        if binding == &self.local_binding && role == self.local_role {
            return Some(self.local.clone());
        }
        let expected = self.services.get(&binding.node)?;
        if expected.role != role || &expected.binding != binding {
            return None;
        }
        let (_, mut keys) = read_exact_peers(
            &self.peers_path,
            &self.local.node_id,
            self.local_binding.fingerprint,
        )
        .ok()?;
        let public_key = keys.remove(&binding.node)?;
        if node_key_fingerprint(&public_key) != Some(binding.fingerprint) {
            return None;
        }
        Some(NodeIdentity {
            node_id: NodeId::try_from_str(&binding.node).ok()?,
            public_key,
            key_ref: String::new(),
        })
    }

    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64> {
        self.service_identity(binding, Role::Worker)?;
        self.netsec.active_epoch(&binding.node)
    }

    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<SurrenderVerifier> {
        if binding == &self.local_binding {
            return self.local_surrender.clone();
        }
        let service = self
            .services
            .get(&binding.node)
            .filter(|service| &service.binding == binding)?;
        service.surrender_verifier.clone()
    }
}

enum Mode {
    Provision,
    Prepare(String),
    Serve,
    #[cfg(feature = "onion-fleet-compile")]
    CompileReview(Option<String>),
}

#[path = "fleet_cmd/hosted_turn.rs"]
mod hosted_turn;
#[cfg(feature = "onion-fleet-process")]
#[path = "fleet_cmd/process.rs"]
mod process;
#[cfg(feature = "onion-fleet-compile")]
#[path = "fleet_cmd/compile.rs"]
mod compile;
#[cfg(feature = "onion-fleet-compile")]
pub use compile::owner::{mount_local_fleet_compile, review_local_fleet_compile};

pub(crate) fn run(home: Option<PathBuf>, action: CloudFleetAction) -> Result<(), String> {
    let (path, mode) = match action {
        CloudFleetAction::Provision { config } => (config, Mode::Provision),
        CloudFleetAction::Prepare { config, id } => (config, Mode::Prepare(id)),
        CloudFleetAction::Serve { config } => (config, Mode::Serve),
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::CompileReview { config, approve } => (config, Mode::CompileReview(approve)),
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::Compile { hub_profile, worker_profile, worker_control, registration, approval } => {
            return compile::run(home, compile::Action::Start { hub_profile, worker_profile, worker_control, registration, approval });
        }
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::CompileStatus { worker_profile, worker_control, receipt } => {
            return compile::run(home, compile::Action::Lookup { worker_profile, worker_control, receipt });
        }
        CloudFleetAction::HostedTurn {
            hub_profile,
            worker_profile,
            worker_control,
            session,
            id,
            generation,
            head,
            input,
        } => {
            return hosted_turn::run(
                home,
                hosted_turn::Request {
                    hub_profile,
                    worker_profile,
                    worker_control,
                    session,
                    id,
                    generation,
                    head,
                    input,
                },
            );
        }
        CloudFleetAction::HostedTurnStatus {
            worker_profile,
            receipt,
        } => {
            return hosted_turn::status(home, &worker_profile, &receipt);
        }
        #[cfg(feature = "onion-fleet-process")]
        CloudFleetAction::Process {
            hub_profile,
            worker_profile,
            worker_control,
            profile,
            id,
        } => {
            return process::run(
                home,
                process::Action::Submit {
                    hub_profile,
                    worker_profile,
                    worker_control,
                    profile,
                    id,
                },
            );
        }
        #[cfg(feature = "onion-fleet-process")]
        CloudFleetAction::ProcessStatus {
            worker_profile,
            receipt,
        } => {
            return process::run(
                home,
                process::Action::Status {
                    worker_profile,
                    receipt,
                },
            );
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet runtime unavailable")?;
    runtime.block_on(async move {
        let home = crate::home::resolve_home(home)?;
        let prepared = prepare(&home, &path).await?;
        if prepared.config.hosted_session_instance.is_some() && matches!(&mode, Mode::Serve) {
            return Err("a hosted-turn worker is served by its actual SessionHost gateway".into());
        }
        match mode {
            Mode::Provision => provision_journal(
                &prepared.config,
                &prepared.trust,
                prepared.local_binding,
                prepared.predecessor,
            ),
            Mode::Prepare(id) => {
                prepare_local(
                    &prepared.config,
                    &prepared.trust,
                    &prepared.auth,
                    &prepared.local_binding,
                    prepared.predecessor,
                    &id,
                )
                .await
            }
            Mode::Serve => {
                let (control, service_config, verifier) = prepared.open_runtime().await?;
                serve_fleet_onion(
                    control,
                    service_config,
                    verifier,
                    crate::gateway::shutdown_signal(),
                )
                .await
                .map_err(|_| "the pinned fleet Onion service is unavailable".into())
            }
            #[cfg(feature = "onion-fleet-compile")]
            Mode::CompileReview(approve) => compile::owner::review(&prepared, approve.as_deref()),
        }
    })
}

struct PreparedFleet {
    config: Config,
    local: LocalNode,
    local_binding: PeerBinding,
    service_config: OnionServerConfig,
    verifier: Arc<dyn harw_node_transport::NodeVerifier>,
    trust: Arc<Trust>,
    auth: AuthHubClient,
    predecessor: Option<HubBinding>,
    surrender_signer: Option<Arc<AuthHubSurrender>>,
}

impl PreparedFleet {
    async fn open_runtime(
        self,
    ) -> Result<
        (
            Arc<FleetRuntime>,
            OnionServerConfig,
            Arc<dyn harw_node_transport::NodeVerifier>,
        ),
        String,
    > {
        #[cfg(feature = "onion-fleet-compile")]
        let compile_registration = self.config.compile_registration.clone();
        let tor = OnionClient::launch(&OnionClientConfig::new(
            self.config.outbound_state,
            self.config.outbound_cache,
        ))
        .map_err(|_| "could not initialize the fleet Onion client")?;
        let dialer = FleetDialer::new(self.local, Arc::new(tor));
        let control = match self.config.local.role {
            Role::HubCandidate => FleetRuntime::hub(
                HubStore::open(
                    &self.config.journal,
                    &self.config.fleet,
                    &self.local_binding,
                )
                .map_err(|error| error.to_string())?,
                dialer,
                self.trust,
                self.predecessor,
                self.surrender_signer
                    .ok_or("fleet surrender signer unavailable")?,
            ),
            Role::Worker => FleetRuntime::worker(
                WorkerStore::open(
                    &self.config.journal,
                    &self.config.fleet,
                    &self.local_binding,
                )
                .map_err(|error| error.to_string())?,
                dialer,
                self.trust,
            ),
        }
        .map_err(|error| error.to_string())?;
        let control = Arc::new(control);
        #[cfg(feature = "onion-fleet-compile")]
        if let Some(path) = compile_registration {
            mount_local_fleet_compile(&control, &path).await?;
        }
        Ok((control, self.service_config, self.verifier))
    }
}

async fn prepare(home: &std::path::Path, path: &std::path::Path) -> Result<PreparedFleet, String> {
    let source = read_private(path, CONFIG_LIMIT)
        .ok_or("select a bounded owner-private fleet configuration")?;
    let config: Config = toml::from_str(&source).map_err(|_| "invalid fleet configuration")?;
    if config.version != 1
        || (config.hosted_session_instance.is_some() && config.local.role != Role::Worker)
        || (config.enable_fixed_processes
            && (!cfg!(feature = "onion-fleet-process") || config.hosted_session_instance.is_none()))
        || config.service_peers.len() > MAX_PEERS
        || [&config.journal, &config.auth_socket, &config.netsec_socket]
            .into_iter()
            .any(|path| !plain_absolute(path))
        || config.auth_socket == config.netsec_socket
        || config
            .auth_token_file
            .as_ref()
            .is_some_and(|path| !plain_absolute(path))
    {
        return Err("invalid fleet configuration scope or paths".into());
    }
    #[cfg(feature = "onion-fleet-compile")]
    if config.compile_registration.as_ref().is_some_and(|path| {
        config.local.role != Role::Worker || !plain_absolute(path)
    }) {
        return Err("compile registration must be an absolute fixed Worker-local file".into());
    }
    let service_paths = [
        &config.service_state,
        &config.service_cache,
        &config.outbound_state,
        &config.outbound_cache,
    ];
    if service_paths
        .iter()
        .any(|path| private_directory(path).is_none())
        || service_paths.iter().collect::<BTreeSet<_>>().len() != service_paths.len()
        || service_paths
            .iter()
            .any(|path| path.starts_with(&config.journal) || config.journal.starts_with(path))
    {
        return Err(
            "use distinct private directories for the fleet publisher, client and journal".into(),
        );
    }
    let local_binding = config.local.binding()?;
    let local_surrender = config.local.surrender_verifier()?;
    let local_id =
        NodeId::try_from_str(&local_binding.node).map_err(|_| "invalid local fleet identity")?;
    let locator: OnionLocator = local_binding
        .onion
        .parse()
        .map_err(|_| "invalid local fleet locator")?;
    let mut service_config = OnionServerConfig::new(&config.service_state, &config.service_cache);
    service_config.virtual_port = locator.port();
    if !matches!(OnionServer::stored_identity(&service_config), Ok(Some(ref stored)) if stored == &locator)
    {
        return Err(
            "the fleet service's independently pinned Onion identity must already be provisioned"
                .into(),
        );
    }
    let profile =
        harw_home::profile_dir(home, &config.profile).map_err(|_| "invalid fleet profile")?;
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    let peers_path = remote.join(PEERS_FILE);
    let registry = Registry::open(remote)?;
    let (peer_verifier, keys) =
        read_exact_peers(&peers_path, &local_id, local_binding.fingerprint)?;
    let mut services = BTreeMap::new();
    let mut locators = BTreeSet::from([local_binding.onion.clone()]);
    let mut surrender_keys = BTreeSet::new();
    if let Some(local) = &local_surrender {
        surrender_keys.insert(local.public_key().to_vec());
    }
    for service in &config.service_peers {
        let binding = service.binding()?;
        let surrender_verifier = service.surrender_verifier()?;
        if binding.node == local_binding.node
            || binding.fingerprint == local_binding.fingerprint
            || !locators.insert(binding.onion.clone())
            || keys
                .get(&binding.node)
                .and_then(|bytes| node_key_fingerprint(bytes))
                != Some(binding.fingerprint)
            || surrender_verifier
                .as_ref()
                .is_some_and(|pin| !surrender_keys.insert(pin.public_key().to_vec()))
            || services
                .insert(
                    binding.node.clone(),
                    TrustedService {
                        role: service.role,
                        binding,
                        surrender_verifier,
                    },
                )
                .is_some()
        {
            return Err("fleet role peers must use distinct, independently enrolled pins and Onion endpoints".into());
        }
    }
    let predecessor = config
        .predecessor
        .as_ref()
        .map(|expected| {
            let service = services
                .get(&expected.node)
                .ok_or("unknown fleet predecessor")?;
            if service.role != Role::HubCandidate
                || expected.generation == 0
                || expected.revision == 0
            {
                return Err("invalid fleet predecessor role or generation");
            }
            Ok(HubBinding {
                endpoint: service.binding.clone(),
                generation: expected.generation,
                revision: expected.revision,
            })
        })
        .transpose()?;
    let netsec = OwnerEpochClient::new(config.netsec_socket.clone(), config.netsec_peer_uid)
        .map_err(|_| "invalid fleet NetSec socket configuration")?;
    let token = config
        .auth_token_file
        .as_deref()
        .map(BearerToken::read_from_file)
        .transpose()
        .map_err(|_| "fleet AuthHub credential unavailable")?;
    let auth = AuthHubClient::new_uid_pinned(
        config.auth_socket.clone(),
        config.auth_peer_uid,
        token,
        ClientOptions::default(),
    )
    .map_err(|_| "invalid fleet AuthHub socket configuration")?;
    let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, local_id.as_str())
        .map_err(|_| "invalid fleet service key reference")?;
    let public_key = auth
        .public_key(&key)
        .await
        .map_err(|_| "the fleet service key must already be provisioned")?
        .into_vec();
    if node_key_fingerprint(&public_key) != Some(local_binding.fingerprint) {
        return Err("the AuthHub service key does not match the selected fleet role pin".into());
    }
    let signer = AuthHubNodeSigner::new(Arc::new(HubSign(auth.clone())), &local_id)
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|_| "fleet service signer unavailable")?;
    let identity = NodeIdentity {
        key_ref: format!("{NODE_IDENTITY_NAMESPACE}/{}", local_id.as_str()),
        node_id: local_id,
        public_key,
    };
    let local = LocalNode::new(identity.clone(), Arc::new(signer));
    let surrender_signer = if let Some(pin) = &local_surrender {
        let version = pin.version();
        let key = KeyRef::versioned(SURRENDER_KEY_NAMESPACE, &local_binding.node, version.get())
            .map_err(|_| "invalid fleet surrender key reference")?;
        let actual = auth
            .public_key(&key)
            .await
            .map_err(|_| "the fleet surrender key must already be provisioned")?;
        if actual.into_vec() != pin.public_key() {
            return Err(
                "the versioned AuthHub surrender key does not match the independent public pin"
                    .into(),
            );
        }
        Some(Arc::new(AuthHubSurrender {
            auth: auth.clone(),
            key,
            version,
        }))
    } else {
        None
    };
    let trust = Arc::new(Trust {
        registry,
        peers_path,
        local: identity,
        local_binding: local_binding.clone(),
        local_role: config.local.role,
        local_surrender,
        services,
        netsec: NetsecOwnerLifecycle::new(netsec),
    });
    Ok(PreparedFleet {
        config,
        local,
        local_binding,
        service_config,
        verifier: Arc::new(TranscriptWrappedVerifier::new(peer_verifier)),
        trust,
        auth,
        predecessor,
        surrender_signer,
    })
}

pub(crate) struct MountedFleetWorker {
    stop: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl MountedFleetWorker {
    pub(crate) async fn shutdown(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for MountedFleetWorker {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// A fleet Worker shares this gateway's already owned SessionHost and exact
/// node identity. Its separate coordination publisher cannot serve sessions.
pub(crate) async fn mount_hosted_worker(
    home: &std::path::Path,
    remote_dir: &std::path::Path,
    config: &std::path::Path,
    identity: &NodeIdentity,
    onion: OnionLocator,
    live: harw_session_host::FleetTurnCurrent,
    host: harw_session_host::SessionHost,
    intake: &harw_node_listener::StreamIntake,
    managed_rollover: bool,
) -> Result<MountedFleetWorker, String> {
    let prepared = prepare(home, config).await?;
    let instance = prepared
        .config
        .hosted_session_instance
        .clone()
        .ok_or("the fleet worker must name its exact hosted SessionHost instance")?;
    if prepared.config.local.role != Role::Worker
        || prepared.trust.peers_path.parent() != Some(remote_dir)
        || prepared.local.identity.node_id != identity.node_id
        || prepared.local.identity.public_key != identity.public_key
        || prepared.local_binding.onion == onion.to_string()
    {
        return Err("the fleet worker must bind this exact gateway profile and node key with a distinct Onion route".into());
    }
    #[cfg(feature = "onion-fleet-process")]
    let processes_enabled = prepared.config.enable_fixed_processes;
    #[cfg(not(feature = "onion-fleet-process"))]
    let _ = intake;
    let (control, mut service_config, verifier) = prepared.open_runtime().await?;
    control
        .mount_hosted_turns(host, instance, onion.to_string(), live.clone())
        .map_err(|err| err.to_string())?;
    #[cfg(feature = "onion-fleet-process")]
    if processes_enabled {
        let gate = control
            .enable_fixed_processes()
            .map_err(|error| error.to_string())?;
        intake
            .install_fleet_processes(gate)
            .map_err(|error| error.to_string())?;
    }
    let (stop, mut shutdown) = tokio::sync::watch::channel(false);
    if managed_rollover {
        service_config.limits.max_circuits = service_config.limits.max_circuits.min(24);
        service_config.limits.max_streams = service_config.limits.max_streams.min(24);
        let publisher = harw_cloud_gateway::fleet::start_hosted_worker_control(
            control,
            service_config,
            verifier,
            crate::onion_internal::DUAL_LIMITS,
        )
        .map_err(|error| error.to_string())?;
        let task = tokio::spawn(async move {
            let _ = shutdown.wait_for(|requested| *requested).await;
            publisher.stop_and_join().await;
        });
        return Ok(MountedFleetWorker {
            stop,
            task: Some(task),
        });
    }
    let task = tokio::spawn(async move {
        let retire = async move {
            let _ = shutdown.wait_for(|requested| *requested).await;
        };
        if let Err(error) = serve_fleet_onion(control, service_config, verifier, retire).await {
            tracing::warn!(%error, "Fleet worker publisher stopped");
        }
    });
    Ok(MountedFleetWorker {
        stop,
        task: Some(task),
    })
}

fn provision_journal(
    config: &Config,
    trust: &Trust,
    binding: PeerBinding,
    previous: Option<HubBinding>,
) -> Result<(), String> {
    match (
        config.local.role,
        config.genesis_owner_device.as_deref(),
        config.tenant.as_deref(),
        previous,
    ) {
        (Role::HubCandidate, Some(device), None, None) => {
            let device = DeviceId::try_from_str(device)
                .map_err(|_| "invalid enrolled fleet owner device")?;
            let owner = trust
                .registry
                .fleet_owner_for_device(&device)
                .ok_or("fleet genesis requires a current enrolled Owner device")?;
            let state = HubJournal::genesis(config.fleet.clone(), binding, owner)
                .map_err(|error| error.to_string())?;
            HubStore::provision(&config.journal, state).map_err(|error| error.to_string())?;
        }
        (Role::HubCandidate, None, None, Some(_)) => {
            let state = HubJournal::candidate(config.fleet.clone(), binding)
                .map_err(|error| error.to_string())?;
            HubStore::provision(&config.journal, state).map_err(|error| error.to_string())?;
        }
        (Role::Worker, None, Some(tenant), Some(previous)) => {
            let epoch = trust
                .worker_epoch(&binding)
                .ok_or("fleet worker provisioning requires active NetSec enrollment")?;
            let tenant =
                TenantId::try_from_str(tenant).map_err(|_| "invalid fleet worker tenant")?;
            let state = WorkerJournal::enrolled(
                config.fleet.clone(),
                tenant.as_str().into(),
                binding,
                previous,
                epoch,
            )
            .map_err(|error| error.to_string())?;
            WorkerStore::provision(&config.journal, state).map_err(|error| error.to_string())?;
        }
        _ => {
            return Err(
                "fleet provision requires one explicit genesis, candidate or worker configuration"
                    .into(),
            );
        }
    }
    Ok(())
}

async fn prepare_local(
    config: &Config,
    trust: &Trust,
    auth: &AuthHubClient,
    local: &PeerBinding,
    previous: Option<HubBinding>,
    id: &str,
) -> Result<(), String> {
    if config.local.role != Role::HubCandidate {
        return Err("fleet preparation requires the local hub candidate role".into());
    }
    let previous =
        previous.ok_or("fleet preparation requires the exactly pinned current predecessor")?;
    let selected = config
        .preparation_owner_device
        .as_deref()
        .ok_or("select the current local enrolled Owner device")?;
    let device =
        DeviceId::try_from_str(selected).map_err(|_| "invalid enrolled fleet owner device")?;
    let actor = trust
        .registry
        .fleet_owner_for_device(&device)
        .ok_or("the local device needs current Owner enrollment")?;
    let device_key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, &actor.node)
        .map_err(|_| "invalid local device custody reference")?;
    let public = auth
        .public_key(&device_key)
        .await
        .map_err(|_| "the enrolled device key must be held by the local AuthHub")?;
    if node_key_fingerprint(&public.into_vec()) != Some(actor.fingerprint)
        || actor.fingerprint == local.fingerprint
        || actor.node == local.node
    {
        return Err(
            "local device custody and independent hub-role custody do not match enrollment".into(),
        );
    }
    let store =
        HubStore::open(&config.journal, &config.fleet, local).map_err(|error| error.to_string())?;
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "could not generate a fleet preparation nonce")?;
    let prepared = store
        .update(|journal| {
            if !trust.owner_is_current(&actor) {
                return Err(harw_cloud_gateway::fleet::FleetError::Denied);
            }
            journal.prepare_local(&previous, &actor, id, nonce)
        })
        .map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::to_string(&prepared).map_err(|_| "could not encode fleet preparation")?
    );
    Ok(())
}
