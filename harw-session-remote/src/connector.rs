//! Shared authenticated node/session connection paths.

#[cfg(feature = "onion")]
pub(crate) mod rollover;

use std::future::Future;
use std::io;
#[cfg(feature = "onion")]
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::{
    ClientOptions, HandshakeError, LocalNode, NodeTransportClient, NodeVerifier, TransportError,
    UpgradeError, VerifyError, node_key_fingerprint,
};
#[cfg(feature = "operator-command")]
use harw_onion::DialedOperatorCommandOnionStream;
#[cfg(feature = "operator-command")]
use harw_protocol::operator_command as command_wire;
#[cfg(feature = "operator-command")]
use crate::operator_command::{CommandError, Connection as OperatorCommandConnection};
#[cfg(feature = "terminal")]
use harw_onion::DialedTerminalOnionStream;
#[cfg(feature = "onion")]
use harw_onion::{
    DialedOnionStream, OnionClient, OnionClientConfig, OnionError, OnionLocator, OnionStage,
    OnionStream,
};
use harw_protocol::PortError;
#[cfg(feature = "onion")]
use harw_protocol::channel::ClientChannel;
#[cfg(feature = "terminal")]
use harw_protocol::terminal::{
    MAX_TERMINAL_BINARY_BYTES, TERMINAL_WS_OFFER, TERMINAL_WS_PATH, TerminalVersion,
};
#[cfg(any(feature = "terminal", feature = "operator-command"))]
use harw_session_ws::{Role, WebSocketStream, WsLimits, upgrade};
use harw_types::NodeId;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::conn::{NodeUpgradeError, open_node_socket, start, verified_node_key};
#[cfg(feature = "terminal")]
use crate::terminal::{Disconnect, Refusal, TerminalConnection, TerminalError};
use crate::{ConnectOptions, ConnectionProfile, NodeEndpoint, RemoteConnection};
#[cfg(feature = "onion")]
use crate::{AgentToolConnection, AgentToolTarget, RemoteError};

/// Cancellation of an individual connect attempt. Clones cancel each other.
pub use tokio_util::sync::CancellationToken as ConnectCancellation;

/// Selects exactly one route for a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoutePolicy {
    /// Dial the selected v3 Onion service with no direct or DNS fallback.
    #[default]
    OnionOnly,
    /// Explicitly dial the configured direct IP endpoint.
    DirectOptIn,
}

/// The stage at which a connection attempt stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectStage {
    Configuration,
    Trust,
    TorBootstrap,
    Dial,
    NodeHandshake,
    Upgrade,
    SessionHello,
    RolloverProbe,
    TerminalHello,
    OperatorCommandHello,
}

/// Stable failure classification for callers that need to decide whether to redial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectFailureKind {
    Configuration,
    UnsupportedRoute,
    MissingRoute,
    UnknownPeer,
    PinMismatch,
    AuthorityDenied,
    AuthorityRevoked,
    Protocol,
    Unavailable,
    Timeout,
    Cancelled,
}

/// An authenticated connection attempt did not finish. Display omits the
/// implementation diagnostic, which may contain endpoint details.
#[derive(Debug, thiserror::Error)]
#[error("{stage:?}: {kind:?}")]
pub struct ConnectFailure {
    stage: ConnectStage,
    kind: ConnectFailureKind,
    #[source]
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl ConnectFailure {
    #[cfg(feature = "onion")]
    pub fn from_onion(error: OnionError) -> Self {
        onion_failure(error)
    }

    /// Classify a connection failure without an implementation diagnostic.
    pub fn new(stage: ConnectStage, kind: ConnectFailureKind) -> Self {
        Self {
            stage,
            kind,
            source: None,
        }
    }

    fn caused_by(
        stage: ConnectStage,
        kind: ConnectFailureKind,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            stage,
            kind,
            source: Some(Box::new(error)),
        }
    }

    #[must_use]
    pub const fn stage(&self) -> ConnectStage {
        self.stage
    }

    #[must_use]
    pub const fn kind(&self) -> ConnectFailureKind {
        self.kind
    }

    /// Whether this failure permits another connection attempt to the same pin.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            ConnectFailureKind::Unavailable | ConnectFailureKind::Timeout
        )
    }
}

/// Authenticated session connector for explicitly opted-in direct IP routes.
#[derive(Clone)]
pub struct DirectConnector {
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
}

impl DirectConnector {
    #[must_use]
    pub fn new(local: LocalNode, verifier: Arc<dyn NodeVerifier>) -> Self {
        Self { local, verifier }
    }

