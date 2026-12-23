//! Onion-service half (cargo feature `service`).
//!
//! [`OnionServer`] launches an arti onion service and runs its own accept
//! loop over rendezvous requests. Every accepted Tor stream is handed to the
//! caller's handler unchanged: Tor gives no client identity, authentication
//! happens above this crate.

mod accept;
mod health;
mod identity;
mod isolation_plan;
mod manager;
#[cfg(all(unix, feature = "protected-service"))]
mod protected;
mod supervisor;

pub use health::OnionServiceStatus;
pub use isolation_plan::{
    IsolatedOnionPair, IsolatedOnionPlan, IsolatedOnionSpec, PublisherBudget,
};
pub use manager::{
    OnionAggregateLimits, OnionCandidatePublisher, OnionCandidateReservation, OnionCandidateTurn,
    OnionServiceManager, OnionServiceSpec,
};
#[cfg(all(unix, feature = "protected-service"))]
pub use protected::{
    ProtectedOnionNetwork, ProtectedOnionNetworkOwner, ProtectedOnionPublisher, ProtectedOnionRole,
    ProtectedOnionRoleClient, ProtectedPublisherRetirement, ProtectedPublisherStatus,
};
pub use supervisor::{OnionPublisherStatus, OnionSupervisor};

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use safelog::DisplayRedacted;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tor_hsservice::config::OnionServiceConfigBuilder;
use tor_hsservice::{HsNickname, OnionServiceConfig, RendRequest, RunningOnionService};
use tracing::info;

use crate::client::runtime::{ArtiClient, create_client, map_arti_error, spawn_progress};
use crate::publication::PublicationOwner;
use crate::rotation::LocatorGeneration;
use crate::{
    AcceptedOnionStream, BootstrapProgress, DEFAULT_VIRTUAL_PORT, OnionError, OnionLocator,
    OnionPlane, OnionPublication, OnionServiceId, OnionStage, OnionStream,
};
use accept::{AcceptCtx, accept_loop};

/// Default arti nickname of the harw session onion service. It names the
/// service's key and state directories inside the arti state directory.
pub const DEFAULT_NICKNAME: &str = "harw-session";

const DEFAULT_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(300);

/// Admission limits of the onion-service accept loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcceptLimits {
    /// Maximum number of concurrent rendezvous circuits; further rendezvous
    /// requests are rejected before any circuit is built.
    pub max_circuits: usize,
    /// Maximum accepted streams on one circuit; excess requests receive END.
    pub max_streams_per_circuit: u32,
    /// Maximum accepted streams across all circuits; excess requests receive END.
    pub max_streams: usize,
    /// A circuit without live streams for this long is dropped.
    pub circuit_idle: Duration,
    /// Upper bound for building one rendezvous circuit.
    pub rendezvous_timeout: Duration,
}

impl Default for AcceptLimits {
    fn default() -> Self {
        Self {
            max_circuits: 64,
            max_streams_per_circuit: 8,
            max_streams: 64,
            circuit_idle: Duration::from_secs(30),
            rendezvous_timeout: Duration::from_secs(60),
        }
    }
}

/// Configuration of an [`OnionServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnionServerConfig {
    /// arti state directory (includes the keystore, hence the persistent
    /// onion identity).
    pub state_dir: PathBuf,
    /// arti cache directory (directory documents).
    pub cache_dir: PathBuf,
    /// arti onion-service nickname.
    pub nickname: String,
    /// Virtual port clients connect to; only BEGIN requests to it are served.
    pub virtual_port: u16,
    /// Upper bound for the Tor bootstrap during [`OnionServer::launch`].
    pub bootstrap_timeout: Duration,
    /// Accept-loop admission limits.
    pub limits: AcceptLimits,
    /// Previously published locator to verify before bringing the service online.
    pub expected_locator: Option<OnionLocator>,
}

impl OnionServerConfig {
    /// Creates a configuration with [`DEFAULT_NICKNAME`],
    /// [`DEFAULT_VIRTUAL_PORT`], a 300 s bootstrap timeout and default limits.
    pub fn new(state_dir: impl Into<PathBuf>, cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            cache_dir: cache_dir.into(),
            nickname: DEFAULT_NICKNAME.to_owned(),
            virtual_port: DEFAULT_VIRTUAL_PORT,
            bootstrap_timeout: DEFAULT_BOOTSTRAP_TIMEOUT,
            limits: AcceptLimits::default(),
            expected_locator: None,
        }
    }
}

