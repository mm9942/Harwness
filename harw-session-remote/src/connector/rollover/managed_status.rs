//! Dial both status roles through one verified managed platform generation.

use std::future::Future;

use harw_node_transport::{PinnedPeers, TranscriptWrappedVerifier, node_key_fingerprint};
use harw_onion::OnionStream;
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
            let (mut owner_link, mut hub_link) = open_status_links(
                self.connector
                    .dial_isolated(locator.locator(), owner_scope, time, network),
                self.connector
                    .dial_isolated(hub.onion(), hub_scope, time, network),
                |io| {
                    let owner_io = Box::pin(FencedStream::new(io, lifetime.clone(), lease));
                    device.connect_managed_owner(
                        owner_io,
                        &enrollment.peer,
                        enrollment.scope.transport_fingerprint,
                        self.connector.node.verifier.as_ref(),
                        locator.generation(),
                        &transport,
                        lifetime.clone(),
                    )
                },
                |io| async {
                    let hub_io = Box::pin(FencedStream::new(io, lifetime.clone(), ()));
                    device
                        .connect_hub_over(hub_io, hub.node_id(), &hub_verifier, &transport)
                        .await
                        .map_err(|_| ManagedStatusStage::HubAuthentication)
                },
            )
            .await?;
            drop(permit);
            self.connector.require_network(network)?;
            require_pins(&self.connector, enrollment)?;
            // The first link may have closed while its peer was connecting.
            // reserve() also checks the Owner link before sending anything.
            hub_link
                .require_live()
                .map_err(|_| RolloverError::ManagedStatus(ManagedStatusStage::HubClosed))?;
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

// Each peer starts its handshake clock when it accepts its own stream.
// Never park a connected stream behind the other isolated Onion dial.
// Both sides are still required before the one-use reservation can begin.
async fn open_status_links<Owner, Hub, OwnerAuth, HubAuth>(
    owner_dial: impl Future<Output = std::result::Result<OnionStream, ConnectFailure>>,
    hub_dial: impl Future<Output = std::result::Result<OnionStream, ConnectFailure>>,
    owner_auth: impl FnOnce(OnionStream) -> OwnerAuth,
    hub_auth: impl FnOnce(OnionStream) -> HubAuth,
) -> Result<(Owner, Hub)>
where
    OwnerAuth: Future<Output = std::result::Result<Owner, ManagedStatusStage>>,
    HubAuth: Future<Output = std::result::Result<Hub, ManagedStatusStage>>,
{
    tokio::try_join!(
        async {
            owner_auth(owner_dial.await?)
                .await
                .map_err(RolloverError::ManagedStatus)
        },
        async {
            hub_auth(hub_dial.await?)
                .await
                .map_err(RolloverError::ManagedStatus)
        },
    )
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

    #[tokio::test(start_paused = true)]
    async fn each_status_handshake_starts_on_its_own_dial() -> Result<()> {
        use std::time::Duration;

        let quick = Duration::from_secs(1);
        let slow = Duration::from_secs(40);
        let dial = |delay| async move {
            tokio::time::sleep(delay).await;
            let io: OnionStream = Box::pin(tokio::io::duplex(16).0);
            Ok(io)
        };
        let authenticate = |_io: OnionStream| async { Ok(Instant::now()) };
        for (owner_delay, hub_delay) in [(quick, slow), (slow, quick)] {
            let start = Instant::now();
            let (owner, hub) = open_status_links(
                dial(owner_delay),
                dial(hub_delay),
                authenticate,
                authenticate,
            )
            .await?;
            assert!(owner < start + owner_delay + Duration::from_secs(1));
            assert!(hub < start + hub_delay + Duration::from_secs(1));
            assert!(Instant::now() >= start + slow);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_owner_authentication_cancels_the_pending_hub_dial() {
        let io: OnionStream = Box::pin(tokio::io::duplex(16).0);
        let opening = open_status_links(
            std::future::ready(Ok(io)),
            std::future::pending(),
            |_| async { Err::<(), _>(ManagedStatusStage::OwnerAuthentication) },
            |_| async { Ok(()) },
        );
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), opening).await,
            Ok(Err(RolloverError::ManagedStatus(
                ManagedStatusStage::OwnerAuthentication
            )))
        ));
    }

    #[test]
    fn managed_status_reports_only_the_failed_step() {
        use std::error::Error as _;

        let mut labels = std::collections::HashSet::new();
        for stage in [
            ManagedStatusStage::OwnerAuthentication,
            ManagedStatusStage::OwnerHandshakeTimeout,
            ManagedStatusStage::OwnerTransport,
            ManagedStatusStage::OwnerChannelBinding,
            ManagedStatusStage::OwnerUpgrade,
            ManagedStatusStage::OwnerHello,
            ManagedStatusStage::HubAuthentication,
            ManagedStatusStage::HubClosed,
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
