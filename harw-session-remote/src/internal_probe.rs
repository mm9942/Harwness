//! Readiness and optional scoped operations over the authenticated Internal plane.

use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, ClientOptions, LocalNode, NodeIdentity, NodeTransportClient,
    PinnedPeers, TranscriptWrappedVerifier, empty_body, node_key_fingerprint,
};
use harw_onion::rotation::LocatorVersion;
use harw_onion::{IsolationScope, OnionClient, OnionLocator, OnionServiceId, OnionStream};
use harw_protocol::internal_probe::{
    INTERNAL_PROBE_PATH, InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE,
};
use harw_types::NodeId;
use http::{Request, StatusCode};
use http_body_util::{BodyExt as _, Limited};

use crate::ConnectCancellation;

mod memory;
pub use memory::read_memory;
mod peer_work;
pub(crate) mod rollover;
pub use peer_work::deliver_peer_work;
pub use rollover::{InternalRecipient, InternalRecipientStatus};
#[cfg(all(unix, feature = "endpoint-credentials"))]
mod runtime;
#[cfg(all(unix, feature = "endpoint-credentials"))]
pub use runtime::AttemptChannel;

#[cfg(all(unix, feature = "endpoint-credentials"))]
mod child_info;
#[cfg(all(unix, feature = "endpoint-credentials"))]
pub use child_info::{
    BrokerChildInfoSender, BrokerFetchedChildInfo, ChildInfoBrokerTarget, DirectChildInfoSendError,
    DirectChildInfoSender,
};

/// Failure stages are redacted; neither locators nor keys enter the display.
#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
pub enum InternalProbeError {
    #[error("invalid internal probe configuration")]
    Configuration,
    #[error("internal probe cancelled")]
    Cancelled,
    #[error("internal probe deadline expired")]
    Timeout,
    #[error("internal Onion dial failed")]
    Dial,
    #[error("internal peer authentication failed")]
    Authentication,
    #[error("internal probe response refused")]
    Response,
}

/// One service authenticated by an independent exact public key and locator.
pub struct InternalProbeTarget {
    service: OnionServiceId,
    locator: LocatorVersion,
    node: NodeId,
    fingerprint: [u8; 32],
    verifier: TranscriptWrappedVerifier<PinnedPeers>,
}

impl InternalProbeTarget {
    /// Construct from trusted local pins rather than a discovered locator or claims.
    pub fn new(
        service: OnionServiceId,
        locator: LocatorVersion,
        node: NodeId,
        public_key: Vec<u8>,
    ) -> Result<Self, InternalProbeError> {
        let fingerprint =
            node_key_fingerprint(&public_key).ok_or(InternalProbeError::Configuration)?;
        let mut pins = PinnedPeers::new();
        pins.pin(node.clone(), public_key)
            .map_err(|_| InternalProbeError::Configuration)?;
        Ok(Self {
            service,
            locator,
            node,
            fingerprint,
            verifier: TranscriptWrappedVerifier::for_service(pins),
        })
    }
}

