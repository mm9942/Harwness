//! Starts the worker of an admitted remote child and stops it afterwards.
//! One container per attempt runs through the existing job runtime, and only
//! an operator launch profile selects this at all. Image, program, network,
//! limits and idle time come from that profile and never from the child.
//!
//! The worker's keys and credentials are fresh per attempt and reach the
//! container only over its stdin. A start whose end is not proven stays
//! `uncertain`. It is never repeated and it blocks every further start.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read as _, Write as _},
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    pin::Pin as Pinned,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_agent_artifact::{ArtifactDigest, TransportProfile};
use harw_config::{ModelToml, ProviderToml};
use harw_fsutil::{OpenMode, entry_type_at, mkdir_at, open_beneath, unlink_at};
use harw_job_executor_oci::{
    EngineKind, ImageDigest, OciConfig, OciExecutor, PeerPolicy, PoolKey, WarmPool,
};
use harw_job_runtime::{
    Coordinator, CoordinatorConfig, JobSpec, JobSpecEnvelope, Persistence, ResourceRequest,
    RunnerId, SandboxProfileName, SandboxRequirement, SubmitOptions,
    coordinator::{HandedStdio, OutputCapture, StdioHandoff},
};
use harw_job_store::{FsJobRecordStore, RecordLock, RecordStore};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_onion::{OnionPublication, OnionPublisherStatus};
use harw_protocol::{
    e2ee::{
        SealedControlPlane,
        child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION},
        context::{ControlFence, SealedControlContext},
        credential::{EndpointPurposes, EndpointRole, MESSAGE_PUBLIC_KEY_BYTES},
    },
    internal_probe::runtime::{Permit, Policy, WorkerProfile},
};
use harw_runtime::deployment::network::MountedNetworkWorker;
use harw_session_host::SessionHost;
use harw_session_remote::endpoint_credentials::{
    AttemptIssue, EndpointIssue, EndpointIssuer, EndpointScope, SealedMessageSigner,
    SealedRecipientKey,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, NodeId, SessionId, TenantId, WorkId, WorkspaceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, spawn_blocking},
    time::Instant,
};
use zeroize::Zeroizing;

use crate::{
    job_worker::native_worker,
    onion_rollover::PrivateDirectory,
    session_listener::OnionPublicationStatus,
    session_serve_remote::{EmbeddedPublication, EmbeddedSource},
};

const MAX_PROFILE: usize = 64 * 1024;
const MAX_TASK: usize = 16 * 1024;
const MAX_ISSUER_RECORD: usize = 8192;
const SEED: usize = 32;
/// ML-DSA-65 signature of the publisher over the worker artifact.
const ARTIFACT_SIGNATURE: usize = 3309;
/// Slots the gateway scans for attempt grants.
const SLOTS: u8 = 16;
/// The worker gives up its own boot after this time.
const MAX_BOOT_SECONDS: u32 = 240;

const KIND: &str = "worker_launch";
const ACTIVE: &str = "active";
const RUNNER: &str = "remote-worker-";
/// Sidecars of the owner's job. This module only reads them.
const RESERVED: &str = "worker_reserved";
const BOOT: &str = "worker_boot";
const RESULT: &str = "worker_result";

const GRANT: &str = "grant.toml";
const PENDING_GRANT: &str = "grant.pending";
const CHANNELS: &str = "channels.toml";
/// Everything beside the grant that one attempt leaves in the slot.
const SLOT_FILES: [&str; 6] = [
    "sender-transport.pub",
    "issuer.pub",
    "sender.credential",
    "recipient.credential",
    "recipient-signing.seed",
    PENDING_GRANT,
];

const POLL: Duration = Duration::from_millis(250);
/// Time beyond the engine's own stop grace until an end counts as unproven.
const STOP_MARGIN: Duration = Duration::from_secs(10);

type Seed = Zeroizing<[u8; SEED]>;
type Current = Arc<dyn Fn() -> bool + Send + Sync>;

/// Names the launch profile inside the pinned child policy.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LaunchRef {
    path: PathBuf,
    digest: ContentDigest,
}

/// The part of the child policy a launch depends on.
#[derive(Clone)]
pub(super) struct Terms {
    pub revision: NonZeroU64,
    pub tenant: TenantId,
    pub workspace: WorkspaceId,
    pub root: SessionId,
    pub job_root: PathBuf,
    pub worker: NodeId,
    pub worker_key: ContentDigest,
    pub permit: Permit,
    pub wall_seconds: NonZeroU32,
    pub valid_until_ms: NonZeroU64,
}

fn default_network() -> String {
    "bridge".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    engine: EngineKind,
    socket: PathBuf,
    /// Absent means that the engine must run as this very user.
    #[serde(default)]
    peer_uid: Option<u32>,
    image: ImageDigest,
    /// Absolute path of the native worker inside the image.
    program: String,
    #[serde(default = "default_network")]
    network: String,
    memory_bytes: NonZeroU64,
    pids: NonZeroU32,
    stop_grace_seconds: NonZeroU32,
    executable: ArtifactDigest,
    publisher_key: PathBuf,
    signature: PathBuf,
    slot: u8,
    state: PathBuf,
    issuer_directory: PathBuf,
    owner_node: NodeId,
    owner_transport_key: PathBuf,
    enrollment_revision: NonZeroU64,
    policy_revision: NonZeroU64,
    worker_transport_key: PathBuf,
    worker_transport_seed: PathBuf,
    provider: ProviderToml,
    model: ModelToml,
    task: PathBuf,
    boot_seconds: NonZeroU32,
    drain_seconds: u32,
    /// How long a verified image stays trusted. Never a running worker.
    idle_seconds: u32,
    #[serde(default)]
    body_bytes: Option<NonZeroU32>,
    #[serde(default)]
    progress: bool,
    #[serde(default)]
    questions: Option<Questions>,
    #[serde(default)]
    messages: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Questions {
    seconds: NonZeroU32,
    approvals: bool,
}

impl Document {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        if text.trim_start().starts_with('{') {
            serde_json::from_str(text).ok()
        } else {
            toml::from_str(text).ok()
        }
    }

    /// The exact permit of the policy, its lookup and result, and what the
    /// operator adds, in the order both sides require.
    fn grants(&self, permit: &Permit) -> Vec<Permit> {
        let mut grants = vec![
            permit.clone(),
            Permit::Reconcile {
                subject: NonZeroU32::MIN,
            },
            Permit::WorkerResult,
        ];
        grants.extend(self.body_bytes.map(|bytes| Permit::WorkerBody { bytes }));
        grants.extend(self.progress.then_some(Permit::WorkerProgress));
        grants.extend(
            self.questions
                .as_ref()
                .map(|questions| Permit::WorkerQuestions {
                    seconds: questions.seconds,
                    approvals: questions.approvals,
                }),
        );
        grants.extend(self.messages.then_some(Permit::WorkerMessages));
        grants
    }
}

/// The route conditions the worker applies itself. Its model must need no
/// credential, because the launcher has no way to hand one over.
fn route_admitted(agent: &str, provider: &ProviderToml, model: &ModelToml) -> bool {
    provider.auth.is_none()
        && provider.auth_header.as_deref() == Some("none")
        && provider.api != "anthropic-messages"
        && provider.enabled
        && provider.headers.is_empty()
        && provider.api_key.is_none()
        && !provider.gateway_identity_headers
        && !provider.allow_insecure_lan
        && model.provider == provider.name
        && !provider.name.trim().is_empty()
        && !model.id.trim().is_empty()
        && model.max_tokens != Some(0)
        && (provider.models.is_empty() || provider.models.contains(&model.id))
        && provider.origin_allowlist.channels.is_empty()
        && (provider.origin_allowlist.agents.is_empty()
            || provider
                .origin_allowlist
                .agents
                .iter()
                .any(|id| id == agent))
        && provider.validate().is_ok()
        && model.validate().is_ok()
        && harw_provider_http::ExactRequestAdmission::effective_endpoint(provider).is_ok()
}

type Revision = (u64, u64, u64, i64, i64);

/// One private file of the profile, fixed to the revision read at start.
struct Pin {
    path: PathBuf,
    revision: Revision,
}

impl Pin {
    fn open(path: &Path) -> Option<(PrivateDirectory, File, Revision)> {
        let directory = PrivateDirectory::open(path.parent()?).ok()?;
        let file = directory.file(path.file_name()?.to_str()?).ok()??;
        let metadata = file.metadata().ok()?;
        let revision = (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        );
        Some((directory, file, revision))
    }

    fn read(path: &Path, limit: usize) -> Option<(Self, Zeroizing<Vec<u8>>)> {
        let (directory, file, revision) = Self::open(path)?;
        // Reserved up front so that a seed is never copied by a reallocation.
        let mut bytes = Zeroizing::new(Vec::with_capacity(limit + 1));
        (&file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let name = path.file_name()?.to_str()?;
        (bytes.len() <= limit
            && bytes.len() as u64 == revision.2
            && directory.same_file(name, &file).ok()?)
        .then_some((
            Self {
                path: path.to_owned(),
                revision,
            },
            bytes,
        ))
    }

    fn exact(path: &Path, size: usize) -> Option<(Self, Zeroizing<Vec<u8>>)> {
        Self::read(path, size).filter(|(_, bytes)| bytes.len() == size)
    }

    fn current(&self) -> bool {
        Self::open(&self.path).is_some_and(|(_, _, revision)| revision == self.revision)
    }

    /// The pinned seed again. A replaced file is refused.
    fn seed(&self) -> Option<Seed> {
        let (pin, bytes) = Self::exact(&self.path, SEED)?;
        let mut seed = Seed::new([0; SEED]);
        seed.copy_from_slice(&bytes);
        (pin.revision == self.revision).then_some(seed)
    }
}

/// Public description beside the issuer seed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuerRecord {
    format: u32,
    issuer: String,
    issuer_version: NonZeroU32,
    deployment: String,
    tenant: String,
    plane: String,
    public_key: ContentDigest,
}

