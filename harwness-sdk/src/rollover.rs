use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harw_node_transport::node_key_fingerprint;
use harw_protocol::channel::ClientChannel;
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, RemotePort,
    rollover::{MountedRollover, RecoveryBundle, RolloverEnrollment},
};

pub use harw_protocol::onion_rollover::RolloverPlane;
pub use harw_protocol::onion_rollover::RouteScope as RolloverScope;
pub use harw_session_remote::rollover::{
    CheckpointOwner, LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES, PinCheckpoint,
    PinMount, RolloverError, RolloverPhase, RolloverStatus,
};

use crate::{ConnectionProfile, NodeContext, RemoteSource, Result, SdkError};

/// Total budget for one managed connection or offline recovery attempt.
const ROLLOVER_BUDGET: Duration = Duration::from_secs(120);

/// An exact, explicitly enrolled Onion target with a private pin journal.
/// Clones share the caller's existing Arti and single-flight channel manager.
#[derive(Clone)]
pub struct ManagedRolloverTarget {
    owner: Arc<MountedRollover>,
    source: RemoteSource,
    profile: ConnectionProfile,
    #[cfg(all(unix, feature = "cloud-files"))]
    own: harw_node_transport::NodeIdentity,
    #[cfg(any(feature = "terminal", feature = "operator-command"))]
    context: NodeContext,
}