    /// Connects to the profile's direct IP route using the selected trust store.
    ///
    /// # Errors
    /// The route must be explicitly permitted, configured, and authenticate
    /// against a matching pin in the verifier before completing session hello.
    pub async fn connect(
        &self,
        profile: &ConnectionProfile,
        route: RoutePolicy,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        if route != RoutePolicy::DirectOptIn {
            return Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        let addr = profile.direct_addr().ok_or_else(missing_route)?;
        let peer = self.profile_peer(profile)?;
        connect_direct(
            addr,
            &self.local,
            self.verifier.as_ref(),
            peer,
            options,
            cancellation,
        )
        .await
    }

    /// Checks the selected profile against trusted pins before initializing a dialer.
    ///
    /// # Errors
    /// The selected profile has no trusted key or its pin does not match.
    pub fn validate_profile_pin(&self, profile: &ConnectionProfile) -> Result<(), ConnectFailure> {
        self.profile_peer(profile).map(|_| ())
    }

    fn profile_peer<'a>(
        &self,
        profile: &'a ConnectionProfile,
    ) -> Result<SelectedPeer<'a>, ConnectFailure> {
        profile_peer(self.verifier.as_ref(), profile)
    }
}

fn profile_peer<'a>(
    verifier: &dyn NodeVerifier,
    profile: &'a ConnectionProfile,
) -> Result<SelectedPeer<'a>, ConnectFailure> {
    let node = profile.node_id();
    let fingerprint = node_key_fingerprint(profile.public_key())
        .ok_or_else(|| ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::PinMismatch))?;
    check_known(verifier, node)?;
    if !verifier
        .sealed_peer_verifier()
        .is_some_and(|pins| pins.matches_pin(node, profile.public_key()))
    {
        return Err(ConnectFailure::new(
            ConnectStage::Trust,
            ConnectFailureKind::PinMismatch,
        ));
    }
    Ok(SelectedPeer {
        node,
        fingerprint: Some(fingerprint),
    })
}

/// Connects an already selected legacy direct endpoint against a configured pin.
/// The caller is responsible for explicit direct opt-in and any legacy name resolution.
///
/// # Errors
/// A missing pin, cancellation, network failure or rejected node/session handshake.
pub async fn connect_pinned_direct(
    endpoint: NodeEndpoint,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    cancellation: &ConnectCancellation,
) -> Result<RemoteConnection, ConnectFailure> {
    check_cancelled(cancellation, ConnectStage::Configuration)?;
    check_known(verifier, &endpoint.expected_node)?;
    let peer = SelectedPeer {
        node: &endpoint.expected_node,
        fingerprint: None,
    };
    connect_direct(endpoint.addr, local, verifier, peer, options, cancellation).await
}

#[cfg(feature = "onion")]
/// Independent Tor bootstrap and circuit dial limits, followed by authenticated
/// node/session negotiation limits.
#[derive(Clone, Copy, Debug)]
pub struct OnionConnectBudgets {
    pub bootstrap: Duration,
    pub dial: Duration,
    pub node_handshake: Duration,
}

#[cfg(feature = "onion")]
impl Default for OnionConnectBudgets {
    fn default() -> Self {
        Self {
            bootstrap: Duration::from_secs(90),
            dial: Duration::from_secs(30),
            node_handshake: Duration::from_secs(30),
        }
    }
}

/// Open the exact, separately pinned workspace-agent Onion publication. The
/// returned object exposes only R18 ToolPort and never reconnects or replays.
#[cfg(feature = "onion")]
pub async fn connect_agent_tools(
    target: &AgentToolTarget,
    local: &LocalNode,
    client: &Arc<OnionClient>,
    budgets: OnionConnectBudgets,
    cancellation: &ConnectCancellation,
) -> Result<AgentToolConnection, ConnectFailure> {
    check_cancelled(cancellation, ConnectStage::Configuration)?;
    let agent_key = node_key_fingerprint(&local.identity.public_key).ok_or_else(|| {
        ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Configuration)
    })?;
    if local.node_id() == target.node() || agent_key == target.fingerprint() {
        return Err(ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::PinMismatch));
    }
    let mut pins = harw_node_transport::PinnedPeers::new();
    pins.pin(target.node().clone(), target.public_key().to_vec()).map_err(|error| {
        ConnectFailure::caused_by(ConnectStage::Trust, ConnectFailureKind::PinMismatch, error)
    })?;
    let verifier = harw_node_transport::TranscriptWrappedVerifier::new(pins);
    checked_deadline(checked_deadline(Instant::now(), budgets.bootstrap)?, budgets.dial)?;
    let dial = client.dial_agent_tools_retaining_client(
        target.locator(), budgets.bootstrap, budgets.dial,
    );
    let io = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
        result = Box::pin(dial) => result.map_err(onion_failure)?,
    };
    let transport = ClientOptions {
        handshake_timeout: budgets.node_handshake,
        ..ClientOptions::default()
    };
    let mut options = ConnectOptions::new("Harwness workspace agent");
    options.requested_caps = Some(harw_protocol::ClientCaps::TOOL_CALL);
    options.limits.hello_timeout = budgets.node_handshake.checked_add(options.limits.hello_timeout)
        .ok_or_else(|| ConnectFailure::new(
            ConnectStage::Configuration, ConnectFailureKind::Configuration,
        ))?;
    let deadline = checked_deadline(Instant::now(), options.limits.hello_timeout)?;
    let connection = crate::conn::connect_verified_node_onion(
        io, target.node(), Some(target.fingerprint()), local, &verifier, options, &transport,
    );
    let wire = during(ConnectStage::NodeHandshake, deadline, cancellation, connection).await?
        .map_err(|error| {
            let kind = match error {
                RemoteError::SourceIdentity => ConnectFailureKind::PinMismatch,
                _ => ConnectFailureKind::Protocol,
            };
            ConnectFailure::caused_by(ConnectStage::NodeHandshake, kind, error)
        })?;
    AgentToolConnection::from_wire(wire, target).map_err(hello_failure)
}

