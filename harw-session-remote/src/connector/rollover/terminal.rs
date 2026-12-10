use super::*;
use crate::terminal::{TerminalConnection, TerminalProfileInfo, TerminalSnapshot};

impl ManagedOnionRollover {
    pub(crate) async fn terminal(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        expected_record: Option<Digest>,
    ) -> Result<TerminalConnection> {
        self.connect_terminal(deadline, cancellation, |snapshot| {
            expected_record.is_none_or(|record| record == snapshot.active_record())
        })
        .await
    }

    pub(crate) async fn lookup_terminal_open(
        &self,
        origin: Digest,
        request_id: &str,
        profile: &TerminalProfileInfo,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Option<TerminalSnapshot>> {
        let mut connection = self
            .connect_terminal(deadline, cancellation, |snapshot| {
                snapshot.committed_records.contains(&origin)
            })
            .await?;
        let receipt = connection.lookup_saved_open(request_id, profile).await?;
        if connection.route_retired() {
            return Err(RolloverError::Stale);
        }
        Ok(receipt)
    }

    async fn connect_terminal(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        accepts: impl FnOnce(&PinSnapshot) -> bool,
    ) -> Result<TerminalConnection> {
        let enrollment = self.store.enrollment();
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        if !accepts(&snapshot) {
            return Err(RolloverError::Stale);
        }
        let network = self.connector.network_generation();
        let (lease, _permit) = self
            .connector
            .channels
            .reserve_dedicated(&fence, cancellation, deadline)
            .await?;
        let lifetime = lease.lifetime.clone();
        let locator = snapshot.active();
        let mut label = b"harw:onion-rollover:dedicated:v1\0".to_vec();
        label.extend(enrollment.root_digest);
        label.extend(snapshot.active_record());
        label.extend(b"terminal");
        let isolation = IsolationScope::from_label(&label).map_err(|_| RolloverError::Invalid)?;
        let options = transport_options(&self.connector);
        let operation = async {
            let stream = Box::pin(self.connector.dial_isolated(
                locator.locator(),
                isolation,
                dial_budget(&self.connector)?,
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
            require_pins(&self.connector, enrollment)?;
            let peer = SelectedPeer {
                node: &enrollment.peer,
                fingerprint: Some(enrollment.scope.transport_fingerprint),
            };
            super::super::finish_terminal(client, peer, cancellation, |headers| {
                crate::conn::matches_publication(headers, locator.generation())
            })
            .await
            .map_err(RolloverError::from)
        };
        let result = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(RolloverError::Stale),
            result = operation => result,
        };
        if lifetime.is_retired() {
            return Err(RolloverError::Stale);
        }
        let mut connection = result?;
        require_pins(&self.connector, enrollment)?;
        connection.retain_route(lifetime, snapshot.active_record());
        Ok(connection)
    }
}