impl NodeContext {
    /// Mount this profile's separately provisioned locator authority and
    /// independently retained checkpoint. The ordinary profile is unchanged.
    /// Connecting through this handle never selects a direct route.
    pub async fn managed_rollover(
        &self,
        profile: &ConnectionProfile,
        scope: RolloverScope,
        authority: LocatorAuthority,
        journal: &Path,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<ManagedRolloverTarget> {
        self.managed_rollover_at(
            profile,
            scope,
            authority,
            LocatorGeneration::FIRST,
            journal,
            checkpoints,
            mode,
        )
        .await
    }

    /// Mount a separately reviewed recipient that first joined at this exact
    /// committed generation. Existing device pins are never re-rooted.
    ///
    /// # Errors
    /// Refuses invalid enrollment, stale pins or a conflicting existing store.
    #[allow(clippy::too_many_arguments)]
    pub async fn managed_rollover_at(
        &self,
        profile: &ConnectionProfile,
        scope: RolloverScope,
        authority: LocatorAuthority,
        genesis: LocatorGeneration,
        journal: &Path,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<ManagedRolloverTarget> {
        self.managed_rollover_at_floor(
            profile,
            scope,
            authority,
            genesis,
            genesis,
            journal,
            checkpoints,
            mode,
        )
        .await
    }

    /// Enroll the active route and its independently approved reservation
    /// high-water after an Abort. Existing devices retain their original root.
    ///
    /// # Errors
    /// Refuses a stale or incompatible role, checkpoint or pin journal.
    #[allow(clippy::too_many_arguments)]
    pub async fn managed_rollover_at_floor(
        &self,
        profile: &ConnectionProfile,
        scope: RolloverScope,
        authority: LocatorAuthority,
        genesis: LocatorGeneration,
        genesis_high_water: LocatorGeneration,
        journal: &Path,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<ManagedRolloverTarget> {
        let enrollment = RolloverEnrollment::from_trusted_profile_at_floor(
            scope,
            &profile.0,
            self.rollover_identity(),
            authority,
            genesis,
            genesis_high_water,
            genesis,
        )
        .map_err(SdkError::from_rollover)?;
        let connector = self.onion_connector().await?;
        let mounted = connector
            .mount_rollover(journal, enrollment, checkpoints, mode)
            .map_err(SdkError::from_rollover)?;
        let key = node_key_fingerprint(profile.public_key())
            .ok_or(SdkError::from_rollover(RolloverError::Scope))?;
        Ok(ManagedRolloverTarget {
            owner: Arc::new(mounted),
            source: RemoteSource::authenticated(profile.node_id().to_owned(), key),
            profile: profile.clone(),
            #[cfg(all(unix, feature = "cloud-files"))]
            own: self.rollover_identity().clone(),
            #[cfg(any(feature = "terminal", feature = "operator-command"))]
            context: self.clone(),
        })
    }
}

impl ManagedRolloverTarget {
    /// Start independently admitted DoD operations on this managed route.
    pub fn dod(&self) -> Result<crate::DodClient> {
        crate::DodClient::from_managed_rollover(self.profile.clone(), self.owner.clone())
            .map_err(SdkError::from_rollover)
    }

    /// Select independent Files visits on this managed route.
    #[cfg(feature = "cloud-files")]
    pub fn cloud_files(&self) -> Result<crate::CloudFilesClient> {
        let client = crate::CloudFilesClient::from_managed_rollover(
            self.profile.clone(),
            self.owner.clone(),
        )
        .map_err(SdkError::from_rollover)?;
        #[cfg(unix)]
        let client = client.with_own_identity(self.own.clone());
        Ok(client)
    }

    /// Open separately granted Terminal connections on the managed publication.
    #[cfg(feature = "terminal")]
    pub fn terminal(&self) -> Result<crate::TerminalClient> {
        self.context
            .terminal(&self.profile)?
            .with_managed_rollover(self.owner.clone())
    }

    /// Open separately granted fixed-command connections on the managed publication.
    #[cfg(feature = "operator-command")]
    pub fn operator_commands(&self) -> Result<crate::OperatorCommandClient> {
        self.context
            .operator_commands(&self.profile)?
            .with_managed_rollover(self.owner.clone())
    }

    /// Apply this exact, enrolled Worker route to a Fleet coordinator's Worker operations.
    #[cfg(all(unix, feature = "fleet"))]
    pub fn fleet_worker(
        &self,
        client: crate::fleet::FleetClient,
    ) -> std::result::Result<crate::fleet::FleetClient, crate::fleet::FleetError> {
        client.with_managed_worker(&self.profile, self.owner.clone())
    }

    /// Apply this Worker route to read-only recovery of original Fleet receipts.
    #[cfg(all(unix, feature = "fleet"))]
    pub fn fleet_worker_receipts(
        &self,
        reader: crate::fleet::FleetReceiptReader,
    ) -> std::result::Result<crate::fleet::FleetReceiptReader, crate::fleet::FleetError> {
        reader.with_managed_worker(&self.profile, self.owner.clone())
    }

    /// Read the local generation and verified durable pin state without dialing.
    pub async fn status(&self) -> Result<RolloverStatus> {
        self.owner.status().await.map_err(SdkError::from_rollover)
    }

    /// Read the enrolled controller's current progress. This does not stage,
    /// commit, probe a candidate or acknowledge anything. While a signed
    /// recovery awaits its final proof, only the local state is reported.
    ///
    /// # Errors
    /// Refuses a changed pin or checkpoint and reports an unavailable or
    /// unverifiable controller. Dropping the future cancels the read.
    pub async fn preflight(&self) -> Result<RolloverStatus> {
        let cancellation = ConnectCancellation::new();
        let _cancel = cancellation.clone().drop_guard();
        self.owner
            .preflight(&cancellation)
            .await
            .map_err(SdkError::from_rollover)
    }

    /// Recover this enrollment from signed transitions exported by its
    /// controller. Obtain the JSON bundle, at most
    /// [`MAX_RECOVERY_BUNDLE_BYTES`] long, through an independently trusted
    /// channel. Every signature and scope is checked against the mounted
    /// enrollment, and the final committed locator must still answer a fresh
    /// authenticated probe. The bundle cannot change the enrollment, pin
    /// authority or mount mode.
    ///
    /// One attempt is bounded to 120 seconds and is never retried
    /// automatically. Dropping the future cancels the attempt, but a verified
    /// plan that is already durable remains in the journal.
    ///
    /// # Errors
    /// Malformed input is [`crate::RolloverFailure::Invalid`]; input above the
    /// byte or history limit is [`crate::RolloverFailure::Capacity`]. Both are
    /// refused before any network work. After
    /// [`crate::RolloverFailure::RecoveryPending`] or
    /// [`crate::RolloverFailure::OutcomeUncertain`], read [`Self::status`] and
    /// decide explicitly how to continue.
    pub async fn recover(&self, signed_bundle: &[u8]) -> Result<RolloverStatus> {
        let bundle = recovery_bundle(signed_bundle)?;
        let deadline = tokio::time::Instant::now() + ROLLOVER_BUDGET;
        let cancellation = ConnectCancellation::new();
        let _cancel = cancellation.clone().drop_guard();
        self.owner
            .recover_from_chain(bundle.transitions(), deadline, &cancellation)
            .await
            .map_err(SdkError::from_rollover)
    }

    /// Check for the enrolled controller's exact handover, preserving the
    /// original business-operation receipts and session identity.
    pub async fn synchronize(&self) -> Result<RolloverStatus> {
        self.owner
            .synchronize(&ConnectCancellation::new())
            .await
            .map_err(SdkError::from_rollover)
    }

    pub(crate) async fn connect(
        &self,
        options: ConnectOptions,
    ) -> Result<(RemotePort, RemoteSource)> {
        let cancellation = ConnectCancellation::new();
        let deadline = tokio::time::Instant::now() + ROLLOVER_BUDGET;
        self.owner
            .synchronize_before(deadline, &cancellation)
            .await
            .map_err(SdkError::from_rollover)?;
        let connection = self
            .owner
            .acquire_channel(
                ClientChannel::Session,
                b"sdk-session",
                options,
                deadline,
                &cancellation,
            )
            .await
            .map_err(SdkError::from_rollover)?;
        Ok((
            RemotePort::from_rollover_session(connection, self.owner.clone()),
            self.source.clone(),
        ))
    }
}

/// Decode bounded recovery input. Trust is decided by the mounted target.
fn recovery_bundle(bytes: &[u8]) -> Result<RecoveryBundle> {
    RecoveryBundle::from_json(bytes).map_err(SdkError::from_rollover)
}

pub(crate) fn unique_purpose() -> std::result::Result<[u8; 8], RolloverError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    })
    .map(u64::to_be_bytes)
    .map_err(|_| RolloverError::Capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RolloverFailure;

    #[test]
    fn recovery_bundle_refuses_malformed_and_oversized_input() {
        for malformed in [
            b"".as_slice(),
            b"not json",
            b"{}",
            br#"{"version":1,"transitions":[]}"#,
            br#"{"version":1,"transitions":[],"authority":"new"}"#,
        ] {
            assert!(matches!(
                recovery_bundle(malformed),
                Err(SdkError::Rollover(RolloverFailure::Invalid))
            ));
        }
        // The byte limit is checked before parsing and has its own class.
        let oversized = vec![b' '; MAX_RECOVERY_BUNDLE_BYTES + 1];
        assert!(matches!(
            recovery_bundle(&oversized),
            Err(SdkError::Rollover(RolloverFailure::Capacity))
        ));
        assert!(matches!(
            recovery_bundle(&oversized[1..]),
            Err(SdkError::Rollover(RolloverFailure::Invalid))
        ));
    }
}