#[cfg(feature = "onion")]
/// One reusable Arti context with an explicit local signer and trust store.
/// Each dial and its resulting socket retain the Arti client independently.
#[derive(Clone)]
pub struct OnionConnector {
    node: DirectConnector,
    client: Arc<OnionClient>,
    budgets: OnionConnectBudgets,
    channels: crate::channel_manager::ChannelManager<RemoteConnection>,
}

#[cfg(feature = "onion")]
impl OnionConnector {
    /// Launches a reusable context with the configured Tor storage, without
    /// waiting for the network. Call from the Tokio runtime that will drive it.
    ///
    /// # Errors
    /// The local Arti runtime or storage could not be initialized.
    pub fn launch(
        local: LocalNode,
        verifier: Arc<dyn NodeVerifier>,
        config: &OnionClientConfig,
    ) -> Result<Self, ConnectFailure> {
        let client = Arc::new(OnionClient::launch(config).map_err(onion_failure)?);
        Ok(Self::with_client(local, verifier, client))
    }

    /// Reuses an existing Tor client in the same storage and network context.
    #[must_use]
    pub fn with_client(
        local: LocalNode,
        verifier: Arc<dyn NodeVerifier>,
        client: Arc<OnionClient>,
    ) -> Self {
        Self {
            node: DirectConnector::new(local, verifier),
            client,
            budgets: OnionConnectBudgets::default(),
            channels: crate::channel_manager::ChannelManager::default(),
        }
    }

    #[must_use]
    pub fn with_budgets(mut self, budgets: OnionConnectBudgets) -> Self {
        self.budgets = budgets;
        self
    }

