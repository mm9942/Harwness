//! Foreground-owned Android candidate. Chat, its selected worker and its
//! reconnect policy never supply input or lifetime to this publisher.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use harw_cloud_gateway::fleet::{
    FleetError, FleetTrust, HubBinding, HubJournal, HubStore, Member, MembershipChange,
    PeerBinding, ProtectedFleetOwnerClient, Role, RoleGrant, SurrenderVerifier, TransferOutcome,
    wire::{
        AdvanceRequest, BeginRequest, CandidateAuthorityView, CandidateGrant, CoordinatorStatus,
        MembershipRequest, OutcomeRequest,
    },
};
use harw_node_transport::{LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{
    OnionError, ProtectedOnionNetworkOwner, ProtectedOnionPublisher, ProtectedPublisherStatus,
    rotation::LocatorGeneration,
};
use harw_types::NodeId;
use serde::Deserialize;
use tokio::{runtime::Runtime, sync::watch};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    MobileCore, MobileFleetHubCandidate, MobileFleetHubCustody, MobileFleetHubKeyPin, ServerProfile,
};

use super::{AndroidFleetPublisherError, BoundAndroidFleetPublisher, network, rotation};
pub(super) mod address;
pub(super) mod authority;
mod receipt;
mod worker_selection;
pub use address::{MobileFleetHubAddress, MobileFleetHubAddressPhase};
pub use worker_selection::{MobileFleetWorkerProof, validate_fleet_worker_session_profile};

use MobileFleetHubOwnerError as Error;
use authority::{AUTHORITY_BUDGET, Trust};
type Result<T> = std::result::Result<T, Error>;

const MAX_ORIGIN: usize = 32 * 1024;
const AUTHORITY_INTERVAL: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileFleetHubOwnerError {
    #[error("The Fleet origin document or predecessor pin is invalid")]
    InvalidOrigin,
    #[error(
        "Prepare and retain the original independent device role keys and Onion identity first"
    )]
    KeysUnavailable,
    #[error("The exact source did not confirm the phone's current Owner or candidate permission")]
    Denied,
    #[error("A fresh Owner confirmation was not received within its authority window")]
    AuthorityExpired,
    #[error("There is no current protected physical Fleet network")]
    NetworkChanged,
    #[error("The private Fleet journal could not be verified and saved")]
    Storage,
    #[error("The original request may have taken effect. Check its saved receipt")]
    OutcomeUnknown,
    #[error("The confirmed Fleet review changed or is already used")]
    StaleReview,
    #[error(
        "Use this Worker's independently issued profile with its full node key and a distinct session Onion"
    )]
    InvalidWorkerProfile,
    #[error("The Fleet publisher is unavailable")]
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubOrigin {
    pub fleet: String,
    pub node: String,
    pub pin: String,
    pub onion: String,
    pub generation: u64,
    pub revision: u64,
    pub surrender_version: u32,
    pub surrender_pin: String,
}

