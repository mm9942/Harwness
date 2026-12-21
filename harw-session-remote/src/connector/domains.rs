//! Retain only the pinned Session's own publication and network generation.
//! Auxiliary visits use the same manager but each has its own channel key.
use super::{
    ConnectFailure, ConnectFailureKind, ConnectStage, LocatorGeneration, OnionConnector,
    OnionLocator, OnionPurpose, RemoteConnection, SelectedPeer, node_key_fingerprint,
};
use crate::channel_manager::{ChannelKey, ClientChannelScope};
use std::num::NonZeroU64;

impl OnionConnector {
    pub(super) fn with_domain_route(
        &self,
        anchor: RemoteConnection,
        locator: &OnionLocator,
        network: NonZeroU64,
    ) -> RemoteConnection {
        let connector = self.clone();
        let locator = locator.clone();
        let node = anchor.authenticated_node().cloned();
        let fingerprint = anchor.authenticated_key;
        anchor.with_pinned_domains(move |channel, scope, options, deadline, cancel| {
            let connector = connector.clone();
            let locator = locator.clone();
            let node = node.clone();
            async move {
                let refused =
                    || ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::PinMismatch);
                if connector.network_generation() != network || channel.domain_route().is_none() {
                    return Err(refused());
                }
                let node = node.ok_or_else(refused)?;
                let peer = fingerprint.ok_or_else(refused)?;
                let local = node_key_fingerprint(&connector.node.local.identity.public_key)
                    .ok_or_else(refused)?;
                let key = ChannelKey::client(
                    local,
                    node.clone(),
                    peer,
                    locator.clone(),
                    channel,
                    ClientChannelScope {
                        profile_revision: NonZeroU64::MIN,
                        network_generation: network,
                        locator_generation: LocatorGeneration::FIRST,
                        purpose: &scope.purpose().to_be_bytes(),
                    },
                    &options,
                )?;
                scope.retain(channel, &connector.channels, &key)?;
                let dialer = connector.clone();
                let result = connector
                    .channels
                    .acquire(key, deadline, &cancel, move |attempt| {
                        let connector = dialer.clone();
                        let locator = locator.clone();
                        let node = node.clone();
                        let options = options.clone();
                        async move {
                            let target = SelectedPeer {
                                node: &node,
                                fingerprint: Some(peer),
                            };
                            connector
                                .connect_onion(
                                    &locator,
                                    target,
                                    OnionPurpose::Domain(channel),
                                    LocatorGeneration::FIRST,
                                    options,
                                    &attempt,
                                )
                                .await
                        }
                    })
                    .await?;
                if connector.network_generation() != network {
                    result.abort_transport();
                    return Err(refused());
                }
                Ok(result)
            }
        })
    }
}
