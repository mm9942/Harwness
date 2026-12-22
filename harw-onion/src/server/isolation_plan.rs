//! Preflight for independently pinned embedded Onion publishers.
//!
//! The plan carries no peer authority. It is built only from local operator
//! configuration. Preparing does not create state, start tasks or generate keys.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{OnionServer, OnionServerConfig, OnionSupervisor, service_config};
use crate::rotation::LocatorGeneration;
use crate::{AcceptedOnionStream, BootstrapProgress, OnionError, OnionPlane, OnionServiceId};

/// Aggregate application-level admission ceilings, shared by both publishers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublisherBudget {
    /// Maximum configured rendezvous circuits across all publishers.
    pub circuits: usize,
    /// Maximum configured accepted streams across all publishers.
    pub streams: usize,
}

/// Prepared, immutable two-service plan. Both publishers must already have
/// distinct, expected service identities and operator-owned private state.
#[derive(Debug)]
pub struct IsolatedOnionPlan {
    client: IsolatedOnionSpec,
    internal: IsolatedOnionSpec,
}

/// Trusted per-service deployment input, not a transport claim.
#[derive(Clone, Debug)]
pub struct IsolatedOnionSpec {
    /// Stable service identifier.
    pub id: OnionServiceId,
    /// Durable generation of the independently pinned locator.
    pub locator_generation: LocatorGeneration,
    /// Publisher settings including its expected locator.
    pub publisher: OnionServerConfig,
}

impl IsolatedOnionPlan {
    /// Check pair topology and resource reservations before any launch.
    ///
    /// The caller must protect the pre-existing local directory roots against
    /// replacement, and publication still independently checks the exact
    /// service key. Canonicalization rejects symlink path aliases in the plan;
    /// it is not an OS ownership or mount-policy check.
    ///
    /// # Errors
    /// Rejects absent or overlapping directories, unpinned or shared
    /// service identities, invalid limits, and reservations over the budget.
    pub fn prepare(
        mut client_spec: IsolatedOnionSpec,
        mut internal_spec: IsolatedOnionSpec,
        budget: PublisherBudget,
    ) -> Result<Self, OnionError> {
        if client_spec.id == internal_spec.id {
            return Err(invalid("publisher service ID overlap"));
        }
        let client = &mut client_spec.publisher;
        let internal = &mut internal_spec.publisher;
        validate_service(client)?;
        validate_service(internal)?;
        let client_pin = client
            .expected_locator
            .as_ref()
            .ok_or_else(|| invalid("client publisher requires a pin"))?;
        let internal_pin = internal
            .expected_locator
            .as_ref()
            .ok_or_else(|| invalid("internal publisher requires a pin"))?;
        if client_pin.host() == internal_pin.host() || client.nickname == internal.nickname {
            return Err(invalid("publisher identity or nickname overlap"));
        }
        let fits = |a: usize, b: usize, ceiling: usize| {
            a.checked_add(b).is_some_and(|total| total <= ceiling)
        };
        if !fits(
            client.limits.max_circuits,
            internal.limits.max_circuits,
            budget.circuits,
        ) || !fits(
            client.limits.max_streams,
            internal.limits.max_streams,
            budget.streams,
        ) {
            return Err(invalid("publisher admission exceeds aggregate budget"));
        }

        client.state_dir = existing_directory(&client.state_dir)?;
        client.cache_dir = existing_directory(&client.cache_dir)?;
        internal.state_dir = existing_directory(&internal.state_dir)?;
        internal.cache_dir = existing_directory(&internal.cache_dir)?;
        let paths = [
            &client.state_dir,
            &client.cache_dir,
            &internal.state_dir,
            &internal.cache_dir,
        ];
        for (index, current) in paths.iter().enumerate() {
            if paths[..index].iter().any(|other| {
                current.starts_with(other.as_path()) || other.starts_with(current.as_path())
            }) {
                return Err(invalid("publisher directories overlap"));
            }
        }
        Ok(Self {
            client: client_spec,
            internal: internal_spec,
        })
    }