#[derive(Clone)]
struct Source {
    public: MobileFleetHubOrigin,
    previous: HubBinding,
    identity: NodeIdentity,
    surrender: SurrenderVerifier,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OriginDocument {
    version: u8,
    fleet: String,
    node: String,
    key_blake3: String,
    public_key_hex: String,
    onion: String,
    generation: u64,
    revision: u64,
    surrender_version: std::num::NonZeroU32,
    surrender_key_hex: String,
}

impl Source {
    fn parse(document: &str) -> Result<Self> {
        if document.len() > MAX_ORIGIN {
            return Err(Error::InvalidOrigin);
        }
        let OriginDocument {
            version,
            fleet,
            node,
            key_blake3,
            public_key_hex,
            onion,
            generation,
            revision,
            surrender_version,
            surrender_key_hex,
        } = serde_json::from_str(document).map_err(|_| Error::InvalidOrigin)?;
        let public_key = hex::decode(public_key_hex).map_err(|_| Error::InvalidOrigin)?;
        let fingerprint = node_key_fingerprint(&public_key).ok_or(Error::InvalidOrigin)?;
        let node_id = NodeId::try_from_str(&node).map_err(|_| Error::InvalidOrigin)?;
        let locator: harw_onion::OnionLocator = onion.parse().map_err(|_| Error::InvalidOrigin)?;
        if version != 1
            || generation == 0
            || revision == 0
            || key_blake3 != hex::encode(fingerprint)
            || onion != locator.to_string()
            || fleet.len() > 160
            || fleet.is_empty()
            || !fleet.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
        {
            return Err(Error::InvalidOrigin);
        }
        let surrender = SurrenderVerifier::new(
            surrender_version,
            hex::decode(surrender_key_hex).map_err(|_| Error::InvalidOrigin)?,
        )
        .map_err(|_| Error::InvalidOrigin)?;
        let previous = HubBinding {
            endpoint: PeerBinding {
                node: node.clone(),
                fingerprint,
                onion: onion.clone(),
            },
            generation,
            revision,
        };
        let public = MobileFleetHubOrigin {
            fleet,
            node,
            pin: key_blake3,
            onion,
            generation,
            revision,
            surrender_version: surrender_version.get(),
            surrender_pin: blake3::hash(surrender.public_key()).to_hex().to_string(),
        };
        Ok(Self {
            public,
            previous,
            identity: NodeIdentity {
                node_id,
                public_key,
                key_ref: String::new(),
            },
            surrender,
        })
    }
}

#[uniffi::export]
pub fn validate_fleet_hub_origin(document: String) -> Result<MobileFleetHubOrigin> {
    Ok(Source::parse(&document)?.public)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum MobileFleetHubPhase {
    Starting,
    AwaitingOwner,
    Publishing,
    AwaitingExternalGrant,
    EnrollmentOutcomeUnknown,
    Eligible,
    Prepared,
    TransferPending,
    OutcomeUnknown,
    AdoptionPending,
    Active,
    Revoked,
    NetworkChanged,
    PublicationStopped,
    Failed,
    TeardownUnconfirmed,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubWorker {
    pub node: String,
    pub pin: String,
    pub onion: String,
    pub revoked: bool,
    pub adopted_generation: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubStatus {
    pub phase: MobileFleetHubPhase,
    pub origin: MobileFleetHubOrigin,
    pub local_node: String,
    pub local_pin: String,
    pub local_onion: String,
    pub local_generation: Option<u64>,
    pub workers: Vec<MobileFleetHubWorker>,
    pub receipt: Option<String>,
    pub enrollment_receipt: Option<String>,
    pub enrollment_recorded_revision: Option<u64>,
    pub can_request_candidate_grant: bool,
    /// The signed address chain. `None` without an address key. `local_onion`
    /// always names the paired address.
    #[uniffi(default = None)]
    pub address: Option<MobileFleetHubAddress>,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubSavedReceipts {
    pub handover: Option<String>,
    pub enrollment: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum MobileFleetHubReviewKind {
    CandidateEnrollment,
    Handover,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubReview {
    pub id: String,
    pub kind: MobileFleetHubReviewKind,
    pub owner_node: String,
    pub owner_pin: String,
    pub owner_device: String,
    pub owner_tenant: String,
    pub owner_revision: u64,
    pub candidate_surrender_version: u32,
    pub candidate_surrender_pin: String,
    pub origin: MobileFleetHubOrigin,
    pub candidate_node: String,
    pub candidate_pin: String,
    pub candidate_onion: String,
    pub workers: Vec<MobileFleetHubWorker>,
}

#[derive(uniffi::Object)]
pub struct MobileFleetHubOwner {
    run: Arc<Run>,
    runtime: &'static Runtime,
}

/// An exact foreground attempt's withdrawal control, available before JNI
/// enters synchronous custody and journal setup.
#[derive(uniffi::Object)]
pub struct MobileFleetHubStart(CancellationToken);

#[uniffi::export]
impl MobileFleetHubStart {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self(CancellationToken::new()))
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }
}

struct Run {
    source: Source,
    local: PeerBinding,
    store: HubStore,
    receipt: receipt::Journal,
    custody: Arc<MobileFleetHubCustody>,
    pin: MobileFleetHubKeyPin,
    trust: Arc<Trust>,
    address: Option<Arc<address::Change>>,
    stop: CancellationToken,
    completed: watch::Receiver<Option<MobileFleetHubPhase>>,
    mount: Mutex<Option<Mounted>>,
    review: Mutex<Option<BeginRequest>>,
    enrollment_review: Mutex<Option<receipt::Enrollment>>,
    operation: tokio::sync::Mutex<()>,
    observed: Mutex<Option<TransferOutcome>>,
}

#[derive(Clone)]
struct Mounted {
    client: Arc<ProtectedFleetOwnerClient>,
    health: watch::Receiver<ProtectedPublisherStatus>,
}

/// One running publication with the Owner client of its own carrier.
struct Live {
    generation: LocatorGeneration,
    publisher: ProtectedOnionPublisher,
    client: Arc<ProtectedFleetOwnerClient>,
    lease: ProtectedOnionNetworkOwner,
}

impl Live {
    async fn stop(self) -> std::result::Result<(), OnionError> {
        let stopped = self.publisher.stop_and_join().await;
        self.lease.retire();
        stopped
    }
}

/// What every publication of this role is built from.
struct Launcher {
    custody: Arc<MobileFleetHubCustody>,
    local: PeerBinding,
    surrender: SurrenderVerifier,
    fleet: String,
    root: PathBuf,
    phone: LocalNode,
}

type Prepared = (BoundAndroidFleetPublisher, HubStore);

impl Launcher {
    /// Without a route this is the paired address with its usual limits.
    fn bind(&self, route: Option<rotation::Route>) -> Result<BoundAndroidFleetPublisher> {
        let bound = BoundAndroidFleetPublisher::bind(
            self.custody.clone(),
            &self.local,
            &self.surrender,
            &self.root,
            LocatorGeneration::FIRST,
        )
        .map_err(|_| Error::KeysUnavailable)?;
        Ok(match route {
            Some(route) => bound.on_route(route),
            None => bound,
        })
    }

    /// Each publication has its own handle of the one existing journal.
    fn store(&self) -> Result<HubStore> {
        HubStore::open(&journal_path(&self.root), &self.fleet, &self.local)
            .map_err(|_| Error::Storage)
    }

    fn prepare(&self, route: Option<rotation::Route>) -> Result<Prepared> {
        Ok((self.bind(route)?, self.store()?))
    }
}

fn journal_path(root: &Path) -> PathBuf {
    root.join("fleet-hub-role-v1").join("journal")
}

/// The one Hub role of this process. The address key is set up only while no
/// role holds it.
pub(super) fn role_slot() -> Result<tokio::sync::OwnedSemaphorePermit> {
    static SLOT: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SLOT.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::Unavailable)
}

fn runtime() -> Result<&'static Runtime> {
    static FLEET: OnceLock<Option<Runtime>> = OnceLock::new();
    FLEET
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(8)
                .enable_all()
                .thread_name("harw-fleet-role")
                .build()
                .ok()
        })
        .as_ref()
        .ok_or(Error::Unavailable)
}

#[uniffi::export]
impl MobileCore {
    /// Local metadata inspection after app recreation. This never launches or
    /// tries to resolve a saved operation against a replacement source.
    pub fn saved_fleet_hub_receipts(
        &self,
        custody: Arc<MobileFleetHubCustody>,
        no_backup: String,
        document: String,
    ) -> Result<MobileFleetHubSavedReceipts> {
        let source = Source::parse(&document)?;
        let current = custody
            .current_local_fleet_hub(no_backup.clone())
            .map_err(|_| Error::KeysUnavailable)?;
        let local = local_pins(&current)?.0;
        let journal = receipt::Journal::open(&Path::new(&no_backup).join("fleet-hub-role-v1"))?;
        let phone = self.fleet_phone_node();
        let handover = journal
            .read()?
            .map(|row| {
                receipt::check_scope(&row, &source, &local, &phone.identity)?;
                Ok::<_, Error>(row.request.id)
            })
            .transpose()?;
        let enrollment = journal
            .enrollment()?
            .map(|row| {
                receipt::check_enrollment_scope(&row, &source, &local, &phone.identity)?;
                Ok::<_, Error>(row.request.id)
            })
            .transpose()?;
        Ok(MobileFleetHubSavedReceipts {
            handover,
            enrollment,
        })
    }