/// Arti detaches background tasks onto the supplied executor. End their
/// lifetime with this publisher, including when a pending launch is cancelled.
struct PublisherRuntime(Option<tokio::runtime::Runtime>);

impl PublisherRuntime {
    fn shutdown_job(runtime: tokio::runtime::Runtime) -> impl FnOnce() + Send + 'static {
        // The outer executor can discard a queued blocking job on an async
        // worker during shutdown. Keep the nonblocking Drop fallback until
        // the blocking job has actually started.
        let pending = Self(Some(runtime));
        move || {
            let mut active = pending;
            drop(active.0.take());
        }
    }

    async fn stop_and_join(&mut self) -> bool {
        if let Some(runtime) = self.0.take() {
            // Runtime::drop waits for Arti's tasks and the state/cache leases.
            tokio::task::spawn_blocking(Self::shutdown_job(runtime))
                .await
                .is_ok()
        } else {
            true
        }
    }
}

impl Drop for PublisherRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// A running onion service.
///
/// Dropping it (or calling [`OnionServer::shutdown`]) aborts the accept loop
/// with all its circuits and handlers, stops progress reporting and drops the
/// onion service and the Tor client.
pub struct OnionServer {
    publication: OnionPublication,
    publication_owner: PublicationOwner,
    accept: Option<JoinHandle<()>>,
    // Field order is drop order: tasks first, then the service, then the client.
    tasks: TaskGuard,
    status: watch::Receiver<OnionServiceStatus>,
    live_streams: Arc<AtomicUsize>,
    _service: Arc<RunningOnionService>,
    _client: PublisherClient,
    runtime: PublisherRuntime,
    // Managed process budgets stay reserved until this service has stopped.
    _reservation: Option<Arc<manager::Reservation>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OnionServer>();
};

#[derive(Clone)]
enum PublisherClient {
    Ordinary(Arc<ArtiClient>),
    #[cfg(all(unix, feature = "protected-service"))]
    Protected(Arc<crate::client::vpn::ArtiProtectedClient>),
}

type RendezvousRequests = futures::stream::BoxStream<'static, RendRequest>;

impl PublisherClient {
    fn progress(&self) -> (watch::Receiver<BootstrapProgress>, JoinHandle<()>) {
        match self {
            Self::Ordinary(client) => spawn_progress(client.as_ref()),
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected(client) => spawn_progress(client.as_ref()),
        }
    }

    async fn launch_service(
        self,
        config: OnionServiceConfig,
    ) -> Result<(Arc<RunningOnionService>, RendezvousRequests), OnionError> {
        match self {
            Self::Ordinary(client) => launch_service(client.as_ref(), config).await,
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected(client) => launch_service(client.as_ref(), config).await,
        }
    }
}

async fn launch_service<R: tor_rtcompat::Runtime>(
    client: &arti_client::TorClient<R>,
    config: OnionServiceConfig,
) -> Result<(Arc<RunningOnionService>, RendezvousRequests), OnionError> {
    client
        .bootstrap()
        .await
        .map_err(|error| map_arti_error(error, OnionStage::Bootstrap))?;
    let (service, requests) = client
        .launch_onion_service(config)
        .map_err(|error| map_arti_error(error, OnionStage::Service))?
        .ok_or_else(|| OnionError::Service("onion service is disabled".to_owned()))?;
    Ok((service, Box::pin(requests)))
}

enum LaunchNetwork {
    Ordinary,
    #[cfg(all(unix, feature = "protected-service"))]
    Protected {
        protector: Arc<dyn crate::RelaySocketProtector>,
        outbound: ProtectedOnionRoleClient,
    },
}

impl LaunchNetwork {
    fn client(&self, config: &OnionServerConfig) -> Result<PublisherClient, OnionError> {
        match self {
            Self::Ordinary => {
                create_client(&config.state_dir, &config.cache_dir).map(PublisherClient::Ordinary)
            }
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected {
                protector,
                outbound,
            } => crate::client::vpn::protected_publisher_client(
                &crate::OnionClientConfig::new(config.state_dir.clone(), config.cache_dir.clone()),
                Arc::clone(protector),
                outbound.lifetime().clone(),
            )
            .map(PublisherClient::Protected),
        }
    }