    /// Connects only to the independently pinned R18 workspace-agent route.
    /// The caller must have selected the exact allowance's agent identity,
    /// peer and session before reaching this operation.
    pub async fn connect_workspace_agent(
        &self,
        target: &AgentToolTarget,
        cancellation: &ConnectCancellation,
    ) -> Result<AgentToolConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        if !self.node.verifier.sealed_peer_verifier().is_some_and(|pins| {
            pins.matches_pin(target.node(), target.public_key())
        }) {
            return Err(ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::PinMismatch));
        }
        connect_agent_tools(target, &self.node.local, &self.client, self.budgets, cancellation).await
    }

    /// Selects one route and connects to the profile's authenticated session service.
    ///
    /// # Errors
    /// A missing route or trust pin, cancellation, transport failure, or rejected
    /// node/session handshake.
    pub async fn connect(
        &self,
        profile: &ConnectionProfile,
        route: RoutePolicy,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        match route {
            RoutePolicy::DirectOptIn => {
                self.node
                    .connect(profile, route, options, cancellation)
                    .await
            }
            RoutePolicy::OnionOnly => {
                self.connect_profile_onion(profile, OnionPurpose::Session, options, cancellation)
                    .await
            }
        }
    }

    /// Opens a separate pinned Onion connection using the Files isolation
    /// purpose. The server and session options still govern Files negotiation.
    ///
    /// # Errors
    /// A missing Onion route or trust pin, cancellation, transport failure, or
    /// rejected node/session handshake.
    pub async fn connect_files(
        &self,
        profile: &ConnectionProfile,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        self.connect_profile_onion(profile, OnionPurpose::Files, options, cancellation)
            .await
    }

    /// Connects the pinned client-plane operator command port without opening a session.
    #[cfg(feature = "operator-command")]
    pub async fn connect_operator_command(
        &self, profile: &ConnectionProfile, cancellation: &ConnectCancellation,
    ) -> Result<OperatorCommandConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        let locator = profile.onion().ok_or_else(missing_route)?;
        let peer = self.node.profile_peer(profile)?;
        let OnionConnectBudgets { bootstrap, dial, node_handshake } = self.budgets;
        checked_deadline(checked_deadline(Instant::now(), bootstrap)?, dial)?;
        let attempt = Box::pin(self.client.dial_operator_command_retaining_client(locator, bootstrap, dial));
        let stream = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            result = attempt => result.map_err(onion_failure)?,
        };
        let transport = ClientOptions { handshake_timeout: node_handshake, ..ClientOptions::default() };
        operator_command_over(stream, &self.node.local, self.node.verifier.as_ref(), peer, &transport, cancellation).await
    }

    /// Opens a terminal socket on a separate retained Onion circuit.
    /// A matching explicit profile pin and a current terminal grant are required.
    #[cfg(feature = "terminal")]
    pub async fn connect_terminal(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<TerminalConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        let locator = profile.onion().ok_or_else(missing_route)?;
        let peer = self.node.profile_peer(profile)?;
        let OnionConnectBudgets {
            bootstrap,
            dial,
            node_handshake,
        } = self.budgets;
        checked_deadline(checked_deadline(Instant::now(), bootstrap)?, dial)?;
        let attempt = Box::pin(
            self.client
                .dial_terminal_retaining_client(locator, bootstrap, dial),
        );
        let dialed = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            result = attempt => result.map_err(onion_failure)?,
        };
        let transport = ClientOptions {
            handshake_timeout: node_handshake,
            ..ClientOptions::default()
        };
        terminal_over(
            dialed,
            &self.node.local,
            self.node.verifier.as_ref(),
            peer,
            &transport,
            cancellation,
        )
        .await
    }

    /// Opens a DoD-purpose stream using the exact enrolled profile pin.
    pub async fn connect_dod(
        &self,
        profile: &ConnectionProfile,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        self.connect_profile_onion(profile, OnionPurpose::Dod, options, cancellation).await
    }

    /// Public-key digest of the local identity used to authenticate this connector.
    pub fn caller_key_digest(&self) -> harw_types::ContentDigest {
        harw_types::ContentDigest::of(&self.node.local.identity.public_key)
    }

    /// Connects a legacy Onion alias against its already configured node pin.
    ///
    /// # Errors
    /// A missing pin, cancellation, transport failure, or rejected node/session handshake.
    pub async fn connect_pinned(
        &self,
        locator: &OnionLocator,
        node: &NodeId,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        check_known(self.node.verifier.as_ref(), node)?;
        let peer = SelectedPeer {
            node,
            fingerprint: None,
        };
        self.connect_onion(locator, peer, OnionPurpose::Session, options, cancellation)
            .await
    }

    async fn connect_profile_onion(
        &self,
        profile: &ConnectionProfile,
        purpose: OnionPurpose,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        let locator = profile.onion().ok_or_else(missing_route)?;
        let peer = self.node.profile_peer(profile)?;
        self.connect_onion(locator, peer, purpose, options, cancellation)
            .await
    }

    async fn connect_onion(
        &self,
        locator: &OnionLocator,
        peer: SelectedPeer<'_>,
        purpose: OnionPurpose,
        mut options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        let OnionConnectBudgets {
            bootstrap, dial, ..
        } = self.budgets;
        // The Tor layer opens the dial budget after bootstrap.
        checked_deadline(checked_deadline(Instant::now(), bootstrap)?, dial)?;
        // A shared connector is awaited inside callers' futures. Keep the
        // generated layout of the Arti dial future behind a pointer here.
        let dial_stream: Pin<Box<dyn Future<Output = Result<OnionDial, OnionError>> + Send + '_>> =
            Box::pin(async {
                match purpose {
                    OnionPurpose::Session => self
                        .client
                        .dial_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Session),
                    OnionPurpose::Files => self
                        .client
                        .dial_files_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Files),
                    OnionPurpose::Dod => self
                        .client
                        .dial_dod_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Session),
                }
            });
        let dialed = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            result = dial_stream => result.map_err(onion_failure)?,
        };
        let (io, files) = match dialed {
            OnionDial::Session(io) => (io, false),
            OnionDial::Files(io) => (io.into_io(), true),
        };
        options.limits.hello_timeout = options.limits.hello_timeout.max(Duration::from_secs(60));
        let deadline = checked_deadline(Instant::now(), options.limits.hello_timeout)?;
        let transport = ClientOptions {
            handshake_timeout: self.budgets.node_handshake,
            ..ClientOptions::default()
        };
        let attempt = NodeTransportClient::connect_over(
            io,
            &self.node.local,
            peer.node,
            self.node.verifier.as_ref(),
            &transport,
        );
        let client = during(ConnectStage::NodeHandshake, deadline, cancellation, attempt)
            .await?
            .map_err(node_failure)?;
        finish(client, peer, files, &options, deadline, cancellation).await
    }
}