    /// Call only from the Android foreground service after Android accepted
    /// startForeground. The separate role scope retains the actual phone signer.
    pub fn start_fleet_hub_role(
        &self,
        custody: Arc<MobileFleetHubCustody>,
        no_backup: String,
        document: String,
        start: Arc<MobileFleetHubStart>,
    ) -> Result<Arc<MobileFleetHubOwner>> {
        MobileFleetHubOwner::start(
            self.fleet_phone_node(),
            custody,
            PathBuf::from(no_backup),
            Source::parse(&document)?,
            start.0.clone(),
        )
    }
}

impl MobileFleetHubOwner {
    fn start(
        phone: LocalNode,
        custody: Arc<MobileFleetHubCustody>,
        root: PathBuf,
        source: Source,
        stop: CancellationToken,
    ) -> Result<Arc<Self>> {
        if stop.is_cancelled() {
            return Err(Error::Unavailable);
        }
        let runtime = runtime()?;
        let slot = role_slot()?;
        let current = custody
            .current_local_fleet_hub(root.to_str().ok_or(Error::Storage)?.into())
            .map_err(|_| Error::KeysUnavailable)?;
        let (local, surrender) = local_pins(&current)?;
        if phone.node_id().as_str() != current.keys.pin.device_node_id
            || node_key_fingerprint(&phone.identity.public_key)
                .map(hex::encode)
                .as_deref()
                != Some(current.keys.pin.device_key_blake3.as_str())
            || local.node == source.previous.endpoint.node
            || source.previous.endpoint.fingerprint == local.fingerprint
            || source.previous.endpoint.onion == local.onion
        {
            return Err(Error::InvalidOrigin);
        }
        let (network_owner, network) = network::current()
            .map_err(|_| Error::NetworkChanged)?
            .role_lease();
        let book = rotation::Address::open(&root, &current, &source.public.fleet, &local)
            .map_err(|_| Error::Storage)?;
        let route = book
            .as_ref()
            .map(rotation::Address::active_route)
            .transpose()
            .map_err(|_| Error::Storage)?;
        let launcher = Launcher {
            custody: custody.clone(),
            local: local.clone(),
            surrender: surrender.clone(),
            fleet: source.public.fleet.clone(),
            root,
            phone: phone.clone(),
        };
        let bound = launcher.bind(route)?;
        let store = open_journal(&journal_path(&launcher.root), &source, &local)?;
        let prepared = (bound, launcher.store()?);
        let address = book.map(address::Change::new);
        let receipt = receipt::Journal::open(&launcher.root.join("fleet-hub-role-v1"))?;
        if let Some(record) = receipt.read()? {
            receipt::check_scope(&record, &source, &local, &phone.identity)?;
        }
        if let Some(record) = receipt.enrollment()? {
            receipt::check_enrollment_scope(&record, &source, &local, &phone.identity)?;
        }
        if stop.is_cancelled() {
            return Err(Error::Unavailable);
        }
        let trust = Trust::new(
            source.clone(),
            local.clone(),
            surrender,
            network,
            stop.clone(),
            address.clone(),
        );
        let (completed_tx, completed) = watch::channel(None);
        let run = Arc::new(Run {
            source,
            local,
            store,
            receipt,
            custody,
            pin: current.keys.pin,
            trust,
            address,
            stop,
            completed,
            mount: Mutex::new(None),
            review: Mutex::new(None),
            enrollment_review: Mutex::new(None),
            operation: tokio::sync::Mutex::new(()),
            observed: Mutex::new(None),
        });
        let worker = run.clone();
        runtime.spawn(async move {
            let phase = supervise(worker.clone(), prepared, launcher, network_owner).await;
            worker.trust.revoke();
            if let Ok(mut mounted) = worker.mount.lock() {
                mounted.take();
            }
            if let Some(address) = &worker.address {
                address.close();
            }
            if phase == MobileFleetHubPhase::TeardownUnconfirmed {
                // Reusing this process slot would let an unverified former
                // publisher overlap the next role.
                slot.forget();
            } else {
                drop(slot);
            }
            completed_tx.send_replace(Some(phase));
        });
        Ok(Arc::new(Self { run, runtime }))
    }