impl IssuerRecord {
    fn key(&self, seed: &[u8; SEED]) -> Option<EndpointIssuer> {
        EndpointIssuer::from_seed(
            EndpointScope {
                deployment: &self.deployment,
                tenant: &self.tenant,
                plane: SealedControlPlane::AgentInternal,
            },
            &self.issuer,
            self.issuer_version,
            seed,
        )
        .ok()
    }
}

fn apart(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

/// The operator's launch profile with every file it names, checked and
/// pinned. Seeds are read again only when an attempt needs them.
pub(super) struct Profile {
    document: Document,
    /// The slot of the live attempt directory this launcher fills.
    slot: PathBuf,
    issuer: IssuerRecord,
    issuer_seed: Pin,
    issuer_public: Vec<u8>,
    worker_seed: Pin,
    worker_public: Vec<u8>,
    owner_public: Vec<u8>,
    owner_key: ContentDigest,
    publisher: Vec<u8>,
    signature: Vec<u8>,
    task: Vec<u8>,
    pins: Vec<Pin>,
}

impl Profile {
    /// `None` for anything that is missing, foreign, changed or refused.
    pub(super) fn load(reference: &LaunchRef, terms: &Terms, attempts: &Path) -> Option<Self> {
        let (pin, bytes) = Pin::read(&reference.path, MAX_PROFILE)?;
        if ContentDigest::of(&bytes) != reference.digest {
            return None;
        }
        let document = Document::parse(&bytes)?;
        let Permit::StartWorker {
            profile: WorkerProfile::AgentOutbound,
            agent,
            task: expected,
            max_seconds,
            ..
        } = &terms.permit
        else {
            return None;
        };
        let boot = document.boot_seconds.get();
        let directories = [
            document.state.as_path(),
            document.issuer_directory.as_path(),
            terms.job_root.as_path(),
            attempts,
        ];
        if document.version != 1
            || !document.socket.is_absolute()
            || !document.program.starts_with('/')
            || document.slot >= SLOTS
            || boot > MAX_BOOT_SECONDS
            || boot
                .checked_add(max_seconds.get())
                .is_none_or(|needed| needed > terms.wall_seconds.get())
            || document.owner_node == terms.worker
            || !route_admitted(agent, &document.provider, &document.model)
            || directories
                .iter()
                .enumerate()
                .any(|(index, path)| directories[..index].iter().any(|other| !apart(path, other)))
        {
            return None;
        }
        PrivateDirectory::open(&document.state).ok()?;
        let slot = attempts.join(document.slot.to_string());
        PrivateDirectory::open(&slot).ok()?;

        let mut pins = vec![pin];
        let mut material = |path: &Path, size: usize| {
            let (pin, bytes) = Pin::exact(path, size)?;
            pins.push(pin);
            Some(bytes.to_vec())
        };
        let publisher = material(&document.publisher_key, MESSAGE_PUBLIC_KEY_BYTES)?;
        let signature = material(&document.signature, ARTIFACT_SIGNATURE)?;
        let owner_public = material(&document.owner_transport_key, ML_DSA_65_PUBLIC_KEY_LEN)?;
        let worker_public = material(&document.worker_transport_key, ML_DSA_65_PUBLIC_KEY_LEN)?;
        let issuer_public = material(
            &document.issuer_directory.join("issuer.pub"),
            MESSAGE_PUBLIC_KEY_BYTES,
        )?;
        let (pin, task) = Pin::read(&document.task, MAX_TASK)?;
        pins.push(pin);
        let (pin, record) = Pin::read(
            &document.issuer_directory.join("issuer.json"),
            MAX_ISSUER_RECORD,
        )?;
        pins.push(pin);
        let issuer: IssuerRecord = serde_json::from_slice(&record).ok()?;
        let (issuer_seed, _) = Pin::exact(&document.issuer_directory.join("issuer.seed"), SEED)?;
        let (worker_seed, _) = Pin::exact(&document.worker_transport_seed, SEED)?;

        let issuer_key = issuer.key(&issuer_seed.seed()?)?;
        let worker_key =
            PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &worker_seed.seed()?[..]).ok()?;
        let owner_key = ContentDigest::of(&owner_public);
        if issuer.format != 1
            || issuer.plane != "agent-internal"
            || issuer.tenant != terms.tenant.as_str()
            || issuer_public.as_slice() != issuer_key.public_key()
            || issuer.public_key != ContentDigest::of(&issuer_public)
            || worker_key.public_key().as_ref() != worker_public.as_slice()
            || node_key_fingerprint(&worker_public)? != *terms.worker_key.as_bytes()
            || node_key_fingerprint(&owner_public)? != *owner_key.as_bytes()
            || owner_key == terms.worker_key
            || task.is_empty()
            || ContentDigest::of(&task) != *expected
        {
            return None;
        }
        let this = Self {
            slot,
            issuer,
            issuer_seed,
            issuer_public,
            worker_seed,
            worker_public,
            owner_public,
            owner_key,
            publisher,
            signature,
            task: task.to_vec(),
            pins,
            document,
        };
        // Refuse unusable limits, networks and grants now, not at the first
        // child.
        this.engine(RUNNER)?;
        let sample = Policy {
            revision: terms.revision,
            context: terms.worker_key,
            lease_commitment: terms.worker_key,
            runtime: None,
            root: terms.root.clone(),
            child: SessionId::new(),
            parent: terms.root.clone(),
            work_id: WorkId::new(),
            attempt: NonZeroU32::MIN,
            owner_epoch: NonZeroU64::MIN,
            valid_until_ms: terms.valid_until_ms,
            grants: this.document.grants(&terms.permit),
        };
        (sample.worker() && sample.valid()).then_some(this)
    }

    pub(super) fn current(&self) -> bool {
        self.pins
            .iter()
            .chain([&self.issuer_seed, &self.worker_seed])
            .all(Pin::current)
    }

    fn engine(&self, runner: &str) -> Option<OciExecutor> {
        let document = &self.document;
        let mut config = OciConfig::new(
            document.socket.clone(),
            document.engine,
            runner,
            &self.issuer.tenant,
        )
        .with_image(SandboxProfileName::WorkspaceBuild, document.image.clone());
        config.peer = document
            .peer_uid
            .map_or(PeerPolicy::SameUser, PeerPolicy::Uid);
        config.stop_grace_secs = document.stop_grace_seconds.get();
        config.network = Some(document.network.clone());
        // The native worker ends its session in order only on this signal.
        config.stop_signal = Some("SIGINT".to_owned());
        OciExecutor::new(config).ok()
    }

    fn store(&self) -> Option<FsJobRecordStore> {
        PrivateDirectory::open(&self.document.state).ok()?;
        FsJobRecordStore::create_ambient(&self.document.state.join("jobs")).ok()
    }

    fn coordinator(&self, executor: OciExecutor, runner: &str) -> Option<Runtime> {
        let mut config =
            CoordinatorConfig::new(RunnerId::new(runner).ok()?, self.document.state.clone());
        // What the worker prints never reaches a record of the owner.
        config.output_capture = OutputCapture::new(0, 0);
        Coordinator::new(self.store()?, executor, config).ok()
    }

    fn stop_limit(&self) -> Duration {
        Duration::from_secs(u64::from(self.document.stop_grace_seconds.get())) + STOP_MARGIN
    }

    fn channels(&self) -> PathBuf {
        self.document.state.join("channels")
    }

    fn pool_key(&self) -> PoolKey {
        PoolKey::new(
            &self.issuer.tenant,
            self.document.image.clone(),
            SandboxProfileName::WorkspaceBuild,
        )
    }
}

type Runtime = Coordinator<FsJobRecordStore, OciExecutor>;

/// Verified images only. It never holds a running or a used container.
static POOL: Mutex<Option<WarmPool>> = Mutex::new(None);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Admitted,
    Booting,
    Provisioned,
    Authenticated,
    Executing,
    Handoff,
    Draining,
    Stopped,
    Failed,
    Uncertain,
}

