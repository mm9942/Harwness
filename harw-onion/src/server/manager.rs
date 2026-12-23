//! Operator-selected service inventory, exclusive storage and process budgets.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};

use super::{OnionServerConfig, OnionSupervisor, service_config};
use crate::rotation::LocatorGeneration;
use crate::{
    AcceptedOnionStream, BootstrapProgress, OnionError, OnionPlane, OnionPublication,
    OnionServiceId,
};

/// Aggregate upper bounds reserved by managed publishers in this process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnionAggregateLimits {
    pub circuits: usize,
    pub streams: usize,
}

/// Trusted operator configuration for one independently published service.
#[derive(Clone, Debug)]
pub struct OnionServiceSpec {
    pub id: OnionServiceId,
    pub plane: OnionPlane,
    pub locator_generation: LocatorGeneration,
    pub config: OnionServerConfig,
}

/// An immutable inventory of known services. Each running service owns an
/// independent Arti runtime, persistent identity, state and cache.
#[derive(Clone)]
pub struct OnionServiceManager(Arc<Inventory>);

struct Inventory {
    entries: Vec<ValidatedSpec>,
    limits: OnionAggregateLimits,
}

struct ValidatedSpec {
    spec: OnionServiceSpec,
    state: Storage,
    cache: Storage,
}

#[derive(PartialEq, Eq)]
struct Storage {
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

struct Active {
    inventory: Arc<Inventory>,
    index: usize,
    claim: Arc<()>,
    candidate: bool,
}

static ACTIVE: Mutex<Vec<Active>> = Mutex::new(Vec::new());
static CANDIDATE_TURN: Semaphore = Semaphore::const_new(1);

/// A turn to durably reserve one candidate across all local Onion planes.
/// Starting its publisher transfers the turn to the actual runtime reservation.
pub struct OnionCandidateTurn {
    _permit: SemaphorePermit<'static>,
}

/// Physical capacity held for the exact generated identity. The caller must
/// persist its signed offer before handing the reservation to a publisher.
pub struct OnionCandidateReservation(Arc<Reservation>);

impl OnionCandidateReservation {
    pub fn spec(&self) -> &OnionServiceSpec {
        &self.0.inventory.entries[self.0.index].spec
    }

    pub fn start<P, H, F>(
        self,
        progress: P,
        handler: H,
    ) -> Result<OnionCandidatePublisher, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        self.0.verify_storage()?;
        let spec = self.spec().clone();
        let claim = self.0.publication_claim();
        let reservation = Arc::downgrade(&self.0);
        let supervisor = OnionSupervisor::spawn(
            None,
            spec.config,
            spec.id,
            spec.plane,
            spec.locator_generation,
            Some(self.0),
            progress,
            handler,
        );
        Ok(OnionCandidatePublisher {
            supervisor,
            claim,
            reservation,
        })
    }
}

pub(super) struct Reservation {
    inventory: Arc<Inventory>,
    index: usize,
    stream_slots: Arc<Semaphore>,
    claim: Arc<()>,
    candidate_turn: Mutex<Option<OnionCandidateTurn>>,
}

impl Reservation {
    pub(super) fn publication_claim(&self) -> Arc<()> {
        Arc::clone(&self.claim)
    }

    pub(super) fn stream_slots(&self) -> Arc<Semaphore> {
        self.stream_slots.clone()
    }

    pub(super) fn verify_storage(&self) -> Result<(), OnionError> {
        self.inventory.entries[self.index].verify_storage()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut active = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.retain(|entry| {
            !Arc::ptr_eq(&entry.inventory, &self.inventory) || entry.index != self.index
        });
    }
}

/// An exclusive, temporary publisher for an already reserved generation.
/// Dropping this owner requests teardown and retains the capacity charge
/// until the actual supervisor and its accepted streams have stopped.
pub struct OnionCandidatePublisher {
    supervisor: OnionSupervisor,
    claim: Arc<()>,
    reservation: Weak<Reservation>,
}

impl OnionCandidatePublisher {
    pub fn status(&self) -> tokio::sync::watch::Receiver<super::OnionPublisherStatus> {
        self.supervisor.status()
    }

    pub async fn wait_published(&self, timeout: Duration) -> Option<OnionPublication> {
        self.supervisor.wait_published(timeout).await
    }

    pub async fn stop_and_join(self) {
        self.supervisor.stop_and_join().await;
    }

    /// Withdraw this candidate and confirm its publisher runtime finished.
    /// A cancelled wait can be resumed by the same owner.
    pub async fn stop_and_confirm(&mut self) -> Result<(), OnionError> {
        self.supervisor.stop_and_confirm().await
    }

    /// Release the temporary-publisher designation once this candidate is
    /// live and its exact predecessor has been stopped and joined. Admission
    /// remains the enclosing controller's responsibility.
    /// Drop any borrowed supervisor status before calling this method.
    pub fn promote(&self, publication: &OnionPublication) -> Result<(), OnionError> {
        if self.promote_if_current(publication)? {
            Ok(())
        } else {
            Err(config_error(
                "candidate publication changed before promotion",
            ))
        }
    }