    async fn operation<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        AbortOnDropHandle::new(self.runtime.spawn(work))
            .await
            .map_err(|_| Error::Unavailable)?
    }
}

#[uniffi::export]
impl MobileFleetHubOwner {
    pub fn status(&self) -> Result<MobileFleetHubStatus> {
        self.run.status()
    }

    pub fn review_worker_session(
        &self,
        expected: MobileFleetHubWorker,
        profile: ServerProfile,
    ) -> Result<MobileFleetWorkerProof> {
        self.run.worker_proof(&expected, &profile)
    }

    pub async fn prepare_candidate_enrollment(&self) -> Result<MobileFleetHubReview> {
        let run = self.run.clone();
        self.operation(async move { run.prepare_enrollment() })
            .await
    }

    pub async fn confirm_candidate_enrollment(&self, id: String) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.confirm_enrollment(&id).await?;
            run.status()
        })
        .await
    }

    pub async fn prepare_handover(&self) -> Result<MobileFleetHubReview> {
        let run = self.run.clone();
        self.operation(async move { run.prepare() }).await
    }

    pub async fn confirm_handover(&self, id: String) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.confirm(&id).await?;
            run.status()
        })
        .await
    }

    pub async fn recover_handover(&self) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.recover().await?;
            run.status()
        })
        .await
    }

    /// Create the next address of this Hub and offer it to every peer. The
    /// paired identity and the current address stay in use.
    pub async fn prepare_address_change(&self) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.prepare_address_change()?;
            run.status()
        })
        .await
    }

    /// Switch to the exact reviewed address, once every peer reached it.
    pub async fn commit_address_change(&self, id: String) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.commit_address_change(&id).await?;
            run.status()
        })
        .await
    }

    /// Discard the exact reviewed address. It is never used again.
    pub async fn abort_address_change(&self, id: String) -> Result<MobileFleetHubStatus> {
        let run = self.run.clone();
        self.operation(async move {
            run.abort_address_change(&id)?;
            run.status()
        })
        .await
    }

    /// Synchronously fences admission. The native supervisor confirms teardown
    /// and never closes the device's VPN or chat owner.
    pub fn stop_publication(&self) {
        self.run.trust.revoke();
    }

    /// Await the role supervisor's terminal result. TeardownUnconfirmed
    /// keeps the process role slot fenced.
    pub async fn await_stopped(&self) -> Result<MobileFleetHubPhase> {
        let mut watch = self.run.completed.clone();
        let phase = *watch
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::Unavailable)?;
        phase.ok_or(Error::Unavailable)
    }
}

impl Drop for MobileFleetHubOwner {
    fn drop(&mut self) {
        self.run.trust.revoke();
    }
}

impl Run {
    fn mount(&self) -> Result<Mounted> {
        self.mount
            .lock()
            .map_err(|_| Error::Unavailable)?
            .clone()
            .ok_or(Error::Unavailable)
    }

    fn published(&self) -> bool {
        self.mount().is_ok_and(|mounted| {
            *mounted.health.borrow() == ProtectedPublisherStatus::DescriptorPublished
        })
    }