impl State {
    fn terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }

    /// Only forward. Whatever is uncertain can still be proven to be gone.
    fn admits(self, next: Self) -> bool {
        match self {
            Self::Stopped | Self::Failed => false,
            Self::Uncertain => next == Self::Stopped,
            _ => next as u8 > self as u8,
        }
    }

    /// The name under which the parent sees this state, if it does.
    fn stage(self) -> Option<&'static str> {
        match self {
            Self::Booting => Some("booting"),
            Self::Provisioned => Some("provisioned"),
            Self::Authenticated => Some("authenticated"),
            Self::Executing => Some("executing"),
            Self::Handoff => Some("handoff"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cause {
    BootTimeout,
    Cancelled,
    Withdrawn,
    GatewayRestart,
    Refused,
    WorkerExit,
}

/// `absent` is `None` if the engine could not answer, which proves nothing.
fn verdict(absent: Option<bool>, cause: Option<Cause>) -> State {
    match (absent, cause) {
        (Some(true), Some(Cause::BootTimeout | Cause::Refused | Cause::WorkerExit)) => {
            State::Failed
        }
        (Some(true), _) => State::Stopped,
        _ => State::Uncertain,
    }
}

/// Durable trace of one launch. It holds no credential, task or address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    key: String,
    state: State,
    runner: String,
    engine: EngineKind,
    socket: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cause: Option<Cause>,
}

impl Record {
    fn read<R>(store: &RecordStore<R>, name: &str) -> Option<Option<Self>> {
        let Some(bytes) = store.read_sidecar(KIND, name).ok()? else {
            return Some(None);
        };
        let record: Self = serde_json::from_slice(&bytes).ok()?;
        (record.version == 1).then_some(Some(record))
    }
}

/// The launch record while its locks are held.
struct Ledger {
    store: FsJobRecordStore,
    record: Record,
    _locks: [RecordLock; 2],
}

impl Ledger {
    /// Refuses a second start for the attempt in every state of the first
    /// one, and any start while an earlier worker is not proven to be gone.
    fn admit(profile: &Profile, key: &str) -> Option<Self> {
        let store = profile.store()?;
        let records = store.records();
        let locks = [records.lock(ACTIVE).ok()?, records.lock(key).ok()?];
        if records.read_sidecar(KIND, key).ok()?.is_some()
            || Record::read(records, ACTIVE)?.is_some_and(|last| !last.state.terminal())
        {
            return None;
        }
        let this = Self {
            record: Record {
                version: 1,
                key: key.to_owned(),
                state: State::Admitted,
                runner: format!("{RUNNER}{key}"),
                engine: profile.document.engine,
                socket: profile.document.socket.clone(),
                cause: None,
            },
            store,
            _locks: locks,
        };
        this.write()?;
        Some(this)
    }

    /// The last launch of an earlier gateway process, if there was one.
    fn resume(profile: &Profile) -> Option<Option<Self>> {
        let store = profile.store()?;
        let records = store.records();
        let active = records.lock(ACTIVE).ok()?;
        let Some(record) = Record::read(records, ACTIVE)? else {
            return Some(None);
        };
        let locks = [active, records.lock(&record.key).ok()?];
        Some(Some(Self {
            store,
            record,
            _locks: locks,
        }))
    }

    fn advance(&mut self, state: State, cause: Option<Cause>) -> Option<()> {
        if !self.record.state.admits(state) {
            return None;
        }
        self.record.state = state;
        self.record.cause = cause;
        self.write()
    }

    fn write(&self) -> Option<()> {
        let bytes = serde_json::to_vec(&self.record).ok()?;
        let records = self.store.records();
        for name in [self.record.key.as_str(), ACTIVE] {
            records.write_sidecar(KIND, name, &bytes).ok()?;
        }
        Some(())
    }
}

/// Where the worker reaches this gateway, taken from the live publication.
#[derive(Clone, Serialize)]
struct Destination {
    service: String,
    locator: String,
    generation: NonZeroU64,
}

enum Address {
    Fixed(OnionPublicationStatus),
    Managed(EmbeddedSource),
}

/// Facts of the running gateway that no profile or child can supply.
pub(super) struct Gateway {
    host: SessionHost,
    internal: Address,
}

static GATEWAY: OnceLock<Gateway> = OnceLock::new();

impl Gateway {
    pub(super) fn new(host: SessionHost, internal: &EmbeddedPublication) -> Self {
        Self {
            host,
            internal: match &internal.managed {
                Some((_, source)) => Address::Managed(source.clone()),
                None => Address::Fixed(internal.status.clone()),
            },
        }
    }

    pub(super) fn install(self) -> bool {
        GATEWAY.set(self).is_ok()
    }

    fn publication(&self) -> Option<OnionPublication> {
        match &self.internal {
            Address::Managed(source) => source(),
            Address::Fixed(status) => match &*status.borrow() {
                OnionPublisherStatus::Published(launch) => Some(launch.clone()),
                _ => None,
            },
        }
        .filter(OnionPublication::is_live)
    }

    /// The address and the owner epoch of this host.
    fn current(&self) -> Option<(Destination, NonZeroU64)> {
        if self.host.is_draining() {
            return None;
        }
        let publication = self.publication()?;
        let destination = Destination {
            service: publication.service_id().as_str().to_owned(),
            locator: publication.locator().to_string(),
            generation: NonZeroU64::new(publication.locator_generation().get())?,
        };
        Some((destination, NonZeroU64::new(self.host.epoch())?))
    }
}

/// One admitted and leased attempt whose worker is to be started.
pub(super) struct Attempt {
    pub profile: Arc<Profile>,
    pub terms: Terms,
    pub child: SessionId,
    pub parent: SessionId,
    pub work: WorkId,
    /// Commitment and epoch of the held job lease, and when it ends.
    pub lease: ContentDigest,
    pub lease_epoch: u64,
    pub lease_until: Timestamp,
    pub stop: Timestamp,
    pub current: Current,
}

fn random<const N: usize>() -> Option<Zeroizing<[u8; N]>> {
    let mut bytes = Zeroizing::new([0; N]);
    getrandom::fill(&mut bytes[..]).ok()?;
    Some(bytes)
}

fn serial() -> Option<NonZeroU64> {
    NonZeroU64::new(u64::from_be_bytes(*random()?))
}

fn millis(time: Timestamp) -> Option<u64> {
    u64::try_from(time.as_millisecond()).ok()
}

/// Fresh message keys of one endpoint.
struct Keys {
    seed: Seed,
    signing: Vec<u8>,
    recipient: Vec<u8>,
}

impl Keys {
    fn fresh() -> Option<Self> {
        let seed: Seed = random()?;
        let recipient: Seed = random()?;
        Some(Self {
            signing: SealedMessageSigner::from_seed(NonZeroU32::MIN, &seed)
                .ok()?
                .public_key()
                .to_vec(),
            // Direct attempts seal nothing to this key, so its seed ends here.
            recipient: SealedRecipientKey::from_seed(NonZeroU32::MIN, &recipient)
                .ok()?
                .public_key()
                .to_vec(),
            seed,
        })
    }
}

/// One endpoint as the worker's settings name it.
#[derive(Clone, Copy, Serialize)]
struct Endpoint<'a> {
    node: &'a NodeId,
    transport_key: ContentDigest,
    credential: ContentDigest,
    signing_version: NonZeroU32,
    recipient_version: NonZeroU32,
    revision: NonZeroU64,
}

#[derive(Serialize)]
struct WorkerSettings<'a> {
    directory: &'static str,
    issuer: &'a str,
    issuer_version: NonZeroU32,
    deployment: &'a str,
    tenant: &'a str,
    workspace: &'a str,
    runtime_instance: &'a str,
    grant_revision: NonZeroU64,
    policy_revision: NonZeroU64,
    valid_until_ms: NonZeroU64,
    context_id: ContentDigest,
    local_transport: bool,
    /// The section is required and stays empty: no AuthHub.
    infrastructure: BTreeMap<String, String>,
    outbound: &'a Destination,
    sender: Endpoint<'a>,
    recipient: Endpoint<'a>,
    policy: &'a Policy,
    provider: &'a ProviderToml,
    model: &'a ModelToml,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Role<'a> {
    Owner,
    Runtime {
        instance: &'a str,
        work_id: &'a str,
        attempt: NonZeroU32,
    },
}

#[derive(Serialize)]
struct Enrollment<'a> {
    session: &'a SessionId,
    #[serde(flatten)]
    endpoint: Endpoint<'a>,
    role: Role<'a>,
}

#[derive(Serialize)]
struct Grant<'a> {
    issuer: &'a str,
    issuer_version: NonZeroU32,
    deployment: &'a str,
    tenant: &'a str,
    workspace: &'a str,
    root: &'a SessionId,
    context_id: ContentDigest,
    grant_revision: NonZeroU64,
    policy_revision: NonZeroU64,
    work_id: &'a str,
    attempt: NonZeroU32,
    owner_epoch: NonZeroU64,
    valid_until_ms: NonZeroU64,
    sender: Enrollment<'a>,
    recipient: Enrollment<'a>,
}

/// What the live attempt directory expects as `grant.toml`.
#[derive(Serialize)]
struct SlotGrant<'a> {
    job_root: &'a Path,
    lease_commitment: ContentDigest,
    channels: &'a Path,
    grant: Grant<'a>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    directory: &'a Path,
    policy: &'a Policy,
}

