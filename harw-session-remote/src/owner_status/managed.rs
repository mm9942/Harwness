//! Optional managed client contract. Trust the independently pinned Hub
//! transport for its observer-floor assertion, then compare the independently
//! retained Client record. Standalone observer authority is not enrolled here.

use harw_node_transport::TransportError;
use harw_onion::{OnionStream, rotation::LocatorGeneration};
use harw_protocol::onion_rollover::hub_observer::managed_status::{
    MANAGED_OWNER_STATUS_FEATURE, MANAGED_OWNER_STATUS_PAIR_PATH, MANAGED_OWNER_STATUS_SUBPROTOCOL,
    MANAGED_OWNER_STATUS_WS_PATH, MAX_MANAGED_STATUS_PAIR_BYTES, ManagedStatusClient,
    ManagedStatusPairReply, ManagedStatusPairRequest,
};

use super::*;
use crate::rollover::ManagedStatusStage as Stage;

impl OwnerStatusDevice {
    pub(crate) async fn connect_managed_owner(
        &self,
        io: OnionStream,
        expected: &NodeId,
        expected_key: [u8; 32],
        verifier: &dyn NodeVerifier,
        generation: LocatorGeneration,
        transport: &ClientOptions,
        lifetime: crate::ChannelLiveness,
    ) -> Result<FencedOwnerStatusLink, Stage> {
        let mut options = ConnectOptions::new("Harw managed Owner Status");
        options.features = vec![MANAGED_OWNER_STATUS_FEATURE.into()];
        options.requested_caps = Some(ClientCaps::OBSERVE);
        let client =
            NodeTransportClient::connect_over(io, &self.local, expected, verifier, transport)
                .await
                .map_err(owner_handshake_stage)?;
        let witness =
            verified_channel(&client, expected).map_err(|_| Stage::OwnerChannelBinding)?;
        if witness.verified_peer_key_fingerprint() != Some(expected_key) {
            return Err(Stage::OwnerChannelBinding);
        }
        let (ws, node) = crate::conn::open_node_socket_for_route(
            client,
            &options,
            MANAGED_OWNER_STATUS_WS_PATH,
            MANAGED_OWNER_STATUS_SUBPROTOCOL,
            Some(generation),
        )
        .await
        .map_err(|_| Stage::OwnerUpgrade)?;
        let connection =
            crate::conn::start_with_liveness(ws, &options, Some(node), false, Some(lifetime))
                .await
                .map_err(|_| Stage::OwnerHello)?;
        if !only_managed_lane(&connection.hello_ack().features) {
            connection.abort_transport();
            return Err(Stage::OwnerHello);
        }
        self.owner_link_with_feature(connection, expected.clone(), MANAGED_OWNER_STATUS_FEATURE)
            .map_err(|_| Stage::OwnerHello)
    }
}

// Only report the local phase. Never carry transport diagnostics, peer names
// or key material through the single-use status error.
pub(super) fn owner_handshake_stage(error: TransportError) -> Stage {
    match error {
        TransportError::HandshakeTimeout => Stage::OwnerHandshakeTimeout,
        TransportError::Io(_) | TransportError::Http(_) => Stage::OwnerTransport,
        _ => Stage::OwnerAuthentication,
    }
}

fn only_managed_lane(features: &[String]) -> bool {
    matches!(features, [feature] if feature == MANAGED_OWNER_STATUS_FEATURE)
}

impl ReservedOwnerStatus<'_> {
    pub(crate) async fn read_managed(
        self,
        hub: &mut OwnerStatusHubLink,
        client: ManagedStatusClient,
    ) -> Result<OwnerObservationStatus, Stage> {
        let Self {
            owner,
            session,
            reservation,
            deadline,
        } = self;
        if owner.device != hub.device
            || Instant::now() >= deadline
            || !only_managed_lane(&owner.connection.hello_ack().features)
        {
            return Err(Stage::PairRequest);
        }
        owner.require_live().map_err(|_| Stage::PairRequest)?;
        let request = ManagedStatusPairRequest::new(session.clone(), &reservation, client)
            .ok_or(Stage::PairRequest)?;
        let body = serde_json::to_vec(&request).map_err(|_| Stage::PairRequest)?;
        let response: ManagedStatusPairReply = hub
            .exchange_pair(
                MANAGED_OWNER_STATUS_PAIR_PATH,
                body,
                MAX_MANAGED_STATUS_PAIR_BYTES,
                MAX_MANAGED_STATUS_PAIR_BYTES,
                deadline,
            )
            .await
            .map_err(|_| Stage::HubExchange)?;
        owner.require_live().map_err(|_| Stage::PairVerification)?;
        hub.require_live().map_err(|_| Stage::PairVerification)?;
        let (pair, reply_owner, _stamp) = response
            .match_request(&session, &reservation, client)
            .ok_or(Stage::PairVerification)?;
        if reply_owner.node != owner.owner_node
            || reply_owner.owner_epoch.get() != owner.connection.hello_ack().host_epoch
            || Instant::now() >= deadline
        {
            return Err(Stage::PairVerification);
        }
        let expected = DirectOwnerStatusExpectation {
            session_id: session,
            owner_instance: reply_owner.instance,
            placement_generation: reply_owner.placement_generation,
            owner_epoch: reply_owner.owner_epoch,
        };
        let result = Self::finish(owner, hub, expected, pair, reservation, deadline).await;
        // A managed visit is always single-use, including a definitive result.
        owner.usable = false;
        hub.usable = false;
        result.map_err(|_| Stage::OwnerRead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_handshake_diagnostics_do_not_include_transport_details() {
        let io = TransportError::Io(std::io::Error::other("private connection detail"));
        assert_eq!(owner_handshake_stage(io), Stage::OwnerTransport);
        assert_eq!(
            owner_handshake_stage(TransportError::HandshakeTimeout),
            Stage::OwnerHandshakeTimeout
        );
        assert_eq!(
            owner_handshake_stage(TransportError::Signer(SignerError::new("private signer"))),
            Stage::OwnerAuthentication
        );
    }

    #[test]
    fn managed_hello_never_accepts_static_or_mixed_negotiation() {
        let active = MANAGED_OWNER_STATUS_FEATURE.to_owned();
        let static_v2 = features::DIRECT_OWNER_STATUS_FENCED_V1.to_owned();
        assert!(only_managed_lane(std::slice::from_ref(&active)));
        assert!(!only_managed_lane(&[]));
        assert!(!only_managed_lane(std::slice::from_ref(&static_v2)));
        assert!(!only_managed_lane(&[active, static_v2]));
    }
}