    /// Promote only the observed launch. A false result leaves the candidate
    /// turn reserved so a recovering supervisor can publish the route again.
    /// Drop any borrowed supervisor status before calling this method.
    pub fn promote_if_current(&self, publication: &OnionPublication) -> Result<bool, OnionError> {
        let reservation = self
            .reservation
            .upgrade()
            .ok_or_else(|| config_error("candidate publisher no longer owns its reservation"))?;
        if !promote_claim(&self.claim, publication, &self.status())? {
            return Ok(false);
        }
        let turn = reservation
            .candidate_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(turn);
        Ok(true)
    }
}

fn promote_claim(
    claim: &Arc<()>,
    publication: &OnionPublication,
    status: &tokio::sync::watch::Receiver<super::OnionPublisherStatus>,
) -> Result<bool, OnionError> {
    if !publication.belongs_to(claim) {
        return Err(config_error(
            "candidate publication changed before promotion",
        ));
    }
    // A recovering supervisor reuses the reservation. Pin this launch's
    // Published state across the role change, before taking the process lock.
    let state = status.borrow();
    status
        .has_changed()
        .map_err(|_| config_error("candidate publisher status is unavailable"))?;
    if !matches!(
        &*state,
        super::OnionPublisherStatus::Published(current) if current.same_launch(publication)
    ) {
        return Ok(false);
    }
    let mut active = ACTIVE
        .lock()
        .map_err(|_| config_error("Onion service reservations unavailable"))?;
    if active.iter().any(|entry| {
        !Arc::ptr_eq(&entry.claim, claim)
            && entry.inventory.entries[entry.index].spec.id == *publication.service_id()
    }) {
        return Err(config_error(
            "predecessor publication still owns its reservation",
        ));
    }
    let role = active
        .iter_mut()
        .find(|entry| Arc::ptr_eq(&entry.claim, claim))
        .filter(|entry| entry.candidate)
        .ok_or_else(|| config_error("candidate reservation is unavailable"))?;
    // Serialize only the physical role change with retirement.
    Ok(publication.with_live(|| role.candidate = false).is_some())
}

impl OnionServiceManager {
    /// Validate identities, paths and labels without starting Tor. Paths must
    /// be existing private directories and each service needs a pinned locator.
    pub fn new(
        limits: OnionAggregateLimits,
        specs: impl IntoIterator<Item = OnionServiceSpec>,
    ) -> Result<Self, OnionError> {
        if limits.circuits == 0 || limits.streams == 0 {
            return Err(config_error("Onion aggregate limits must be nonzero"));
        }
        let mut entries = Vec::new();
        for spec in specs {
            let entry = ValidatedSpec::validate(spec, limits)?;
            for previous in &entries {
                entry.require_distinct(previous)?;
            }
            entries.push(entry);
        }
        Ok(Self(Arc::new(Inventory { entries, limits })))
    }

