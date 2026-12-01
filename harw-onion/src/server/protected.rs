//! An isolated role publisher using the protected relay socket provider.

use std::{
    future::Future,
    io,
    num::NonZeroU64,
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    task::JoinHandle,
};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

use super::{LaunchNetwork, OnionServer, OnionServerConfig, OnionServiceStatus};
use crate::{
    AcceptedOnionStream, BootstrapProgress, OnionError, OnionLocator, OnionPlane, OnionPublication,
    OnionServiceId, OnionStream, RelaySocketProtector,
    client::vpn::{ArtiProtectedClient, dial_protected_role_peer},
    rotation::LocatorGeneration,
};

pub(super) const WITHDRAWAL_TIMEOUT: Duration = Duration::from_secs(8);

/// The platform owner retires this exact physical-network generation. It
/// does not own any independent outbound clients or sibling publications.
pub struct ProtectedOnionNetworkOwner(CancellationToken);

/// A snapshot of the platform's selected protected/bound relay network.
#[derive(Clone)]
pub struct ProtectedOnionNetwork {
    generation: NonZeroU64,
    protector: Arc<dyn RelaySocketProtector>,
    lifetime: CancellationToken,
}

impl ProtectedOnionNetworkOwner {
    /// Called by the platform after accepting one exact network generation.
    pub fn new(
        generation: NonZeroU64,
        protector: Arc<dyn RelaySocketProtector>,
    ) -> (Self, ProtectedOnionNetwork) {
        let lifetime = CancellationToken::new();
        let lease = ProtectedOnionNetwork {
            generation,
            protector,
            lifetime: lifetime.clone(),
        };
        (Self(lifetime), lease)
    }

    pub fn retire(&self) {
        self.0.cancel();
    }
}

impl Drop for ProtectedOnionNetworkOwner {
    fn drop(&mut self) {
        self.retire();
    }
}

impl ProtectedOnionNetwork {
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    pub fn is_current(&self) -> bool {
        !self.lifetime.is_cancelled()
    }

    /// Gives one role independent withdrawal of its exact network generation.
    /// Retiring the physical generation still retires all of its role leases.
    pub fn role_lease(&self) -> (ProtectedOnionNetworkOwner, Self) {
        let lifetime = self.lifetime.child_token();
        let lease = Self {
            generation: self.generation,
            protector: Arc::clone(&self.protector),
            lifetime: lifetime.clone(),
        };
        (ProtectedOnionNetworkOwner(lifetime), lease)
    }
}

/// A pending publisher and outbound role bound to the same physical lease
/// and exact saved Onion identity. Dropping this owner retires its views.
pub struct ProtectedOnionRole {
    config: OnionServerConfig,
    network: ProtectedOnionNetwork,
    outbound: ProtectedOnionRoleClient,
    launch_guard: DropGuard,
}

/// An outbound view of one verified publication. It cannot create a Tor
/// client, keep the publisher alive, or attach to a replacement generation.
#[derive(Clone)]
pub struct ProtectedOnionRoleClient(Arc<RoleScope>);

struct RoleScope {
    lifetime: CancellationToken,
    mounted: OnceLock<MountedRole>,
}

struct MountedRole {
    publication: OnionPublication,
    client: Weak<ArtiProtectedClient>,
}

impl ProtectedOnionRole {
    pub fn new(
        config: OnionServerConfig,
        network: ProtectedOnionNetwork,
    ) -> Result<Self, OnionError> {
        if config.expected_locator.is_none() {
            return Err(OnionError::Identity(
                "protected publisher needs an exact Onion locator",
            ));
        }
        if !network.is_current() {
            return Err(OnionError::RelayNetworkRetired);
        }
        let lifetime = network.lifetime.child_token();
        Ok(Self {
            config,
            network,
            outbound: ProtectedOnionRoleClient(Arc::new(RoleScope {
                lifetime: lifetime.clone(),
                mounted: OnceLock::new(),
            })),
            launch_guard: lifetime.drop_guard(),
        })
    }

    /// The view is unavailable until this owner launches its own publication.
    pub fn outbound(&self) -> ProtectedOnionRoleClient {
        self.outbound.clone()
    }