/// Uses a sealed terminal stream from the caller's retained protected Tor
/// runtime. The stream must have dialed the chosen profile's exact locator.
#[cfg(feature = "terminal")]
pub async fn connect_terminal_over(
    stream: DialedTerminalOnionStream,
    profile: &ConnectionProfile,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
) -> Result<TerminalConnection, ConnectFailure> {
    check_cancelled(cancellation, ConnectStage::Configuration)?;
    if profile.onion().ok_or_else(missing_route)? != stream.locator() {
        return Err(ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::UnsupportedRoute,
        ));
    }
    let peer = profile_peer(verifier, profile)?;
    terminal_over(stream, local, verifier, peer, transport, cancellation).await
}

#[cfg(feature = "terminal")]
async fn terminal_over(
    stream: DialedTerminalOnionStream,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    peer: SelectedPeer<'_>,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
) -> Result<TerminalConnection, ConnectFailure> {
    let handshake_end = checked_deadline(Instant::now(), transport.handshake_timeout)?;
    let attempt =
        NodeTransportClient::connect_over(stream.into_io(), local, peer.node, verifier, transport);
    let client = during(
        ConnectStage::NodeHandshake,
        handshake_end,
        cancellation,
        attempt,
    )
    .await?
    .map_err(node_failure)?;
    finish_terminal(client, peer, cancellation, |_| true).await
}

#[cfg(feature = "terminal")]
async fn finish_terminal(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    cancellation: &ConnectCancellation,
    verify_publication: impl FnOnce(&http::HeaderMap) -> bool,
) -> Result<TerminalConnection, ConnectFailure> {
    if !verified_node_key(&client, peer.node).is_some_and(|key| Some(key) == peer.fingerprint) {
        return Err(ConnectFailure::new(
            ConnectStage::NodeHandshake,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(30))?;
    let (upgraded, version) = during(ConnectStage::Upgrade, deadline, cancellation, async {
        let (request, key) =
            upgrade::client_request_for("localhost", TERMINAL_WS_PATH, TERMINAL_WS_OFFER)
                .map_err(|_| {
                    ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
                })?;
        let upgraded = client
            .upgrade(request.map(|_| harw_node_transport::empty_body()))
            .await
            .map_err(terminal_upgrade_failure)?;
        let selected = upgraded
            .response
            .headers()
            .get(http::header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok())
            .map(str::trim);
        let version = [TerminalVersion::V2, TerminalVersion::V1]
            .into_iter()
            .find(|version| selected == Some(version.subprotocol()))
            .ok_or_else(|| ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol))?;
        upgrade::verify_client_response_for(&upgraded.response, &key, version.subprotocol())
            .map_err(|_| {
                ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
            })?;
        if !verify_publication(upgraded.response.headers()) {
            return Err(ConnectFailure::new(
                ConnectStage::Upgrade,
                ConnectFailureKind::PinMismatch,
            ));
        }
        Ok::<_, ConnectFailure>((upgraded, version))
    })
    .await??;
    let limits = WsLimits {
        max_message_bytes: MAX_TERMINAL_BINARY_BYTES,
        max_frame_bytes: MAX_TERMINAL_BINARY_BYTES,
        ..WsLimits::default()
    }
    .tungstenite_config()
    .read_buffer_size(MAX_TERMINAL_BINARY_BYTES)
    .write_buffer_size(0)
    .max_write_buffer_size(MAX_TERMINAL_BINARY_BYTES + 1024);
    let socket = WebSocketStream::from_raw_socket(upgraded.io, Role::Client, Some(limits)).await;
    // Ready includes bounded launcher checks over the eligible catalog.
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(40))?;
    during(
        ConnectStage::TerminalHello,
        deadline,
        cancellation,
        TerminalConnection::negotiate(socket, upgraded.peer.node_id, version),
    )
    .await?
    .map_err(terminal_hello_failure)
}

#[cfg(feature = "terminal")]
fn terminal_upgrade_failure(error: UpgradeError) -> ConnectFailure {
    match error {
        UpgradeError::NotSwitched(404) => {
            ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Unavailable)
        }
        error => upgrade_failure(NodeUpgradeError::Transport(error)),
    }
}

#[cfg(feature = "terminal")]
fn terminal_hello_failure(error: TerminalError) -> ConnectFailure {
    let kind = match error {
        TerminalError::Refused(Refusal::Denied) => ConnectFailureKind::AuthorityDenied,
        TerminalError::Refused(Refusal::Unavailable | Refusal::Busy)
        | TerminalError::Disconnected(Disconnect::Transport) => ConnectFailureKind::Unavailable,
        _ => ConnectFailureKind::Protocol,
    };
    ConnectFailure::caused_by(ConnectStage::TerminalHello, kind, error)
}

