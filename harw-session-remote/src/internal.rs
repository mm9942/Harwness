//! A dedicated internal service target and its pinned, retained connection.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::{
    ClientOptions, LocalNode, NodeTransportClient, PinnedPeers, TranscriptWrappedVerifier,
    empty_body, node_key_fingerprint,
};
use harw_onion::rotation::LocatorVersion;
use harw_onion::{IsolationScope, OnionClient, OnionLocator, OnionServiceId, OnionStream};
use harw_protocol::channel::{
    INTERNAL_PROBE_PATH, INTERNAL_REMOTE_TOOLS_PATH, INTERNAL_REMOTE_TOOLS_SUBPROTOCOL,
    InternalProbeReply, MAX_INTERNAL_PROBE_RESPONSE,
};
use harw_types::NodeId;
use http::{Request, StatusCode};
use http_body_util::{BodyExt as _, Limited};
use tokio::time::Instant;

use crate::conn::verified_node_key;
use crate::connector::{cancelled, check_cancelled, checked_deadline, node_failure, onion_failure};
use crate::{ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectStage};

const HANDSHAKE_BUDGET: Duration = Duration::from_secs(8);
const PROBE_BUDGET: Duration = Duration::from_secs(5);

/// The exact independent pin for one operator-approved internal service.
/// Its profile revision and durable locator generation have separate roles.
#[derive(Clone)]
pub struct InternalProfile {
    service: OnionServiceId,
    locator: LocatorVersion,
    node: NodeId,
    key: [u8; 32],
    verifier: TranscriptWrappedVerifier<PinnedPeers>,
    revision: NonZeroU64,
}

impl InternalProfile {
    pub fn new(
        service: OnionServiceId,
        locator: LocatorVersion,
        node: NodeId,
        public_key: Vec<u8>,
        revision: NonZeroU64,
    ) -> Result<Self, ConnectFailure> {
        let key = node_key_fingerprint(&public_key).ok_or_else(config_error)?;
        let mut peers = PinnedPeers::new();
        peers
            .pin(node.clone(), public_key)
            .map_err(|_| config_error())?;
        Ok(Self {
            service,
            locator,
            node,
            key,
            verifier: TranscriptWrappedVerifier::for_service(peers),
            revision,
        })
    }

    #[must_use]
    pub fn service(&self) -> &OnionServiceId {
        &self.service
    }

    #[must_use]
    pub fn locator(&self) -> &LocatorVersion {
        &self.locator
    }

    #[must_use]
    pub fn node(&self) -> &NodeId {
        &self.node
    }

    #[must_use]
    pub fn key_fingerprint(&self) -> [u8; 32] {
        self.key
    }

    #[must_use]
    pub fn revision(&self) -> NonZeroU64 {
        self.revision
    }
}

#[derive(Clone)]
enum Dialer {
    Onion(Arc<OnionClient>),
    #[cfg(all(feature = "onion-vpn", unix))]
    Protected(Arc<harw_onion::ProtectedOnionClient>),
}

impl Dialer {
    async fn dial(
        &self,
        locator: &OnionLocator,
        group: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, ConnectFailure> {
        match self {
            Self::Onion(client) => {
                client
                    .dial_isolated_retaining_client(locator, group, timeout)
                    .await
            }
            #[cfg(all(feature = "onion-vpn", unix))]
            Self::Protected(client) => client.dial_hub_isolated(locator, group, timeout).await,
        }
        .map_err(onion_failure)
    }
}

/// Internal dialing always uses the selected Onion provider and authenticates
/// the remote service separately from human client-plane connection profiles.
#[derive(Clone)]
pub struct InternalConnector {
    local: LocalNode,
    dialer: Dialer,
}

impl InternalConnector {
    #[must_use]
    pub fn new(local: LocalNode, client: Arc<OnionClient>) -> Self {
        Self {
            local,
            dialer: Dialer::Onion(client),
        }
    }

    #[cfg(all(feature = "onion-vpn", unix))]
    #[must_use]
    pub fn with_protected(local: LocalNode, client: Arc<harw_onion::ProtectedOnionClient>) -> Self {
        Self {
            local,
            dialer: Dialer::Protected(client),
        }
    }

    /// Establish a fresh, pinned service connection and require its fixed
    /// authenticated probe before returning it. Scope is a trusted local
    /// circuit label. It does not become a grant or a wire credential.
    pub async fn connect(
        &self,
        profile: &InternalProfile,
        local_scope: &[u8],
        timeout: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<InternalConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        let now = Instant::now();
        let deadline = checked_deadline(now, timeout)?;
        let local =
            node_key_fingerprint(&self.local.identity.public_key).ok_or_else(config_error)?;
        if local == profile.key
            || self.local.node_id() == &profile.node
            || local_scope.is_empty()
            || local_scope.len() > 512
        {
            return Err(config_error());
        }
        // Fixed-length public key identities and lengths for the variable service and scope.
        let mut label = Vec::with_capacity(150 + local_scope.len());
        label.extend_from_slice(b"harw.agent-internal.v1\0");
        label.extend_from_slice(&local);
        label.extend_from_slice(&profile.key);
        label.extend_from_slice(&profile.revision.get().to_be_bytes());
        label.extend_from_slice(&(profile.service.as_str().len() as u16).to_be_bytes());
        label.extend_from_slice(profile.service.as_str().as_bytes());
        label.extend_from_slice(local_scope);
        let isolation = IsolationScope::from_label(&label).map_err(onion_failure)?;
        let io = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            io = tokio::time::timeout_at(deadline, self.dialer.dial(profile.locator.locator(), isolation, timeout)) => {
                io.map_err(|_| timed_out(ConnectStage::Dial))??
            }
        };
        let handshake = ClientOptions {
            handshake_timeout: HANDSHAKE_BUDGET,
            ..ClientOptions::default()
        };
        let connected = NodeTransportClient::connect_over(
            io,
            &self.local,
            &profile.node,
            &profile.verifier,
            &handshake,
        );
        let mut transport = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::NodeHandshake)),
            result = tokio::time::timeout_at(deadline, connected) => {
                result.map_err(|_| timed_out(ConnectStage::NodeHandshake))?.map_err(node_failure)?
            }
        };
        if verified_node_key(&transport, &profile.node) != Some(profile.key) {
            return Err(ConnectFailure::new(
                ConnectStage::Trust,
                ConnectFailureKind::PinMismatch,
            ));
        }
        let probe_deadline = deadline.min(checked_deadline(Instant::now(), PROBE_BUDGET)?);
        let probe = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::InternalProbe)),
            result = tokio::time::timeout_at(probe_deadline, probe(&mut transport, profile)) => {
                result.map_err(|_| timed_out(ConnectStage::InternalProbe))??
            }
        };
        Ok(InternalConnection {
            transport,
            profile: profile.clone(),
            publication_generation: probe.publication_generation,
        })
    }
}