type Files = Vec<(&'static str, Zeroizing<Vec<u8>>)>;

/// Everything issued for one attempt. Neither the issuer seed nor the owner's
/// signing seed is part of the worker's files.
struct Material {
    worker: Files,
    slot: Files,
    channels: String,
    grant: String,
}

struct Prepared {
    runtime: Runtime,
    executor: OciExecutor,
    envelope: JobSpecEnvelope,
    bundle: Zeroizing<Vec<u8>>,
}

impl Attempt {
    fn key(&self) -> Option<String> {
        native_worker::slot(&self.work, NonZeroU32::MIN)
    }

    fn current(&self) -> bool {
        (self.current)() && Timestamp::now() < self.stop
    }

    /// Everything before the engine is asked to start something.
    fn prepare(&self, key: &str) -> Option<Prepared> {
        let profile = &self.profile;
        if !self.current() {
            return None;
        }
        let runner = format!("{RUNNER}{key}");
        let executor = profile.engine(&runner)?;
        let warm = locked(&POOL)
            .as_mut()
            .and_then(|pool| pool.take(&profile.pool_key(), Timestamp::now().as_second()));
        if warm.is_none() {
            executor
                .verify_image(SandboxProfileName::WorkspaceBuild)
                .ok()?;
        }
        let (destination, epoch) = GATEWAY.get()?.current()?;
        let material = self.issue(&destination, epoch, key)?;
        let files: Vec<(&str, &[u8])> = material
            .worker
            .iter()
            .map(|(name, bytes)| (*name, bytes.as_slice()))
            .collect();
        let bundle = MountedNetworkWorker::encode_provision(&files)?;
        let runtime = profile.coordinator(executor.clone(), &runner)?;
        let envelope = self.envelope()?;
        install(profile, key, &material)?;
        Some(Prepared {
            runtime,
            executor,
            envelope,
            bundle,
        })
    }

    /// The container's command. It names files and no content.
    fn envelope(&self) -> Option<JobSpecEnvelope> {
        let document = &self.profile.document;
        let root = MountedNetworkWorker::provision_root();
        let left = self.stop.duration_since(Timestamp::now());
        if !left.is_positive() {
            return None;
        }
        let spec = JobSpec::command(document.program.clone())
            .args(["--interface", "cli"])
            .env("HARW_EMBEDDED_WORKER_PROVISION", "stdin")
            .env(
                "HARW_EMBEDDED_TRANSPORT_CONFIG",
                format!("{root}/deployment.json"),
            )
            .env(
                "HARW_EMBEDDED_PUBLISHER_KEY",
                format!("{root}/publisher.pub"),
            )
            .env(
                "HARW_EMBEDDED_TRANSPORT_PROFILE",
                TransportProfile::AgentOutbound.as_str(),
            )
            .env("HOME", format!("{root}/session"))
            .sandbox(SandboxProfileName::WorkspaceBuild)
            .sandbox_requirement(SandboxRequirement::Required)
            .resources(ResourceRequest {
                memory_max: Some(document.memory_bytes.get()),
                pids_max: Some(document.pids.get()),
                ..ResourceRequest::default()
            })
            .timeout(left)
            .build()
            .ok()?;
        JobSpecEnvelope::new(spec).ok()
    }

    fn issue(
        &self,
        destination: &Destination,
        owner_epoch: NonZeroU64,
        key: &str,
    ) -> Option<Material> {
        let (profile, terms) = (&self.profile, &self.terms);
        let (document, record) = (&profile.document, &profile.issuer);
        let issuer = record.key(&profile.issuer_seed.seed()?)?;
        let version = NonZeroU32::MIN;
        let now = millis(Timestamp::now())?;
        let lease_until = millis(self.lease_until)?;
        let valid_until = NonZeroU64::new(millis(self.stop)?.min(terms.valid_until_ms.get()))?;
        let (worker, owner) = (Keys::fresh()?, Keys::fresh()?);
        let (worker_serial, owner_serial) = (serial()?, serial()?);
        if now >= valid_until.get() || worker_serial == owner_serial {
            return None;
        }
        let instance = ContentDigest::of(&random::<SEED>()?[..]).to_string();
        let context_id = ContentDigest::of(&random::<SEED>()?[..]);
        let purposes = EndpointPurposes::from_bits(EndpointPurposes::DIRECT).ok()?;
        let sender_credential = issuer
            .issue_for_attempt(&AttemptIssue {
                child: &self.child,
                instance: &instance,
                work_id: &self.work,
                attempt: NonZeroU32::MIN,
                owner_epoch,
                lease_until_ms: lease_until,
                now_ms: now,
                node_id: &terms.worker,
                transport_fingerprint: *terms.worker_key.as_bytes(),
                recipient_version: version,
                recipient_public_key: &worker.recipient,
                signing_version: version,
                signing_public_key: &worker.signing,
                purposes,
                enrollment_revision: document.enrollment_revision,
                policy_revision: document.policy_revision,
                serial: worker_serial,
            })
            .ok()?;
        let recipient_credential = issuer
            .issue(&EndpointIssue {
                logical_id: self.parent.as_str(),
                node_id: &document.owner_node,
                transport_fingerprint: *profile.owner_key.as_bytes(),
                role: EndpointRole::Owner {
                    epoch: owner_epoch.get(),
                },
                recipient_version: version,
                recipient_public_key: &owner.recipient,
                signing_version: version,
                signing_public_key: &owner.signing,
                purposes,
                not_before_ms: now,
                not_after_ms: lease_until,
                enrollment_revision: document.enrollment_revision,
                policy_revision: document.policy_revision,
                serial: owner_serial,
            })
            .ok()?;
        let endpoint = |node, transport_key, credential: &[u8]| Endpoint {
            node,
            transport_key,
            credential: ContentDigest::of(credential),
            signing_version: version,
            recipient_version: version,
            revision: document.enrollment_revision,
        };
        let sender = endpoint(&terms.worker, terms.worker_key, &sender_credential);
        let recipient = endpoint(
            &document.owner_node,
            profile.owner_key,
            &recipient_credential,
        );
        // The grant is fenced by the held job lease, the attempt by the epoch
        // of this session host. The two counters are unrelated.
        let grant_revision = NonZeroU64::new(self.lease_epoch)?;
        let context = SealedControlContext {
            context_id: *context_id.as_bytes(),
            plane: SealedControlPlane::AgentInternal,
            deployment: &record.deployment,
            tenant: &record.tenant,
            workspace: terms.workspace.as_str(),
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: sender.credential,
            recipient_credential: recipient.credential,
            sender_signing_version: version,
            recipient_kem_version: version,
            grant_revision,
            policy_revision: document.policy_revision,
            fence: ControlFence::Work {
                work_id: self.work.as_str(),
                attempt: NonZeroU32::MIN,
                owner_epoch,
            },
        }
        .commitment()
        .ok()?;
        let policy = Policy {
            revision: terms.revision,
            context,
            lease_commitment: self.lease,
            runtime: None,
            root: terms.root.clone(),
            child: self.child.clone(),
            parent: self.parent.clone(),
            work_id: self.work.clone(),
            attempt: NonZeroU32::MIN,
            owner_epoch,
            valid_until_ms: valid_until,
            grants: document.grants(&terms.permit),
        };
        if !policy.worker() || policy.bind(context).is_none() {
            return None;
        }

        let settings = toml::to_string(&WorkerSettings {
            directory: MountedNetworkWorker::provision_root(),
            issuer: &record.issuer,
            issuer_version: record.issuer_version,
            deployment: &record.deployment,
            tenant: &record.tenant,
            workspace: terms.workspace.as_str(),
            runtime_instance: &instance,
            grant_revision,
            policy_revision: document.policy_revision,
            valid_until_ms: valid_until,
            context_id,
            local_transport: true,
            infrastructure: BTreeMap::new(),
            outbound: destination,
            sender,
            recipient,
            policy: &policy,
            provider: &document.provider,
            model: &document.model,
        })
        .ok()?;
        let Permit::StartWorker {
            agent, artifact, ..
        } = &terms.permit
        else {
            return None;
        };
        let deployment = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "deployment": "coding",
            "profile": TransportProfile::AgentOutbound.as_str(),
            "bundle": artifact,
            "executable": document.executable,
            "agent": agent,
            "publisher": ContentDigest::of(&profile.publisher),
            "valid_until_ms": valid_until,
            "entry": {"kind": "worker", "settings": ContentDigest::of(settings.as_bytes())},
        }))
        .ok()?;
        let directory = profile.channels().join(key);
        let grant = toml::to_string(&SlotGrant {
            job_root: &terms.job_root,
            lease_commitment: self.lease,
            channels: &directory.join(CHANNELS),
            grant: Grant {
                issuer: &record.issuer,
                issuer_version: record.issuer_version,
                deployment: &record.deployment,
                tenant: &record.tenant,
                workspace: terms.workspace.as_str(),
                root: &terms.root,
                context_id,
                grant_revision,
                policy_revision: document.policy_revision,
                work_id: self.work.as_str(),
                attempt: NonZeroU32::MIN,
                owner_epoch,
                valid_until_ms: valid_until,
                sender: Enrollment {
                    session: &self.child,
                    endpoint: sender,
                    role: Role::Runtime {
                        instance: &instance,
                        work_id: self.work.as_str(),
                        attempt: NonZeroU32::MIN,
                    },
                },
                recipient: Enrollment {
                    session: &self.parent,
                    endpoint: recipient,
                    role: Role::Owner,
                },
            },
        })
        .ok()?;
        let channels = toml::to_string(&Manifest {
            directory: &directory.join("journal"),
            policy: &policy,
        })
        .ok()?;
        let copy = |bytes: &[u8]| Zeroizing::new(bytes.to_vec());
        Some(Material {
            worker: vec![
                ("deployment.json", Zeroizing::new(deployment)),
                ("worker.toml", Zeroizing::new(settings.into_bytes())),
                ("task.txt", copy(&profile.task)),
                ("issuer.pub", copy(&profile.issuer_public)),
                ("sender.credential", copy(&sender_credential)),
                ("recipient.credential", copy(&recipient_credential)),
                ("route-transport.pub", copy(&profile.owner_public)),
                ("sender-signing.seed", copy(&worker.seed[..])),
                ("transport.seed", copy(&profile.worker_seed.seed()?[..])),
                ("artifact.sig", copy(&profile.signature)),
                ("publisher.pub", copy(&profile.publisher)),
            ],
            slot: vec![
                ("sender-transport.pub", copy(&profile.worker_public)),
                ("issuer.pub", copy(&profile.issuer_public)),
                ("sender.credential", Zeroizing::new(sender_credential)),
                ("recipient.credential", Zeroizing::new(recipient_credential)),
                ("recipient-signing.seed", copy(&owner.seed[..])),
            ],
            channels,
            grant,
        })
    }
}

fn write_new(directory: &PrivateDirectory, name: &str, bytes: &[u8]) -> Option<()> {
    let mut file = open_beneath(
        directory.dir.as_fd(),
        Path::new(name),
        OpenMode::write_create_new(0o600),
    )
    .ok()?;
    directory.require_file(&file).ok()?;
    file.write_all(bytes).ok()?;
    file.sync_all().ok()
}