/// Bind a protected Tor client's command-only stream to the exact selected locator and pin.
#[cfg(feature = "operator-command")]
pub async fn connect_operator_command_over(
    stream: DialedOperatorCommandOnionStream,
    profile: &ConnectionProfile,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
) -> Result<OperatorCommandConnection, ConnectFailure> {
    check_cancelled(cancellation, ConnectStage::Configuration)?;
    if profile.onion() != Some(stream.locator()) {
        return Err(ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::PinMismatch));
    }
    let peer = profile_peer(verifier, profile)?;
    operator_command_over(stream, local, verifier, peer, transport, cancellation).await
}

#[cfg(feature = "operator-command")]
async fn operator_command_over(
    stream: DialedOperatorCommandOnionStream,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    peer: SelectedPeer<'_>,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
) -> Result<OperatorCommandConnection, ConnectFailure> {
    let handshake_end = checked_deadline(Instant::now(), transport.handshake_timeout)?;
    let attempt = NodeTransportClient::connect_over(stream.into_io(), local, peer.node, verifier, transport);
    let client = during(ConnectStage::NodeHandshake, handshake_end, cancellation, attempt)
        .await?.map_err(node_failure)?;
    if !verified_node_key(&client, peer.node).is_some_and(|key| Some(key) == peer.fingerprint) {
        return Err(ConnectFailure::new(ConnectStage::NodeHandshake, ConnectFailureKind::PinMismatch));
    }
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(30))?;
    let upgraded = during(ConnectStage::Upgrade, deadline, cancellation, async {
        let (request, key) = upgrade::client_request_for("localhost", command_wire::PATH, command_wire::SUBPROTOCOL)
            .map_err(|_| ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol))?;
        let upgraded = client.upgrade(request.map(|_| harw_node_transport::empty_body())).await
            .map_err(|error| match error {
                UpgradeError::NotSwitched(404) => ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Unavailable),
                error => upgrade_failure(NodeUpgradeError::Transport(error)),
            })?;
        upgrade::verify_client_response_for(&upgraded.response, &key, command_wire::SUBPROTOCOL)
            .map_err(|_| ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol))?;
        Ok::<_, ConnectFailure>(upgraded)
    }).await??;
    let limits = WsLimits { max_message_bytes: command_wire::MAX_CONTROL_BYTES,
        max_frame_bytes: command_wire::MAX_CONTROL_BYTES, ..WsLimits::default() }
        .tungstenite_config().read_buffer_size(command_wire::MAX_CONTROL_BYTES)
        .write_buffer_size(0).max_write_buffer_size(command_wire::MAX_CONTROL_BYTES + 1024);
    let socket = WebSocketStream::from_raw_socket(upgraded.io, Role::Client, Some(limits)).await;
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(20))?;
    during(ConnectStage::OperatorCommandHello, deadline, cancellation,
        OperatorCommandConnection::negotiate(socket, upgraded.peer.node_id)).await?
        .map_err(|error| {
            let kind = match error {
                CommandError::Refused(command_wire::Refusal::Denied) => ConnectFailureKind::AuthorityDenied,
                CommandError::Refused(command_wire::Refusal::Busy | command_wire::Refusal::Unavailable)
                    | CommandError::Transport => ConnectFailureKind::Unavailable,
                CommandError::Timeout => ConnectFailureKind::Timeout,
                _ => ConnectFailureKind::Protocol,
            };
            ConnectFailure::caused_by(ConnectStage::OperatorCommandHello, kind, error)
        })
}

#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
enum OnionPurpose {
    Session,
    Files,
    Dod,
}

#[cfg(feature = "onion")]
enum OnionDial {
    Session(OnionStream),
    Files(DialedOnionStream),
}

struct SelectedPeer<'a> {
    node: &'a NodeId,
    fingerprint: Option<[u8; 32]>,
}

async fn connect_direct(
    addr: std::net::SocketAddr,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    peer: SelectedPeer<'_>,
    options: ConnectOptions,
    cancellation: &ConnectCancellation,
) -> Result<RemoteConnection, ConnectFailure> {
    let now = Instant::now();
    let transport = ClientOptions::default();
    let deadline = checked_deadline(now, options.limits.hello_timeout)?;
    let node_deadline = deadline.min(checked_deadline(now, transport.handshake_timeout)?);
    let tcp = during(
        ConnectStage::Dial,
        node_deadline,
        cancellation,
        TcpStream::connect(addr),
    )
    .await?
    .map_err(|error| {
        let kind = io_failure_kind(&error, ConnectFailureKind::Configuration);
        ConnectFailure::caused_by(ConnectStage::Dial, kind, error)
    })?;
    let _ = tcp.set_nodelay(true);
    let attempt = NodeTransportClient::connect_over(tcp, local, peer.node, verifier, &transport);
    let client = during(
        ConnectStage::NodeHandshake,
        node_deadline,
        cancellation,
        attempt,
    )
    .await?
    .map_err(node_failure)?;
    finish(client, peer, false, &options, deadline, cancellation).await
}