    /// Starts both independent publishers, then enables handler dispatch.
    /// The caller still supplies separately authenticated, authorized handlers;
    /// this API does not expose a route or infer either plane's peer authority.
    /// Keys must already exist and match their expected locators.
    ///
    /// # Errors
    /// If either publisher fails, no stream is handed to either handler.
    pub async fn launch<P, C, CF, I, IF>(
        self,
        progress: P,
        client: C,
        internal: I,
    ) -> Result<IsolatedOnionPair, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        C: Fn(AcceptedOnionStream) -> CF + Clone + Send + Sync + 'static,
        CF: Future<Output = ()> + Send + 'static,
        I: Fn(AcceptedOnionStream) -> IF + Clone + Send + Sync + 'static,
        IF: Future<Output = ()> + Send + 'static,
    {
        let accepting = Arc::new(AtomicBool::new(false));
        let client = gated(client, accepting.clone());
        let internal = gated(internal, accepting.clone());
        let (client_server, internal_server) = tokio::try_join!(
            OnionServer::launch_for(
                self.client.publisher.clone(),
                progress.clone(),
                self.client.id.clone(),
                OnionPlane::Client,
                self.client.locator_generation,
                client.clone(),
            ),
            OnionServer::launch_for(
                self.internal.publisher.clone(),
                progress.clone(),
                self.internal.id.clone(),
                OnionPlane::Internal,
                self.internal.locator_generation,
                internal.clone(),
            ),
        )?;
        let client = OnionSupervisor::start_verified(
            client_server,
            self.client.publisher,
            progress.clone(),
            client,
        );
        let internal = OnionSupervisor::start_verified(
            internal_server,
            self.internal.publisher,
            progress,
            internal,
        );
        accepting.store(true, Ordering::Release);
        Ok(IsolatedOnionPair {
            accepting,
            client,
            internal,
        })
    }

    /// The client-facing publisher's prepared local configuration.
    #[must_use]
    pub const fn client(&self) -> &IsolatedOnionSpec {
        &self.client
    }

    /// The internal publisher's prepared local configuration.
    #[must_use]
    pub const fn internal(&self) -> &IsolatedOnionSpec {
        &self.internal
    }
}

/// Two running publishers with independent recovery and an explicit stop path.
pub struct IsolatedOnionPair {
    accepting: Arc<AtomicBool>,
    client: OnionSupervisor,
    internal: OnionSupervisor,
}

impl IsolatedOnionPair {
    /// Read-only watches for owners which must fence work to both launches.
    #[must_use]
    pub fn initial_statuses(
        &self,
    ) -> (
        tokio::sync::watch::Receiver<super::OnionPublisherStatus>,
        tokio::sync::watch::Receiver<super::OnionPublisherStatus>,
    ) {
        (self.client.status(), self.internal.status())
    }

    /// Stop dispatching new streams, request both shutdowns and await them.
    pub async fn shutdown(self) {
        self.accepting.store(false, Ordering::Release);
        tokio::join!(self.client.shutdown(), self.internal.shutdown());
    }
}

type DispatchFuture = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

fn gated<H, F>(
    handler: H,
    accepting: Arc<AtomicBool>,
) -> impl Fn(AcceptedOnionStream) -> DispatchFuture + Clone + Send + Sync + 'static
where
    H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    move |stream| -> DispatchFuture {
        let admitted = accepting.load(Ordering::Acquire).then(|| handler(stream));
        Box::pin(async move {
            if let Some(future) = admitted {
                future.await;
            }
        })
    }
}

fn validate_service(config: &OnionServerConfig) -> Result<(), OnionError> {
    let limits = config.limits;
    let per_circuit = usize::try_from(limits.max_streams_per_circuit)
        .map_err(|_| invalid("publisher stream limit is not representable"))?;
    if config.virtual_port == 0
        || config
            .expected_locator
            .as_ref()
            .is_some_and(|pin| pin.port() != config.virtual_port)
        || config.bootstrap_timeout.is_zero()
        || limits.circuit_idle.is_zero()
        || limits.rendezvous_timeout.is_zero()
        || limits.max_circuits == 0
        || limits.max_circuits > tokio::sync::Semaphore::MAX_PERMITS
        || limits.max_streams == 0
        || limits.max_streams > tokio::sync::Semaphore::MAX_PERMITS
        || !(1..=limits.max_streams).contains(&per_circuit)
    {
        return Err(invalid(
            "invalid publisher port, deadline or admission limit",
        ));
    }
    service_config(config)?;
    Ok(())
}

fn existing_directory(path: &Path) -> Result<PathBuf, OnionError> {
    let canonical = path
        .canonicalize()
        .map_err(|_| invalid("publisher directory unavailable"))?;
    if !canonical.is_dir() {
        return Err(invalid("publisher path must be a directory"));
    }
    Ok(canonical)
}

fn invalid(message: &str) -> OnionError {
    OnionError::Config(message.to_owned())
}
