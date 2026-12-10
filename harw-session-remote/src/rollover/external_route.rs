use super::{MountedRollover, Result, RolloverError, RolloverMonitor, by_deadline};
use crate::{ChannelLiveness, ConnectCancellation};
use std::sync::Arc;
use tokio::time::Instant;

/// Pins a protocol over an independent carrier to the current managed route.
/// Dropping the handle releases its share in the signed handover watcher.
#[derive(Clone)]
pub struct ExternalRolloverRoute {
    lifetime: ChannelLiveness,
    _monitor: Arc<RolloverMonitor>,
}

impl ExternalRolloverRoute {
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.lifetime.is_retired()
    }

    pub async fn retired(&self) {
        self.lifetime.retired().await;
    }
}

impl MountedRollover {
    /// Keep a relayed application bound to the exact active record, even
    /// though its carrier dials a separately pinned broker locator.
    pub async fn external_route(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<ExternalRolloverRoute> {
        let mut workflow = by_deadline(deadline, cancellation, async {
            Ok(self.workflow.lock().await)
        })
        .await?;
        let current = self.checked_local_pin(|current| self.retain(&mut workflow, current))?;
        if current.is_recovering() {
            return Err(RolloverError::RecoveryPending);
        }
        if current.committed.is_some() && workflow.confirmed != Some(current.active_record()) {
            return Err(RolloverError::OutcomeUncertain);
        }
        let lifetime = self.carrier.external_channel_liveness(current.revision())?;
        if lifetime.is_retired() || cancellation.is_cancelled() {
            return Err(RolloverError::Stale);
        }
        Ok(ExternalRolloverRoute {
            lifetime,
            _monitor: self.monitor_session(),
        })
    }
}
