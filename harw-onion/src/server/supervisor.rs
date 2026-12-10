//! Recovery of an embedded Onion service under the same persisted identity.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::manager::Reservation;
use super::{OnionServer, OnionServerConfig, OnionServiceStatus, stop_requested};
use crate::rotation::LocatorGeneration;
use crate::{
    AcceptedOnionStream, BootstrapProgress, OnionError, OnionPlane, OnionPublication,
    OnionServiceId, OnionStage, OnionStream,
};

const PUBLICATION_BUDGET: Duration = Duration::from_secs(600);
const ACTIVE_STREAM_GRACE: Duration = Duration::from_secs(60);
const INITIAL_BACKOFF: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Publication and recovery state. Published describes Arti's descriptor
/// status. A successful pinned probe is separate application evidence.
#[derive(Clone, Debug)]
pub enum OnionPublisherStatus {
    Starting,
    Publishing(OnionPublication),
    Published(OnionPublication),
    Recovering,
    Failed(OnionStage),
    Stopped,
}

/// Owns a single embedded Onion publisher and its recovery task.
pub struct OnionSupervisor {
    stop: watch::Sender<bool>,
    status: watch::Receiver<OnionPublisherStatus>,
    task: Option<JoinHandle<Result<(), OnionError>>>,
}

impl OnionSupervisor {
    /// Preserve actual service provenance across publisher restarts.
    pub fn start_verified<P, H, F>(
        server: OnionServer,
        mut config: OnionServerConfig,
        progress: P,
        handler: H,
    ) -> Self
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        config.expected_locator = Some(server.locator().clone());
        let id = server.publication().service_id().clone();
        let plane = server.publication().plane();
        let locator_generation = server.publication().locator_generation();
        let reservation = server._reservation.clone();
        Self::spawn(
            Some(server),
            config,
            id,
            plane,
            locator_generation,
            reservation,
            progress,
            handler,
        )
    }

    /// Supervises an already-started service. A replacement must load the
    /// started service's identity and the old tasks are joined first.
    #[must_use]
    pub fn start<P, H, F>(
        server: OnionServer,
        config: OnionServerConfig,
        progress: P,
        handler: H,
    ) -> Self
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(OnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::start_verified(server, config, progress, move |stream| {
            handler(stream.into_parts().0)
        })
    }

    pub(super) fn spawn<P, H, F>(
        mut server: Option<OnionServer>,
        config: OnionServerConfig,
        id: OnionServiceId,
        plane: OnionPlane,
        locator_generation: LocatorGeneration,
        reservation: Option<Arc<Reservation>>,
        progress: P,
        handler: H,
    ) -> Self
    where
        P: FnMut(&BootstrapProgress) + Clone + Send + 'static,
        H: Fn(AcceptedOnionStream) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let (stop, mut shutdown) = watch::channel(false);
        let (publish_status, status) = watch::channel(OnionPublisherStatus::Starting);
        let task = tokio::spawn(async move {
            let mut delay = INITIAL_BACKOFF;
            loop {
                if *shutdown.borrow() {
                    if let Some(server) = server.take() {
                        if !server.join_shutdown().await {
                            publish_status
                                .send_replace(OnionPublisherStatus::Failed(OnionStage::Service));
                            return Err(OnionError::TeardownUnconfirmed);
                        }
                    }
                    break;
                }
                if server.is_none() {
                    match OnionServer::launch_scoped(
                        config.clone(),
                        id.clone(),
                        plane,
                        locator_generation,
                        progress.clone(),
                        handler.clone(),
                        reservation.clone(),
                        Some(shutdown.clone()),
                    )
                    .await
                    {
                        Ok(replacement) => server = Some(replacement),
                        Err(OnionError::ServiceCancelled) => break,
                        Err(OnionError::TeardownUnconfirmed) => {
                            publish_status
                                .send_replace(OnionPublisherStatus::Failed(OnionStage::Service));
                            return Err(OnionError::TeardownUnconfirmed);
                        }
                        Err(error) => {
                            let stage = error.stage();
                            tracing::warn!(?stage, "embedded onion publication failed");
                            if matches!(
                                stage,
                                OnionStage::Identity
                                    | OnionStage::Configuration
                                    | OnionStage::Compatibility
                            ) {
                                publish_status.send_replace(OnionPublisherStatus::Failed(stage));
                                return Ok(());
                            }
                        }
                    }
                }
                if let Some(active) = server.take() {
                    let stop = tokio::select! {
                        biased;
                        () = stop_requested(Some(&mut shutdown)) => true,
                        () = wait_until_unhealthy(&active, &publish_status) => false,
                    };
                    if !active.join_shutdown().await {
                        publish_status
                            .send_replace(OnionPublisherStatus::Failed(OnionStage::Service));
                        return Err(OnionError::TeardownUnconfirmed);
                    }
                    if stop {
                        break;
                    }
                    delay = INITIAL_BACKOFF;
                }
                publish_status.send_replace(OnionPublisherStatus::Recovering);
                tokio::select! {
                    biased;
                    () = stop_requested(Some(&mut shutdown)) => break,
                    () = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(MAX_BACKOFF);
            }
            drop(reservation);
            publish_status.send_replace(OnionPublisherStatus::Stopped);
            Ok(())
        });
        Self {
            stop,
            status,
            task: Some(task),
        }
    }

    #[must_use]
    pub fn status(&self) -> watch::Receiver<OnionPublisherStatus> {
        self.status.clone()
    }

    pub async fn wait_published(&self, timeout: Duration) -> Option<OnionPublication> {
        let mut status = self.status();
        let wait = async {
            loop {
                let current = status.borrow_and_update().clone();
                match current {
                    OnionPublisherStatus::Published(publication) if publication.is_live() => {
                        return Some(publication);
                    }
                    OnionPublisherStatus::Failed(_) | OnionPublisherStatus::Stopped => return None,
                    _ => {}
                }
                status.changed().await.ok()?;
            }
        };
        tokio::time::timeout(timeout, wait).await.ok().flatten()
    }

    /// Shutdown alias used by the separately configured isolated pair.
    pub async fn shutdown(self) {
        self.stop_and_join().await;
    }

    /// Withdraw this service and join its accept loop and publisher runtime.
    pub async fn stop_and_join(mut self) {
        if let Err(error) = self.stop_and_confirm().await {
            tracing::warn!(%error, "embedded onion publication shutdown could not be confirmed");
        }
    }

    /// Withdraw this service and confirm its publisher runtime finished.
    /// A cancelled wait can be resumed by the same owner.
    pub async fn stop_and_confirm(&mut self) -> Result<(), OnionError> {
        self.stop.send_replace(true);
        let task = self.task.as_mut().ok_or(OnionError::TeardownUnconfirmed)?;
        let result = task.await;
        self.task.take();
        result.map_err(|_| OnionError::TeardownUnconfirmed)?
    }
}