    /// Start a defined service under a reserved slice of the aggregate limit.
    /// The returned supervisor owns the service until withdrawn or dropped.
    pub fn start<P, H, F>(
        &self,
        id: &OnionServiceId,
        progress: P,
        handler: H,
    ) -> Result<OnionSupervisor, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let reservation = self.reserve(id)?;
        let spec = &self.0.entries[reservation.index].spec;
        Ok(OnionSupervisor::spawn(
            None,
            spec.config.clone(),
            spec.id.clone(),
            spec.plane,
            spec.locator_generation,
            Some(reservation),
            progress,
            handler,
        ))
    }

    /// Wait in FIFO order before signing a fresh candidate reservation.
    pub async fn wait_candidate_turn(&self) -> Result<OnionCandidateTurn, OnionError> {
        CANDIDATE_TURN
            .acquire()
            .await
            .map(|permit| OnionCandidateTurn { _permit: permit })
            .map_err(|_| config_error("Onion candidate turn is unavailable"))
    }

    /// Start an already reserved generation beside the actual live managed
    /// predecessor. This is the only inventory path that permits a duplicate
    /// logical service ID. The controller supplies its durable counter before
    /// the reservation, which may exceed the active locator after an abort.
    pub fn start_candidate<P, H, F>(
        &self,
        predecessor: &OnionPublication,
        high_water_before_reservation: LocatorGeneration,
        candidate: OnionServiceSpec,
        progress: P,
        handler: H,
    ) -> Result<OnionCandidatePublisher, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let permit = CANDIDATE_TURN
            .try_acquire()
            .map_err(|_| config_error("Onion candidate slot is unavailable"))?;
        self.start_candidate_with_turn(
            OnionCandidateTurn { _permit: permit },
            predecessor,
            high_water_before_reservation,
            candidate,
            progress,
            handler,
        )
    }

    /// Transfer the controller's turn to the candidate's physical reservation.
    pub fn start_candidate_with_turn<P, H, F>(
        &self,
        turn: OnionCandidateTurn,
        predecessor: &OnionPublication,
        high_water_before_reservation: LocatorGeneration,
        candidate: OnionServiceSpec,
        progress: P,
        handler: H,
    ) -> Result<OnionCandidatePublisher, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let inventory = Self::new(self.0.limits, [candidate])?;
        let reservation =
            inventory.reserve_candidate(predecessor, high_water_before_reservation)?;
        *reservation
            .candidate_turn
            .lock()
            .map_err(|_| config_error("candidate turn could not be retained"))? = Some(turn);
        OnionCandidateReservation(reservation).start(progress, handler)
    }

    /// The caller has persisted a scoped intent and acquired the shared turn.
    /// Check all process budgets and aliases before generating any key. The
    /// inventory lock stays held through provisioning and reservation, so a
    /// competing ordinary publisher cannot spend the same resources.
    pub fn provision_candidate_with_turn(
        &self,
        turn: OnionCandidateTurn,
        predecessor: &OnionPublication,
        high_water: LocatorGeneration,
        candidate: OnionServiceSpec,
    ) -> Result<OnionCandidateReservation, OnionError> {
        if candidate.config.expected_locator.is_some()
            || candidate.config.virtual_port != predecessor.locator().port()
        {
            return Err(config_error(
                "candidate provisioning requires a fresh identity on the enrolled port",
            ));
        }
        let entry = ValidatedSpec::validate_storage(candidate, self.0.limits)?;
        let inventory = Self(Arc::new(Inventory {
            entries: vec![entry],
            limits: self.0.limits,
        }));
        let reservation = inventory.reserve_candidate(predecessor, high_water)?;
        *reservation
            .candidate_turn
            .lock()
            .map_err(|_| config_error("candidate turn could not be retained"))? = Some(turn);
        Ok(OnionCandidateReservation(reservation))
    }

    fn reserve(&self, id: &OnionServiceId) -> Result<Arc<Reservation>, OnionError> {
        let index = self
            .0
            .entries
            .iter()
            .position(|entry| &entry.spec.id == id)
            .ok_or_else(|| config_error("unknown Onion service ID"))?;
        self.reserve_index(index, None)
    }

    fn reserve_candidate(
        &self,
        predecessor: &OnionPublication,
        high_water: LocatorGeneration,
    ) -> Result<Arc<Reservation>, OnionError> {
        let spec = &self.0.entries[0].spec;
        if !predecessor.is_live()
            || &spec.id != predecessor.service_id()
            || spec.plane != predecessor.plane()
            || high_water < predecessor.locator_generation()
            || high_water.next().ok() != Some(spec.locator_generation)
        {
            return Err(config_error(
                "candidate does not match the live service reservation",
            ));
        }
        self.reserve_index(0, Some(predecessor))
    }

    fn reserve_index(
        &self,
        index: usize,
        predecessor: Option<&OnionPublication>,
    ) -> Result<Arc<Reservation>, OnionError> {
        let entry = &self.0.entries[index];
        entry.verify_storage()?;
        let mut active = ACTIVE
            .lock()
            .map_err(|_| config_error("Onion service reservations unavailable"))?;
        if active.len() >= 3 {
            return Err(config_error("Onion aggregate publisher limit reached"));
        }
        if let Some(predecessor) = predecessor
            && (active.len() > 2
                || !predecessor.is_live()
                || active.iter().any(|row| row.candidate)
                || !active.iter().any(|row| predecessor.belongs_to(&row.claim)))
        {
            return Err(config_error("Onion candidate slot is unavailable"));
        }
        let mut circuits = entry.spec.config.limits.max_circuits;
        let mut streams = entry.spec.config.limits.max_streams;
        let mut limits = self.0.limits;
        for running in active.iter() {
            let other = &running.inventory.entries[running.index];
            if predecessor.is_some_and(|publication| publication.belongs_to(&running.claim)) {
                entry.require_distinct_transport(other)?;
            } else {
                entry.require_distinct(other)?;
            }
            circuits = circuits.saturating_add(other.spec.config.limits.max_circuits);
            streams = streams.saturating_add(other.spec.config.limits.max_streams);
            limits.circuits = limits.circuits.min(running.inventory.limits.circuits);
            limits.streams = limits.streams.min(running.inventory.limits.streams);
        }
        if circuits > limits.circuits || streams > limits.streams {
            return Err(config_error(
                "Onion process circuit or stream budget exhausted",
            ));
        }
        let inventory = if entry.spec.config.expected_locator.is_none() {
            if predecessor.is_none() || index != 0 || self.0.entries.len() != 1 {
                return Err(config_error(
                    "identity generation requires a live candidate turn",
                ));
            }
            entry.verify_storage()?;
            let mut spec = entry.spec.clone();
            let locator = super::OnionServer::provision_identity(&spec.config)?;
            entry.verify_storage()?;
            spec.config.expected_locator = Some(locator);
            let prepared = ValidatedSpec::validate(spec, self.0.limits)?;
            for running in active.iter() {
                prepared.require_distinct_transport(&running.inventory.entries[running.index])?;
            }
            Arc::new(Inventory {
                entries: vec![prepared],
                limits: self.0.limits,
            })
        } else {
            self.0.clone()
        };
        let claim = Arc::new(());
        active.push(Active {
            inventory: inventory.clone(),
            index,
            claim: Arc::clone(&claim),
            candidate: predecessor.is_some(),
        });
        Ok(Arc::new(Reservation {
            inventory,
            index,
            stream_slots: Arc::new(Semaphore::new(entry.spec.config.limits.max_streams)),
            claim,
            candidate_turn: Mutex::new(None),
        }))
    }
}