    fn status(&self) -> Result<MobileFleetHubStatus> {
        use MobileFleetHubPhase as Phase;
        let view = self.trust.view();
        let record = self.receipt.read()?;
        let enrollment = self.receipt.enrollment()?;
        let observed = self.observed.lock().map_err(|_| Error::Unavailable)?;
        let local = self
            .store
            .read(|journal| {
                Ok(journal
                    .active()
                    .ok()
                    .cloned()
                    .map(|binding| (binding, journal.all_worker_adoptions_recorded())))
            })
            .ok()
            .flatten();
        let mut origin = self.source.public.clone();
        if let Some(view) = &view {
            origin.revision = view.original.revision;
        }
        let workers = match (view.as_ref(), local.as_ref()) {
            (Some(view), Some((local, _))) => self
                .store
                .read(|journal| {
                    if journal.active()? != local {
                        return Err(FleetError::Stale);
                    }
                    Ok(journal
                        .snapshot(&view.owner)?
                        .grants
                        .iter()
                        .filter(|row| row.grant.role == Role::Worker)
                        .map(|row| {
                            let binding = &row.grant.endpoint;
                            worker(
                                binding,
                                row.revoked.is_some(),
                                journal.worker_adopted(binding).then_some(local.generation),
                            )
                        })
                        .collect::<Vec<_>>())
                })
                .unwrap_or_default(),
            (Some(view), None) => view
                .status
                .workers
                .iter()
                .map(|row| {
                    worker(
                        &row.membership.grant.endpoint,
                        row.membership.revoked.is_some(),
                        row.adopted_generation,
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        let completed = *self.completed.borrow();
        let phase = if let Some(completed) = completed {
            completed
        } else if !self.trust.network_current() {
            Phase::PublicationStopped
        } else if self.mount().is_err() {
            Phase::Starting
        } else if view.is_none() {
            if record.is_some() {
                Phase::OutcomeUnknown
            } else {
                Phase::AwaitingOwner
            }
        } else if !self.published() {
            Phase::Publishing
        } else if view
            .as_ref()
            .is_some_and(|view| view.grant == CandidateGrant::Revoked)
        {
            Phase::Revoked
        } else if let Some((_, all_adopted)) = &local {
            if !self.trust.role_is_current() {
                Phase::AwaitingOwner
            } else if !all_adopted {
                Phase::AdoptionPending
            } else {
                Phase::Active
            }
        } else if record.is_some() {
            match observed.as_ref() {
                Some(TransferOutcome::Pending(_) | TransferOutcome::Surrendered(_)) => {
                    Phase::TransferPending
                }
                _ => Phase::OutcomeUnknown,
            }
        } else if view
            .as_ref()
            .is_some_and(|view| view.grant == CandidateGrant::AwaitingExternalGrant)
        {
            if enrollment.is_some() {
                Phase::EnrollmentOutcomeUnknown
            } else {
                Phase::AwaitingExternalGrant
            }
        } else if self
            .review
            .lock()
            .map_err(|_| Error::Unavailable)?
            .is_some()
        {
            Phase::Prepared
        } else {
            Phase::Eligible
        };
        Ok(MobileFleetHubStatus {
            phase,
            origin,
            local_node: self.local.node.clone(),
            local_pin: hex::encode(self.local.fingerprint),
            local_onion: self.local.onion.clone(),
            local_generation: local
                .filter(|_| matches!(phase, Phase::Active | Phase::AdoptionPending))
                .map(|(local, _)| local.generation),
            workers,
            receipt: record.map(|record| record.request.id),
            can_request_candidate_grant: phase == Phase::AwaitingExternalGrant
                && enrollment.is_none()
                && view
                    .as_ref()
                    .is_some_and(|view| view.can_request_candidate_grant),
            enrollment_recorded_revision: view
                .as_ref()
                .and_then(|view| view.enrollment_recorded_revision),
            enrollment_receipt: enrollment.map(|record| record.request.id),
            address: self.address.as_ref().and_then(|address| address.status()),
        })
    }

    fn prepare(&self) -> Result<MobileFleetHubReview> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        if !self.published() || self.receipt.read()?.is_some() {
            return Err(Error::StaleReview);
        }
        let view = self.trust.view().ok_or(Error::AuthorityExpired)?;
        if !matches!(view.grant, CandidateGrant::Current(_))
            || !matches!(&view.status.coordinator, CoordinatorStatus::Active(binding) if binding == &view.original)
        {
            return Err(Error::Denied);
        }
        let nonce = nonce()?;
        let mut operation = blake3::Hasher::new();
        operation.update(b"harw/android-fleet-handover/v1\0");
        operation.update(&self.local.fingerprint);
        operation.update(&view.original.endpoint.fingerprint);
        operation.update(&view.original.generation.to_le_bytes());
        operation.update(&view.original.revision.to_le_bytes());
        operation.update(&view.owner.fingerprint);
        operation.update(&view.owner.issued_revision.to_le_bytes());
        let id = operation.finalize().to_hex().to_string();
        let prepared = self
            .store
            .update(|journal| {
                if !self.trust.owner_is_current(&view.owner) {
                    return Err(FleetError::Denied);
                }
                journal.prepare_local(&view.original, &view.owner, &id, nonce)
            })
            .map_err(|_| Error::Storage)?;
        self.trust.prepared_at(view.original.revision)?;
        let mut review = self.review.lock().map_err(|_| Error::Unavailable)?;
        *review = Some(BeginRequest {
            id: id.clone(),
            preparation: prepared,
        });
        Ok(self.review_details(id, MobileFleetHubReviewKind::Handover, &view))
    }

    fn prepare_enrollment(&self) -> Result<MobileFleetHubReview> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        if !self.published() || self.receipt.enrollment()?.is_some() {
            return Err(Error::StaleReview);
        }
        let view = self.trust.view().ok_or(Error::AuthorityExpired)?;
        if !view.can_request_candidate_grant
            || view.grant != CandidateGrant::AwaitingExternalGrant
            || !matches!(&view.status.coordinator, CoordinatorStatus::Active(binding) if binding == &view.original)
        {
            return Err(Error::Denied);
        }
        let id = hex::encode(nonce()?);
        let request = MembershipRequest {
            id: id.clone(),
            expected_revision: view.original.revision,
            change: MembershipChange::Grant(RoleGrant {
                role: Role::HubCandidate,
                host: view.owner.clone(),
                endpoint: self.local.clone(),
                worker_epoch: None,
            }),
        };
        let digest = request.digest().map_err(|_| Error::Storage)?;
        *self
            .enrollment_review
            .lock()
            .map_err(|_| Error::Unavailable)? = Some(receipt::Enrollment {
            request,
            origin: view.original.clone(),
            fleet: self.source.public.fleet.clone(),
            digest,
        });
        Ok(self.review_details(id, MobileFleetHubReviewKind::CandidateEnrollment, &view))
    }

    async fn confirm_enrollment(&self, id: &str) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let mount = self.mount()?;
        let original = {
            let mut review = self
                .enrollment_review
                .lock()
                .map_err(|_| Error::Unavailable)?;
            if review.as_ref().is_none_or(|review| review.request.id != id) {
                return Err(Error::StaleReview);
            }
            review.take().ok_or(Error::StaleReview)?
        };
        let MembershipChange::Grant(grant) = &original.request.change else {
            return Err(Error::StaleReview);
        };
        let current = || {
            self.published()
                && self.trust.view().is_some_and(|view| {
                    view.can_request_candidate_grant
                        && view.owner == grant.host
                        && view.original == original.origin
                })
        };
        if !current() {
            return Err(Error::StaleReview);
        }
        self.receipt.record_enrollment(&original)?;
        let revision = mount
            .client
            .enroll_candidate(&original.request, current)
            .await
            .map_err(|_| Error::OutcomeUnknown)?;
        if revision
            != original
                .origin
                .revision
                .checked_add(1)
                .ok_or(Error::OutcomeUnknown)?
        {
            return Err(Error::OutcomeUnknown);
        }
        Ok(())
    }

    fn review_details(
        &self,
        id: String,
        kind: MobileFleetHubReviewKind,
        view: &CandidateAuthorityView,
    ) -> MobileFleetHubReview {
        let mut origin = self.source.public.clone();
        origin.revision = view.original.revision;
        let Member {
            node,
            fingerprint,
            device,
            tenant,
            issued_revision,
            ..
        } = &view.owner;
        let workers = if kind == MobileFleetHubReviewKind::Handover {
            view.status
                .workers
                .iter()
                .filter(|row| row.membership.retirement.is_none())
                .map(|row| {
                    worker(
                        &row.membership.grant.endpoint,
                        row.membership.revoked.is_some(),
                        row.adopted_generation,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        MobileFleetHubReview {
            id,
            kind,
            owner_node: node.clone(),
            owner_pin: hex::encode(fingerprint),
            owner_device: device.clone(),
            owner_tenant: tenant.clone(),
            owner_revision: *issued_revision,
            candidate_surrender_version: self.pin.surrender_key_version,
            candidate_surrender_pin: self.pin.surrender_key_blake3.clone(),
            origin,
            candidate_node: self.local.node.clone(),
            candidate_pin: hex::encode(self.local.fingerprint),
            candidate_onion: self.local.onion.clone(),
            workers,
        }
    }

    async fn confirm(&self, id: &str) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let mount = self.mount()?;
        let request = {
            let mut review = self.review.lock().map_err(|_| Error::Unavailable)?;
            if review.as_ref().is_none_or(|review| review.id != id) {
                return Err(Error::StaleReview);
            }
            review.take().ok_or(Error::StaleReview)?
        };
        let current = || {
            self.published()
                && self.trust.role_is_current()
                && self.trust.view().is_some_and(|view| {
                    view.owner == request.preparation.actor
                        && view.original == request.preparation.previous
                })
        };
        let view = self.trust.view().ok_or(Error::StaleReview)?;
        if !current() || !matches!(view.status.coordinator, CoordinatorStatus::Active(_)) {
            return Err(Error::StaleReview);
        }
        let affected_workers = view
            .status
            .workers
            .iter()
            .filter(|row| row.membership.retirement.is_none())
            .count();
        self.store
            .read(|journal| journal.confirm_preparation(&request.preparation))
            .map_err(|_| Error::StaleReview)?;
        let original = self.receipt.record(request.clone())?;
        let result = mount
            .client
            .begin(&request, current)
            .await
            .map_err(|_| Error::OutcomeUnknown)?;
        let mut outcome = self.observe(&original, result)?;
        let advance = AdvanceRequest {
            id: original.request.id.clone(),
            digest: original.digest,
        };
        // Bounded continuation applies solely to the authenticated exact known operation.
        for _ in 0..affected_workers + 2 {
            if !matches!(
                outcome,
                TransferOutcome::Pending(_) | TransferOutcome::Surrendered(_)
            ) {
                break;
            }
            let result = mount
                .client
                .advance_previous(&advance, current)
                .await
                .map_err(|_| Error::OutcomeUnknown)?;
            outcome = self.observe(&original, result)?;
        }
        for _ in 0..affected_workers {
            if !matches!(outcome, TransferOutcome::Committed(_))
                || self
                    .store
                    .read(|journal| Ok(journal.all_worker_adoptions_recorded()))
                    .map_err(|_| Error::OutcomeUnknown)?
            {
                break;
            }
            let result = mount
                .client
                .adopt_local(&advance, current)
                .await
                .map_err(|_| Error::OutcomeUnknown)?;
            outcome = self.observe(&original, result)?;
        }
        Ok(())
    }

    async fn recover(&self) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let original = self.receipt.read()?.ok_or(Error::StaleReview)?;
        let request = OutcomeRequest {
            id: original.request.id.clone(),
        };
        let mount = self.mount()?;
        let current = || {
            self.trust.network_current()
                && self.trust.view().is_some_and(|view| {
                    view.owner == original.request.preparation.actor
                        && view.original.endpoint == original.request.preparation.previous.endpoint
                        && view.original.generation
                            == original.request.preparation.previous.generation
                })
        };
        let result = mount
            .client
            .outcome(&request, current)
            .await
            .map_err(|_| Error::OutcomeUnknown)?;
        self.observe(&original, result)?;
        Ok(())
    }

    fn observe(
        &self,
        original: &receipt::Saved,
        outcome: TransferOutcome,
    ) -> Result<TransferOutcome> {
        receipt::verify(original, &outcome, &self.source.surrender)?;
        *self.observed.lock().map_err(|_| Error::Unavailable)? = Some(outcome.clone());
        if outcome == TransferOutcome::Unknown {
            return Err(Error::OutcomeUnknown);
        }
        Ok(outcome)
    }
}

/// Launch one publication on its own lease of the role's network. When
/// `withdrawn` ends first, only this launch is retired.
async fn launch_role(
    run: &Run,
    (bound, store): Prepared,
    phone: LocalNode,
    withdrawn: impl Future<Output = ()>,
) -> std::result::Result<Live, AndroidFleetPublisherError> {
    let (lease, network) = run.trust.original_network().role_lease();
    let generation = bound.locator_generation;
    let launch = bound.launch_owned(
        store,
        run.trust.clone(),
        run.source.previous.clone(),
        phone,
        run.source.identity.clone(),
        network,
    );
    tokio::pin!(launch, withdrawn);
    let (publisher, client) = tokio::select! {
        biased;
        () = &mut withdrawn => {
            lease.retire();
            // Drive the same launch through its cleanup. Dropping this
            // future would lose the join result for partially started Arti.
            launch.await
        }
        result = &mut launch => result,
    }?;
    Ok(Live {
        generation,
        publisher,
        client: Arc::new(client),
        lease,
    })
}

async fn supervise(
    run: Arc<Run>,
    prepared: Prepared,
    launcher: Launcher,
    network_owner: ProtectedOnionNetworkOwner,
) -> MobileFleetHubPhase {
    use MobileFleetHubPhase as Phase;
    if run.stop.is_cancelled() {
        return Phase::PublicationStopped;
    }
    let mounted = launch_role(
        &run,
        prepared,
        launcher.phone.clone(),
        run.stop.cancelled(),
    )
    .await;
    let mut active = match mounted {
        Ok(mounted) => mounted,
        Err(AndroidFleetPublisherError::Onion(OnionError::TeardownUnconfirmed)) => {
            return Phase::TeardownUnconfirmed;
        }
        Err(_) if run.stop.is_cancelled() => return Phase::PublicationStopped,
        Err(_) if !run.trust.network_current() => return Phase::NetworkChanged,
        Err(_) => return Phase::Failed,
    };
    // A candidate before its change, or the replaced address while it drains.
    let mut other: Option<Live> = None;
    let mut phase = loop {
        let registered = if let Ok(mut mount) = run.mount.lock() {
            *mount = Some(Mounted {
                client: active.client.clone(),
                health: active.publisher.status(),
            });
            true
        } else {
            false
        };
        if !registered {
            break Phase::Failed;
        }
        let turn = {
            let observe = observe_publication(&run, &active.publisher, &active.client);
            let drive = address::drive(&run, &active, &mut other, &launcher);
            tokio::pin!(observe, drive);
            tokio::select! {
                biased;
                phase = &mut observe => {
                    // Ends a second launch or teardown, which must be joined.
                    run.trust.revoke();
                    match drive.await {
                        address::Turn::End(end) => address::Turn::End(end),
                        address::Turn::Switch | address::Turn::Stopped => {
                            address::Turn::End(phase)
                        }
                    }
                }
                turn = &mut drive => turn,
            }
        };
        match turn {
            address::Turn::Switch => {
                if let Some(next) = other.as_mut() {
                    std::mem::swap(&mut active, next);
                }
            }
            address::Turn::Stopped => break Phase::PublicationStopped,
            address::Turn::End(phase) => break phase,
        }
    };
    run.trust.revoke();
    let mut unconfirmed = active.stop().await.is_err();
    if let Some(other) = other {
        unconfirmed |= other.stop().await.is_err();
    }
    network_owner.retire();
    if unconfirmed {
        phase = Phase::TeardownUnconfirmed;
    }
    phase
}

async fn observe_publication(
    run: &Run,
    publisher: &ProtectedOnionPublisher,
    client: &ProtectedFleetOwnerClient,
) -> MobileFleetHubPhase {
    use MobileFleetHubPhase as Phase;
    let mut health = publisher.status();
    loop {
        if matches!(
            *health.borrow(),
            ProtectedPublisherStatus::Retired(_) | ProtectedPublisherStatus::TeardownUnconfirmed(_)
        ) || !run.trust.network_current()
        {
            return if run.stop.is_cancelled() {
                Phase::PublicationStopped
            } else {
                Phase::NetworkChanged
            };
        }
        let nonce = match nonce() {
            Ok(nonce) => nonce,
            Err(_) => return Phase::Failed,
        };
        let enrollment = match run.receipt.enrollment() {
            Ok(enrollment) => enrollment.map(|row| row.request),
            Err(_) => return Phase::Failed,
        };
        let started = Instant::now();
        let fresh = tokio::select! {
            biased;
            () = run.stop.cancelled() => return Phase::PublicationStopped,
            response = tokio::time::timeout(AUTHORITY_BUDGET,
                client.candidate_authority(nonce, enrollment, || run.trust.network_current())) => response,
        };
        match fresh {
            Ok(Ok(view)) => {
                let revoked = view.grant == CandidateGrant::Revoked;
                let granted = matches!(view.grant, CandidateGrant::Current(_));
                let owner = view.owner.clone();
                match run.trust.install(started, view) {
                    Ok(()) if revoked => return Phase::Revoked,
                    Ok(()) if granted => {
                        if let Ok(Some(record)) = run.receipt.read() {
                            if record.request.preparation.actor != owner {
                                return Phase::Revoked;
                            }
                            let eligible = run.store.read(|journal| {
                                let exact_commit = match journal.outcome(&owner, &record.request.id)
                                {
                                    Ok(outcome @ TransferOutcome::Committed(_)) => {
                                        receipt::verify(&record, &outcome, &run.source.surrender)
                                            .is_ok()
                                    }
                                    _ => false,
                                };
                                Ok(exact_commit
                                    || journal
                                        .confirm_preparation(&record.request.preparation)
                                        .is_ok())
                            });
                            if eligible == Ok(true)
                                && run
                                    .trust
                                    .prepared_at(record.request.preparation.previous.revision)
                                    .is_err()
                            {
                                return Phase::Revoked;
                            }
                        }
                    }
                    Ok(()) | Err(Error::AuthorityExpired) => {}
                    Err(_) => return Phase::Revoked,
                }
            }
            Ok(Err(FleetError::Denied | FleetError::Stale)) => return Phase::Revoked,
            _ => {}
        }
        if super::stored_pin(&run.custody).as_ref() != Ok(&run.pin) {
            return Phase::Failed;
        }
        tokio::select! {
            biased;
            () = run.stop.cancelled() => return Phase::PublicationStopped,
            update = health.changed() => { if update.is_err() { return Phase::Failed; } }
            () = tokio::time::sleep(AUTHORITY_INTERVAL) => {}
        }
    }
}

fn open_journal(path: &Path, source: &Source, local: &PeerBinding) -> Result<HubStore> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => HubStore::open(path, &source.public.fleet, local).map_err(|_| Error::Storage),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let initial = HubJournal::candidate(source.public.fleet.clone(), local.clone())
                .map_err(|_| Error::InvalidOrigin)?;
            HubStore::provision(path, initial).map_err(|_| Error::Storage)
        }
        Err(_) => Err(Error::Storage),
    }
}