impl Drop for OnionSupervisor {
    fn drop(&mut self) {
        // The supervisor owns teardown even when an explicit join future is
        // cancelled. Its task keeps the reservation until it has joined.
        self.stop.send_replace(true);
    }
}

async fn wait_until_unhealthy(server: &OnionServer, publish: &watch::Sender<OnionPublisherStatus>) {
    let mut status = server.status();
    let mut publication_deadline = Instant::now() + PUBLICATION_BUDGET;
    loop {
        let current = *status.borrow_and_update();
        match current {
            OnionServiceStatus::AcceptLoopEnded | OnionServiceStatus::StatusStreamEnded => return,
            OnionServiceStatus::Publishing => {
                publish.send_replace(OnionPublisherStatus::Publishing(
                    server.publication().clone(),
                ));
                match tokio::time::timeout_at(publication_deadline, status.changed()).await {
                    Ok(Ok(())) => {}
                    Err(_) if server.has_active_streams() => {
                        publication_deadline = Instant::now() + ACTIVE_STREAM_GRACE;
                    }
                    Ok(Err(_)) | Err(_) => return,
                }
            }
            OnionServiceStatus::Published => {
                publish.send_replace(OnionPublisherStatus::Published(
                    server.publication().clone(),
                ));
                if status.changed().await.is_err() {
                    return;
                }
                publication_deadline = Instant::now() + PUBLICATION_BUDGET;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_stop_wait_can_confirm_the_original_shutdown() -> Result<(), OnionError> {
        let (stop, requested) = watch::channel(false);
        let (_status_owner, status) = watch::channel(OnionPublisherStatus::Starting);
        let (finish, finished) = tokio::sync::oneshot::channel();
        let task =
            tokio::spawn(
                async move { finished.await.map_err(|_| OnionError::TeardownUnconfirmed) },
            );
        let mut supervisor = OnionSupervisor {
            stop,
            status,
            task: Some(task),
        };

        let interrupted = tokio::select! {
            biased;
            _ = supervisor.stop_and_confirm() => false,
            () = std::future::ready(()) => true,
        };
        assert!(interrupted);
        assert!(*requested.borrow());
        finish
            .send(())
            .map_err(|_| OnionError::TeardownUnconfirmed)?;
        supervisor.stop_and_confirm().await
    }
}