impl ValidatedSpec {
    fn validate(spec: OnionServiceSpec, limits: OnionAggregateLimits) -> Result<Self, OnionError> {
        let config = &spec.config;
        let Some(locator) = config.expected_locator.as_ref() else {
            return Err(OnionError::Identity(
                "managed Onion service needs a recorded locator",
            ));
        };
        if config.virtual_port != locator.port() {
            return Err(OnionError::Identity(
                "managed Onion service port differs from recorded locator",
            ));
        }
        Self::validate_storage(spec, limits)
    }

    fn validate_storage(
        mut spec: OnionServiceSpec,
        limits: OnionAggregateLimits,
    ) -> Result<Self, OnionError> {
        let config = &mut spec.config;
        let accept = config.limits;
        if accept.max_circuits == 0
            || accept.max_streams == 0
            || accept.max_streams_per_circuit == 0
            || accept.max_circuits > limits.circuits.min(tokio::sync::Semaphore::MAX_PERMITS)
            || accept.max_streams > limits.streams.min(tokio::sync::Semaphore::MAX_PERMITS)
            || accept.circuit_idle.is_zero()
            || accept.rendezvous_timeout.is_zero()
            || config.bootstrap_timeout.is_zero()
            || config.bootstrap_timeout > Duration::from_secs(600)
        {
            return Err(config_error("invalid managed Onion service limits"));
        }
        service_config(config)?;
        let state = Storage::open(&config.state_dir)?;
        let cache = Storage::open(&config.cache_dir)?;
        if state.overlaps(&cache) {
            return Err(config_error("Onion service state and cache overlap"));
        }
        config.state_dir.clone_from(&state.path);
        config.cache_dir.clone_from(&cache.path);
        Ok(Self { spec, state, cache })
    }

    fn verify_storage(&self) -> Result<(), OnionError> {
        if Storage::open(&self.state.path)? != self.state
            || Storage::open(&self.cache.path)? != self.cache
        {
            return Err(config_error(
                "Onion service storage changed after validation",
            ));
        }
        Ok(())
    }

    fn require_distinct(&self, other: &Self) -> Result<(), OnionError> {
        if self.spec.id == other.spec.id {
            return Err(config_error("duplicate Onion service ID"));
        }
        self.require_distinct_transport(other)
    }

    fn require_distinct_transport(&self, other: &Self) -> Result<(), OnionError> {
        let config = &self.spec.config;
        let other_config = &other.spec.config;
        if config.nickname == other_config.nickname {
            return Err(config_error("duplicate Onion service nickname"));
        }
        if config
            .expected_locator
            .as_ref()
            .map(crate::OnionLocator::host)
            == other_config
                .expected_locator
                .as_ref()
                .map(crate::OnionLocator::host)
        {
            return Err(OnionError::Identity(
                "Onion services have the same Tor identity",
            ));
        }
        if [&self.state, &self.cache].into_iter().any(|path| {
            [&other.state, &other.cache]
                .into_iter()
                .any(|other| path.overlaps(other))
        }) {
            return Err(config_error("managed Onion service storage overlaps"));
        }
        Ok(())
    }
}

