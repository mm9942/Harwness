//! Operator-selected service inventory, exclusive storage and process budgets.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

use super::{OnionServerConfig, OnionSupervisor, service_config};
use crate::rotation::LocatorGeneration;
use crate::{AcceptedOnionStream, BootstrapProgress, OnionError, OnionPlane, OnionServiceId};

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
}

static ACTIVE: Mutex<Vec<Active>> = Mutex::new(Vec::new());

pub(super) struct Reservation {
    inventory: Arc<Inventory>,
    index: usize,
    stream_slots: Arc<Semaphore>,
}

impl Reservation {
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
        for mut spec in specs {
            let config = &mut spec.config;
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
            let entry = ValidatedSpec { spec, state, cache };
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

    fn reserve(&self, id: &OnionServiceId) -> Result<Arc<Reservation>, OnionError> {
        let index = self
            .0
            .entries
            .iter()
            .position(|entry| &entry.spec.id == id)
            .ok_or_else(|| config_error("unknown Onion service ID"))?;
        let entry = &self.0.entries[index];
        entry.verify_storage()?;
        let mut active = ACTIVE
            .lock()
            .map_err(|_| config_error("Onion service reservations unavailable"))?;
        let mut circuits = entry.spec.config.limits.max_circuits;
        let mut streams = entry.spec.config.limits.max_streams;
        let mut limits = self.0.limits;
        for running in active.iter() {
            let other = &running.inventory.entries[running.index];
            entry.require_distinct(other)?;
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
        active.push(Active {
            inventory: self.0.clone(),
            index,
        });
        Ok(Arc::new(Reservation {
            inventory: self.0.clone(),
            index,
            stream_slots: Arc::new(Semaphore::new(entry.spec.config.limits.max_streams)),
        }))
    }
}

impl ValidatedSpec {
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
        let config = &self.spec.config;
        let other_config = &other.spec.config;
        if self.spec.id == other.spec.id || config.nickname == other_config.nickname {
            return Err(config_error("duplicate Onion service ID or nickname"));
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

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn spec(
        path: &Path,
        id: &str,
        plane: OnionPlane,
    ) -> Result<OnionServiceSpec, Box<dyn std::error::Error>> {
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
}