    fn is_retired(&self) -> bool {
        match self {
            Self::Ordinary => false,
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected { outbound, .. } => outbound.lifetime().is_cancelled(),
        }
    }

    async fn retired(&self) {
        match self {
            Self::Ordinary => std::future::pending().await,
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected { outbound, .. } => outbound.retired().await,
        }
    }

    fn shutdown_budget(&self) -> Option<Duration> {
        match self {
            Self::Ordinary => None,
            #[cfg(all(unix, feature = "protected-service"))]
            Self::Protected { .. } => Some(protected::WITHDRAWAL_TIMEOUT),
        }
    }

    async fn failed_launch(
        &self,
        error: OnionError,
        cleanup: impl Future<Output = bool>,
    ) -> OnionError {
        let stopped = if let Some(budget) = self.shutdown_budget() {
            matches!(tokio::time::timeout(budget, cleanup).await, Ok(true))
        } else {
            cleanup.await
        };
        if !stopped {
            tracing::warn!(stage = ?error.stage(), "publisher startup cleanup unconfirmed");
            return OnionError::TeardownUnconfirmed;
        }
        error
    }

    #[cfg(all(unix, feature = "protected-service"))]
    fn lifetime(&self) -> Option<tokio_util::sync::CancellationToken> {
        match self {
            Self::Ordinary => None,
            Self::Protected { outbound, .. } => Some(outbound.lifetime().clone()),
        }
    }
}

impl OnionServer {
    /// Read and validate the on-disk service identity without network access.
    pub fn stored_identity(config: &OnionServerConfig) -> Result<Option<OnionLocator>, OnionError> {
        identity::stored(config, &service_config(config)?)
    }

    /// Explicit operator provisioning. Refuse to replace an existing key or
    /// any identity for which a locator is already recorded.
    pub fn provision_identity(config: &OnionServerConfig) -> Result<OnionLocator, OnionError> {
        if config.virtual_port == 0 || config.expected_locator.is_some() {
            return Err(OnionError::Identity(
                "cannot generate a configured Onion identity",
            ));
        }
        identity::provision(config, &service_config(config)?)
    }