impl Storage {
    fn open(path: &Path) -> Result<Self, OnionError> {
        if !path.is_absolute() {
            return Err(config_error("Onion service directories must be absolute"));
        }
        let path = path
            .canonicalize()
            .map_err(|_| config_error("Onion service directory is unavailable"))?;
        let metadata = path
            .metadata()
            .map_err(|_| config_error("Onion service directory is unavailable"))?;
        if !metadata.is_dir() {
            return Err(config_error("Onion service storage is not a directory"));
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.mode() & 0o077 != 0 {
                return Err(config_error("Onion service directory is not private"));
            }
            (metadata.dev(), metadata.ino())
        };
        Ok(Self {
            path,
            #[cfg(unix)]
            identity,
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self.identity == other.identity {
            return true;
        }
        self.path.starts_with(&other.path) || other.path.starts_with(&self.path)
    }
}

fn config_error(message: &str) -> OnionError {
    OnionError::Config(message.into())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::DirBuilderExt;

    use super::*;
    use crate::{AcceptLimits, OnionServer};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    static TEST_RESERVATIONS: Mutex<()> = Mutex::new(());

    fn spec(path: &Path, id: &str, plane: OnionPlane) -> TestResult<OnionServiceSpec> {
        let path = path.join(id);
        let mut config = OnionServerConfig::new(path.join("state"), path.join("cache"));
        for dir in [&config.state_dir, &config.cache_dir] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        config.nickname = id.into();
        config.limits = AcceptLimits {
            max_streams: 2,
            max_circuits: 2,
            ..AcceptLimits::default()
        };
        config.expected_locator = Some(OnionServer::provision_identity(&config)?);
        Ok(OnionServiceSpec {
            id: OnionServiceId::new(id)?,
            plane,
            locator_generation: LocatorGeneration::FIRST,
            config,
        })
    }

    const PROCESS_LIMITS: OnionAggregateLimits = OnionAggregateLimits {
        circuits: 64,
        streams: 64,
    };

    fn publisher(
        path: &Path,
        id: &str,
        plane: OnionPlane,
        capacity: usize,
    ) -> TestResult<OnionServiceSpec> {
        let mut service = spec(path, id, plane)?;
        service.config.limits.max_circuits = capacity;
        service.config.limits.max_streams = capacity;
        Ok(service)
    }

    fn publication(
        service: &OnionServiceSpec,
        reserved: &Reservation,
    ) -> TestResult<(crate::publication::PublicationOwner, OnionPublication)> {
        Ok(crate::publication::PublicationOwner::new_scoped(
            service.id.clone(),
            service.plane,
            service
                .config
                .expected_locator
                .clone()
                .ok_or("publication pin")?,
            service.locator_generation,
            Some(reserved.publication_claim()),
            #[cfg(all(unix, feature = "protected-service"))]
            None,
        )?)
    }

    #[test]
    fn separate_control_and_workspace_managers_share_the_client_process_budget() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let client = publisher(dir.path(), "harw-session", OnionPlane::Client, 40)?;
        let control = publisher(dir.path(), "harw-fleet-control", OnionPlane::Internal, 24)?;
        let workspace = publisher(dir.path(), "harw-workspace", OnionPlane::Internal, 24)?;
        let start = |service: &OnionServiceSpec, limits| {
            OnionServiceManager::new(limits, [service.clone()])?.start(
                &service.id,
                |_| {},
                |_| async {},
            )
        };
        let generous = OnionAggregateLimits {
            circuits: 65,
            streams: 65,
        };
        for (extra, blocked) in [(&control, &workspace), (&workspace, &control)] {
            // Exercise start's synchronous admission. The current-thread runtime
            // is never driven, so the queued supervisors cannot bootstrap Tor.
            let runtime = tokio::runtime::Builder::new_current_thread().build()?;
            let _entered = runtime.enter();
            let _client = start(&client, PROCESS_LIMITS)?;
            for (circuits, streams) in [(25, 24), (24, 25)] {
                let mut large = extra.clone();
                large.config.limits.max_circuits = circuits;
                large.config.limits.max_streams = streams;
                assert!(matches!(
                    start(&large, generous),
                    Err(OnionError::Config(reason)) if reason.contains("budget exhausted")
                ));
            }
            let _active = start(extra, PROCESS_LIMITS)?;
            assert!(matches!(
                start(blocked, PROCESS_LIMITS),
                Err(OnionError::Config(reason)) if reason.contains("budget exhausted")
            ));
        }
        Ok(())
    }

    #[test]
    fn fresh_candidate_is_provisioned_only_inside_the_reserved_budget() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let client = publisher(dir.path(), "harw-session", OnionPlane::Client, 40)?;
        let manager = OnionServiceManager::new(PROCESS_LIMITS, [client.clone()])?;
        let primary = manager.reserve(&client.id)?;
        let (_owner, current) = publication(&client, &primary)?;
        let mut candidate = client.clone();
        candidate.locator_generation = LocatorGeneration::new(2)?;
        candidate.config.nickname = "fresh-session".into();
        candidate.config.state_dir = dir.path().join("fresh-state");
        candidate.config.cache_dir = dir.path().join("fresh-cache");
        candidate.config.expected_locator = None;
        for path in [&candidate.config.state_dir, &candidate.config.cache_dir] {
            std::fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        let reserve = |spec| {
            let turn = OnionCandidateTurn {
                _permit: CANDIDATE_TURN
                    .try_acquire()
                    .map_err(|_| config_error("test turn unavailable"))?,
            };
            manager.provision_candidate_with_turn(turn, &current, LocatorGeneration::FIRST, spec)
        };
        assert!(reserve(candidate.clone()).is_err());
        assert!(OnionServer::stored_identity(&candidate.config)?.is_none());
        candidate.config.limits.max_streams = 24;
        candidate.config.limits.max_circuits = 24;
        let prepared = reserve(candidate.clone())?;
        assert!(CANDIDATE_TURN.try_acquire().is_err());
        assert_ne!(
            prepared.spec().config.expected_locator,
            client.config.expected_locator
        );
        assert_eq!(
            OnionServer::stored_identity(&candidate.config)?,
            prepared.spec().config.expected_locator
        );
        drop(prepared);
        assert!(reserve(candidate).is_err());
        Ok(())
    }

    #[test]
    fn workspace_leaves_room_for_the_exact_client_rotation_budget() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let workspace = publisher(dir.path(), "harw-workspace", OnionPlane::Internal, 24)?;
        let client = publisher(dir.path(), "harw-session", OnionPlane::Client, 20)?;
        let mut successor = publisher(dir.path(), "session-next", OnionPlane::Client, 20)?;
        successor.id = client.id.clone();
        successor.locator_generation = LocatorGeneration::new(2)?;
        let tools = OnionServiceManager::new(PROCESS_LIMITS, [workspace.clone()])?;
        let clients = OnionServiceManager::new(PROCESS_LIMITS, [client.clone()])?;
        let _workspace = tools.reserve(&workspace.id)?;
        let primary = clients.reserve(&client.id)?;
        let (_owner, current) = publication(&client, &primary)?;
        // An over-budget attempt must also give the process candidate turn back.
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let _entered = runtime.enter();
        let launch = |spec| {
            clients.start_candidate(
                &current,
                LocatorGeneration::FIRST,
                spec,
                |_| {},
                |_| async {},
            )
        };
        let mut oversized = successor.clone();
        oversized.config.limits.max_streams += 1;
        assert!(matches!(
            launch(oversized),
            Err(OnionError::Config(reason)) if reason.contains("budget exhausted")
        ));
        let _candidate = launch(successor)?;
        Ok(())
    }