/// One authenticated internal connection after the selected service passed
/// its versioned probe. The transport owns its original Arti path.
///
/// It is short-lived by design and needs no renewal: the peer ends this HTTP
/// phase after 30 seconds, and [`Self::upgrade_remote_tools`] consumes the
/// value. [`crate::agent_tools::AgentToolConnection`] limits the lifetime of
/// the upgraded channel.
pub struct InternalConnection {
    transport: NodeTransportClient,
    profile: InternalProfile,
    publication_generation: u64,
}

impl InternalConnection {
    #[must_use]
    pub fn profile(&self) -> &InternalProfile {
        &self.profile
    }

    #[must_use]
    pub fn publication_generation(&self) -> u64 {
        self.publication_generation
    }

    /// Request the fixed RemoteTools channel, when the independently
    /// authorized application adapter is mounted on the internal service.
    pub async fn upgrade_remote_tools(
        self,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_ws::WebSocketStream<harw_node_transport::UpgradedIo>, ConnectFailure>
    {
        let (request, key) = harw_session_ws::upgrade::client_request_for(
            "localhost",
            INTERNAL_REMOTE_TOOLS_PATH,
            INTERNAL_REMOTE_TOOLS_SUBPROTOCOL,
        )
        .map_err(|_| protocol_error(ConnectStage::Upgrade))?;
        let attempt = self.transport.upgrade(request.map(|_| empty_body()));
        let socket = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Upgrade)),
            result = tokio::time::timeout(PROBE_BUDGET, attempt) => result
                .map_err(|_| timed_out(ConnectStage::Upgrade))?
                .map_err(|error| match error {
                    harw_node_transport::UpgradeError::NotSwitched(401 | 403 | 404) => {
                        ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::AuthorityDenied)
                    }
                    _ => protocol_error(ConnectStage::Upgrade),
                })?,
        };
        harw_session_ws::upgrade::verify_client_response_for(
            &socket.response,
            &key,
            INTERNAL_REMOTE_TOOLS_SUBPROTOCOL,
        )
        .map_err(|_| protocol_error(ConnectStage::Upgrade))?;
        Ok(harw_session_ws::WebSocketStream::from_raw_socket(
            socket.io,
            harw_session_ws::Role::Client,
            Some(harw_session_ws::WsLimits::default().tungstenite_config()),
        )
        .await)
    }
}

async fn probe(
    transport: &mut NodeTransportClient,
    profile: &InternalProfile,
) -> Result<InternalProbeReply, ConnectFailure> {
    let stage = ConnectStage::InternalProbe;
    let request = Request::get(INTERNAL_PROBE_PATH)
        .header(http::header::HOST, "localhost")
        .body(empty_body())
        .map_err(|_| protocol_error(stage))?;
    let response = transport.send_request(request).await.map_err(|error| {
        ConnectFailure::caused_by(stage, ConnectFailureKind::Unavailable, error)
    })?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(ConnectFailure::new(
                stage,
                ConnectFailureKind::AuthorityDenied,
            ));
        }
        StatusCode::SERVICE_UNAVAILABLE => {
            return Err(ConnectFailure::new(stage, ConnectFailureKind::Unavailable));
        }
        _ => return Err(protocol_error(stage)),
    }
    let bytes = Limited::new(response.into_body(), MAX_INTERNAL_PROBE_RESPONSE)
        .collect()
        .await
        .map_err(|_| protocol_error(stage))?
        .to_bytes();
    let reply: InternalProbeReply =
        serde_json::from_slice(&bytes).map_err(|_| protocol_error(stage))?;
    if reply.service != profile.service.as_str()
        || reply.locator_generation != profile.locator.generation().get()
        || reply.publication_generation == 0
    {
        return Err(ConnectFailure::new(stage, ConnectFailureKind::PinMismatch));
    }
    Ok(reply)
}

fn config_error() -> ConnectFailure {
    ConnectFailure::new(
        ConnectStage::Configuration,
        ConnectFailureKind::Configuration,
    )
}

fn protocol_error(stage: ConnectStage) -> ConnectFailure {
    ConnectFailure::new(stage, ConnectFailureKind::Protocol)
}

fn timed_out(stage: ConnectStage) -> ConnectFailure {
    ConnectFailure::new(stage, ConnectFailureKind::Timeout)
}
