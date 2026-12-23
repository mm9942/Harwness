//! Client contract for a status read before the first Client Commit. It has
//! its own feature, paths and wire types. A refused visit ends here: it never
//! continues on the managed or static lane.

use harw_onion::{OnionStream, rotation::LocatorGeneration};
use harw_protocol::onion_rollover::hub_observer::genesis_status::{
    GENESIS_OWNER_STATUS_FEATURE, GENESIS_OWNER_STATUS_PAIR_PATH, GENESIS_OWNER_STATUS_SUBPROTOCOL,
    GENESIS_OWNER_STATUS_WS_PATH, GenesisStatusClient, GenesisStatusPairReply,
    GenesisStatusPairRequest, MAX_GENESIS_STATUS_PAIR_BYTES,
};

use super::managed::owner_handshake_stage;
use super::*;
use crate::rollover::ManagedStatusStage as Stage;

impl OwnerStatusDevice {
    pub(crate) async fn connect_genesis_owner(
        &self,
        io: OnionStream,
        expected: &NodeId,
        expected_key: [u8; 32],
        verifier: &dyn NodeVerifier,
        generation: LocatorGeneration,
        transport: &ClientOptions,
        lifetime: crate::ChannelLiveness,
    ) -> Result<FencedOwnerStatusLink, Stage> {
        let mut options = ConnectOptions::new("Harw genesis Owner Status");
        options.features = vec![GENESIS_OWNER_STATUS_FEATURE.into()];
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
            GENESIS_OWNER_STATUS_WS_PATH,
            GENESIS_OWNER_STATUS_SUBPROTOCOL,
            Some(generation),
        )
        .await
        .map_err(|_| Stage::OwnerUpgrade)?;
        let connection =
            crate::conn::start_with_liveness(ws, &options, Some(node), false, Some(lifetime))
                .await
                .map_err(|_| Stage::OwnerHello)?;
        if !only_genesis_lane(&connection.hello_ack().features) {
            connection.abort_transport();
            return Err(Stage::OwnerHello);
        }
        self.owner_link_with_feature(connection, expected.clone(), GENESIS_OWNER_STATUS_FEATURE)
            .map_err(|_| Stage::OwnerHello)
    }
}

fn only_genesis_lane(features: &[String]) -> bool {
    matches!(features, [feature] if feature == GENESIS_OWNER_STATUS_FEATURE)
}

impl ReservedOwnerStatus<'_> {
    pub(crate) async fn read_genesis(
        self,
        hub: &mut OwnerStatusHubLink,
        client: GenesisStatusClient,
    ) -> Result<OwnerObservationStatus, Stage> {
        let Self {
            owner,
            session,
            reservation,
            deadline,
        } = self;
        if owner.device != hub.device
            || Instant::now() >= deadline
            || !only_genesis_lane(&owner.connection.hello_ack().features)
        {
            return Err(Stage::PairRequest);
        }
        owner.require_live().map_err(|_| Stage::PairRequest)?;
        let request = GenesisStatusPairRequest::new(session.clone(), &reservation, client)
            .ok_or(Stage::PairRequest)?;
        let body = serde_json::to_vec(&request).map_err(|_| Stage::PairRequest)?;
        let response: GenesisStatusPairReply = hub
            .exchange_pair(
                GENESIS_OWNER_STATUS_PAIR_PATH,
                body,
                MAX_GENESIS_STATUS_PAIR_BYTES,
                MAX_GENESIS_STATUS_PAIR_BYTES,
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
        // A genesis visit is always single-use, including a definitive result.
        owner.usable = false;
        hub.usable = false;
        result.map_err(|_| Stage::OwnerRead)
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::onion_rollover::hub_observer::managed_status::MANAGED_OWNER_STATUS_FEATURE;

    use super::*;

    #[test]
    fn genesis_hello_never_accepts_another_or_mixed_negotiation() {
        let genesis = GENESIS_OWNER_STATUS_FEATURE.to_owned();
        let managed = MANAGED_OWNER_STATUS_FEATURE.to_owned();
        let static_v2 = features::DIRECT_OWNER_STATUS_FENCED_V1.to_owned();
        assert!(only_genesis_lane(std::slice::from_ref(&genesis)));
        assert!(!only_genesis_lane(&[]));
        for other in [managed, static_v2] {
            assert!(!only_genesis_lane(std::slice::from_ref(&other)));
            assert!(!only_genesis_lane(&[genesis.clone(), other]));
        }
    }
}