fn subdirectory(parent: &Path, name: &str, fresh: bool) -> Option<PrivateDirectory> {
    let directory = PrivateDirectory::open(parent).ok()?;
    let created = mkdir_at(directory.dir.as_fd(), Path::new(name), 0o700).ok()?;
    if fresh && !created {
        return None;
    }
    PrivateDirectory::open(&parent.join(name)).ok()
}

/// Fill the slot. The gateway reads whatever `grant.toml` it finds, so that
/// name appears last, complete, and never in place of another grant.
fn install(profile: &Profile, key: &str, material: &Material) -> Option<()> {
    let slot = PrivateDirectory::open(&profile.slot).ok()?;
    for name in SLOT_FILES.into_iter().chain([GRANT]) {
        if entry_type_at(slot.dir.as_fd(), Path::new(name))
            .ok()?
            .is_some()
        {
            return None;
        }
    }
    let root = profile.channels();
    subdirectory(&profile.document.state, "channels", false)?;
    let channels = subdirectory(&root, key, true)?;
    subdirectory(&root.join(key), "journal", true)?;
    // This file also marks the slot files as written here.
    write_new(&channels, CHANNELS, material.channels.as_bytes())?;
    channels.dir.sync_all().ok()?;
    for (name, bytes) in &material.slot {
        write_new(&slot, name, bytes)?;
    }
    write_new(&slot, PENDING_GRANT, material.grant.as_bytes())?;
    slot.still_owned().ok()?;
    harw_fsutil::rename_noreplace_at(
        slot.dir.as_fd(),
        Path::new(PENDING_GRANT),
        slot.dir.as_fd(),
        Path::new(GRANT),
    )
    .ok()?;
    slot.dir.sync_all().ok()
}

/// Remove the grant if this launcher wrote it. Afterwards the gateway admits
/// the worker no longer. `None` if the slot holds a foreign grant or cannot
/// be read, so that nothing beside it may be removed either.
fn withdraw(profile: &Profile) -> Option<()> {
    #[derive(Deserialize)]
    struct Owner {
        channels: Option<PathBuf>,
    }
    let slot = PrivateDirectory::open(&profile.slot).ok()?;
    let Some(file) = slot.file(GRANT).ok()? else {
        return Some(());
    };
    let mut text = String::new();
    file.take(MAX_PROFILE as u64)
        .read_to_string(&mut text)
        .ok()?;
    let owner: Owner = toml::from_str(&text).ok()?;
    if !owner.channels?.starts_with(profile.channels()) {
        return None;
    }
    unlink_at(slot.dir.as_fd(), Path::new(GRANT)).ok()?;
    slot.dir.sync_all().ok()
}

/// Remove what the attempt `key` left in the slot, the seed included.
fn clear(profile: &Profile, key: &str) -> Option<()> {
    withdraw(profile)?;
    let path = profile.channels().join(key);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Some(());
    }
    let channels = PrivateDirectory::open(&path).ok()?;
    if channels.file(CHANNELS).ok()?.is_none() {
        return Some(());
    }
    let slot = PrivateDirectory::open(&profile.slot).ok()?;
    for name in SLOT_FILES {
        match unlink_at(slot.dir.as_fd(), Path::new(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return None,
            _ => {}
        }
    }
    slot.dir.sync_all().ok()?;
    unlink_at(channels.dir.as_fd(), Path::new(CHANNELS)).ok()?;
    channels.dir.sync_all().ok()
}

/// Whether the engine holds no container of this launch any more. `None` if
/// it did not answer. A removal may still be under way.
async fn absent(executor: &OciExecutor) -> Option<bool> {
    for wait in [0, 1, 2] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let executor = executor.clone();
        if spawn_blocking(move || executor.owned_absent())
            .await
            .ok()?
            .ok()?
        {
            return Some(true);
        }
    }
    Some(false)
}

pub(super) enum Step {
    Stage(&'static str),
    Failed,
    Uncertain,
}

type Stop = watch::Sender<Option<Cause>>;

/// The first cause wins.
fn request(stop: &Stop, cause: Cause) {
    stop.send_if_modified(|asked| {
        let first = asked.is_none();
        if first {
            *asked = Some(cause);
        }
        first
    });
}

async fn stopped(asked: &mut watch::Receiver<Option<Cause>>) -> Cause {
    let cause = asked
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|cause| *cause);
    match cause {
        Some(cause) => cause,
        None => std::future::pending().await,
    }
}

type Job = Pinned<Box<dyn Future<Output = ()> + Send>>;

/// Ends once the job has ended, however often it is asked.
async fn ended(job: &mut Option<Job>) {
    if let Some(running) = job {
        running.as_mut().await;
        *job = None;
    }
}

async fn deliver(handed: oneshot::Receiver<HandedStdio>, bundle: Zeroizing<Vec<u8>>) -> Option<()> {
    let mut stdin = handed.await.ok()?.stdin?;
    // A container that never reads blocks only this thread. Its end closes
    // the stream.
    spawn_blocking(move || stdin.write_all(&bundle).and_then(|()| stdin.flush()).ok())
        .await
        .ok()?
}

struct Launcher {
    attempt: Arc<Attempt>,
    key: String,
    ledger: Ledger,
    jobs: RecordStore<()>,
    boot: Instant,
    steps: mpsc::UnboundedSender<Step>,
}

impl Launcher {
    fn open(attempt: Attempt, steps: mpsc::UnboundedSender<Step>) -> Option<Self> {
        let key = attempt.key()?;
        let boot = Duration::from_secs(u64::from(attempt.profile.document.boot_seconds.get()));
        let jobs = JobStore::new(&attempt.terms.job_root);
        Some(Self {
            jobs: RecordStore::create_ambient(jobs.root()).ok()?,
            ledger: Ledger::admit(&attempt.profile, &key)?,
            boot: Instant::now().checked_add(boot)?,
            attempt: Arc::new(attempt),
            key,
            steps,
        })
    }

    fn advance(&mut self, state: State) -> Option<()> {
        let written = self.ledger.advance(state, None);
        if let Some(stage) = state.stage().filter(|_| written.is_some()) {
            let _ = self.steps.send(Step::Stage(stage));
        }
        written
    }

    /// Unreadable counts as not there yet. The boot limit still ends the wait.
    fn seen(&self, kind: &str) -> bool {
        matches!(self.jobs.read_sidecar(kind, &self.key), Ok(Some(_)))
    }

    /// The durable start slot of the owner. Nothing starts before it.
    async fn reserved(&self) {
        while !self.seen(RESERVED) {
            tokio::time::sleep(POLL).await;
        }
    }

    async fn prepare(&self, asked: &mut watch::Receiver<Option<Cause>>) -> Result<Prepared, Cause> {
        tokio::select! {
            biased;
            cause = stopped(asked) => return Err(cause),
            waited = tokio::time::timeout_at(self.boot, self.reserved()) => {
                waited.map_err(|_| Cause::BootTimeout)?;
            }
        }
        // Not interrupted, so that no write is still under way at the end.
        let (attempt, key) = (self.attempt.clone(), self.key.clone());
        spawn_blocking(move || attempt.prepare(&key))
            .await
            .ok()
            .flatten()
            .ok_or(Cause::Refused)
    }