/// A selected Onion provider. Protected failures never retry on an unprotected provider.
pub enum InternalProbeDialer<'a> {
    /// Regular Arti client authorized by the caller's local policy.
    Onion(&'a OnionClient),
    /// Arti client using protected relay sockets.
    #[cfg(all(feature = "onion-vpn", unix))]
    Protected(&'a harw_onion::ProtectedOnionClient),
}

impl InternalProbeDialer<'_> {
    async fn dial(
        &self,
        locator: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, InternalProbeError> {
        match self {
            Self::Onion(client) => client.dial_isolated(locator, scope, timeout).await,
            #[cfg(all(feature = "onion-vpn", unix))]
            Self::Protected(client) => client.dial_hub_isolated(locator, scope, timeout).await,
        }
        .map_err(|_| InternalProbeError::Dial)
    }
}

/// Authenticate the exact configured service and verify its versioned readiness reply.
/// The connection is dropped before returning. Readiness is not a job or tool grant.
pub async fn probe_internal(
    dialer: &InternalProbeDialer<'_>,
    target: &InternalProbeTarget,
    identity: NodeIdentity,
    hub: Arc<dyn AuthHubSign>,
    timeout: Duration,
    cancellation: &ConnectCancellation,
) -> Result<InternalProbeReply, InternalProbeError> {
    if timeout.is_zero() || timeout > Duration::from_secs(120) {
        return Err(InternalProbeError::Configuration);
    }
    let local =
        node_key_fingerprint(&identity.public_key).ok_or(InternalProbeError::Configuration)?;
    if local == target.fingerprint || identity.node_id == target.node {
        return Err(InternalProbeError::Configuration);
    }
    let signer = AuthHubNodeSigner::for_service(hub, &identity.node_id)
        .and_then(|signer| signer.with_self_check(identity.public_key.clone()))
        .map_err(|_| InternalProbeError::Configuration)?;
    let local_identity = LocalNode::new(identity, Arc::new(signer));

    // Fixed-width fields precede the variable service ID; no user-supplied label.
    let mut label = Vec::from(b"harw.agent-internal.probe/v1\0".as_slice());
    label.extend_from_slice(&local);
    label.extend_from_slice(&target.fingerprint);
    label.extend_from_slice(&target.locator.generation().get().to_be_bytes());
    label.extend_from_slice(target.service.as_str().as_bytes());
    let scope =
        IsolationScope::from_label(&label).map_err(|_| InternalProbeError::Configuration)?;

    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(InternalProbeError::Cancelled),
        result = tokio::time::timeout(timeout, async {
            let io = dialer.dial(target.locator.locator(), scope, timeout).await?;
            exchange(io, target, &local_identity).await
        }) => result.map_err(|_| InternalProbeError::Timeout)?,
    }
}

async fn exchange(
    io: OnionStream,
    target: &InternalProbeTarget,
    local: &LocalNode,
) -> Result<InternalProbeReply, InternalProbeError> {
    let mut transport = authenticate_transport(io, target, local).await?;
    probe_transport(&mut transport, target).await
}

async fn authenticate_transport(
    io: OnionStream,
    target: &InternalProbeTarget,
    local: &LocalNode,
) -> Result<NodeTransportClient, InternalProbeError> {
    let options = ClientOptions {
        handshake_timeout: Duration::from_secs(8),
        ..ClientOptions::default()
    };
    let transport =
        NodeTransportClient::connect_over(io, local, &target.node, &target.verifier, &options)
            .await
            .map_err(|_| InternalProbeError::Authentication)?;
    if crate::conn::verified_node_key(&transport, &target.node) != Some(target.fingerprint) {
        return Err(InternalProbeError::Authentication);
    }
    Ok(transport)
}

async fn probe_transport(
    transport: &mut NodeTransportClient,
    target: &InternalProbeTarget,
) -> Result<InternalProbeReply, InternalProbeError> {
    negotiate_probe(transport, target, None).await
}

async fn negotiate_probe(
    transport: &mut NodeTransportClient,
    target: &InternalProbeTarget,
    capability: Option<(&'static str, &'static str)>,
) -> Result<InternalProbeReply, InternalProbeError> {
    let mut request = Request::get(INTERNAL_PROBE_PATH).header(http::header::HOST, "localhost");
    if let Some((name, value)) = capability {
        request = request.header(name, value);
    }
    let request = request
        .body(empty_body())
        .map_err(|_| InternalProbeError::Response)?;
    let reply = transport
        .send_request(request)
        .await
        .map_err(|_| InternalProbeError::Response)?;
    if reply.status() != StatusCode::OK {
        return Err(InternalProbeError::Response);
    }
    if let Some((name, value)) = capability {
        let mut values = reply.headers().get_all(name).iter();
        if values.next() != Some(&http::HeaderValue::from_static(value)) || values.next().is_some()
        {
            return Err(InternalProbeError::Response);
        }
    }
    let bytes = Limited::new(reply.into_body(), MAX_INTERNAL_PROBE_RESPONSE)
        .collect()
        .await
        .map_err(|_| InternalProbeError::Response)?
        .to_bytes();
    let reply: InternalProbeReply =
        serde_json::from_slice(&bytes).map_err(|_| InternalProbeError::Response)?;
    if reply.service != target.service.as_str()
        || reply.locator_generation != target.locator.generation().get()
        || reply.publication_generation == 0
    {
        return Err(InternalProbeError::Response);
    }
    Ok(reply)
}