    /// Launch the one Arti client that owns this role and its publication.
    pub async fn launch<P, H, F>(
        self,
        id: OnionServiceId,
        locator_generation: LocatorGeneration,
        progress: P,
        handler: H,
    ) -> Result<ProtectedOnionPublisher, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let Self {
            config,
            network,
            outbound,
            launch_guard,
        } = self;
        let server = OnionServer::launch_on_network(
            config,
            id,
            OnionPlane::Client,
            locator_generation,
            progress,
            handler,
            None,
            None,
            LaunchNetwork::Protected {
                protector: Arc::clone(&network.protector),
                outbound,
            },
        )
        .await?;
        if !server.publication().is_live() {
            return Err(if stop_within_budget(server).await {
                OnionError::RelayNetworkRetired
            } else {
                OnionError::TeardownUnconfirmed
            });
        }
        let publication = server.publication().clone();
        let network_generation = network.generation();
        let (send, status) = watch::channel(ProtectedPublisherStatus::Publishing);
        let scope = launch_guard.disarm();
        let task_scope = scope.clone();
        let task_guard = scope.clone().drop_guard();
        let task = tokio::spawn(async move {
            let _retire_on_exit = task_guard;
            supervise(server, network, task_scope, send).await
        });
        Ok(ProtectedOnionPublisher {
            publication,
            network_generation,
            status,
            scope,
            task: Some(task),
        })
    }
}

impl ProtectedOnionRoleClient {
    pub(super) fn lifetime(&self) -> &CancellationToken {
        &self.0.lifetime
    }

    pub(super) fn attach(
        &self,
        client: &Arc<ArtiProtectedClient>,
        publication: &OnionPublication,
    ) -> Result<(), OnionError> {
        if self.lifetime().is_cancelled() || !publication.is_live() {
            return Err(OnionError::RelayNetworkRetired);
        }
        self.0
            .mounted
            .set(MountedRole {
                publication: publication.clone(),
                client: Arc::downgrade(client),
            })
            .map_err(|_| OnionError::Service("protected role client already attached".into()))
    }

    fn mounted(&self) -> Result<&MountedRole, OnionError> {
        if self.lifetime().is_cancelled() {
            return Err(OnionError::RelayNetworkRetired);
        }
        let mounted = self
            .0
            .mounted
            .get()
            .ok_or(OnionError::RelayNetworkUnavailable)?;
        if !mounted.publication.is_live() {
            return Err(OnionError::RelayNetworkRetired);
        }
        Ok(mounted)
    }

    /// Transport liveness carries no peer permissions or Fleet readiness.
    pub fn is_live(&self) -> bool {
        self.mounted()
            .is_ok_and(|mounted| mounted.client.strong_count() > 0)
    }

    /// Waits for this role's lease to end, including when its owner never starts.
    pub async fn retired(&self) {
        if let Some(mounted) = self.0.mounted.get() {
            mounted.publication.retired().await;
        } else {
            self.lifetime().cancelled().await;
        }
    }

    /// Transport for an independently pinned peer of this native role.
    /// The caller verifies the exact peer's identity and applies its grants.
    #[doc(hidden)]
    pub async fn dial_peer(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_control(target, timeout, b"fleet/role-control/v1").await
    }

    /// Dedicated circuit purpose for the independent Owner identity retained
    /// by the typed Fleet client. The Arti owner and network fence are shared.
    #[doc(hidden)]
    pub async fn dial_owner(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_control(target, timeout, b"fleet/owner-control/v1").await
    }

    async fn dial_control(
        &self, target: &OnionLocator, timeout: Duration, purpose: &[u8],
    ) -> Result<OnionStream, OnionError> {
        let scope = crate::IsolationScope::from_label(purpose)?;
        let mounted = self.mounted()?;
        let client = mounted
            .client
            .upgrade()
            .ok_or(OnionError::RelayNetworkRetired)?;
        let stream = tokio::select! {
            biased;
            () = self.retired() => return Err(OnionError::RelayNetworkRetired),
            result = dial_protected_role_peer(&client, target, timeout, scope) => result?,
        };
        self.mounted()?;
        Ok(Box::pin(RoleStream::new(stream, self.lifetime())))
    }
}

// Read and write may have different wakers after the transport splits the
// stream. Each direction registers independently with the same retirement.
struct RoleStream {
    io: OnionStream,
    lifetime: CancellationToken,
    read_retired: Pin<Box<WaitForCancellationFutureOwned>>,
    write_retired: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl RoleStream {
    fn new(io: OnionStream, lifetime: &CancellationToken) -> Self {
        Self {
            io,
            lifetime: lifetime.clone(),
            read_retired: Box::pin(lifetime.clone().cancelled_owned()),
            write_retired: Box::pin(lifetime.clone().cancelled_owned()),
        }
    }

    fn check(
        lifetime: &CancellationToken,
        retired: Pin<&mut WaitForCancellationFutureOwned>,
        cx: &mut Context<'_>,
    ) -> io::Result<()> {
        if lifetime.is_cancelled() || retired.poll(cx).is_ready() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
}

impl AsyncRead for RoleStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.read_retired.as_mut(), cx)?;
        this.io.as_mut().poll_read(cx, bytes)
    }
}