    /// From the running container to the handed-off result.
    async fn follow(
        &mut self,
        handed: oneshot::Receiver<HandedStdio>,
        bundle: Zeroizing<Vec<u8>>,
    ) -> Result<(), Cause> {
        match tokio::time::timeout_at(self.boot, deliver(handed, bundle)).await {
            Ok(Some(())) => {}
            Ok(None) => return Err(Cause::Refused),
            Err(_) => return Err(Cause::BootTimeout),
        }
        self.advance(State::Provisioned);
        let mut booted = false;
        loop {
            if !booted && self.seen(BOOT) {
                booted = true;
                self.advance(State::Authenticated);
                self.advance(State::Executing);
            }
            if self.seen(RESULT) {
                return Ok(());
            }
            if !booted && Instant::now() >= self.boot {
                return Err(Cause::BootTimeout);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn run(mut self, mut asked: watch::Receiver<Option<Cause>>) {
        let prepared = match self.prepare(&mut asked).await {
            Ok(prepared) => prepared,
            Err(cause) => {
                // Nothing was submitted, so there is nothing to prove.
                self.clear().await;
                self.end(State::Failed, Some(cause));
                return;
            }
        };
        let Prepared {
            runtime,
            executor,
            envelope,
            bundle,
        } = prepared;
        if self.advance(State::Booting).is_none() {
            self.clear().await;
            self.end(State::Failed, Some(Cause::Refused));
            return;
        }
        let (handoff, handed) = StdioHandoff::new(true, false);
        let options = SubmitOptions {
            stdio_handoff: Some(handoff),
            persistence: Persistence::MetadataOnly,
            ..SubmitOptions::default()
        };
        let early = *asked.borrow();
        let submitted = if early.is_none() && self.attempt.current() {
            runtime.submit_with(envelope, options).await.ok()
        } else {
            None
        };
        let mut id = None;
        let mut job: Option<Job> = submitted.map(|(handle, _)| {
            id = Some(handle.id().clone());
            Box::pin(async move {
                let _ = handle.wait().await;
            }) as Job
        });
        let cause = if job.is_none() {
            Some(early.unwrap_or(Cause::Refused))
        } else {
            tokio::select! {
                biased;
                cause = stopped(&mut asked) => Some(cause),
                () = ended(&mut job) => {
                    (!self.seen(RESULT)).then_some(Cause::WorkerExit)
                }
                followed = self.follow(handed, bundle) => followed.err(),
            }
        };
        if cause.is_none() {
            self.advance(State::Handoff);
        }

        // First the grant, then the worker, then the proof.
        let profile = self.attempt.profile.clone();
        let _ = spawn_blocking(move || withdraw(&profile)).await;
        let profile = self.attempt.profile.clone();
        if job.is_some() && cause.is_none() {
            // Its result is handed off, so it may end by itself.
            self.advance(State::Draining);
            let drain = Duration::from_secs(u64::from(profile.document.drain_seconds));
            tokio::select! {
                biased;
                () = ended(&mut job) => {}
                _ = stopped(&mut asked) => {}
                () = tokio::time::sleep(drain) => {}
            }
        }
        if job.is_some() {
            if let Some(id) = &id {
                runtime.cancel(id);
            }
            let _ = tokio::time::timeout(profile.stop_limit(), ended(&mut job)).await;
        }
        let state = verdict(absent(&executor).await, cause);
        self.clear().await;
        let idle = profile.document.idle_seconds;
        if state == State::Stopped && idle > 0 {
            locked(&POOL)
                .get_or_insert_with(|| WarmPool::new(1, Duration::from_secs(u64::from(idle))))
                .offer(profile.pool_key(), Timestamp::now().as_second());
        }
        self.end(state, cause);
    }

    async fn clear(&self) {
        let (profile, key) = (self.attempt.profile.clone(), self.key.clone());
        let cleared = spawn_blocking(move || clear(&profile, &key)).await;
        if cleared.ok().flatten().is_none() {
            tracing::warn!("the slot of an ended remote worker could not be cleared");
        }
    }

    /// Record the end. After a handoff the answer never waits for it.
    fn end(&mut self, state: State, cause: Option<Cause>) {
        if self.ledger.advance(state, cause).is_none() {
            tracing::warn!("the end of a remote worker could not be recorded");
        }
        if state == State::Uncertain {
            tracing::warn!("a remote worker is not proven to be gone, no other one is started");
        }
        if cause.is_some() {
            let _ = self.steps.send(if state == State::Uncertain {
                Step::Uncertain
            } else {
                Step::Failed
            });
        }
    }
}

struct Running {
    stop: Arc<Stop>,
    task: JoinHandle<()>,
    limit: Duration,
}

struct Tracker {
    closed: bool,
    running: Option<Running>,
}

static TRACKER: Mutex<Tracker> = Mutex::new(Tracker {
    closed: false,
    running: None,
});

/// Held by the child's run. Dropping it early stops the worker, but the
/// spawned task still finishes the cleanup and the proof.
pub(super) struct Launch {
    steps: mpsc::UnboundedReceiver<Step>,
    stop: Arc<Stop>,
    current: Current,
    finished: bool,
}

impl Launch {
    /// The next step. Pending once there is none left to report.
    pub(super) async fn next(&mut self) -> Step {
        match self.steps.recv().await {
            Some(step) => step,
            None => std::future::pending().await,
        }
    }

    /// The worker handed off its result and may end in its own time.
    pub(super) fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if !self.finished {
            request(
                &self.stop,
                if (self.current)() {
                    Cause::Cancelled
                } else {
                    Cause::Withdrawn
                },
            );
        }
    }
}

/// Start the worker of an attempt that was just leased. At most one runs.
pub(super) fn start(attempt: Attempt) -> Launch {
    let (steps, received) = mpsc::unbounded_channel();
    let (stop, asked) = watch::channel(None);
    let stop = Arc::new(stop);
    let launch = Launch {
        steps: received,
        stop: stop.clone(),
        current: attempt.current.clone(),
        finished: false,
    };
    let limit = attempt.profile.stop_limit() + STOP_MARGIN;
    let mut tracker = locked(&TRACKER);
    let busy = tracker
        .running
        .as_ref()
        .is_some_and(|running| !running.task.is_finished());
    if tracker.closed || busy {
        let _ = steps.send(Step::Failed);
        return launch;
    }
    let task = tokio::spawn(async move {
        let failed = steps.clone();
        match spawn_blocking(move || Launcher::open(attempt, steps)).await {
            Ok(Some(launcher)) => launcher.run(asked).await,
            _ => {
                let _ = failed.send(Step::Failed);
            }
        }
    });
    tracker.running = Some(Running { stop, task, limit });
    launch
}

/// Stop the running worker before the gateway goes away, and refuse others.
pub(super) async fn drain() {
    let running = {
        let mut tracker = locked(&TRACKER);
        tracker.closed = true;
        tracker.running.take()
    };
    let Some(running) = running else {
        return;
    };
    request(&running.stop, Cause::GatewayRestart);
    if tokio::time::timeout(running.limit, running.task)
        .await
        .is_err()
    {
        tracing::warn!("a remote worker outlived the gateway, the next start checks it");
    }
}

/// Settle what an earlier gateway process left behind. It starts nothing.
pub(super) async fn recover(profile: Arc<Profile>) {
    if settle(profile).await.is_none() {
        tracing::warn!("the last remote worker launch could not be settled");
    }
}

async fn settle(profile: Arc<Profile>) -> Option<()> {
    let shared = profile.clone();
    let Some(mut ledger) = spawn_blocking(move || Ledger::resume(&shared))
        .await
        .ok()??
    else {
        return Some(());
    };
    let (shared, key) = (profile.clone(), ledger.record.key.clone());
    let cleared = spawn_blocking(move || clear(&shared, &key)).await.ok()?;
    if ledger.record.state.terminal() {
        return cleared;
    }
    let record = &ledger.record;
    let gone = record.engine == profile.document.engine
        && record.socket == profile.document.socket
        && ended_earlier(&profile, &record.runner).await == Some(true);
    if gone {
        ledger.advance(State::Stopped, Some(Cause::GatewayRestart))?;
    } else {
        tracing::warn!("a remote worker is not proven to be gone, no other one is started");
        if ledger.record.state != State::Uncertain {
            ledger.advance(State::Uncertain, Some(Cause::GatewayRestart))?;
        }
    }
    cleared
}

/// Take over, stop and await the jobs of an earlier process.
async fn ended_earlier(profile: &Profile, runner: &str) -> Option<bool> {
    let executor = profile.engine(runner)?;
    let runtime = profile.coordinator(executor.clone(), runner)?;
    for job in runtime.recover(&RunnerId::new(runner).ok()?).await.ok()? {
        if let Some(handle) = job.handle {
            handle.cancel();
            let _ = tokio::time::timeout(profile.stop_limit(), handle.wait()).await;
        }
    }
    absent(&executor).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use serde_json::{Value, json};
    use std::{fs, os::unix::fs::PermissionsExt as _};

    const TASK: &[u8] = b"private review task";
    const LOCATOR: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const EVERY_STATE: [State; 10] = [
        State::Admitted,
        State::Booting,
        State::Provisioned,
        State::Authenticated,
        State::Executing,
        State::Handoff,
        State::Draining,
        State::Stopped,
        State::Failed,
        State::Uncertain,
    ];

    /// An operator's private directories with one complete launch profile.
    struct Owner {
        home: tempfile::TempDir,
        document: Value,
        terms: Terms,
    }

    fn private(path: &Path) -> TestResult {
        fs::create_dir_all(path).map_err(ctx("directory"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(ctx("private directory"))
    }

    fn write(path: &Path, bytes: &[u8]) -> TestResult {
        fs::write(path, bytes).map_err(ctx("file"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(ctx("private file"))
    }

    fn public(seed: u8) -> TestResult<Vec<u8>> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; SEED])
            .map_err(ctx("transport key"))?;
        Ok(key.public_key().as_ref().to_vec())
    }

    impl Owner {
        fn new() -> TestResult<Self> {
            let home = tempfile::tempdir().map_err(ctx("owner"))?;
            let root = home.path().to_path_buf();
            for name in [
                "",
                "state",
                "issuer",
                "job",
                "keys",
                "attempts",
                "attempts/3",
            ] {
                private(&root.join(name))?;
            }
            let issuer = IssuerRecord {
                format: 1,
                issuer: "issuer".into(),
                issuer_version: NonZeroU32::MIN,
                deployment: "deployment".into(),
                tenant: "tenant".into(),
                plane: "agent-internal".into(),
                public_key: ContentDigest::of(b"unused"),
            };
            let key = some_or(issuer.key(&[1; SEED]), "issuer")?;
            write(&root.join("issuer/issuer.seed"), &[1; SEED])?;
            write(&root.join("issuer/issuer.pub"), key.public_key())?;
            let record = json!({
                "format": 1, "issuer": "issuer", "issuer_version": 1,
                "deployment": "deployment", "tenant": "tenant", "plane": "agent-internal",
                "public_key": ContentDigest::of(key.public_key()),
            });
            write(
                &root.join("issuer/issuer.json"),
                record.to_string().as_bytes(),
            )?;
            let worker = public(2)?;
            for (name, bytes) in [
                ("worker.pub", worker.clone()),
                ("worker.seed", vec![2; SEED]),
                ("owner.pub", public(3)?),
                ("publisher.pub", public(4)?),
                ("artifact.sig", vec![7; ARTIFACT_SIGNATURE]),
                ("task.txt", TASK.to_vec()),
            ] {
                write(&root.join("keys").join(name), &bytes)?;
            }
            let document = json!({
                "version": 1,
                "engine": "podman",
                "socket": root.join("engine.sock"),
                "image": format!("registry.example/worker@sha256:{}", "a".repeat(64)),
                "program": "/usr/bin/harw-worker",
                "memory_bytes": 1 << 28,
                "pids": 64,
                "stop_grace_seconds": 1,
                "executable": ArtifactDigest::of(b"executable"),
                "publisher_key": root.join("keys/publisher.pub"),
                "signature": root.join("keys/artifact.sig"),
                "slot": 3,
                "state": root.join("state"),
                "issuer_directory": root.join("issuer"),
                "owner_node": "owner",
                "owner_transport_key": root.join("keys/owner.pub"),
                "enrollment_revision": 4,
                "policy_revision": 5,
                "worker_transport_key": root.join("keys/worker.pub"),
                "worker_transport_seed": root.join("keys/worker.seed"),
                "provider": {
                    "name": "local", "api": "openai-responses",
                    "base_url": "https://provider.example/v1", "auth_header": "none",
                },
                "model": {"id": "model", "provider": "local"},
                "task": root.join("keys/task.txt"),
                "boot_seconds": 10,
                "drain_seconds": 1,
                "idle_seconds": 0,
            });
            let expiry = Timestamp::now()
                .checked_add(jiff::SignedDuration::from_secs(120))
                .map_err(ctx("expiry"))?;
            let terms = Terms {
                revision: NonZeroU64::MIN,
                tenant: TenantId::from_str("tenant"),
                workspace: WorkspaceId::from_str("workspace"),
                root: SessionId::from_str("root"),
                job_root: root.join("job"),
                worker: NodeId::from_str("worker"),
                worker_key: ContentDigest::of(&worker),
                permit: Permit::StartWorker {
                    profile: WorkerProfile::AgentOutbound,
                    agent: "worker@1".into(),
                    artifact: ContentDigest::of(b"artifact"),
                    task: ContentDigest::of(TASK),
                    max_tokens: some_or(NonZeroU64::new(40), "tokens")?,
                    max_seconds: some_or(NonZeroU32::new(30), "seconds")?,
                },
                wall_seconds: some_or(NonZeroU32::new(60), "wall")?,
                valid_until_ms: some_or(millis(expiry).and_then(NonZeroU64::new), "valid until")?,
            };
            Ok(Self {
                home,
                document,
                terms,
            })
        }

        fn load(&self, document: &Value) -> TestResult<Option<Profile>> {
            let path = self.home.path().join("launch.json");
            let bytes = document.to_string();
            write(&path, bytes.as_bytes())?;
            let reference = LaunchRef {
                path,
                digest: ContentDigest::of(bytes.as_bytes()),
            };
            Ok(Profile::load(
                &reference,
                &self.terms,
                &self.home.path().join("attempts"),
            ))
        }

        fn profile(&self) -> TestResult<Arc<Profile>> {
            some_or(self.load(&self.document)?, "launch profile").map(Arc::new)
        }

        fn attempt(&self, profile: Arc<Profile>) -> TestResult<Attempt> {
            let after = |seconds| {
                Timestamp::now()
                    .checked_add(jiff::SignedDuration::from_secs(seconds))
                    .map_err(ctx("time"))
            };
            Ok(Attempt {
                profile,
                terms: self.terms.clone(),
                child: SessionId::from_str("child"),
                parent: SessionId::from_str("root"),
                work: WorkId::from_str("work"),
                lease: ContentDigest::of(b"lease"),
                lease_epoch: 9,
                lease_until: after(65)?,
                stop: after(60)?,
                current: Arc::new(|| true),
            })
        }

        fn slot(&self, name: &str) -> PathBuf {
            self.home.path().join("attempts/3").join(name)
        }
    }

    fn destination() -> Destination {
        Destination {
            service: "agents".into(),
            locator: LOCATOR.into(),
            generation: NonZeroU64::MIN,
        }
    }

    fn issued(attempt: &Attempt, key: &str) -> TestResult<Material> {
        let epoch = some_or(NonZeroU64::new(77), "host epoch")?;
        some_or(attempt.issue(&destination(), epoch, key), "issued attempt")
    }

    fn contains(bytes: &[u8], part: &[u8]) -> bool {
        bytes.windows(part.len()).any(|window| window == part)
    }

    #[test]
    fn a_profile_is_exact_private_and_pinned() -> TestResult {
        let owner = Owner::new()?;
        let profile = owner.profile()?;
        assert!(profile.current());
        let text = toml::to_string(&owner.document).map_err(ctx("TOML profile"))?;
        assert!(Document::parse(text.as_bytes()).is_some());
        write(&owner.home.path().join("keys/task.txt"), b"another task")?;
        assert!(!profile.current());
        assert!(owner.load(&owner.document)?.is_none());

        let owner = Owner::new()?;
        let path = owner.home.path().join("launch.json");
        owner.profile()?;
        let attempts = owner.home.path().join("attempts");
        let load = |path: &Path, digest| {
            let path = path.to_owned();
            Profile::load(&LaunchRef { path, digest }, &owner.terms, &attempts)
        };
        let digest = ContentDigest::of(&fs::read(&path).map_err(ctx("profile"))?);
        assert!(load(&path, digest).is_some());
        assert!(load(&path, ContentDigest::of(b"other")).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).map_err(ctx("shared"))?;
        assert!(load(&path, digest).is_none());
        Ok(())
    }

    #[test]
    fn every_unsafe_profile_value_is_refused() -> TestResult {
        let owner = Owner::new()?;
        let root = owner.home.path();
        for (field, value) in [
            ("version", json!(2)),
            ("engine", json!("kubernetes")),
            ("socket", json!("engine.sock")),
            ("image", json!("registry.example/worker:latest")),
            ("program", json!("harw-worker")),
            ("network", json!("")),
            ("network", json!("none")),
            ("network", json!("host")),
            ("network", json!("container:other")),
            ("network", json!("ns:/proc/1/ns/net")),
            ("network", json!("slirp4netns")),
            ("network", json!("pasta")),
            ("memory_bytes", json!(0)),
            ("pids", json!(0)),
            ("slot", json!(16)),
            ("slot", json!(4)),
            ("boot_seconds", json!(0)),
            ("boot_seconds", json!(31)),
            ("boot_seconds", json!(241)),
            ("owner_node", json!("worker")),
            ("owner_transport_key", json!(root.join("keys/worker.pub"))),
            ("worker_transport_key", json!(root.join("keys/owner.pub"))),
            (
                "worker_transport_seed",
                json!(root.join("issuer/issuer.seed")),
            ),
            ("signature", json!(root.join("keys/publisher.pub"))),
            ("state", json!(root.join("job"))),
            ("state", json!(root.join("attempts/3"))),
            ("state", json!(root)),
            ("issuer_directory", json!(root.join("state"))),
            ("task", json!(root.join("keys/worker.pub"))),
            ("body_bytes", json!(0)),
            ("questions", json!({"seconds": 0, "approvals": false})),
            ("provider_token", json!(root.join("keys/worker.seed"))),
            ("worker_address", json!(true)),
        ] {
            let mut document = owner.document.clone();
            document[field] = value.clone();
            assert!(owner.load(&document)?.is_none(), "{field} = {value}");
        }
        for (field, value) in [
            ("auth", json!("env:WORKER_TOKEN")),
            ("auth", json!("file:/private/token")),
            ("auth_header", json!("bearer")),
            ("base_url", json!("http://provider.example/v1")),
            ("enabled", json!(false)),
            ("name", json!("other")),
            ("origin_allowlist", json!({"agents": ["other@1"]})),
        ] {
            let mut document = owner.document.clone();
            document["provider"][field] = value.clone();
            assert!(
                owner.load(&document)?.is_none(),
                "provider {field} = {value}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_an_outbound_worker_of_the_same_tenant_and_task_fits() -> TestResult {
        let mut owner = Owner::new()?;
        let terms = owner.terms.clone();
        let refused = |owner: &Owner| owner.load(&owner.document).map(|found| found.is_none());
        assert!(!refused(&owner)?);
        owner.terms.tenant = TenantId::from_str("other");
        assert!(refused(&owner)?);
        owner.terms = terms.clone();
        owner.terms.worker_key = ContentDigest::of(b"other");
        assert!(refused(&owner)?);
        owner.terms = terms.clone();
        if let Permit::StartWorker { profile, .. } = &mut owner.terms.permit {
            *profile = WorkerProfile::AgentPeer;
        }
        assert!(refused(&owner)?);
        owner.terms = terms;
        if let Permit::StartWorker { task, .. } = &mut owner.terms.permit {
            *task = ContentDigest::of(b"other task");
        }
        assert!(refused(&owner)?);
        Ok(())
    }

    #[test]
    fn states_only_move_forward_and_uncertain_only_to_stopped() {
        for (index, state) in EVERY_STATE.into_iter().enumerate() {
            for (other, next) in EVERY_STATE.into_iter().enumerate() {
                let expected = match state {
                    State::Stopped | State::Failed => false,
                    State::Uncertain => next == State::Stopped,
                    _ => other > index,
                };
                assert_eq!(state.admits(next), expected, "{state:?} to {next:?}");
            }
        }
    }

    #[test]
    fn only_a_clear_listing_proves_the_end() {
        for cause in [None, Some(Cause::Cancelled), Some(Cause::WorkerExit)] {
            assert_eq!(verdict(None, cause), State::Uncertain);
            assert_eq!(verdict(Some(false), cause), State::Uncertain);
        }
        assert_eq!(verdict(Some(true), None), State::Stopped);
        assert_eq!(verdict(Some(true), Some(Cause::Withdrawn)), State::Stopped);
        assert_eq!(verdict(Some(true), Some(Cause::BootTimeout)), State::Failed);
    }

    #[test]
    fn an_attempt_is_started_once_in_every_state_of_its_record() -> TestResult {
        let owner = Owner::new()?;
        let profile = owner.profile()?;
        let first = some_or(Ledger::admit(&profile, "first"), "fresh attempt")?;
        assert_eq!(first.record.state, State::Admitted);
        // While it is held, not even another attempt can start.
        assert!(Ledger::admit(&profile, "second").is_none());
        let store = some_or(profile.store(), "store")?;
        let mut record = first.record.clone();
        drop(first);
        for state in EVERY_STATE {
            record.state = state;
            let bytes = serde_json::to_vec(&record).map_err(ctx("record"))?;
            for name in ["first", ACTIVE] {
                store
                    .records()
                    .write_sidecar(KIND, name, &bytes)
                    .map_err(ctx("sidecar"))?;
            }
            assert!(Ledger::admit(&profile, "first").is_none(), "{state:?}");
            let next = format!("next-{}", state as u8);
            assert_eq!(
                Ledger::admit(&profile, &next).is_some(),
                state.terminal(),
                "{state:?}"
            );
        }
        // A damaged record is not a free slot.
        store
            .records()
            .write_sidecar(KIND, ACTIVE, b"{}")
            .map_err(ctx("damaged"))?;
        assert!(Ledger::admit(&profile, "third").is_none());
        Ok(())
    }

    #[test]
    fn both_sides_receive_the_same_policy_and_only_their_own_secrets() -> TestResult {
        let mut owner = Owner::new()?;
        owner.document["body_bytes"] = json!(4096);
        owner.document["messages"] = json!(true);
        let attempt = owner.attempt(owner.profile()?)?;
        let material = issued(&attempt, "key")?;
        let files: Vec<(&str, &[u8])> = material
            .worker
            .iter()
            .map(|(name, bytes)| (*name, bytes.as_slice()))
            .collect();
        assert!(MountedNetworkWorker::encode_provision(&files).is_some());

        let file = |files: &Files, name: &str| {
            some_or(
                files
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, bytes)| bytes.to_vec()),
                "issued file",
            )
        };
        let table = |bytes: &[u8]| {
            let text = std::str::from_utf8(bytes).map_err(ctx("text"))?;
            toml::from_str::<Value>(text).map_err(ctx("TOML"))
        };
        let worker = table(&file(&material.worker, "worker.toml")?)?;
        let channels = table(material.channels.as_bytes())?;
        let slot = table(material.grant.as_bytes())?;
        assert_eq!(worker["policy"], channels["policy"]);
        assert_eq!(worker["policy"]["owner_epoch"], json!(77));
        assert_eq!(slot["grant"]["owner_epoch"], json!(77));
        assert_eq!(worker["grant_revision"], json!(9));
        assert_eq!(slot["grant"]["grant_revision"], json!(9));
        assert_eq!(worker["policy"]["grants"].as_array().map(Vec::len), Some(5));
        assert_eq!(slot["grant"]["recipient"]["role"], json!({"kind": "owner"}));
        assert_eq!(
            slot["grant"]["sender"]["role"]["instance"],
            worker["runtime_instance"]
        );
        for (role, name) in [
            ("sender", "sender.credential"),
            ("recipient", "recipient.credential"),
        ] {
            let credential = file(&material.worker, name)?;
            assert_eq!(credential, file(&material.slot, name)?);
            let digest = json!(ContentDigest::of(&credential));
            assert_eq!(worker[role]["credential"], digest);
            assert_eq!(slot["grant"][role]["credential"], digest);
        }

        // Neither side holds the issuer's seed or the other one's.
        let owner_seed = file(&material.slot, "recipient-signing.seed")?;
        let worker_seed = file(&material.worker, "sender-signing.seed")?;
        assert_ne!(owner_seed, worker_seed);
        for (_, bytes) in &material.worker {
            assert!(!contains(bytes, &[1; SEED]) && !contains(bytes, &owner_seed));
        }
        for (_, bytes) in &material.slot {
            assert!(!contains(bytes, &[1; SEED]) && !contains(bytes, &worker_seed));
        }
        // A second attempt shares no key with the first one.
        let again = issued(&attempt, "key")?;
        assert_ne!(worker_seed, file(&again.worker, "sender-signing.seed")?);
        Ok(())
    }

    #[test]
    fn the_command_and_the_record_hold_no_secret_and_follow_the_profile() -> TestResult {
        let owner = Owner::new()?;
        let mut attempt = owner.attempt(owner.profile()?)?;
        let envelope = some_or(attempt.envelope(), "command")?;
        let spec = &envelope.spec;
        assert_eq!(spec.program, "/usr/bin/harw-worker");
        assert_eq!(spec.args, ["--interface", "cli"]);
        assert_eq!(spec.sandbox_profile, SandboxProfileName::WorkspaceBuild);
        assert_eq!(spec.resources.memory_max, Some(1 << 28));
        assert_eq!(spec.resources.pids_max, Some(64));
        let command = serde_json::to_vec(&envelope).map_err(ctx("command"))?;
        let ledger = some_or(Ledger::admit(&attempt.profile, "key"), "record")?;
        let record = serde_json::to_vec(&ledger.record).map_err(ctx("record"))?;
        for bytes in [&command, &record] {
            for secret in [TASK, b"worker@1", b"issuer", LOCATOR.as_bytes()] {
                assert!(!contains(bytes, secret));
            }
        }
        // Another child changes neither the image, the network nor the time a
        // verified image is kept.
        let network = attempt.profile.document.network.clone();
        let pool = attempt.profile.pool_key();
        attempt.child = SessionId::from_str("host");
        attempt.work = WorkId::from_str("container:other");
        let other = some_or(attempt.envelope(), "command")?;
        assert_eq!(other.spec.program, spec.program);
        assert_eq!(other.spec.env, spec.env);
        assert_eq!(attempt.profile.document.network, network);
        assert_eq!(attempt.profile.document.idle_seconds, 0);
        assert!(attempt.profile.pool_key() == pool);
        attempt.stop = Timestamp::now();
        assert!(attempt.envelope().is_none());
        Ok(())
    }

    #[test]
    fn the_grant_appears_last_and_only_the_own_one_is_removed() -> TestResult {
        let owner = Owner::new()?;
        let profile = owner.profile()?;
        let attempt = owner.attempt(profile.clone())?;
        let material = issued(&attempt, "key")?;
        some_or(install(&profile, "key", &material), "installed slot")?;
        for name in SLOT_FILES {
            assert_eq!(owner.slot(name).exists(), name != PENDING_GRANT, "{name}");
        }
        assert!(owner.slot(GRANT).exists());
        let manifest = profile.channels().join("key").join(CHANNELS);
        assert!(manifest.exists());

        // An occupied slot is never overwritten.
        let second = issued(&attempt, "second")?;
        assert!(install(&profile, "second", &second).is_none());
        assert!(!profile.channels().join("second").exists());

        some_or(clear(&profile, "key"), "cleared slot")?;
        for name in SLOT_FILES.into_iter().chain([GRANT]) {
            assert!(!owner.slot(name).exists(), "{name}");
        }
        assert!(!manifest.exists());
        some_or(clear(&profile, "key"), "nothing left")?;

        // Files somebody else left there stay as they are.
        write(&owner.slot("issuer.pub"), b"foreign")?;
        assert!(install(&profile, "third", &issued(&attempt, "third")?).is_none());
        some_or(clear(&profile, "third"), "nothing written")?;
        assert!(owner.slot("issuer.pub").exists());
        write(&owner.slot(GRANT), b"channels = \"/private/other.toml\"")?;
        assert!(clear(&profile, "third").is_none());
        assert!(owner.slot(GRANT).exists() && owner.slot("issuer.pub").exists());
        Ok(())
    }

    #[tokio::test]
    async fn an_unreachable_engine_leaves_the_last_start_uncertain() -> TestResult {
        let owner = Owner::new()?;
        let profile = owner.profile()?;
        // Nothing was started before.
        recover(profile.clone()).await;
        let mut ledger = some_or(Ledger::admit(&profile, "key"), "attempt")?;
        some_or(ledger.advance(State::Booting, None), "booting")?;
        let attempt = owner.attempt(profile.clone())?;
        some_or(
            install(&profile, "key", &issued(&attempt, "key")?),
            "installed slot",
        )?;
        drop(ledger);

        for _ in 0..2 {
            recover(profile.clone()).await;
            assert!(!owner.slot(GRANT).exists());
            assert!(!owner.slot("recipient-signing.seed").exists());
            let ledger = some_or(Ledger::resume(&profile).flatten(), "record")?;
            assert_eq!(ledger.record.state, State::Uncertain);
            assert_eq!(ledger.record.cause, Some(Cause::GatewayRestart));
            drop(ledger);
            assert!(Ledger::admit(&profile, "next").is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_the_first_cause_stops_and_a_finished_run_stops_nothing() {
        let launch = |current: bool| {
            let (steps, received) = mpsc::unbounded_channel();
            let (stop, asked) = watch::channel(None);
            let stop = Arc::new(stop);
            let launch = Launch {
                steps: received,
                stop: stop.clone(),
                current: Arc::new(move || current),
                finished: false,
            };
            (launch, steps, stop, asked)
        };
        let (running, _steps, stop, mut asked) = launch(true);
        drop(running);
        assert_eq!(stopped(&mut asked).await, Cause::Cancelled);
        request(&stop, Cause::GatewayRestart);
        assert_eq!(stopped(&mut asked).await, Cause::Cancelled);

        let (running, _steps, _stop, mut asked) = launch(false);
        drop(running);
        assert_eq!(stopped(&mut asked).await, Cause::Withdrawn);

        let (running, _steps, _stop, asked) = launch(true);
        running.finish();
        assert_eq!(*asked.borrow(), None);
    }
}
