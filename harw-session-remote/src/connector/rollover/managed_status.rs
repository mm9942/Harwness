//! Dial both status roles through one verified managed platform generation.

use harw_node_transport::{PinnedPeers, TranscriptWrappedVerifier, node_key_fingerprint};
use harw_protocol::{
    onion_rollover::{RouteVersion, hub_observer::managed_status::ManagedStatusClient},
    session_wire::OwnerObservationStatus,
};
use harw_types::SessionId;

use super::*;
use crate::rollover::{ManagedStatusStage, by_deadline};
use crate::{ConnectionProfile, OwnerStatusDevice};

pub(crate) struct ManagedStatusOutcome {
    status: OwnerObservationStatus,
    lifetime: crate::ChannelLiveness,
    network: NonZeroU64,
}

impl ManagedOnionRollover {
    pub(crate) async fn read_managed_owner_status(
        &self,
        profile: &ConnectionProfile,
        session: SessionId,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<ManagedStatusOutcome> {
        let enrollment = self.store.enrollment();
        if !enrollment.matches_trusted_profile(profile) {
            return Err(RolloverError::Scope);
        }
        let hub = profile
            .owner_status_hub()
            .ok_or(RolloverError::Unsupported)?;
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        let locator = snapshot.active();
        let tuple = ManagedStatusClient::from_publication(
            &enrollment.scope,
            &RouteVersion {
                generation: locator.generation().get(),
                locator: locator.locator().to_string(),
            },
            snapshot.active_record(),
        )?;
        let hub_key = node_key_fingerprint(hub.public_key()).ok_or(RolloverError::Scope)?;
        if hub.node_id().as_str() == enrollment.scope.recipient_node
            || hub_key == enrollment.scope.recipient_fingerprint
            || hub.onion().host() == locator.locator().host()
        {
            return Err(RolloverError::Scope);
        }
        let mut hub_pins = PinnedPeers::new();
        hub_pins
            .pin(hub.node_id().clone(), hub.public_key().to_vec())
            .map_err(|_| RolloverError::Scope)?;
        let hub_verifier = TranscriptWrappedVerifier::new(hub_pins);
        let device = OwnerStatusDevice::from_enrolled_node(&self.connector.node.local)
            .map_err(|_| RolloverError::Scope)?;

        let network = self.connector.network_generation();
        let (lease, permit) = self
            .connector
            .channels
            .reserve_dedicated(&fence, cancellation, deadline)
            .await?;
        let lifetime = lease.lifetime.clone();
        let visit = SessionId::new();
        let owner_scope = status_isolation(snapshot.active_record(), &visit, b"owner")?;
        let hub_scope = status_isolation(snapshot.active_record(), &visit, b"hub")?;
        let transport = transport_options(&self.connector);

        let read = async {
            let time = dial_budget(&self.connector)?;
            let (owner_io, hub_io) = tokio::try_join!(
                self.connector
                    .dial_isolated(locator.locator(), owner_scope, time, network),
                self.connector
                    .dial_isolated(hub.onion(), hub_scope, time, network),
            )?;
            let owner_io = Box::pin(FencedStream::new(owner_io, lifetime.clone(), lease));
            let hub_io = Box::pin(FencedStream::new(hub_io, lifetime.clone(), ()));
            let (mut owner_link, mut hub_link) = tokio::try_join!(
                device.connect_managed_owner(
                    owner_io,
                    &enrollment.peer,
                    enrollment.scope.transport_fingerprint,
                    self.connector.node.verifier.as_ref(),
                    locator.generation(),
                    &transport,
                    lifetime.clone(),
                ),
                async {
                    device
                        .connect_hub_over(hub_io, hub.node_id(), &hub_verifier, &transport)
                        .await
                        .map_err(|_| ManagedStatusStage::HubAuthentication)
                },
            )
            .map_err(RolloverError::ManagedStatus)?;
            drop(permit);
            self.connector.require_network(network)?;
            let reservation = owner_link.reserve(session).await.map_err(|_| {
                RolloverError::ManagedStatus(ManagedStatusStage::OwnerReservation)
            })?;
            reservation
                .read_managed(&mut hub_link, tuple)
                .await
                .map_err(RolloverError::ManagedStatus)
        };

        let status = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(RolloverError::Stale),
            result = by_deadline(deadline, cancellation, read) => result?,
        };
        let outcome = ManagedStatusOutcome {
            status,
            lifetime,
            network,
        };
        self.check_managed_status_outcome(&outcome, cancellation)?;
        Ok(outcome)
    }

    pub(crate) fn finish_managed_owner_status(
        &self,
        outcome: ManagedStatusOutcome,
        cancellation: &ConnectCancellation,
    ) -> Result<OwnerObservationStatus> {
        self.check_managed_status_outcome(&outcome, cancellation)?;
        Ok(outcome.status)
    }

    fn check_managed_status_outcome(
        &self,
        outcome: &ManagedStatusOutcome,
        cancellation: &ConnectCancellation,
    ) -> Result<()> {
        if outcome.lifetime.is_retired() || cancellation.is_cancelled() {
            return Err(RolloverError::Stale);
        }
        self.connector.require_network(outcome.network)?;
        require_pins(&self.connector, self.store.enrollment())
    }
}

fn status_isolation(record: Digest, visit: &SessionId, role: &[u8]) -> Result<IsolationScope> {
    let mut label = b"harw:onion-rollover:owner-status:v1\0".to_vec();
    label.extend_from_slice(&record);
    label.extend_from_slice(visit.as_str().as_bytes());
    label.extend_from_slice(role);
    IsolationScope::from_label(&label).map_err(|_| RolloverError::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_status_reports_only_the_failed_step() {
        use std::error::Error as _;

        let mut labels = std::collections::HashSet::new();
        for stage in [
            ManagedStatusStage::OwnerAuthentication,
            ManagedStatusStage::OwnerUpgrade,
            ManagedStatusStage::OwnerHello,
            ManagedStatusStage::HubAuthentication,
            ManagedStatusStage::OwnerReservation,
            ManagedStatusStage::PairRequest,
            ManagedStatusStage::HubExchange,
            ManagedStatusStage::PairVerification,
            ManagedStatusStage::OwnerRead,
        ] {
            let error = RolloverError::ManagedStatus(stage);
            assert!(error.source().is_none());
            assert!(labels.insert(error.to_string()));
        }
        assert!(labels.contains("managed Owner status failed during Owner observation reservation"));
    }

    #[test]
    fn managed_status_roles_visits_and_signed_records_use_separate_isolation() -> Result<()> {
        let visit = SessionId::new();
        let owner = status_isolation([1; 32], &visit, b"owner")?;
        assert!(owner != status_isolation([1; 32], &visit, b"hub")?);
        assert!(owner != status_isolation([2; 32], &visit, b"owner")?);
        assert!(owner != status_isolation([1; 32], &SessionId::new(), b"owner")?);
        Ok(())
    }
}