    #[test]
    fn last_control_stream_half_holds_identity_paths_and_process_budget() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let control = publisher(dir.path(), "harw-fleet-control", OnionPlane::Internal, 24)?;
        let workspace = publisher(dir.path(), "harw-workspace", OnionPlane::Internal, 24)?;
        let client = publisher(dir.path(), "harw-session", OnionPlane::Client, 40)?;
        let fleet = OnionServiceManager::new(PROCESS_LIMITS, [control.clone()])?;
        let reserved = fleet.reserve(&control.id)?;
        let (owner, current) = publication(&control, &reserved)?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (owner, slots, handler, accepted) =
            runtime.block_on(super::super::accept::tests::upgraded_publication_socket(
                owner,
                current,
                control.config.limits,
                Some(reserved),
            ))?;
        let (socket, ingress) = accepted.into_parts();
        let (read, write) = tokio::io::split(socket);
        owner.retire();
        handler.abort();
        assert!(
            runtime
                .block_on(handler)
                .is_err_and(|error| error.is_cancelled())
        );
        drop(fleet);
        drop(read);
        assert!(!ingress.publication().is_live());
        assert_eq!(slots.available_permits(), 23);

        let reserve = |service: OnionServiceSpec| {
            let id = service.id.clone();
            OnionServiceManager::new(PROCESS_LIMITS, [service])?.reserve(&id)
        };
        let mut same_key = workspace.clone();
        same_key.config.virtual_port = 9443;
        same_key.config.expected_locator = Some(crate::OnionLocator::new(
            ingress.publication().locator().host(),
            9443,
        )?);
        assert!(matches!(reserve(same_key), Err(OnionError::Identity(_))));
        let alias = dir.path().join("control-cache-link");
        std::os::unix::fs::symlink(&control.config.cache_dir, &alias)?;
        let mut same_path = workspace.clone();
        same_path.config.state_dir = alias;
        assert!(matches!(
            reserve(same_path),
            Err(OnionError::Config(reason)) if reason.contains("storage overlaps")
        ));
        let mut nested = workspace.clone();
        nested.config.cache_dir = control.config.state_dir.join("nested");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&nested.config.cache_dir)?;
        assert!(matches!(
            reserve(nested),
            Err(OnionError::Config(reason)) if reason.contains("storage overlaps")
        ));
        let _client = reserve(client)?;
        assert!(matches!(
            reserve(workspace.clone()),
            Err(OnionError::Config(reason)) if reason.contains("budget exhausted")
        ));
        drop(write);
        assert_eq!(slots.available_permits(), 24);
        drop(reserve(control)?);
        let _workspace = reserve(workspace)?;
        Ok(())
    }

    #[test]
    fn rejects_shared_identity_even_on_a_different_port() -> TestResult {
        let dir = tempfile::tempdir()?;
        let client = spec(dir.path(), "shared-key-client", OnionPlane::Client)?;
        let mut internal = spec(dir.path(), "shared-key-internal", OnionPlane::Internal)?;
        let host = client
            .config
            .expected_locator
            .as_ref()
            .ok_or("client pin")?
            .host();
        internal.config.virtual_port = 9443;
        internal.config.expected_locator = Some(crate::OnionLocator::new(host, 9443)?);
        assert!(matches!(
            OnionServiceManager::new(
                OnionAggregateLimits {
                    circuits: 4,
                    streams: 4
                },
                [client, internal]
            ),
            Err(OnionError::Identity(_))
        ));
        Ok(())
    }

    #[test]
    fn rejects_a_symlink_to_another_services_cache() -> TestResult {
        let dir = tempfile::tempdir()?;
        let client = spec(dir.path(), "alias-client", OnionPlane::Client)?;
        let mut internal = spec(dir.path(), "alias-internal", OnionPlane::Internal)?;
        let alias = dir.path().join("cache-alias");
        std::os::unix::fs::symlink(&client.config.cache_dir, &alias)?;
        internal.config.state_dir = alias;
        assert!(
            OnionServiceManager::new(
                OnionAggregateLimits {
                    circuits: 4,
                    streams: 4
                },
                [client, internal]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn reserve_before_launch_and_keep_claim_until_last_stream_releases() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let client = spec(dir.path(), "budget-client", OnionPlane::Client)?;
        let internal = spec(dir.path(), "budget-internal", OnionPlane::Internal)?;
        let client_id = client.id.clone();
        let internal_id = internal.id.clone();
        let inventory = OnionServiceManager::new(
            OnionAggregateLimits {
                circuits: 4,
                streams: 2,
            },
            [client, internal],
        )?;
        let active = inventory.reserve(&client_id)?;
        assert!(inventory.reserve(&client_id).is_err());
        assert!(
            inventory
                .reserve(&OnionServiceId::new("unknown-service")?)
                .is_err()
        );
        let upgraded = active.clone();
        drop(active);
        assert!(inventory.reserve(&internal_id).is_err());
        drop(upgraded);
        let _restart = inventory.reserve(&internal_id)?;
        Ok(())
    }
    #[test]
    fn replacement_cannot_admit_streams_still_charged_to_its_old_publication() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let service = spec(dir.path(), "restart-stream-budget", OnionPlane::Client)?;
        let inventory = OnionServiceManager::new(
            OnionAggregateLimits {
                circuits: 2,
                streams: 2,
            },
            [service.clone()],
        )?;
        let reserved = inventory.reserve(&service.id)?;
        let old = super::super::stream_slots(service.config.limits, Some(&reserved));
        let transferred = old.try_acquire_many_owned(2)?;
        let replacement = super::super::stream_slots(service.config.limits, Some(&reserved));
        assert!(replacement.clone().try_acquire_owned().is_err());
        drop(transferred);
        assert!(replacement.try_acquire_many_owned(2).is_ok());
        Ok(())
    }

    #[test]
    fn rotation_slot_needs_the_live_exact_primary_and_only_admits_one_candidate() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let primary = spec(dir.path(), "rotation-primary", OnionPlane::Client)?;
        let sibling = spec(dir.path(), "rotation-sibling", OnionPlane::Internal)?;
        let mut candidate = spec(dir.path(), "rotation-candidate", OnionPlane::Client)?;
        candidate.id = primary.id.clone();
        candidate.locator_generation = LocatorGeneration::new(2)?;
        let limits = OnionAggregateLimits {
            circuits: 6,
            streams: 6,
        };
        assert!(OnionServiceManager::new(limits, [primary.clone(), candidate.clone()]).is_err());
        let primary_inventory =
            OnionServiceManager::new(limits, [primary.clone(), sibling.clone()])?;
        let candidate_inventory = OnionServiceManager::new(limits, [candidate.clone()])?;
        let reserved = primary_inventory.reserve(&primary.id)?;
        let _sibling = primary_inventory.reserve(&sibling.id)?;
        assert!(candidate_inventory.reserve(&candidate.id).is_err());

        let make_publication = |claim| {
            crate::publication::PublicationOwner::new_scoped(
                primary.id.clone(),
                primary.plane,
                primary
                    .config
                    .expected_locator
                    .clone()
                    .ok_or("primary pin")?,
                primary.locator_generation,
                claim,
                #[cfg(all(unix, feature = "protected-service"))]
                None,
            )
            .map_err(Box::<dyn std::error::Error>::from)
        };
        let (_local_only, unbound) = make_publication(None)?;
        assert!(
            candidate_inventory
                .reserve_candidate(&unbound, LocatorGeneration::FIRST)
                .is_err()
        );
        let (owner, publication) = make_publication(Some(reserved.publication_claim()))?;
        assert!(
            candidate_inventory
                .reserve_candidate(&publication, LocatorGeneration::new(2)?)
                .is_err()
        );
        let claimed =
            candidate_inventory.reserve_candidate(&publication, LocatorGeneration::FIRST)?;
        assert!(
            candidate_inventory
                .reserve_candidate(&publication, LocatorGeneration::FIRST)
                .is_err()
        );
        drop(claimed);
        owner.retire();
        assert!(
            candidate_inventory
                .reserve_candidate(&publication, LocatorGeneration::FIRST)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn normal_fourth_admission_is_refused_even_when_resource_budget_remains() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let names = ["fourth-one", "fourth-two", "fourth-three", "fourth-four"];
        let specs = names
            .iter()
            .map(|name| spec(dir.path(), name, OnionPlane::Client))
            .collect::<Result<Vec<_>, _>>()?;
        let manager = OnionServiceManager::new(
            OnionAggregateLimits {
                circuits: 100,
                streams: 100,
            },
            specs,
        )?;
        let [_one, _two, _three] = [
            manager.reserve(&OnionServiceId::new(names[0])?)?,
            manager.reserve(&OnionServiceId::new(names[1])?)?,
            manager.reserve(&OnionServiceId::new(names[2])?)?,
        ];
        assert!(manager.reserve(&OnionServiceId::new(names[3])?).is_err());
        Ok(())
    }

    #[test]
    fn candidate_promotion_waits_for_the_predecessors_retained_allocation() -> TestResult {
        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let old = spec(dir.path(), "promotion-old", OnionPlane::Client)?;
        let mut new = spec(dir.path(), "promotion-new", OnionPlane::Client)?;
        new.id = old.id.clone();
        new.locator_generation = LocatorGeneration::new(2)?;
        let limits = OnionAggregateLimits {
            circuits: 4,
            streams: 4,
        };
        let old_manager = OnionServiceManager::new(limits, [old.clone()])?;
        let new_manager = OnionServiceManager::new(limits, [new.clone()])?;
        let old_reserved = old_manager.reserve(&old.id)?;
        let (old_owner, old_pub) = publication(&old, &old_reserved)?;
        let candidate = new_manager.reserve_candidate(&old_pub, LocatorGeneration::FIRST)?;
        let (_new_owner, new_pub) = publication(&new, &candidate)?;
        let (_sender, status) = tokio::sync::watch::channel(
            super::super::OnionPublisherStatus::Published(new_pub.clone()),
        );
        let held_stream_owner = old_reserved.clone();
        old_owner.retire();
        drop(old_reserved);
        assert!(promote_claim(&candidate.claim, &new_pub, &status).is_err());
        drop(held_stream_owner);
        assert!(promote_claim(&candidate.claim, &new_pub, &status)?);
        assert!(promote_claim(&candidate.claim, &new_pub, &status).is_err());
        assert!(new_pub.is_live());
        Ok(())
    }

    #[test]
    fn promotion_requires_the_current_published_launch_even_for_the_same_claim() -> TestResult {
        use super::super::OnionPublisherStatus::{Published, Publishing};

        let _test_reservations = TEST_RESERVATIONS.lock().map_err(|_| "test reservations")?;
        let dir = tempfile::tempdir()?;
        let old = spec(dir.path(), "current-old", OnionPlane::Client)?;
        let mut next = spec(dir.path(), "current-next", OnionPlane::Client)?;
        next.id = old.id.clone();
        next.locator_generation = LocatorGeneration::new(2)?;
        let active = OnionServiceManager::new(PROCESS_LIMITS, [old.clone()])?.reserve(&old.id)?;
        let (owner, predecessor) = publication(&old, &active)?;
        let candidate = OnionServiceManager::new(PROCESS_LIMITS, [next.clone()])?
            .reserve_candidate(&predecessor, LocatorGeneration::FIRST)?;
        owner.retire();
        drop(active);

        let (first_owner, first) = publication(&next, &candidate)?;
        let (sender, status) = tokio::sync::watch::channel(Published(first.clone()));
        let observed = first.clone();
        let (closed, stale) = tokio::sync::watch::channel(Published(first.clone()));
        drop(closed);
        assert!(promote_claim(&candidate.claim, &observed, &stale).is_err());
        sender.send_replace(Publishing(first.clone()));
        assert!(observed.is_live());
        assert!(!promote_claim(&candidate.claim, &observed, &status)?);

        // A restart keeps the claim, locator and durable generation. Only
        // the actual launch identity distinguishes these two live values.
        let (_replacement_owner, replacement) = publication(&next, &candidate)?;
        sender.send_replace(Published(replacement.clone()));
        assert!(!promote_claim(&candidate.claim, &observed, &status)?);
        first_owner.retire();
        sender.send_replace(Published(first));
        assert!(!promote_claim(&candidate.claim, &observed, &status)?);
        sender.send_replace(Published(replacement.clone()));
        assert!(promote_claim(&candidate.claim, &replacement, &status)?);
        Ok(())
    }
}
