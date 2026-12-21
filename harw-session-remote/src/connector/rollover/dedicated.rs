use harw_onion::rotation::LocatorGeneration;

use super::*;
use crate::channel_manager::DialPermit;
use crate::rollover::by_deadline;

impl ManagedOnionRollover {
    #[cfg(feature = "operator-command")]
    pub(crate) async fn operator_command(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::operator_command::Connection> {
        by_deadline(deadline, cancellation, async {
            let Dialed {
                client,
                peer,
                generation,
                lifetime,
                _permit,
            } = Box::pin(self.dedicated(b"operator-command", deadline, cancellation)).await?;
            let mut connection =
                super::super::finish_operator_command(client, peer, Some(generation), cancellation)
                    .await?;
            require_live(&lifetime)?;
            connection.retain_route(lifetime);
            Ok(connection)
        })
        .await
    }

    async fn dedicated<'a>(
        &'a self,
        purpose: &[u8],
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Dialed<'a>> {
        let enrollment = self.store.enrollment();
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        let network = self.connector.network_generation();
        let (lease, permit) = self
            .connector
            .channels
            .reserve_dedicated(&fence, cancellation, deadline)
            .await?;
        let lifetime = lease.lifetime.clone();
        let mut label = b"harw:onion-rollover:dedicated:v1\0".to_vec();
        label.extend(enrollment.root_digest);
        label.extend(snapshot.active_record());
        label.extend(purpose);
        let isolation = IsolationScope::from_label(&label).map_err(|_| RolloverError::Invalid)?;
        let options = transport_options(&self.connector);
        let handshake = async {
            let stream = Box::pin(self.connector.dial_isolated(
                snapshot.active().locator(),
                isolation,
                deadline,
                network,
            ))
            .await?;
            let stream = FencedStream::new(stream, lifetime.clone(), lease);
            let client = NodeTransportClient::connect_over(
                stream,
                &self.connector.node.local,
                &enrollment.peer,
                self.connector.node.verifier.as_ref(),
                &options,
            )
            .await
            .map_err(super::super::node_failure)?;
            Ok::<_, RolloverError>(client)
        };
        let client = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(RolloverError::Stale),
            result = by_deadline(deadline, cancellation, handshake) => result?,
        };
        require_pins(&self.connector, enrollment)?;
        Ok(Dialed {
            client,
            lifetime,
            _permit: permit,
            generation: snapshot.active().generation(),
            peer: SelectedPeer {
                node: &enrollment.peer,
                fingerprint: Some(enrollment.scope.transport_fingerprint),
            },
        })
    }
}

struct Dialed<'a> {
    client: NodeTransportClient,
    peer: SelectedPeer<'a>,
    generation: LocatorGeneration,
    lifetime: crate::ChannelLiveness,
    _permit: DialPermit,
}

fn require_live(lifetime: &crate::ChannelLiveness) -> Result<()> {
    if lifetime.is_retired() {
        return Err(RolloverError::Stale);
    }
    Ok(())
}
