//! Explicit Linux composition for the provisioned Onion fleet control plane.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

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
use harw_protocol::onion_rollover::{
    self, HubAddressReply, HubAddressRequest, fleet_hub_authority_id, fleet_hub_scope,
};
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_session_remote::rollover::{
    CheckpointOwner, HubAddressPins, LocatorAuthority, PinMount, RolloverEnrollment, RolloverError,
};
use harw_types::{DeviceId, NodeId, TenantId};
use serde::Deserialize;

use crate::admin::membership::Registry;
use crate::cli::CloudFleetAction;
use crate::owner_hub::{fixed_pin, plain_absolute, private_directory, read_exact_peers};
use crate::session_listener::{HubSign, NODE_IDENTITY_NAMESPACE, PEERS_FILE, decode_hex};

const CONFIG_LIMIT: u64 = 256 * 1024;
const MAX_PEERS: usize = 64;
const CONTROL_NICKNAME: &str = "harw-fleet-control";
const HOSTED_CONTROL_LIMIT: usize = 24;

#[path = "fleet_cmd/policy.rs"]
mod policy;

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
    // Only an already provisioned, separately pinned hosted Worker may opt in.
    service_nickname: Option<String>,
    outbound_state: PathBuf,
    outbound_cache: PathBuf,
    // Only for peers with an address key. Older configurations have neither.
    #[serde(default)]
    address_state: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    role: Role,
    node: String,
    key_blake3: String,
    onion: String,
    surrender_key: Option<SurrenderKey>,
    /// Lets this Hub move its Onion address by a signed change. `onion` stays
    /// its paired identity.
    #[serde(default)]
    address_key: Option<AddressKey>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddressKey {
    version: NonZeroU32,
    public_key_hex: String,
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

    /// The pinned address key as a locator authority, with its raw bytes.
    fn address_authority(&self) -> Result<Option<(LocatorAuthority, Vec<u8>)>, String> {
        let Some(key) = &self.address_key else {
            return Ok(None);
        };
        let invalid = "a fleet hub address key needs its own versioned ML-DSA-87 pin";
        let bytes = decode_hex(&key.public_key_hex).ok_or(invalid)?;
        let surrender = self.surrender_verifier()?;
        if self.role != Role::HubCandidate
            || surrender.is_some_and(|pin| pin.public_key() == bytes.as_slice())
        {
            return Err(invalid.into());
        }
        let authority = LocatorAuthority::from_trusted_key(
            fleet_hub_authority_id(&bytes),
            key.version.get(),
            bytes.clone(),
        )
        .map_err(|_| invalid)?;
        Ok(Some((authority, bytes)))
    }

    /// Enroll this Hub's address chain at its paired genesis address.
    fn address_enrollment(
        &self,
        fleet: &str,
        binding: &PeerBinding,
        transport: Option<&Vec<u8>>,
    ) -> Result<Option<RolloverEnrollment>, String> {
        let (Some(key), Some((authority, bytes))) = (&self.address_key, self.address_authority()?)
        else {
            return Ok(None);
        };
        let invalid = "the fleet hub address key does not fit its independently enrolled pin";
        let hub = NodeIdentity {
            node_id: NodeId::try_from_str(&binding.node).map_err(|_| invalid)?,
            public_key: transport.ok_or(invalid)?.clone(),
            key_ref: String::new(),
        };
        let genesis: OnionLocator = binding.onion.parse().map_err(|_| invalid)?;
        fleet_hub_scope(
            fleet,
            &binding.node,
            binding.fingerprint,
            &fleet_hub_authority_id(&bytes),
            key.version.get(),
        )
        .map_err(RolloverError::from)
        .and_then(|scope| RolloverEnrollment::for_fleet_hub(scope, &hub, &genesis, authority))
        .map(Some)
        .map_err(|_| invalid.into())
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
    address: Option<RolloverEnrollment>,
}

impl TrustedService {
    /// The paired binding, with the onion replaced by the address that the
    /// pinned chain names. A chain that cannot be read leaves no target.
    fn dial_endpoint(&self, pins: Option<&HubAddressPins>) -> Option<PeerBinding> {
        let mut target = self.binding.clone();
        if self.address.is_some() {
            target.onion = pins?.active_locator().ok()?.to_string();
        }
        Some(target)
    }
}

/// Mount one Hub's pins with an independent floor. New state is created only
/// when neither of the two exists. One without the other is never repaired.
fn mount_address(
    state: &Path,
    binding: &PeerBinding,
    enrollment: RolloverEnrollment,
    current: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<HubAddressPins, String> {
    let unavailable = "the retained fleet hub address state is unavailable or inconsistent";
    let peer = onion_rollover::digest(
        &[
            b"harw:fleet-hub-address:peer:v1\0".as_slice(),
            &binding.fingerprint,
            binding.node.as_bytes(),
        ]
        .concat(),
    );
    let directory = |parent: &Path, name: &str| -> Option<PathBuf> {
        let handle = private_directory(parent)?;
        if harw_fsutil::mkdir_at(handle.as_fd(), Path::new(name), 0o700).ok()? {
            handle.sync_all().ok()?;
        }
        let path = parent.join(name);
        private_directory(&path).map(|_| path)
    };
    let root = directory(state, blake3::Hash::from_bytes(peer).to_hex().as_str())
        .ok_or(unavailable)?;
    let floor = directory(&root, "floor").ok_or(unavailable)?;
    let journal = root.join("pins");
    let retained = match std::fs::symlink_metadata(&journal) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return Err(unavailable.into()),
    };
    let floor = crate::attach_cmd::hosted::FileCheckpointOwner::open(
        &floor,
        enrollment.scope(),
        !retained,
        current,
    )
    .map_err(|_| unavailable)?;
    let known = floor.current(enrollment.scope()).map_err(|_| unavailable)?;
    let mode = match (retained, known) {
        (true, Some(_)) => PinMount::ReconcileExisting,
        (false, None) => PinMount::ProvisionIfAbsent,
        _ => return Err(unavailable.into()),
    };
    HubAddressPins::mount(&journal, enrollment, Arc::new(floor), mode)
        .map_err(|_| unavailable.into())
}

/// The peer learns only what decides about a retry.
fn address_error(error: RolloverError) -> FleetError {
    match error {
        RolloverError::Scope | RolloverError::Signature => FleetError::Denied,
        RolloverError::Invalid => FleetError::Invalid,
        RolloverError::Conflict => FleetError::Conflict,
        RolloverError::Stale => FleetError::Stale,
        RolloverError::Capacity => FleetError::Capacity,
        RolloverError::OutcomeUncertain => FleetError::DurabilityUncertain,
        _ => FleetError::Unavailable,
    }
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
    role_policy: Arc<policy::RolePolicy>,
    registry: Registry,
    peers_path: PathBuf,
    local: NodeIdentity,
    local_binding: PeerBinding,
    local_role: Role,
    local_surrender: Option<SurrenderVerifier>,
    services: BTreeMap<String, TrustedService>,
    // Leased by the one serving process. Other commands never dial a peer.
    addresses: OnceLock<BTreeMap<String, Arc<HubAddressPins>>>,
    netsec: NetsecOwnerLifecycle,
}

impl Trust {
    fn mount_addresses(&self, state: Option<&Path>) -> Result<(), String> {
        let mut mounted = BTreeMap::new();
        for (node, service) in &self.services {
            let Some(enrollment) = &service.address else {
                continue;
            };
            let state = state.ok_or("fleet hub address state is not configured")?;
            let policy = Arc::clone(&self.role_policy);
            let pins = mount_address(state, &service.binding, enrollment.clone(), move || {
                policy.current()
            })?;
            mounted.insert(node.clone(), Arc::new(pins));
        }
        self.addresses
            .set(mounted)
            .map_err(|_| "fleet hub address state is already mounted".into())
    }

    fn address_pins(&self, node: &str) -> Option<&Arc<HubAddressPins>> {
        self.addresses.get()?.get(node)
    }
}

impl FleetTrust for Trust {
    fn role_is_current(&self) -> bool {
        self.role_policy.current()
    }

    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member> {
        if !self.role_is_current() || witness.is_dialer() || !witness.is_live() {
            return None;
        }
        self.registry
            .fleet_owner(
                &witness.peer().node_id,
                witness.verified_peer_key_fingerprint()?,
            )
            .filter(|_| self.role_is_current() && witness.is_live())
    }

    fn owner_is_current(&self, member: &Member) -> bool {
        NodeId::try_from_str(&member.node)
            .ok()
            .and_then(|node| self.registry.fleet_owner(&node, member.fingerprint))
            .as_ref()
            == Some(member)
            && self.role_is_current()
    }

    fn command_owner(&self, origin: &harw_protocol::fleet_process::C1Origin) -> Option<Member> {
        self.registry
            .fleet_owner(&origin.node, origin.fingerprint)
            .filter(|member| {
                member.tenant == origin.tenant.as_str()
                    && member.device == origin.device.as_str()
                    && self.role_is_current()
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
        self.registry.binding_is_current(&binding).unwrap_or(false) && self.role_is_current()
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
        if !self.role_is_current() {
            return None;
        }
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
        if node_key_fingerprint(&public_key) != Some(binding.fingerprint) || !self.role_is_current()
        {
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
        self.netsec
            .active_epoch(&binding.node)
            .filter(|_| self.role_is_current())
    }

    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<SurrenderVerifier> {
        if !self.role_is_current() {
            return None;
        }
        if binding == &self.local_binding {
            return self.local_surrender.clone();
        }
        let service = self
            .services
            .get(&binding.node)
            .filter(|service| &service.binding == binding)?;
        service.surrender_verifier.clone()
    }

    fn dial_endpoint(&self, binding: &PeerBinding) -> Option<PeerBinding> {
        match self.services.get(&binding.node) {
            Some(service) if &service.binding == binding => {
                service.dial_endpoint(self.address_pins(&binding.node).map(AsRef::as_ref))
            }
            // Every other binding keeps meeting the identity checks alone.
            _ => Some(binding.clone()),
        }
    }

    fn address_change<'a>(
        &'a self,
        hub: &'a PeerBinding,
        request: HubAddressRequest,
        dialer: &'a FleetDialer,
    ) -> Pin<Box<dyn Future<Output = Result<HubAddressReply, FleetError>> + Send + 'a>> {
        Box::pin(async move {
            let identity = self
                .service_identity(hub, Role::HubCandidate)
                .ok_or(FleetError::Denied)?;
            let pins = self.address_pins(&hub.node).ok_or(FleetError::Denied)?;
            if matches!(pins.state(), Err(RolloverError::OutcomeUncertain)) {
                let pins = Arc::clone(pins);
                tokio::task::spawn_blocking(move || pins.reconcile())
                    .await
                    .map_err(|_| FleetError::Unavailable)?
                    .map_err(address_error)?;
            }
            let identity = &identity;
            // This service reaches the candidate itself. Neither the address
            // in the request nor its signature makes the candidate ready.
            let reply = pins
                .receive(request, move |locator, challenge| async move {
                    let candidate = PeerBinding {
                        onion: locator.to_string(),
                        ..hub.clone()
                    };
                    dialer
                        .call(&candidate, identity, onion_rollover::PROBE_PATH, &challenge)
                        .await
                        .map_err(|_| RolloverError::Probe)
                })
                .await
                .map_err(address_error)?;
            if !self.role_is_current() {
                return Err(FleetError::Denied);
            }
            Ok(reply)
        })
    }
}

enum Mode {
    Provision,
    Prepare(String),
    Serve,
    #[cfg(feature = "onion-fleet-compile")]
    CompileReview(Option<String>),
}

#[cfg(feature = "onion-fleet-compile")]
#[path = "fleet_cmd/compile.rs"]
mod compile;
#[path = "fleet_cmd/control_identity.rs"]
mod control_identity;
#[path = "fleet_cmd/hosted_turn.rs"]
mod hosted_turn;
#[cfg(feature = "onion-fleet-process")]
#[path = "fleet_cmd/process.rs"]
mod process;
#[cfg(feature = "onion-fleet-compile")]
pub use compile::owner::{mount_local_fleet_compile, review_local_fleet_compile};

pub(crate) fn run(
    home: Option<PathBuf>,
    action: CloudFleetAction,
    output: crate::output::OutputFormat,
) -> Result<(), String> {
    let (path, mode) = match action {
        CloudFleetAction::ControlIdentity {
            service_state,
            service_cache,
            port,
            provision,
        } => {
            return control_identity::run(&service_state, &service_cache, port, provision, output);
        }
        CloudFleetAction::Provision { config } => (config, Mode::Provision),
        CloudFleetAction::Prepare { config, id } => (config, Mode::Prepare(id)),
        CloudFleetAction::Serve { config } => (config, Mode::Serve),
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::CompileReview { config, approve } => {
            (config, Mode::CompileReview(approve))
        }
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::Compile {
            hub_profile,
            worker_profile,
            worker_control,
            registration,
            approval,
        } => {
            return compile::run(
                home,
                compile::Action::Start {
                    hub_profile,
                    worker_profile,
                    worker_control,
                    registration,
                    approval,
                },
            );
        }
        #[cfg(feature = "onion-fleet-compile")]
        CloudFleetAction::CompileStatus {
            worker_profile,
            worker_control,
            receipt,
        } => {
            return compile::run(
                home,
                compile::Action::Lookup {
                    worker_profile,
                    worker_control,
                    receipt,
                },
            );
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
        let prepared = prepare(&home, &path, false).await?;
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
        self.trust.role_policy.require_current()?;
        self.trust
            .mount_addresses(self.config.address_state.as_deref())?;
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

/// Reject a collision with the static Client before launching either service.
/// Repeat these checks from the private file when mounting the actual Worker.
pub(crate) fn require_independent_control(path: &std::path::Path) -> Result<(), String> {
    read_service(path, true).map(|_| ())
}

fn read_service(
    path: &std::path::Path,
    static_client: bool,
) -> Result<(Config, PeerBinding, OnionServerConfig), String> {
    let (policy, source) = policy::RolePolicy::load(path)
        .ok_or("select a bounded owner-private fleet configuration")?;
    let validated = parse_service(path, &source, static_client)?;
    policy.require_current()?;
    Ok(validated)
}

fn parse_service(
    path: &std::path::Path,
    source: &str,
    static_client: bool,
) -> Result<(Config, PeerBinding, OnionServerConfig), String> {
    let config: Config = toml::from_str(source).map_err(|_| "invalid fleet configuration")?;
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
    if config
        .compile_registration
        .as_ref()
        .is_some_and(|path| config.local.role != Role::Worker || !plain_absolute(path))
    {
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
    let mut addressed = false;
    for service in &config.service_peers {
        addressed |= service.address_authority()?.is_some();
    }
    let separate = |state: &Path| {
        private_directory(state).is_some()
            && service_paths
                .iter()
                .map(|path| path.as_path())
                .chain([config.journal.as_path()])
                .chain(path.parent())
                .all(|other| !other.starts_with(state) && !state.starts_with(other))
    };
    if config.local.address_key.is_some()
        || addressed != config.address_state.is_some()
        || config
            .address_state
            .as_deref()
            .is_some_and(|state| !separate(state))
    {
        return Err(concat!(
            "select address_state as a separate private directory exactly when a fleet hub peer ",
            "has an address key",
        )
        .into());
    }
    let local_binding = config.local.binding()?;
    let locator: OnionLocator = local_binding
        .onion
        .parse()
        .map_err(|_| "invalid local fleet locator")?;
    let mut service_config = OnionServerConfig::new(&config.service_state, &config.service_cache);
    service_config.virtual_port = locator.port();
    match config.service_nickname.as_deref() {
        Some(CONTROL_NICKNAME)
            if config
                .hosted_session_instance
                .as_ref()
                .is_some_and(|id| !id.is_empty()) =>
        {
            service_config.nickname = CONTROL_NICKNAME.to_owned();
        }
        Some(_) => return Err("invalid hosted Fleet control nickname or Worker scope".into()),
        None if static_client => {
            return Err(concat!(
                "static Client and Fleet require a separately provisioned Worker identity ",
                "with service_nickname = \"harw-fleet-control\"",
            )
            .into());
        }
        None => {}
    }
    if !matches!(OnionServer::stored_identity(&service_config), Ok(Some(ref stored)) if stored == &locator)
    {
        return Err(
            "the fleet service's independently pinned Onion identity must already be provisioned"
                .into(),
        );
    }
    service_config.expected_locator = Some(locator);
    Ok((config, local_binding, service_config))
}

async fn prepare(
    home: &std::path::Path,
    path: &std::path::Path,
    static_client: bool,
) -> Result<PreparedFleet, String> {
    let (role_policy, source) = policy::RolePolicy::load(path)
        .ok_or("select a bounded owner-private fleet configuration")?;
    let (config, local_binding, service_config) = parse_service(path, &source, static_client)?;
    role_policy.require_current()?;
    let local_surrender = config.local.surrender_verifier()?;
    let local_id =
        NodeId::try_from_str(&local_binding.node).map_err(|_| "invalid local fleet identity")?;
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
        let address_key = service.address_authority()?.map(|(_, bytes)| bytes);
        let address =
            service.address_enrollment(&config.fleet, &binding, keys.get(&binding.node))?;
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
            || address_key.is_some_and(|key| !surrender_keys.insert(key))
            || services
                .insert(
                    binding.node.clone(),
                    TrustedService {
                        role: service.role,
                        binding,
                        surrender_verifier,
                        address,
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
    role_policy.require_current()?;
    let trust = Arc::new(Trust {
        role_policy: Arc::new(role_policy),
        registry,
        peers_path,
        local: identity,
        local_binding: local_binding.clone(),
        local_role: config.local.role,
        local_surrender,
        services,
        addresses: OnceLock::new(),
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

pub(crate) struct MountedFleetWorker(harw_onion::OnionSupervisor);

impl MountedFleetWorker {
    pub(crate) fn initial_status(&self) -> crate::session_listener::OnionPublicationStatus {
        self.0.status()
    }

    pub(crate) async fn shutdown(self) {
        self.0.stop_and_join().await;
    }
}

fn cap_control(limits: &mut harw_onion::AcceptLimits) {
    limits.max_circuits = limits.max_circuits.min(HOSTED_CONTROL_LIMIT);
    limits.max_streams = limits.max_streams.min(HOSTED_CONTROL_LIMIT);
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
    dispatch: crate::session_listener::InitialOnionDispatch,
) -> Result<MountedFleetWorker, String> {
    let prepared = prepare(home, config, !managed_rollover).await?;
    let role = prepared.trust.clone();
    let live: harw_session_host::FleetTurnCurrent =
        Arc::new(move || live() && role.role_is_current());
    let expected = prepared
        .service_config
        .expected_locator
        .clone()
        .ok_or("missing Fleet control locator")?;
    let instance = prepared
        .config
        .hosted_session_instance
        .clone()
        .ok_or("the fleet worker must name its exact hosted SessionHost instance")?;
    if prepared.config.local.role != Role::Worker
        || prepared.trust.peers_path.parent() != Some(remote_dir)
        || prepared.local.identity.node_id != identity.node_id
        || prepared.local.identity.public_key != identity.public_key
        || expected.host() == onion.host()
    {
        return Err("the fleet worker must bind this exact gateway profile and node key with a distinct Onion route".into());
    }
    #[cfg(feature = "onion-fleet-process")]
    let processes_enabled = prepared.config.enable_fixed_processes;
    #[cfg(not(feature = "onion-fleet-process"))]
    let _ = intake;
    let (control, mut service_config, verifier) = prepared.open_runtime().await?;
    if !live() {
        return Err("Fleet Worker requires a current Client publication".into());
    }
    cap_control(&mut service_config.limits);
    let (release, startup) = crate::session_listener::InitialOnionDispatch::closed();
    let accepting = dispatch.clone();
    let publisher = harw_cloud_gateway::fleet::start_hosted_worker_control_with_gate(
        control.clone(),
        service_config,
        verifier,
        crate::onion_internal::DUAL_LIMITS,
        move || startup.is_open() && accepting.is_open(),
    )
    .map_err(|error| error.to_string())?;
    let result: Result<(), String> = async {
        let publication = publisher
            .wait_published(crate::session_listener::ONION_STARTUP_TIMEOUT)
            .await
            .ok_or("Fleet control did not publish")?;
        if publication.plane() != harw_onion::OnionPlane::Internal
            || publication.service_id().as_str() != CONTROL_NICKNAME
            || publication.locator() != &expected
        {
            return Err("unexpected Fleet control publication".into());
        }
        // Managed Clients retain their logical locator across a signed switch.
        // The gateway's own live predicate verifies the actual current route.
        control
            .mount_hosted_turns_with_gate(
                host,
                instance,
                onion.to_string(),
                live.clone(),
                Arc::new(move || dispatch.is_open()),
            )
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
        let status = publisher.status();
        let state = status.borrow();
        if let harw_onion::OnionPublisherStatus::Published(current) = &*state
            && current.same_launch(&publication)
            && current.with_live(|| live() && release.send(true).is_ok()) == Some(true)
        {
            return Ok(());
        }
        Err("Fleet control or Client publication changed during startup".into())
    }
    .await;
    if let Err(error) = result {
        publisher.stop_and_join().await;
        return Err(error);
    }
    Ok(MountedFleetWorker(publisher))
}

fn provision_journal(
    config: &Config,
    trust: &Trust,
    binding: PeerBinding,
    previous: Option<HubBinding>,
) -> Result<(), String> {
    trust.role_policy.require_current()?;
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
                .filter(|member| trust.owner_is_current(member))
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

#[cfg(test)]
mod hosted_control_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _, path::Path};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn private_dir(path: &Path) -> TestResult {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn static_control_requires_a_separately_provisioned_hosted_worker() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for dir in ["", "state", "cache", "outbound", "outbound-cache"] {
            private_dir(&root.join(dir))?;
        }
        let mut service = OnionServerConfig::new(root.join("state"), root.join("cache"));
        let legacy = OnionServer::provision_identity(&service)?;
        let path = root.join("worker.toml");
        let fixture = |locator: &OnionLocator| {
            format!(
                r#"version = 1
profile = "fixture"
fleet = "fixture"
journal = "{root}/worker.json"
hosted_session_instance = "fixture-session"
service_peers = []
auth_socket = "{root}/auth.sock"
auth_peer_uid = 1
netsec_socket = "{root}/netsec.sock"
netsec_peer_uid = 1
service_state = "{root}/state"
service_cache = "{root}/cache"
outbound_state = "{root}/outbound"
outbound_cache = "{root}/outbound-cache"
[local]
role = "worker"
node = "fixture-worker"
key_blake3 = "{pin}"
onion = "{locator}"
"#,
                root = root.display(),
                pin = "11".repeat(32),
            )
        };
        fs::write(&path, fixture(&legacy))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(require_independent_control(&path).is_err());
        let (_, _, managed) = read_service(&path, false)?;
        assert_eq!(managed.nickname, harw_onion::DEFAULT_NICKNAME);
        assert_eq!(managed.expected_locator.as_ref(), Some(&legacy));

        // Selecting another nickname must neither generate a key nor fall back.
        let option = "service_nickname = \"harw-fleet-control\"\n";
        service.nickname = CONTROL_NICKNAME.to_owned();
        fs::write(&path, format!("{option}{}", fixture(&legacy)))?;
        assert!(require_independent_control(&path).is_err());
        assert!(OnionServer::stored_identity(&service)?.is_none());
        let dedicated = OnionServer::provision_identity(&service)?;
        assert!(require_independent_control(&path).is_err());
        let current = format!("{option}{}", fixture(&dedicated));
        fs::write(&path, &current)?;
        require_independent_control(&path)?;
        let (_, _, pinned) = read_service(&path, true)?;
        assert_eq!(pinned.expected_locator, Some(dedicated));
        assert_eq!(pinned.nickname, CONTROL_NICKNAME);

        fs::write(&path, current.replace(CONTROL_NICKNAME, "other-control"))?;
        assert!(read_service(&path, false).is_err());
        fs::write(
            &path,
            current.replace("hosted_session_instance = \"fixture-session\"\n", ""),
        )?;
        assert!(read_service(&path, false).is_err());
        fs::write(&path, fixture(&legacy))?;
        assert!(read_service(&path, true).is_err());
        assert_eq!(OnionServer::stored_identity(&managed)?, Some(legacy));
        Ok(())
    }

    fn address_key() -> TestResult<Vec<u8>> {
        use aws_lc_rs::signature::{KeyPair as _, ML_DSA_87_SIGNING, PqdsaKeyPair};
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        Ok(key.public_key().as_ref().to_vec())
    }

    #[test]
    fn an_address_key_needs_a_hub_peer_its_own_key_and_separate_state() -> TestResult {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("role");
        let state = base.join("addresses");
        for dir in ["", "state", "cache", "outbound", "outbound-cache"] {
            private_dir(&root.join(dir))?;
        }
        private_dir(&state)?;
        let service = OnionServerConfig::new(root.join("state"), root.join("cache"));
        let locator = OnionServer::provision_identity(&service)?;
        let address = hex_text(&address_key()?);
        let surrender = hex_text(&address_key()?);
        let path = root.join("worker.toml");
        let read = |top: &str, peer: &str| -> TestResult<Result<Config, String>> {
            let source = format!(
                r#"{top}version = 1
profile = "fixture"
fleet = "fixture"
journal = "{root}/worker.json"
auth_socket = "{root}/auth.sock"
auth_peer_uid = 1
netsec_socket = "{root}/netsec.sock"
netsec_peer_uid = 1
service_state = "{root}/state"
service_cache = "{root}/cache"
outbound_state = "{root}/outbound"
outbound_cache = "{root}/outbound-cache"
[local]
role = "worker"
node = "fixture-worker"
key_blake3 = "{pin}"
onion = "{locator}"
{peer}"#,
                root = root.display(),
                pin = "11".repeat(32),
            );
            fs::write(&path, source)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(read_service(&path, false).map(|(config, _, _)| config))
        };
        let peer = |role: &str, surrender: &str, address: &str| {
            format!(
                "[[service_peers]]\nrole = \"{role}\"\nnode = \"fixture-hub\"\n\
                 key_blake3 = \"{}\"\nonion = \"{locator}\"\n{surrender}{address}",
                "22".repeat(32),
            )
        };
        let key = |table: &str, text: &str| {
            format!("[service_peers.{table}]\nversion = 1\npublic_key_hex = \"{text}\"\n")
        };
        let top = |state: &Path| format!("address_state = \"{}\"\n", state.display());
        let surrender_key = key("surrender_key", &surrender);
        let addressed = peer("hub_candidate", &surrender_key, &key("address_key", &address));

        // An earlier configuration keeps its exact meaning.
        let old = read("", &peer("hub_candidate", &surrender_key, ""))??;
        assert!(old.address_state.is_none() && old.service_peers[0].address_key.is_none());
        let new = read(&top(&state), &addressed)??;
        assert!(new.service_peers[0].address_authority()?.is_some());

        assert!(read("", &addressed)?.is_err());
        assert!(read(&top(&state), &peer("hub_candidate", &surrender_key, ""))?.is_err());
        for overlapping in [&base, &root, &root.join("state"), &state.join("missing")] {
            assert!(read(&top(overlapping), &addressed)?.is_err());
        }
        for refused in [
            peer("worker", "", &key("address_key", &address)),
            peer(
                "hub_candidate",
                &surrender_key,
                &key("address_key", &surrender),
            ),
            peer(
                "hub_candidate",
                &surrender_key,
                &key("address_key", &address[2..]),
            ),
        ] {
            assert!(read(&top(&state), &refused)?.is_err());
        }
        Ok(())
    }

    fn hex_text(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn a_dial_follows_the_pinned_chain_and_never_a_damaged_one() -> TestResult {
        let temp = tempfile::tempdir()?;
        let state = temp.path().canonicalize()?;
        private_dir(&state)?;
        let onion = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
        let transport = vec![7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let service = Service {
            role: Role::HubCandidate,
            node: "fixture-hub".into(),
            key_blake3: hex_text(&node_key_fingerprint(&transport).ok_or("transport key")?),
            onion: onion.into(),
            surrender_key: Some(SurrenderKey {
                version: NonZeroU32::MIN,
                public_key_hex: hex_text(&address_key()?),
            }),
            address_key: Some(AddressKey {
                version: NonZeroU32::MIN,
                public_key_hex: hex_text(&address_key()?),
            }),
        };
        let binding = service.binding()?;
        let enroll = || service.address_enrollment("fixture", &binding, Some(&transport));
        assert!(
            service
                .address_enrollment("fixture", &binding, None)
                .is_err()
        );
        let trusted = |address| TrustedService {
            role: Role::HubCandidate,
            binding: binding.clone(),
            surrender_verifier: None,
            address,
        };
        // Without a key the paired address stays the only target.
        assert!(trusted(None).dial_endpoint(None).as_ref() == Some(&binding));

        let enrollment = enroll()?.ok_or("address enrollment")?;
        let hub = trusted(Some(enrollment.clone()));
        assert!(hub.dial_endpoint(None).is_none());
        let pins = mount_address(&state, &binding, enrollment.clone(), || true)?;
        assert!(hub.dial_endpoint(Some(&pins)).as_ref() == Some(&binding));
        drop(pins);
        let pins = mount_address(&state, &binding, enrollment.clone(), || true)?;
        assert_eq!(pins.state()?.active_generation, 1);

        let root = fs::read_dir(&state)?.next().ok_or("peer state")??.path();
        let journal = root.join("pins/routes-v1.json");
        fs::write(&journal, b"{}")?;
        assert!(hub.dial_endpoint(Some(&pins)).is_none());
        drop(pins);
        assert!(mount_address(&state, &binding, enrollment.clone(), || true).is_err());
        // A floor without its journal is a loss and never a fresh start.
        fs::rename(root.join("pins"), root.join("lost"))?;
        assert!(mount_address(&state, &binding, enrollment, || true).is_err());
        Ok(())
    }

    #[test]
    fn only_a_distinct_control_nickname_fits_the_static_client_inventory() -> TestResult {
        use crate::onion_internal::{DUAL_LIMITS, MANAGED_CLIENT_LIMIT};
        use harw_onion::{
            OnionPlane, OnionServiceId, OnionServiceManager, OnionServiceSpec,
            rotation::LocatorGeneration,
        };

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        private_dir(&root)?;
        let service =
            |id: &str, plane: OnionPlane, nickname: &str| -> TestResult<OnionServiceSpec> {
                let path = root.join(id);
                let mut config = OnionServerConfig::new(path.join("state"), path.join("cache"));
                private_dir(&config.state_dir)?;
                private_dir(&config.cache_dir)?;
                config.nickname = nickname.to_owned();
                config.expected_locator = Some(OnionServer::provision_identity(&config)?);
                if plane == OnionPlane::Client {
                    config.limits.max_circuits = MANAGED_CLIENT_LIMIT;
                    config.limits.max_streams = MANAGED_CLIENT_LIMIT;
                } else {
                    cap_control(&mut config.limits);
                }
                Ok(OnionServiceSpec {
                    id: OnionServiceId::new(id)?,
                    plane,
                    locator_generation: LocatorGeneration::FIRST,
                    config,
                })
            };
        let client = service(
            harw_protocol::channel::CLIENT_ONION_SERVICE,
            OnionPlane::Client,
            harw_onion::DEFAULT_NICKNAME,
        )?;
        let mut control = service(CONTROL_NICKNAME, OnionPlane::Internal, CONTROL_NICKNAME)?;
        OnionServiceManager::new(DUAL_LIMITS, [client.clone(), control.clone()])?;
        control.config.nickname = harw_onion::DEFAULT_NICKNAME.to_owned();
        assert!(OnionServiceManager::new(DUAL_LIMITS, [client, control]).is_err());
        Ok(())
    }

    #[test]
    fn hosted_control_preserves_smaller_caps_and_the_client_budget() {
        use crate::onion_internal::{DUAL_LIMITS, MANAGED_CLIENT_LIMIT};
        let mut limits = harw_onion::AcceptLimits::default();
        cap_control(&mut limits);
        assert_eq!((limits.max_circuits, limits.max_streams), (24, 24));
        assert_eq!(
            limits.max_circuits + MANAGED_CLIENT_LIMIT,
            DUAL_LIMITS.circuits
        );
        assert_eq!(
            limits.max_streams + MANAGED_CLIENT_LIMIT,
            DUAL_LIMITS.streams
        );
        limits.max_circuits = 6;
        limits.max_streams = 12;
        let smaller = limits;
        cap_control(&mut limits);
        assert_eq!(limits, smaller);
    }
}