impl AsyncWrite for RoleStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectedPublisherRetirement {
    Withdrawn,
    NetworkRetired,
    AcceptLoopEnded,
    StatusStreamEnded,
}

/// Descriptor publication is Arti evidence only. Fleet reachability and
/// membership are independently verified by the application protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectedPublisherStatus {
    Publishing,
    DescriptorPublished,
    Retired(ProtectedPublisherRetirement),
    TeardownUnconfirmed(ProtectedPublisherRetirement),
}

/// Owns the inbound acceptor, service, and a role-only Arti client. Stopping
/// this handle cancels its own child lease, never the physical-network owner.
pub struct ProtectedOnionPublisher {
    publication: OnionPublication,
    network_generation: NonZeroU64,
    status: watch::Receiver<ProtectedPublisherStatus>,
    scope: CancellationToken,
    task: Option<JoinHandle<bool>>,
}

impl ProtectedOnionPublisher {
    /// Launch a pre-provisioned client-plane service. The configuration
    /// must pin its saved locator before any network bootstrap.
    pub async fn launch<P, H, F>(
        config: OnionServerConfig,
        id: OnionServiceId,
        locator_generation: LocatorGeneration,
        network: ProtectedOnionNetwork,
        progress: P,
        handler: H,
    ) -> Result<Self, OnionError>
    where
        P: FnMut(&BootstrapProgress) + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        ProtectedOnionRole::new(config, network)?
            .launch(id, locator_generation, progress, handler)
            .await
    }

    pub fn publication(&self) -> &OnionPublication {
        &self.publication
    }

    pub fn network_generation(&self) -> NonZeroU64 {
        self.network_generation
    }

    pub fn status(&self) -> watch::Receiver<ProtectedPublisherStatus> {
        self.status.clone()
    }

    /// Retire admission synchronously, then confirm the role-only teardown.
    pub async fn stop_and_join(mut self) -> Result<(), OnionError> {
        self.scope.cancel();
        if let Some(task) = &mut self.task {
            if !matches!(task.await, Ok(true)) {
                return Err(OnionError::TeardownUnconfirmed);
            }
        }
        self.task.take();
        Ok(())
    }
}

impl Drop for ProtectedOnionPublisher {
    fn drop(&mut self) {
        // Supervision owns the server and performs bounded cleanup even if
        // the owning role is dropped without awaiting its join.
        self.scope.cancel();
    }
}

async fn supervise(
    server: OnionServer,
    network: ProtectedOnionNetwork,
    scope: CancellationToken,
    send: watch::Sender<ProtectedPublisherStatus>,
) -> bool {
    let mut health = server.status();
    let cancelled = || {
        if network.is_current() {
            ProtectedPublisherRetirement::Withdrawn
        } else {
            ProtectedPublisherRetirement::NetworkRetired
        }
    };
    let cause = loop {
        if scope.is_cancelled() {
            break cancelled();
        }
        if let Some(ended) = match *health.borrow_and_update() {
            OnionServiceStatus::Publishing => {
                send.send_replace(ProtectedPublisherStatus::Publishing);
                None
            }
            OnionServiceStatus::Published => {
                send.send_replace(ProtectedPublisherStatus::DescriptorPublished);
                None
            }
            OnionServiceStatus::AcceptLoopEnded => {
                Some(ProtectedPublisherRetirement::AcceptLoopEnded)
            }
            OnionServiceStatus::StatusStreamEnded => {
                Some(ProtectedPublisherRetirement::StatusStreamEnded)
            }
        } {
            break ended;
        }
        tokio::select! {
            biased;
            () = scope.cancelled() => break cancelled(),
            result = health.changed() => if result.is_err() {
                break ProtectedPublisherRetirement::StatusStreamEnded;
            },
        }
    };
    scope.cancel();
    send.send_replace(ProtectedPublisherStatus::Retired(cause));
    let stopped = stop_within_budget(server).await;
    if !stopped {
        send.send_replace(ProtectedPublisherStatus::TeardownUnconfirmed(cause));
    }
    stopped
}

async fn stop_within_budget(server: OnionServer) -> bool {
    matches!(
        tokio::time::timeout(WITHDRAWAL_TIMEOUT, server.join_shutdown()).await,
        Ok(true)
    )
}

#[cfg(test)]
mod tests;
