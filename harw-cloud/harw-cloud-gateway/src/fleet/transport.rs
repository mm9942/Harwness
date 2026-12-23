//! The canonical fixed-route Fleet client and bounded wire framing.

use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::digest::{Context, SHA256};
use harw_node_transport::{
    ClientOptions, LocalNode, NodeIdentity, NodeTransportClient, PinnedPeers,
    TranscriptWrappedVerifier, full_body, node_key_fingerprint,
};
#[cfg(feature = "hub-fleet-protected-service")]
use harw_onion::ProtectedOnionRoleClient;
use harw_onion::{OnionClient, OnionLocator, OnionStream};
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Digest, FleetError, PeerBinding, Result, store::MAX_BYTES};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(50);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct FleetDialer {
    pub(super) local: LocalNode,
    carrier: FleetCarrier,
}

#[derive(Clone)]
enum FleetCarrier {
    Ordinary(Arc<OnionClient>),
    #[cfg(feature = "hub-fleet-protected-service")]
    Protected(ProtectedOnionRoleClient),
    #[cfg(feature = "hub-fleet-protected-service")]
    ProtectedOwner(ProtectedOnionRoleClient),
}

impl FleetCarrier {
    fn is_live(&self) -> bool {
        match self {
            Self::Ordinary(_) => true,
            #[cfg(feature = "hub-fleet-protected-service")]
            Self::Protected(role) | Self::ProtectedOwner(role) => role.is_live(),
        }
    }

    async fn retired(&self) {
        match self {
            Self::Ordinary(_) => std::future::pending().await,
            #[cfg(feature = "hub-fleet-protected-service")]
            Self::Protected(role) | Self::ProtectedOwner(role) => role.retired().await,
        }
    }

    async fn dial(&self, target: &OnionLocator) -> Result<OnionStream> {
        match self {
            Self::Ordinary(tor) => tor.dial(target, DIAL_TIMEOUT).await,
            #[cfg(feature = "hub-fleet-protected-service")]
            Self::Protected(role) => role.dial_peer(target, DIAL_TIMEOUT).await,
            #[cfg(feature = "hub-fleet-protected-service")]
            Self::ProtectedOwner(role) => role.dial_owner(target, DIAL_TIMEOUT).await,
        }
        .map_err(|_| FleetError::Unavailable)
    }
}

impl FleetDialer {
    pub fn new(local: LocalNode, tor: Arc<OnionClient>) -> Self {
        Self {
            local,
            carrier: FleetCarrier::Ordinary(tor),
        }
    }

    #[cfg(feature = "hub-fleet-protected-service")]
    pub(super) fn for_protected_role(local: LocalNode, role: ProtectedOnionRoleClient) -> Self {
        Self {
            local,
            carrier: FleetCarrier::Protected(role),
        }
    }

    #[cfg(feature = "hub-fleet-protected-service")]
    pub(super) fn for_protected_owner(local: LocalNode, role: ProtectedOnionRoleClient) -> Self {
        Self {
            local,
            carrier: FleetCarrier::ProtectedOwner(role),
        }
    }

    /// Calls one fixed Fleet route over the independently selected and pinned
    /// Onion service. A transport failure leaves mutation outcome uncertain.
    pub async fn call<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        binding: &PeerBinding,
        remote: &NodeIdentity,
        path: &'static str,
        input: &I,
    ) -> Result<O> {
        self.call_while(binding, remote, path, input, || true).await
    }

    /// Also rechecks current local trust immediately before issuing the request.
    /// The receiving service still verifies its own current admission.
    pub async fn call_while<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        binding: &PeerBinding,
        remote: &NodeIdentity,
        path: &'static str,
        input: &I,
        current: impl Fn() -> bool,
    ) -> Result<O> {
        if !current()
            || remote.node_id.as_str() != binding.node
            || node_key_fingerprint(&remote.public_key) != Some(binding.fingerprint)
        {
            return Err(FleetError::Denied);
        }
        if !self.carrier.is_live() {
            return Err(FleetError::Unavailable);
        }
        let locator = canonical_locator(binding)?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(full_body(encode(input)?))
            .map_err(|_| FleetError::Invalid)?;
        let mut peers = PinnedPeers::new();
        peers.pin_identity(remote).map_err(|_| FleetError::Denied)?;
        let verifier = TranscriptWrappedVerifier::new(peers);
        let request = async {
            let io = self.carrier.dial(&locator).await?;
            let mut connection = NodeTransportClient::connect_over(
                io,
                &self.local,
                &remote.node_id,
                &verifier,
                &ClientOptions::default(),
            )
            .await
            .map_err(|_| FleetError::Unavailable)?;
            let witness = connection
                .owner_process_channel_binding()
                .ok_or(FleetError::Denied)?;
            let check = || {
                witness.is_dialer()
                    && witness.peer().node_id == remote.node_id
                    && witness.verified_peer_key_fingerprint() == Some(binding.fingerprint)
            };
            if !check() || !current() {
                return Err(FleetError::Denied);
            }
            if !self.carrier.is_live() {
                return Err(FleetError::Unavailable);
            }
            let response = connection
                .send_request(request)
                .await
                .map_err(|_| FleetError::Unavailable)?;
            if response.status() == StatusCode::FORBIDDEN {
                return Err(FleetError::Denied);
            }
            if response.status() != StatusCode::OK {
                return Err(FleetError::Unavailable);
            }
            let result: Result<O> = decode(response.into_body(), MAX_BYTES).await?;
            if !check() || !self.carrier.is_live() || !current() {
                return Err(FleetError::Unavailable);
            }
            result
        };
        tokio::select! {
            biased;
            () = self.carrier.retired() => Err(FleetError::Unavailable),
            result = tokio::time::timeout(REQUEST_TIMEOUT, request) =>
                result.map_err(|_| FleetError::Unavailable)?,
        }
    }
}

pub(super) fn canonical_locator(binding: &PeerBinding) -> Result<OnionLocator> {
    if !binding.valid() {
        return Err(FleetError::Invalid);
    }
    let locator = binding
        .onion
        .parse::<OnionLocator>()
        .map_err(|_| FleetError::Invalid)?;
    if locator.to_string() != binding.onion {
        return Err(FleetError::Invalid);
    }
    Ok(locator)
}

pub(super) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    let data = serde_json::to_vec(value).map_err(|_| FleetError::Invalid)?;
    if data.len() > MAX_BYTES {
        return Err(FleetError::Capacity);
    }
    Ok(data)
}

pub(super) async fn decode<T, B>(mut body: B, limit: usize) -> Result<T>
where
    T: DeserializeOwned,
    B: BodyExt + Unpin,
    B::Data: AsRef<[u8]>,
{
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let data = frame
            .map_err(|_| FleetError::Invalid)?
            .into_data()
            .map_err(|_| FleetError::Invalid)?;
        let data = data.as_ref();
        if data.len() > limit.saturating_sub(bytes.len()) {
            return Err(FleetError::Capacity);
        }
        bytes.extend_from_slice(data);
    }
    serde_json::from_slice(&bytes).map_err(|_| FleetError::Invalid)
}

pub(super) fn hash<T: Serialize + ?Sized>(kind: &[u8], value: &T) -> Result<Digest> {
    let mut context = Context::new(&SHA256);
    context.update(b"harw-fleet/v1\0");
    context.update(kind);
    context.update(b"\0");
    context.update(&encode(value)?);
    context
        .finish()
        .as_ref()
        .try_into()
        .map_err(|_| FleetError::Invalid)
}