fn local_pins(candidate: &MobileFleetHubCandidate) -> Result<(PeerBinding, SurrenderVerifier)> {
    let pin = &candidate.keys.pin;
    let fingerprint: [u8; 32] = hex::decode(&pin.transport_key_blake3)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(Error::KeysUnavailable)?;
    let version =
        std::num::NonZeroU32::new(pin.surrender_key_version).ok_or(Error::KeysUnavailable)?;
    let public = hex::decode(&candidate.keys.surrender_public_key_hex)
        .map_err(|_| Error::KeysUnavailable)?;
    let surrender = SurrenderVerifier::new(version, public).map_err(|_| Error::KeysUnavailable)?;
    Ok((
        PeerBinding {
            node: pin.hub_node_id.clone(),
            fingerprint,
            onion: candidate.onion.clone(),
        },
        surrender,
    ))
}

fn nonce() -> Result<[u8; 32]> {
    let mut nonce = [0; 32];
    aws_lc_rs::rand::fill(&mut nonce).map_err(|_| Error::Unavailable)?;
    Ok(nonce)
}

fn worker(
    endpoint: &PeerBinding,
    revoked: bool,
    adopted_generation: Option<u64>,
) -> MobileFleetHubWorker {
    MobileFleetHubWorker {
        node: endpoint.node.clone(),
        pin: hex::encode(endpoint.fingerprint),
        onion: endpoint.onion.clone(),
        revoked,
        adopted_generation,
    }
}