async fn finish(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    onion_files: bool,
    options: &ConnectOptions,
    deadline: Instant,
    cancellation: &ConnectCancellation,
) -> Result<RemoteConnection, ConnectFailure> {
    // Bind profile connects to the exact key that verified the handshake.
    // The preflight snapshot alone is insufficient for a dynamic verifier.
    if (peer.fingerprint.is_some() || onion_files)
        && !verified_node_key(&client, peer.node)
            .is_some_and(|key| peer.fingerprint.is_none_or(|expected| key == expected))
    {
        return Err(ConnectFailure::new(
            ConnectStage::NodeHandshake,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let (ws, node) = during(
        ConnectStage::Upgrade,
        deadline,
        cancellation,
        open_node_socket(client, options),
    )
    .await?
    .map_err(upgrade_failure)?;
    during(
        ConnectStage::SessionHello,
        deadline,
        cancellation,
        start(ws, options, Some(node), onion_files),
    )
    .await?
    .map_err(hello_failure)
}

#[cfg(feature = "onion")]
async fn finish_managed(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    channel: ClientChannel,
    locator_generation: harw_onion::rotation::LocatorGeneration,
    options: &ConnectOptions,
    deadline: Instant,
    cancellation: &ConnectCancellation,
    lifetime: Option<crate::ChannelLiveness>,
) -> Result<RemoteConnection, ConnectFailure> {
    // Bind profile connects to the exact key that verified the handshake.
    // The preflight snapshot alone is insufficient for a dynamic verifier.
    if (peer.fingerprint.is_some() || channel != ClientChannel::Session)
        && !verified_node_key(&client, peer.node)
            .is_some_and(|key| peer.fingerprint.is_none_or(|expected| key == expected))
    {
        return Err(ConnectFailure::new(
            ConnectStage::NodeHandshake,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let (ws, node) = during(
        ConnectStage::Upgrade,
        deadline,
        cancellation,
        crate::conn::open_node_socket_for(
            client,
            options,
            channel,
            locator_generation,
        ),
    )
    .await?
    .map_err(upgrade_failure)?;
    let connection = during(
        ConnectStage::SessionHello,
        deadline,
        cancellation,
        crate::conn::start_with_liveness(ws, options, Some(node), channel == ClientChannel::Files, lifetime),
    )
    .await?
    .map_err(hello_failure)?;
    if channel == ClientChannel::Files
        && (connection.hello_ack().granted != harw_protocol::session_wire::ClientCaps::NONE
            || connection.require_cloud_files().is_err())
    {
        connection.abort_transport();
        return Err(ConnectFailure::new(
            ConnectStage::SessionHello,
            ConnectFailureKind::UnsupportedRoute,
        ));
    }
    if channel == ClientChannel::Dod {
        use harw_protocol::session_wire::{ClientCaps, features};

        let ack = connection.hello_ack();
        let caps = ClientCaps {
            observe: ack.granted.observe,
            ..ClientCaps::NONE
        };
        let allowed = [
            features::DOD_READ_V1,
            features::DOD_VERDICTS_V1,
            features::DOD_FEED_V1,
            features::DOD_INBOX_V1,
            features::DOD_ANSWER_V1,
            features::DOD_ANSWER_RECEIPT_V1,
            features::DOD_ANSWER_RECEIPT_V1,
        ];
        if ack.granted != caps
            || ack.features.iter().any(|feature| !allowed.contains(&feature.as_str()))
            || (!ack.features.is_empty() && !caps.observe)
        {
            connection.abort_transport();
            return Err(ConnectFailure::new(
                ConnectStage::SessionHello,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
    }
    Ok(connection)
}

async fn during<F: Future>(
    stage: ConnectStage,
    deadline: Instant,
    cancellation: &ConnectCancellation,
    work: F,
) -> Result<F::Output, ConnectFailure> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled(stage)),
        result = tokio::time::timeout_at(deadline, work) => {
            result.map_err(|error| ConnectFailure::caused_by(stage, ConnectFailureKind::Timeout, error))
        }
    }
}

fn checked_deadline(start: Instant, timeout: Duration) -> Result<Instant, ConnectFailure> {
    start.checked_add(timeout).ok_or_else(|| {
        ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::Configuration,
        )
    })
}

fn check_known(verifier: &dyn NodeVerifier, node: &NodeId) -> Result<(), ConnectFailure> {
    if !verifier.is_known(node) {
        return Err(ConnectFailure::new(
            ConnectStage::Trust,
            ConnectFailureKind::UnknownPeer,
        ));
    }
    Ok(())
}

fn check_cancelled(
    cancellation: &ConnectCancellation,
    stage: ConnectStage,
) -> Result<(), ConnectFailure> {
    if cancellation.is_cancelled() {
        return Err(cancelled(stage));
    }
    Ok(())
}

fn missing_route() -> ConnectFailure {
    ConnectFailure::new(
        ConnectStage::Configuration,
        ConnectFailureKind::MissingRoute,
    )
}

fn cancelled(stage: ConnectStage) -> ConnectFailure {
    ConnectFailure::new(stage, ConnectFailureKind::Cancelled)
}

fn node_failure(error: TransportError) -> ConnectFailure {
    let kind = match &error {
        TransportError::Handshake(HandshakeError::Verify(VerifyError::UnknownPeer(_))) => {
            ConnectFailureKind::UnknownPeer
        }
        TransportError::Handshake(
            HandshakeError::PeerMismatch { .. }
            | HandshakeError::WrongRecipient { .. }
            | HandshakeError::Verify(_),
        ) => ConnectFailureKind::PinMismatch,
        TransportError::Handshake(HandshakeError::RejectedByPeer) => {
            ConnectFailureKind::AuthorityDenied
        }
        TransportError::Signer(_) | TransportError::TlsConfig(_) | TransportError::Crypto(_) => {
            ConnectFailureKind::Configuration
        }
        TransportError::HandshakeTimeout => ConnectFailureKind::Timeout,
        TransportError::Io(error) => io_failure_kind(error, ConnectFailureKind::Protocol),
        TransportError::Http(error) => http_failure_kind(error),
        _ => ConnectFailureKind::Protocol,
    };
    ConnectFailure::caused_by(ConnectStage::NodeHandshake, kind, error)
}

fn io_failure_kind(error: &io::Error, other: ConnectFailureKind) -> ConnectFailureKind {
    match error.kind() {
        io::ErrorKind::TimedOut => ConnectFailureKind::Timeout,
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe => ConnectFailureKind::Unavailable,
        _ => other,
    }
}

fn http_failure_kind(error: &hyper::Error) -> ConnectFailureKind {
    if error.is_timeout() {
        ConnectFailureKind::Timeout
    } else if error.is_closed() || error.is_incomplete_message() {
        ConnectFailureKind::Unavailable
    } else {
        ConnectFailureKind::Protocol
    }
}

fn upgrade_failure(error: NodeUpgradeError) -> ConnectFailure {
    let kind = match &error {
        NodeUpgradeError::Wire(crate::RemoteError::SourceIdentity) => ConnectFailureKind::PinMismatch,
        NodeUpgradeError::Transport(UpgradeError::NotSwitched(401 | 403)) => {
            ConnectFailureKind::AuthorityDenied
        }
        NodeUpgradeError::Transport(UpgradeError::NotSwitched(429 | 502..=504)) => {
            ConnectFailureKind::Unavailable
        }
        NodeUpgradeError::Transport(UpgradeError::Http(error)) => http_failure_kind(error),
        _ => ConnectFailureKind::Protocol,
    };
    ConnectFailure::caused_by(ConnectStage::Upgrade, kind, error)
}

fn hello_failure(error: PortError) -> ConnectFailure {
    let kind = match &error {
        PortError::Denied(_) => ConnectFailureKind::AuthorityDenied,
        PortError::Revoked => ConnectFailureKind::AuthorityRevoked,
        PortError::Transport(_) | PortError::Busy(_) => ConnectFailureKind::Unavailable,
        _ => ConnectFailureKind::Protocol,
    };
    ConnectFailure::caused_by(ConnectStage::SessionHello, kind, error)
}

#[cfg(feature = "onion")]
fn onion_failure(error: OnionError) -> ConnectFailure {
    let (stage, kind) = match &error {
        OnionError::BootstrapTimeout(_) => {
            (ConnectStage::TorBootstrap, ConnectFailureKind::Timeout)
        }
        OnionError::ConnectTimeout(_) => (ConnectStage::Dial, ConnectFailureKind::Timeout),
        _ => match error.stage() {
            OnionStage::Bootstrap => (ConnectStage::TorBootstrap, ConnectFailureKind::Unavailable),
            OnionStage::Dial => (ConnectStage::Dial, ConnectFailureKind::Unavailable),
            _ => (
                ConnectStage::Configuration,
                ConnectFailureKind::Configuration,
            ),
        },
    };
    ConnectFailure::caused_by(stage, kind, error)
}