    /// Launch a service whose handler receives proof of actual Onion ingress.
    pub async fn launch_verified<P, H, F>(
        config: OnionServerConfig,
        progress: P,
        handler: H,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(crate::AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::launch_scoped(
            config,
            OnionServiceId::legacy(),
            OnionPlane::Client,
            LocatorGeneration::FIRST,
            progress,
            handler,
            None,
            None,
        )
        .await
    }

    /// Like [`Self::launch_verified`], but `stop` also ends a launch that is
    /// still bootstrapping. The call returns only after the partial launch is
    /// joined, or with [`OnionError::TeardownUnconfirmed`].
    pub async fn launch_verified_until<P, H, F>(
        config: OnionServerConfig,
        progress: P,
        handler: H,
        stop: watch::Receiver<bool>,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(crate::AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::launch_scoped(
            config,
            OnionServiceId::legacy(),
            OnionPlane::Client,
            LocatorGeneration::FIRST,
            progress,
            handler,
            None,
            Some(stop),
        )
        .await
    }

    /// Bootstraps Tor, launches the onion service and starts accepting.
    ///
    /// `on_progress` receives every bootstrap progress change (also after
    /// launch). `handler` is called once per accepted stream; its future runs
    /// in its own task while the stream budget is held.
    ///
    /// # Errors
    /// [`OnionError::Config`] for an invalid nickname, port 0 or service
    /// configuration. Startup and service-operation failures preserve the
    /// Arti error and stage. A timeout or outdated client has a distinct error.
    pub async fn launch<P, H, F>(
        config: OnionServerConfig,
        on_progress: P,
        handler: H,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(OnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::launch_verified(config, on_progress, move |stream| {
            handler(stream.into_parts().0)
        })
        .await
    }

    pub(super) async fn launch_for<P, H, F>(
        config: OnionServerConfig,
        progress: P,
        id: OnionServiceId,
        plane: OnionPlane,
        locator_generation: LocatorGeneration,
        handler: H,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::launch_scoped(
            config,
            id,
            plane,
            locator_generation,
            progress,
            handler,
            None,
            None,
        )
        .await
    }

    async fn launch_scoped<P, H, F>(
        config: OnionServerConfig,
        id: OnionServiceId,
        plane: OnionPlane,
        locator_generation: LocatorGeneration,
        on_progress: P,
        handler: H,
        reservation: Option<Arc<manager::Reservation>>,
        stop: Option<watch::Receiver<bool>>,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::launch_on_network(
            config,
            id,
            plane,
            locator_generation,
            on_progress,
            handler,
            reservation,
            stop,
            LaunchNetwork::Ordinary,
        )
        .await
    }

    async fn launch_on_network<P, H, F>(
        config: OnionServerConfig,
        id: OnionServiceId,
        plane: OnionPlane,
        locator_generation: LocatorGeneration,
        on_progress: P,
        handler: H,
        reservation: Option<Arc<manager::Reservation>>,
        mut stop: Option<watch::Receiver<bool>>,
        network: LaunchNetwork,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        if let Some(reservation) = &reservation {
            reservation.verify_storage()?;
        }
        if config.virtual_port == 0 {
            return Err(OnionError::Config(
                "virtual port must be 1..=65535".to_owned(),
            ));
        }
        let service_config = service_config(&config)?;
        identity::verify_before_launch(&config, &service_config)?;
        if network.is_retired() {
            return Err(OnionError::RelayNetworkRetired);
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("harw-onion")
            .enable_all()
            .build()
            .map_err(|e| OnionError::Runtime(e.to_string()))?;
        let handle = runtime.handle().clone();
        let mut runtime = PublisherRuntime(Some(runtime));
        let client = {
            let _entered = handle.enter();
            network.client(&config)
        };
        let client = match client {
            Ok(client) => client,
            Err(error) => {
                return Err(network.failed_launch(error, runtime.stop_and_join()).await);
            }
        };

        let mut tasks = TaskGuard::default();
        let (progress, progress_task) = client.progress();
        tasks.push(progress_task);
        tasks.push(tokio::spawn(forward_progress(progress, on_progress)));

        let mut launch = handle.spawn(client.clone().launch_service(service_config));
        let mut join_launch = false;
        let launched = tokio::select! {
            biased;
            () = network.retired() => {
                join_launch = true;
                Err(OnionError::RelayNetworkRetired)
            }
            () = stop_requested(stop.as_mut()) => {
                join_launch = true;
                Err(OnionError::ServiceCancelled)
            }
            result = tokio::time::timeout(config.bootstrap_timeout, &mut launch) => match result {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(OnionError::Runtime(error.to_string())),
                Err(_) => {
                    join_launch = true;
                    Err(OnionError::BootstrapTimeout(config.bootstrap_timeout))
                }
            },
        };
        let (service, rend_requests) = match launched {
            Ok(launched) => launched,
            Err(error) => {
                if join_launch {
                    launch.abort();
                }
                let cleanup = async move {
                    if join_launch {
                        let _ = launch.await;
                    }
                    tasks.stop_and_join().await;
                    drop(client);
                    runtime.stop_and_join().await
                };
                return Err(network.failed_launch(error, cleanup).await);
            }
        };
        let setup = (|| {
            let hsid = service
                .onion_address()
                .ok_or_else(|| OnionError::Service("onion service has no address".to_owned()))?;
            let locator =
                OnionLocator::new(&hsid.display_unredacted().to_string(), config.virtual_port)?;
            if let Some(expected) = &config.expected_locator {
                identity::require_match(expected, &locator)?;
            }

            let (publication_owner, publication) = PublicationOwner::new_scoped(
                id,
                plane,
                locator,
                locator_generation,
                reservation
                    .as_deref()
                    .map(manager::Reservation::publication_claim),
                #[cfg(all(unix, feature = "protected-service"))]
                network.lifetime(),
            )?;
            #[cfg(all(unix, feature = "protected-service"))]
            if let LaunchNetwork::Protected { outbound, .. } = &network {
                let PublisherClient::Protected(client) = &client else {
                    return Err(OnionError::RelayNetworkUnavailable);
                };
                outbound.attach(client, &publication)?;
            }
            Ok((publication_owner, publication))
        })();
        let (publication_owner, publication) = match setup {
            Ok(publication) => publication,
            Err(error) => {
                let cleanup = async move {
                    drop(rend_requests);
                    drop(service);
                    tasks.stop_and_join().await;
                    drop(client);
                    runtime.stop_and_join().await
                };
                return Err(network.failed_launch(error, cleanup).await);
            }
        };
        let stream_slots = stream_slots(config.limits, reservation.as_deref());
        let live_streams = Arc::new(AtomicUsize::new(0));
        let ctx = Arc::new(AcceptCtx {
            publication: publication.clone(),
            reservation: reservation.clone(),
            handler,
            limits: config.limits,
            virtual_port: config.virtual_port,
            stream_slots,
            live_streams: live_streams.clone(),
        });
        let (health, status) = watch::channel(OnionServiceStatus::Publishing);
        let accept_health = health.clone();
        let accept = tokio::spawn(async move {
            accept_loop(rend_requests, ctx, accept_health).await;
        });
        tasks.push(tokio::spawn(health::observe(Arc::clone(&service), health)));

        info!(onion = %publication.locator().redacted(), "onion service launched");
        info!(
            "arti may exit this process if the Tor network starts requiring protocols \
             this build lacks; see the harw-onion crate docs"
        );
        Ok(Self {
            publication,
            publication_owner,
            accept: Some(accept),
            tasks,
            status,
            live_streams,
            _service: service,
            _client: client,
            runtime,
            _reservation: reservation,
        })
    }

    /// The service's locator (persistent while the state directory is kept).
    #[must_use]
    pub fn locator(&self) -> &OnionLocator {
        self.publication.locator()
    }

    /// Identity of this running publication, shared by its accepted streams.
    #[must_use]
    pub fn publication(&self) -> &OnionPublication {
        &self.publication
    }

    /// Observes Onion publication and terminal task failure throughout the service lifetime.
    #[must_use]
    pub fn status(&self) -> watch::Receiver<OnionServiceStatus> {
        self.status.clone()
    }

    /// Waits for Arti to report descriptor publication. Returns false on
    /// timeout or when the accept loop or service status stream terminates.
    pub async fn wait_reachable(&self, timeout: Duration) -> bool {
        let mut status = self.status();
        let wait = async {
            loop {
                match *status.borrow_and_update() {
                    OnionServiceStatus::Published => return true,
                    OnionServiceStatus::AcceptLoopEnded | OnionServiceStatus::StatusStreamEnded => {
                        return false;
                    }
                    OnionServiceStatus::Publishing => {}
                }
                if status.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.unwrap_or(false)
    }

    fn has_active_streams(&self) -> bool {
        self.live_streams.load(Ordering::Relaxed) != 0
    }

    /// Retire admission, close the accept loop and join this publisher runtime.
    pub async fn stop_and_join(self) {
        self.join_shutdown().await;
    }

    async fn join_shutdown(mut self) -> bool {
        self.publication_owner.retire();
        self.tasks.abort_all();
        if let Some(accept) = self.accept.as_mut() {
            let _ = accept.await;
            self.accept.take();
        }
        self.tasks.stop_and_join().await;
        self.runtime.stop_and_join().await
    }

    /// Stops the service (same as dropping it).
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for OnionServer {
    fn drop(&mut self) {
        // Aborting the accept loop drops its `JoinSet`s, which aborts every
        // circuit task and every handler task; the service and the client are
        // dropped right after this, in field order.
        self.publication_owner.retire();
        if let Some(accept) = &self.accept {
            accept.abort();
        }
        self.tasks.abort_all();
    }
}

fn stream_slots(
    limits: AcceptLimits,
    reservation: Option<&manager::Reservation>,
) -> Arc<Semaphore> {
    reservation.map_or_else(
        || {
            Arc::new(Semaphore::new(
                limits.max_streams.min(Semaphore::MAX_PERMITS),
            ))
        },
        manager::Reservation::stream_slots,
    )
}

/// Builds the arti onion-service configuration: nickname and per-circuit
/// stream limit only (no proof-of-work, no restricted discovery).
pub(crate) fn service_config(config: &OnionServerConfig) -> Result<OnionServiceConfig, OnionError> {
    let nickname = HsNickname::new(config.nickname.clone())
        .map_err(|e| OnionError::Config(format!("onion service nickname: {e}")))?;
    const PENDING_STREAM_HEADROOM: u32 = 16;
    OnionServiceConfigBuilder::default()
        .nickname(nickname)
        // Arti's filter counts queued BEGINs before accept.rs can respond and
        // closes the circuit at its limit. Allow a bounded rejection queue
        // above the accepted-stream quota. Arti still cuts an excessive burst.
        .max_concurrent_streams_per_circuit(
            config
                .limits
                .max_streams_per_circuit
                .saturating_add(PENDING_STREAM_HEADROOM),
        )
        .build()
        .map_err(|e| OnionError::Config(e.to_string()))
}

/// Aborts the owned tasks when dropped.
#[derive(Default)]
struct TaskGuard(Vec<JoinHandle<()>>);

impl TaskGuard {
    fn push(&mut self, task: JoinHandle<()>) {
        self.0.push(task);
    }

    fn abort_all(&self) {
        for task in &self.0 {
            task.abort();
        }
    }

    async fn stop_and_join(&mut self) {
        self.abort_all();
        while let Some(task) = self.0.last_mut() {
            let _ = task.await;
            self.0.pop();
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.abort_all();
    }
}

async fn stop_requested(stop: Option<&mut watch::Receiver<bool>>) {
    if let Some(stop) = stop {
        let _ = stop.wait_for(|requested| *requested).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn forward_progress<P>(
    mut progress: tokio::sync::watch::Receiver<BootstrapProgress>,
    mut on_progress: P,
) where
    P: FnMut(&BootstrapProgress),
{
    let first = progress.borrow_and_update().clone();
    on_progress(&first);
    while progress.changed().await.is_ok() {
        let current = progress.borrow_and_update().clone();
        on_progress(&current);
    }
}

#[cfg(test)]
mod tests {
    use super::accept::{Refusal, stream_verdict};
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn discarded_publisher_shutdown_job_is_safe_on_an_async_worker() -> TestResult {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()?;
        let (alive, stopped) = tokio::sync::oneshot::channel::<()>();
        let _task = runtime.spawn(async move {
            std::future::pending::<()>().await;
            drop(alive);
        });
        // Model the queue discarding the exact closure without running it.
        // Dropping a bare Runtime here would panic. Leaking it keeps the
        // pending task alive and fails the timeout below.
        let queued = PublisherRuntime::shutdown_job(runtime);
        drop(queued);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), stopped)
                .await?
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_bootstrap_releases_directory_cache() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
        config.bootstrap_timeout = Duration::from_millis(100);
        let lock_path = config.cache_dir.join("dir.lock");
        for _ in 0..3 {
            let result = OnionServer::launch(config.clone(), |_| {}, |_| async {}).await;
            assert!(matches!(result, Err(OnionError::BootstrapTimeout(_))));
            let lock = std::fs::File::open(&lock_path)?;
            tokio::time::timeout(Duration::from_secs(3), async {
                while lock.try_lock().is_err() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| "stopped publisher still holds the directory lock")?;
        }
        Ok(())
    }

    #[test]
    fn config_defaults() {
        let config = OnionServerConfig::new("/state", "/cache");
        assert_eq!(config.state_dir, PathBuf::from("/state"));
        assert_eq!(config.cache_dir, PathBuf::from("/cache"));
        assert_eq!(config.nickname, "harw-session");
        assert_eq!(config.virtual_port, 443);
        assert_eq!(config.bootstrap_timeout, Duration::from_secs(300));
        assert_eq!(
            config.limits,
            AcceptLimits {
                max_circuits: 64,
                max_streams_per_circuit: 8,
                max_streams: 64,
                circuit_idle: Duration::from_secs(30),
                rendezvous_timeout: Duration::from_secs(60),
            }
        );
    }

    #[test]
    fn service_config_builds() -> TestResult {
        let built = service_config(&OnionServerConfig::new("/state", "/cache"))?;
        assert_eq!(built.nickname().to_string(), "harw-session");
        Ok(())
    }

    #[test]
    fn invalid_nickname_is_a_config_error() {
        let mut config = OnionServerConfig::new("/state", "/cache");
        config.nickname = "bad nick!".to_owned();
        assert!(matches!(
            service_config(&config),
            Err(OnionError::Config(_))
        ));
    }

    #[test]
    fn stream_verdict_rules() {
        assert_eq!(stream_verdict(Some(443), 443, 0, 8), Ok(()));
        assert_eq!(stream_verdict(Some(443), 443, 7, 8), Ok(()));
        assert_eq!(
            stream_verdict(Some(443), 443, 8, 8),
            Err(Refusal::CircuitFull)
        );
        assert_eq!(stream_verdict(Some(80), 443, 0, 8), Err(Refusal::WrongPort));
        assert_eq!(stream_verdict(None, 443, 0, 8), Err(Refusal::NotBegin));
        assert_eq!(
            stream_verdict(Some(443), 443, 0, 0),
            Err(Refusal::CircuitFull)
        );
    }
}
