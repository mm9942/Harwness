//! An isolated role publisher using the protected relay socket provider.

use std::{future::Future, num::NonZeroU64, sync::Arc, time::Duration};

use tokio::{sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::{LaunchNetwork, OnionServer, OnionServerConfig, OnionServiceStatus};
use crate::{
    AcceptedOnionStream, BootstrapProgress, OnionError, OnionPlane, OnionPublication,
    OnionServiceId, RelaySocketProtector, rotation::LocatorGeneration,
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
        if config.expected_locator.is_none() {
            return Err(OnionError::Identity(
                "protected publisher needs an exact Onion locator",
            ));
        }
        if !network.is_current() {
            return Err(OnionError::RelayNetworkRetired);
        }
        let scope = network.lifetime.child_token();
        // Cancel this launch if its caller drops the startup future.
        let launch_guard = scope.clone().drop_guard();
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
                lifetime: scope.clone(),
            },
        )
        .await?;
        if scope.is_cancelled() {
            stop_within_budget(server).await;
            return Err(OnionError::RelayNetworkRetired);
        }
        let publication = server.publication().clone();
        let network_generation = network.generation();
        let (send, status) = watch::channel(ProtectedPublisherStatus::Publishing);
        let scope = launch_guard.disarm();
        let task = tokio::spawn(supervise(server, network, scope.clone(), send));
        Ok(Self {
            publication,
            network_generation,
            status,
            scope,
            task: Some(task),
        })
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
                return Err(OnionError::Service(
                    "protected publisher teardown unconfirmed".into(),
                ));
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
    tokio::time::timeout(WITHDRAWAL_TIMEOUT, server.stop_and_join())
        .await
        .is_ok()
}

#[cfg(test)]
mod tests;
