//! Direct operation grants share only admission checks with sealed delivery.
//! This receiver has no decryption key, delivery ledger or inbox method.
use std::{
    future::{Future, ready},
    pin::Pin,
    sync::{Arc, Mutex},
};

use harw_node_listener::internal_probe::{
    ChildInfoAttemptRegistration, InternalPeerAdmission, InternalProbeIntake,
    InternalSealedChildInfoHandler, SealedChildInfoIntakeOutcome,
};
use harw_protocol::{
    e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES,
    internal_probe::runtime::{Reply, Request, Route, Signed},
};
use harw_session_remote::endpoint_credentials::{
    EndpointUse, SealedMessageSigner, VerifiedEndpointCredential,
};
use harw_types::ContentDigest;

use super::{
    ChildInfoOwner, Grant, GrantDeadline, Recipient, channels, credentials_for, validate_grant,
};

pub(in crate::session_listener::internal_probe) struct DirectKeys {
    pub(in crate::session_listener::internal_probe) issuer: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    pub(in crate::session_listener::internal_probe) sender_credential: Vec<u8>,
    pub(in crate::session_listener::internal_probe) recipient_credential: Vec<u8>,
    pub(in crate::session_listener::internal_probe) signer: SealedMessageSigner,
}

impl DirectKeys {
    pub(super) fn resolve(
        &self,
        grant: &Grant,
        time: u64,
    ) -> Result<
        (
            VerifiedEndpointCredential<'_>,
            VerifiedEndpointCredential<'_>,
        ),
        String,
    > {
        credentials_for(
            grant,
            &self.issuer,
            &self.sender_credential,
            &self.recipient_credential,
            time,
            EndpointUse::Direct,
        )
    }
}

pub(super) type DirectRecipient<O> = Recipient<O, DirectKeys, ()>;
struct Handler<O>(Arc<DirectRecipient<O>>);

pub(in crate::session_listener::internal_probe) fn register<O: ChildInfoOwner>(
    intake: &InternalProbeIntake,
    grant: Grant,
    transport_key: Vec<u8>,
    keys: DirectKeys,
    owner: O,
) -> Result<ChildInfoAttemptRegistration, String> {
    validate_grant(intake, &grant, &transport_key)?;
    if owner.channels().is_none() || !owner.is_current(&grant) {
        return Err("direct attempt policy unavailable".into());
    }
    let context = grant
        .context()
        .commitment()
        .map_err(|_| "invalid direct context")?;
    let receiver = Arc::new(Recipient {
        deadline: GrantDeadline::observe(grant.valid_until_ms.get()),
        grant,
        keys,
        ledger: (),
        owner,
        io: Mutex::new(()),
    });
    let _ = receiver.keys.resolve(
        &receiver.grant,
        receiver.time().ok_or("direct attempt expired")?,
    )?;
    let weak = Arc::downgrade(&receiver);
    intake
        .register_child_info_attempt(
            receiver.grant.sender.node.clone(),
            transport_key,
            context,
            Arc::new(Handler(receiver)),
            move || {
                weak.upgrade().is_some_and(|receiver| {
                    receiver.time().is_some() && receiver.owner.is_current(&receiver.grant)
                })
            },
        )
        .map_err(|error| error.to_string())
}

impl<O: ChildInfoOwner> InternalSealedChildInfoHandler for Handler<O> {
    fn tenant_scope(&self) -> Option<ContentDigest> {
        Some(self.0.grant.tenant_scope())
    }

    fn allows_route(&self, route: Route) -> bool {
        self.0
            .owner
            .channels()
            .is_some_and(|channels| channels.allows(route))
    }

    fn runtime_operation<'a>(
        &'a self,
        peer: &'a InternalPeerAdmission,
        request: Signed<Request>,
    ) -> Pin<Box<dyn Future<Output = Option<Signed<Reply>>> + Send + 'a>> {
        if !self.allows_route(request.payload.route) {
            return Box::pin(ready(None));
        }
        let receiver = self.0.clone();
        let peer = peer.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || channels::handle(receiver, peer, request))
                .await
                .ok()
                .flatten()
        })
    }

    fn accept<'a>(
        &'a self,
        _: &'a InternalPeerAdmission,
        _: bytes::Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoIntakeOutcome> + Send + 'a>> {
        Box::pin(ready(SealedChildInfoIntakeOutcome::Rejected))
    }
}
