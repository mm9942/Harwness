//! Shared authenticated node/session connection paths.

#[cfg(feature = "onion")]
mod domains;
#[cfg(feature = "onion")]
pub(crate) mod rollover;

use std::future::Future;
use std::io;
#[cfg(feature = "onion")]
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "operator-command")]
use crate::operator_command::{CommandError, Connection as OperatorCommandConnection};
use harw_node_transport::{
    ClientOptions, HandshakeError, LocalNode, NodeTransportClient, NodeVerifier, TransportError,
    UpgradeError, VerifyError, node_key_fingerprint,
};
#[cfg(feature = "operator-command")]
use harw_onion::DialedOperatorCommandOnionStream;
#[cfg(feature = "terminal")]
use harw_onion::DialedTerminalOnionStream;
#[cfg(any(feature = "onion", feature = "onion-files"))]
use harw_onion::OnionLocator;
use harw_onion::rotation::LocatorGeneration;
#[cfg(feature = "onion-files")]
use harw_onion::{DialedAssistantOnionStream, DialedDodOnionStream, DialedOnionStream};
#[cfg(feature = "onion")]
use harw_onion::{OnionClient, OnionClientConfig, OnionStream};
use harw_onion::{OnionError, OnionFailureKind, OnionStage};
use harw_protocol::PortError;
use harw_protocol::channel::ClientChannel;
#[cfg(feature = "operator-command")]
use harw_protocol::operator_command as command_wire;
#[cfg(feature = "terminal")]
use harw_protocol::terminal::{
    MAX_TERMINAL_BINARY_BYTES, TERMINAL_WS_OFFER, TERMINAL_WS_PATH, TerminalVersion,
};
#[cfg(any(feature = "terminal", feature = "operator-command"))]
use harw_session_ws::{Role, WebSocketStream, WsLimits, upgrade};
use harw_types::NodeId;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::conn::{NodeUpgradeError, open_node_socket_for, verified_node_key};
#[cfg(feature = "terminal")]
use crate::terminal::{Disconnect, Refusal, TerminalConnection, TerminalError};
use crate::{ConnectOptions, ConnectionProfile, NodeEndpoint, RemoteConnection};

#[cfg(feature = "onion")]
use crate::{AgentToolConnection, AgentToolTarget, RemoteError};
#[cfg(feature = "onion-files")]
use crate::{
    AssistantActivityConnection, AssistantConversationConnection, AssistantCycleStartConnection,
    AssistantHistoryConnection, AssistantInboxConnection, AssistantLearningConnection,
    AssistantLifecycleConnection, AssistantMemoryConnection, AssistantOutreachConnection,
    AssistantPermissionsConnection, AssistantPersonaRevisionConnection,
    AssistantPlanningConnection, AssistantPresentationConnection, AssistantSchedulingConnection,
    AssistantSettingsConnection, AssistantSetupConnection, AssistantSubmitStatusConnection,
    AssistantWorkDriverConnection, AssistantWorkbenchConnection, assistant_activity,
    assistant_conversation, assistant_cycle_start, assistant_history, assistant_inbox,
    assistant_lifecycle, assistant_permissions, assistant_persona_revision, assistant_presentation,
    assistant_settings, assistant_setup,
    assistant_submit_receipt::{self, AssistantReceiptSource},
    assistant_workbench,
};

/// Cancellation of an individual connect attempt. Clones cancel each other.
pub use tokio_util::sync::CancellationToken as ConnectCancellation;

/// Selects exactly one route for a connection. The choice never lowers the
/// transport class that [`LocalNode::required_transport`] demands of it.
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
    TerminalHello,
    InternalProbe,
    RolloverProbe,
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
    /// The authenticated connection is below the operator's required transport class.
    InsufficientTransport,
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
    /// A closed connection attempt with a stable stage and classification.
    pub fn new(stage: ConnectStage, kind: ConnectFailureKind) -> Self {
        Self {
            stage,
            kind,
            source: None,
        }
    }

    pub(crate) fn caused_by(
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

    /// Classify a typed Onion failure for channel acquisition and recovery.
    pub fn from_onion(error: OnionError) -> Self {
        onion_failure(error)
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
    let verifier = agent_verifier(target, local, cancellation)?;
    checked_deadline(
        checked_deadline(Instant::now(), budgets.bootstrap)?,
        budgets.dial,
    )?;
    let dial =
        client.dial_agent_tools_retaining_client(target.locator(), budgets.bootstrap, budgets.dial);
    let io = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
        result = Box::pin(dial) => result.map_err(onion_failure)?,
    };
    authenticate_agent_tools(target, local, io, &verifier, budgets, cancellation).await
}

/// Circuit isolation label also used by a platform-owned protected Tor client.
#[cfg(feature = "onion")]
pub fn agent_tool_isolation() -> Result<harw_onion::IsolationScope, ConnectFailure> {
    harw_onion::IsolationScope::from_label(b"harw.agent-tools.r18").map_err(onion_failure)
}

/// Authenticate one sealed agent-tools stream. Unlike a general stream, its
/// selected v3 locator and isolation scope are attested by the Arti dialer.
#[cfg(feature = "onion")]
pub async fn connect_agent_tools_over(
    target: &AgentToolTarget,
    local: &LocalNode,
    stream: harw_onion::DialedIsolatedOnionStream,
    budgets: OnionConnectBudgets,
    cancellation: &ConnectCancellation,
) -> Result<AgentToolConnection, ConnectFailure> {
    if stream.locator() != target.locator() || stream.scope() != agent_tool_isolation()? {
        return Err(ConnectFailure::new(
            ConnectStage::Trust,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let verifier = agent_verifier(target, local, cancellation)?;
    authenticate_agent_tools(
        target,
        local,
        stream.into_io(),
        &verifier,
        budgets,
        cancellation,
    )
    .await
}

#[cfg(feature = "onion")]
fn agent_verifier(
    target: &AgentToolTarget,
    local: &LocalNode,
    cancellation: &ConnectCancellation,
) -> Result<impl harw_node_transport::NodeVerifier, ConnectFailure> {
    check_cancelled(cancellation, ConnectStage::Configuration)?;
    let agent_key = node_key_fingerprint(&local.identity.public_key).ok_or_else(|| {
        ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::Configuration,
        )
    })?;
    if local.node_id() == target.node() || agent_key == target.fingerprint() {
        return Err(ConnectFailure::new(
            ConnectStage::Trust,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let mut pins = harw_node_transport::PinnedPeers::new();
    pins.pin(target.node().clone(), target.public_key().to_vec())
        .map_err(|error| {
            ConnectFailure::caused_by(ConnectStage::Trust, ConnectFailureKind::PinMismatch, error)
        })?;
    let verifier = harw_node_transport::TranscriptWrappedVerifier::new(pins);
    Ok(verifier)
}

#[cfg(feature = "onion")]
async fn authenticate_agent_tools(
    target: &AgentToolTarget,
    local: &LocalNode,
    io: harw_onion::OnionStream,
    verifier: &dyn harw_node_transport::NodeVerifier,
    budgets: OnionConnectBudgets,
    cancellation: &ConnectCancellation,
) -> Result<AgentToolConnection, ConnectFailure> {
    let transport = ClientOptions {
        handshake_timeout: budgets.node_handshake,
        ..ClientOptions::default()
    };
    let mut options = ConnectOptions::new("Harwness workspace agent");
    options.requested_caps = Some(harw_protocol::ClientCaps::TOOL_CALL);
    options.limits.hello_timeout = budgets
        .node_handshake
        .checked_add(options.limits.hello_timeout)
        .ok_or_else(|| {
            ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::Configuration,
            )
        })?;
    let deadline = checked_deadline(Instant::now(), options.limits.hello_timeout)?;
    let connection = crate::conn::connect_verified_node_onion(
        io,
        target.node(),
        Some(target.fingerprint()),
        local,
        verifier,
        options,
        &transport,
    );
    let wire = during(
        ConnectStage::NodeHandshake,
        deadline,
        cancellation,
        connection,
    )
    .await?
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

/// One opener per connection type, on the exact pinned Client Onion.
#[cfg(feature = "onion")]
macro_rules! assistant_connect {
    ($method:ident, $connection:ident) => {
        #[doc = concat!("Open a dedicated visit as [`crate::", stringify!($connection), "`].")]
        pub async fn $method(
            &self,
            profile: &ConnectionProfile,
            cancellation: &ConnectCancellation,
        ) -> Result<crate::$connection, ConnectFailure> {
            self.connect_assistant(profile, crate::$connection::connect_options(), cancellation)
                .await
                .map(crate::$connection::new)
        }
    };
}

#[cfg(feature = "onion")]
impl OnionConnector {
    /// Share the existing Arti runtime owner with an independent typed
    /// harw control channel. Session and command dials remain isolated.
    #[must_use]
    pub fn onion_client_owner(&self) -> Arc<OnionClient> {
        self.client.clone()
    }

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
            channels: crate::channel_manager::ChannelManager::reserving_session(),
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
        if !self
            .node
            .verifier
            .sealed_peer_verifier()
            .is_some_and(|pins| pins.matches_pin(target.node(), target.public_key()))
        {
            return Err(ConnectFailure::new(
                ConnectStage::Trust,
                ConnectFailureKind::PinMismatch,
            ));
        }
        connect_agent_tools(
            target,
            &self.node.local,
            &self.client,
            self.budgets,
            cancellation,
        )
        .await
    }

    /// Public-key digest of the local identity used to authenticate this connector.
    pub fn caller_key_digest(&self) -> harw_types::ContentDigest {
        harw_types::ContentDigest::of(&self.node.local.identity.public_key)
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
                let network = self.network_generation();
                let locator = profile.onion().ok_or_else(missing_route)?;
                let connection = self
                    .connect_profile_onion(
                        profile,
                        OnionPurpose::Session,
                        LocatorGeneration::FIRST,
                        options,
                        cancellation,
                    )
                    .await?;
                Ok(self.with_domain_route(connection, locator, network))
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
        self.connect_files_lane(profile, 0, options, cancellation)
            .await
    }

    /// Opens a pinned Files connection on the circuit group of one lane. Lanes
    /// only separate circuits: each connection is authenticated and negotiated
    /// on its own, and a refused lane says nothing about the others.
    ///
    /// # Errors
    /// An unknown lane, or any failure of [`Self::connect_files`].
    pub async fn connect_files_lane(
        &self,
        profile: &ConnectionProfile,
        lane: u8,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        self.connect_profile_onion(
            profile,
            OnionPurpose::Files(lane),
            LocatorGeneration::FIRST,
            options,
            cancellation,
        )
        .await
    }

    /// One-shot independent DoD read/triage channel over the exact Onion pin.
    pub async fn connect_dod(
        &self,
        profile: &ConnectionProfile,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        self.connect_profile_onion(
            profile,
            OnionPurpose::Dod,
            LocatorGeneration::FIRST,
            options,
            cancellation,
        )
        .await
    }

    /// Open a separately authorized human decision visit. The DoD snapshot
    /// connection can never submit the answer on behalf of this visit.
    pub async fn connect_dod_action(
        &self,
        profile: &ConnectionProfile,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        self.connect_profile_onion(
            profile,
            OnionPurpose::Domain(ClientChannel::DodAction),
            LocatorGeneration::FIRST,
            options,
            cancellation,
        )
        .await
    }

    /// Connect to the exact pinned Client Onion on its presentation lane.
    pub async fn connect_assistant_presentation(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPresentationConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_presentation::connect_options(),
            cancellation,
        )
        .await
    }

    /// Connect to the exact pinned Client Onion on its independent history lane.
    pub async fn connect_assistant_history(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryConnection, ConnectFailure> {
        self.connect_assistant(profile, assistant_history::connect_options(), cancellation)
            .await
            .map(AssistantHistoryConnection::new)
    }

    /// Explicitly require the history and submit grant on a selected Client
    /// Onion. Read-only negotiation is refused for this opener.
    pub async fn connect_assistant_conversation(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantConversationConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_conversation::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantHistoryConnection::new)
        .map(AssistantConversationConnection::new)
    }

    /// Connect to the exact pinned Client Onion for a read-only submit receipt.
    pub async fn connect_assistant_submit_status(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitStatusConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_submit_receipt::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantSubmitStatusConnection::new)
    }

    /// Open a dedicated preview and confirmation visit on this exact Client Onion.
    pub async fn connect_assistant_cycle_start(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantCycleStartConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_cycle_start::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantCycleStartConnection::new)
    }

    /// Connect to the exact pinned Client Onion for a read-only activity visit.
    pub async fn connect_assistant_activity(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantActivityConnection, ConnectFailure> {
        self.connect_assistant(profile, assistant_activity::connect_options(), cancellation)
            .await
            .map(AssistantActivityConnection::new)
    }

    /// Connect to the exact pinned Client Onion for a read-only WorkDriver status visit.
    pub async fn connect_assistant_work_driver(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantWorkDriverConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_activity::work_driver_options(),
            cancellation,
        )
        .await
        .map(AssistantWorkDriverConnection::new)
    }

    /// Open an independently negotiated endpoint diagnostics visit.
    pub async fn connect_endpoint(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::EndpointConnection, ConnectFailure> {
        self.connect_assistant(profile, crate::endpoint::connect_options(), cancellation)
            .await
            .map(crate::EndpointConnection::new)
    }

    /// Open one observation-only request for an explicitly granted creator session.
    pub async fn connect_session_context(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::SessionContextConnection, ConnectFailure> {
        self.connect_assistant(profile, crate::endpoint::context_options(), cancellation)
            .await
            .map(crate::SessionContextConnection::new)
    }

    /// Open a dedicated visit for exactly one lifecycle request.
    pub async fn connect_assistant_lifecycle(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLifecycleConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_lifecycle::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantLifecycleConnection::new)
    }

    /// Open a dedicated visit for exactly one settings request.
    pub async fn connect_assistant_settings(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSettingsConnection, ConnectFailure> {
        self.connect_assistant(profile, assistant_settings::connect_options(), cancellation)
            .await
            .map(AssistantSettingsConnection::new)
    }

    /// Open a dedicated OBSERVE-only visit for the selected inbox.
    pub async fn connect_assistant_inbox(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantInboxConnection, ConnectFailure> {
        self.connect_assistant(profile, assistant_inbox::connect_options(), cancellation)
            .await
            .map(AssistantInboxConnection::new)
    }

    /// Open a dedicated OBSERVE-only visit for the selected device’s permissions.
    pub async fn connect_assistant_permissions(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPermissionsConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_permissions::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantPermissionsConnection::new)
    }

    /// Open a dedicated OBSERVE-only visit for the selected device’s setup.
    pub async fn connect_assistant_setup(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSetupConnection, ConnectFailure> {
        self.connect_assistant(profile, assistant_setup::connect_options(), cancellation)
            .await
            .map(AssistantSetupConnection::new)
    }

    /// Open a dedicated visit for the selected personal notebook.
    pub async fn connect_assistant_workbench(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantWorkbenchConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_workbench::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantWorkbenchConnection::new)
    }

    /// Open a dedicated visit for the selected personal learning operation.
    pub async fn connect_assistant_learning(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLearningConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            AssistantLearningConnection::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantLearningConnection::new)
    }

    /// Open a dedicated visit for the selected personal memory operation.
    pub async fn connect_assistant_memory(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantMemoryConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            AssistantMemoryConnection::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantMemoryConnection::new)
    }

    /// Open a dedicated visit for the selected personal planning operation.
    pub async fn connect_assistant_planning(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPlanningConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            AssistantPlanningConnection::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantPlanningConnection::new)
    }

    /// Open a dedicated visit for the selected personal outreach operation.
    pub async fn connect_assistant_outreach(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantOutreachConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            AssistantOutreachConnection::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantOutreachConnection::new)
    }

    /// Open a dedicated visit for the selected personal scheduling operation.
    pub async fn connect_assistant_scheduling(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSchedulingConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            AssistantSchedulingConnection::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantSchedulingConnection::new)
    }

    assistant_connect!(
        connect_assistant_persona_editor,
        AssistantPersonaEditorConnection
    );
    assistant_connect!(
        connect_assistant_learning_control,
        AssistantLearningControlConnection
    );
    assistant_connect!(
        connect_assistant_chat_settings,
        AssistantChatSettingsConnection
    );
    assistant_connect!(connect_assistant_threads, AssistantThreadsConnection);
    assistant_connect!(connect_assistant_intents, AssistantIntentsConnection);
    assistant_connect!(
        connect_assistant_capabilities,
        AssistantCapabilitiesConnection
    );
    assistant_connect!(
        connect_assistant_provisioning,
        AssistantProvisioningConnection
    );
    assistant_connect!(connect_assistant_notices, AssistantNoticesConnection);
    assistant_connect!(connect_assistant_approvals, AssistantApprovalsConnection);
    assistant_connect!(connect_assistant_work_list, AssistantWorkListConnection);
    assistant_connect!(
        connect_assistant_work_control,
        AssistantWorkControlConnection
    );
    assistant_connect!(connect_assistant_watches, AssistantWatchesConnection);
    assistant_connect!(connect_assistant_contact, AssistantContactConnection);
    assistant_connect!(connect_assistant_policy, AssistantPolicyConnection);
    assistant_connect!(connect_assistant_devices, AssistantDevicesConnection);
    assistant_connect!(connect_assistant_notebook2, AssistantNotebook2Connection);
    assistant_connect!(connect_assistant_automation, AssistantAutomationConnection);
    assistant_connect!(connect_assistant_topics, AssistantTopicsConnection);
    assistant_connect!(
        connect_assistant_result_decision,
        AssistantResultDecisionConnection
    );
    assistant_connect!(
        connect_assistant_cooperation,
        AssistantCooperationConnection
    );
    assistant_connect!(connect_assistant_defense, AssistantDefenseConnection);
    assistant_connect!(
        connect_assistant_session_control,
        AssistantSessionControlConnection
    );
    assistant_connect!(connect_assistant_project, AssistantProjectConnection);
    assistant_connect!(
        connect_assistant_conversation_v2,
        AssistantConversationV2Connection
    );

    assistant_connect!(connect_assistant_live, AssistantLiveConnection);
    assistant_connect!(connect_assistant_attachments, AssistantAttachmentConnection);

    /// Open a dedicated OBSERVE-only visit for one selected Persona revision.
    pub async fn connect_assistant_persona_revision(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPersonaRevisionConnection, ConnectFailure> {
        self.connect_assistant(
            profile,
            assistant_persona_revision::connect_options(),
            cancellation,
        )
        .await
        .map(AssistantPersonaRevisionConnection::new)
    }

    async fn connect_assistant(
        &self,
        profile: &ConnectionProfile,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPresentationConnection, ConnectFailure> {
        let peer = self.node.profile_peer(profile)?;
        let node = peer.node.clone();
        let fingerprint = peer.fingerprint.ok_or_else(missing_route)?;
        let locator = profile.onion().ok_or_else(missing_route)?;
        let connection = self
            .connect_onion(
                locator,
                peer,
                if crate::endpoint::endpoint_features(&options.features) {
                    OnionPurpose::Domain(ClientChannel::Endpoint)
                } else {
                    OnionPurpose::Assistant
                },
                LocatorGeneration::FIRST,
                options,
                cancellation,
            )
            .await?;
        let source = AssistantReceiptSource::pinned(&self.node.local.identity, locator);
        Ok(AssistantPresentationConnection::new(
            connection,
            node,
            fingerprint,
            source,
        ))
    }

    /// Use the same acquisition owner for isolated domain channels. The
    /// caller parameters must describe the exact trusted scope of its port.
    pub async fn acquire_channel(
        &self,
        profile: &ConnectionProfile,
        channel: ClientChannel,
        scope: crate::channel_manager::ClientChannelScope<'_>,
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Arc<RemoteConnection>, ConnectFailure> {
        use crate::channel_manager::ChannelKey;
        if crate::conn::wake::requested(&options) {
            return Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        let purpose = match channel {
            ClientChannel::Files => OnionPurpose::Files(0),
            ClientChannel::Dod => OnionPurpose::Dod,
            ClientChannel::Session => OnionPurpose::Session,
            domain if domain.domain_route().is_some() => OnionPurpose::Domain(domain),
            _ => {
                return Err(ConnectFailure::new(
                    ConnectStage::Configuration,
                    ConnectFailureKind::UnsupportedRoute,
                ));
            }
        };
        let peer = self.node.profile_peer(profile)?;
        let local =
            node_key_fingerprint(&self.node.local.identity.public_key).ok_or_else(|| {
                ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::Configuration)
            })?;
        let key = ChannelKey::client(
            local,
            peer.node.clone(),
            peer.fingerprint.ok_or_else(missing_route)?,
            profile.onion().ok_or_else(missing_route)?.clone(),
            channel,
            scope,
            &options,
        )?;
        let locator_generation = scope.locator_generation;
        let connector = self.clone();
        let profile = profile.clone();
        self.channels
            .acquire(key, deadline, cancellation, move |cancel| {
                let connector = connector.clone();
                let profile = profile.clone();
                let options = options.clone();
                async move {
                    connector
                        .connect_profile_onion(
                            &profile,
                            purpose,
                            locator_generation,
                            options,
                            &cancel,
                        )
                        .await
                }
            })
            .await
    }

    #[must_use]
    pub fn network_generation(&self) -> std::num::NonZeroU64 {
        self.channels.network_generation()
    }

    pub fn advance_network(&self, generation: std::num::NonZeroU64) -> Result<(), ConnectFailure> {
        self.channels.advance_network(generation)
    }

    /// Connects the pinned client-plane operator command port without opening a session.
    #[cfg(feature = "operator-command")]
    pub async fn connect_operator_command(
        &self,
        profile: &ConnectionProfile,
        cancellation: &ConnectCancellation,
    ) -> Result<OperatorCommandConnection, ConnectFailure> {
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
                .dial_operator_command_retaining_client(locator, bootstrap, dial),
        );
        let stream = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            result = attempt => result.map_err(onion_failure)?,
        };
        let transport = ClientOptions {
            handshake_timeout: node_handshake,
            ..ClientOptions::default()
        };
        operator_command_over(
            stream,
            &self.node.local,
            self.node.verifier.as_ref(),
            peer,
            &transport,
            cancellation,
        )
        .await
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
        let network = self.network_generation();
        let connection = self
            .connect_onion(
                locator,
                peer,
                OnionPurpose::Session,
                LocatorGeneration::FIRST,
                options,
                cancellation,
            )
            .await?;
        Ok(self.with_domain_route(connection, locator, network))
    }

    async fn connect_profile_onion(
        &self,
        profile: &ConnectionProfile,
        purpose: OnionPurpose,
        locator_generation: LocatorGeneration,
        options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        check_cancelled(cancellation, ConnectStage::Configuration)?;
        let locator = profile.onion().ok_or_else(missing_route)?;
        let peer = self.node.profile_peer(profile)?;
        self.connect_onion(
            locator,
            peer,
            purpose,
            locator_generation,
            options,
            cancellation,
        )
        .await
    }

    async fn connect_onion(
        &self,
        locator: &OnionLocator,
        peer: SelectedPeer<'_>,
        purpose: OnionPurpose,
        locator_generation: LocatorGeneration,
        mut options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        if crate::conn::wake::requested(&options)
            || matches!(purpose, OnionPurpose::Session)
                && locator_generation != LocatorGeneration::FIRST
        {
            return Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        let OnionConnectBudgets {
            bootstrap, dial, ..
        } = self.budgets;
        // The Tor layer opens the dial budget after bootstrap.
        checked_deadline(checked_deadline(Instant::now(), bootstrap)?, dial)?;
        // A shared connector is awaited inside callers' futures. Keep the
        // generated layout of the Arti dial future behind a pointer here.
        let domain = match purpose {
            OnionPurpose::Domain(channel) => Some(domain_isolation(channel)?),
            _ => None,
        };
        let dial_stream: Pin<Box<dyn Future<Output = Result<OnionDial, OnionError>> + Send + '_>> =
            Box::pin(async {
                match purpose {
                    OnionPurpose::Session => self
                        .client
                        .dial_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Session),
                    OnionPurpose::Dod => self
                        .client
                        .dial_dod_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Dod),
                    OnionPurpose::Files(lane) => self
                        .client
                        .dial_files_lane_retaining_client(locator, lane, bootstrap, dial)
                        .await
                        .map(OnionDial::Files),
                    OnionPurpose::Assistant => self
                        .client
                        .dial_assistant_retaining_client(locator, bootstrap, dial)
                        .await
                        .map(OnionDial::Assistant),
                    OnionPurpose::Domain(channel) => self
                        .client
                        .dial_sealed_retaining_client(
                            locator,
                            domain.ok_or(OnionError::Config("missing domain scope".into()))?,
                            bootstrap,
                            dial,
                        )
                        .await
                        .map(|stream| OnionDial::Domain(channel, stream)),
                }
            });
        let dialed = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled(ConnectStage::Dial)),
            result = dial_stream => result.map_err(onion_failure)?,
        };
        let (io, channel) = match dialed {
            OnionDial::Session(io) => (io, ClientChannel::Session),
            OnionDial::Files(io) => (io.into_io(), ClientChannel::Files),
            OnionDial::Dod(io) => (io.into_io(), ClientChannel::Dod),
            OnionDial::Assistant(io) => (io.into_io(), ClientChannel::Assistant),
            OnionDial::Domain(channel, io) => (io.into_io(), channel),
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
        finish(
            client,
            peer,
            channel,
            locator_generation,
            &options,
            deadline,
            cancellation,
            None,
        )
        .await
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
    finish_terminal(client, peer, None, cancellation).await
}

#[cfg(feature = "terminal")]
async fn finish_terminal(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    publication: Option<LocatorGeneration>,
    cancellation: &ConnectCancellation,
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
            upgrade::client_request_for("localhost", TERMINAL_WS_PATH, TERMINAL_WS_OFFER).map_err(
                |_| ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol),
            )?;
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
        let version = selected_terminal_version(selected).ok_or_else(|| {
            ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
        })?;
        upgrade::verify_client_response_for(&upgraded.response, &key, version.subprotocol())
            .map_err(|_| {
                ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
            })?;
        if publication.is_some_and(|generation| {
            !crate::conn::matches_publication(upgraded.response.headers(), generation)
        }) {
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

/// The host must select exactly one of the offered versions.
#[cfg(feature = "terminal")]
fn selected_terminal_version(selected: Option<&str>) -> Option<TerminalVersion> {
    [
        TerminalVersion::V3,
        TerminalVersion::V2,
        TerminalVersion::V1,
    ]
    .into_iter()
    .find(|version| selected == Some(version.subprotocol()))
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
        return Err(ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::PinMismatch,
        ));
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
    finish_operator_command(client, peer, None, cancellation).await
}

#[cfg(feature = "operator-command")]
async fn finish_operator_command(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    publication: Option<LocatorGeneration>,
    cancellation: &ConnectCancellation,
) -> Result<OperatorCommandConnection, ConnectFailure> {
    if !verified_node_key(&client, peer.node).is_some_and(|key| Some(key) == peer.fingerprint) {
        return Err(ConnectFailure::new(
            ConnectStage::NodeHandshake,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(30))?;
    let upgraded = during(ConnectStage::Upgrade, deadline, cancellation, async {
        let (request, key) =
            upgrade::client_request_for("localhost", command_wire::PATH, command_wire::SUBPROTOCOL)
                .map_err(|_| {
                    ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
                })?;
        let upgraded = client
            .upgrade(request.map(|_| harw_node_transport::empty_body()))
            .await
            .map_err(|error| match error {
                UpgradeError::NotSwitched(404) => {
                    ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Unavailable)
                }
                error => upgrade_failure(NodeUpgradeError::Transport(error)),
            })?;
        upgrade::verify_client_response_for(&upgraded.response, &key, command_wire::SUBPROTOCOL)
            .map_err(|_| {
                ConnectFailure::new(ConnectStage::Upgrade, ConnectFailureKind::Protocol)
            })?;
        if publication.is_some_and(|generation| {
            !crate::conn::matches_publication(upgraded.response.headers(), generation)
        }) {
            return Err(ConnectFailure::new(
                ConnectStage::Upgrade,
                ConnectFailureKind::PinMismatch,
            ));
        }
        Ok::<_, ConnectFailure>(upgraded)
    })
    .await??;
    let limits = WsLimits {
        max_message_bytes: command_wire::MAX_CONTROL_BYTES,
        max_frame_bytes: command_wire::MAX_CONTROL_BYTES,
        ..WsLimits::default()
    }
    .tungstenite_config()
    .read_buffer_size(command_wire::MAX_CONTROL_BYTES)
    .write_buffer_size(0)
    .max_write_buffer_size(command_wire::MAX_CONTROL_BYTES + 1024);
    let socket = WebSocketStream::from_raw_socket(upgraded.io, Role::Client, Some(limits)).await;
    let deadline = checked_deadline(Instant::now(), Duration::from_secs(20))?;
    during(
        ConnectStage::OperatorCommandHello,
        deadline,
        cancellation,
        OperatorCommandConnection::negotiate(socket, upgraded.peer.node_id),
    )
    .await?
    .map_err(|error| {
        let kind = match error {
            CommandError::Refused(command_wire::Refusal::Denied) => {
                ConnectFailureKind::AuthorityDenied
            }
            CommandError::Refused(
                command_wire::Refusal::Busy | command_wire::Refusal::Unavailable,
            )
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
    /// The local Files circuit lane. It is never sent to the peer.
    Files(u8),
    Dod,
    Assistant,
    Domain(ClientChannel),
}

#[cfg(feature = "onion")]
enum OnionDial {
    Session(OnionStream),
    Files(DialedOnionStream),
    Dod(DialedDodOnionStream),
    Assistant(DialedAssistantOnionStream),
    Domain(ClientChannel, harw_onion::DialedIsolatedOnionStream),
}

/// A selected isolated stream from the caller's ordinary or protected Onion runtime.
#[cfg(feature = "onion-files")]
pub enum IsolatedOnionChannel {
    Files(DialedOnionStream),
    Dod(DialedDodOnionStream),
    Domain(ClientChannel, harw_onion::DialedIsolatedOnionStream),
}

/// Return the local circuit group for an authenticated Client domain.
/// A sealed dial must prove that same group and the enrolled locator.
#[cfg(feature = "onion-files")]
pub fn domain_isolation(
    channel: ClientChannel,
) -> Result<harw_onion::IsolationScope, ConnectFailure> {
    let (_, protocol) = match channel {
        ClientChannel::Endpoint => channel.session_wire_route(),
        _ => channel.domain_route(),
    }
    .ok_or_else(missing_route)?;
    harw_onion::IsolationScope::from_label(protocol.as_bytes()).map_err(onion_failure)
}

/// Exact peer and publication supplied by trusted enrollment.
#[cfg(feature = "onion-files")]
pub struct PinnedOnionPublication<'a> {
    pub locator: &'a OnionLocator,
    pub locator_generation: LocatorGeneration,
    pub node: &'a NodeId,
    pub key_fingerprint: [u8; 32],
}

/// Authenticate an already selected stream using the same typed classification,
/// upgrade proof, and hello as the managed Onion connector.
#[cfg(feature = "onion-files")]
pub async fn connect_onion_channel_over(
    stream: IsolatedOnionChannel,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<RemoteConnection, ConnectFailure> {
    // The sealed dial is pinned but carries no proof that a managed visit
    // owns the publication lease or that its circuit was created for wake.
    if crate::conn::wake::requested(&options) {
        return Err(ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::UnsupportedRoute,
        ));
    }
    let (stream, dialed, channel) = match stream {
        IsolatedOnionChannel::Files(io) => {
            let locator = io.locator().clone();
            (io.into_io(), locator, ClientChannel::Files)
        }
        IsolatedOnionChannel::Dod(io) => {
            let locator = io.locator().clone();
            (io.into_io(), locator, ClientChannel::Dod)
        }
        IsolatedOnionChannel::Domain(channel, io) => {
            if io.scope() != domain_isolation(channel)? {
                return Err(ConnectFailure::new(
                    ConnectStage::Trust,
                    ConnectFailureKind::PinMismatch,
                ));
            }
            let locator = io.locator().clone();
            (io.into_io(), locator, channel)
        }
    };
    connect_isolated_channel(
        stream,
        &dialed,
        channel,
        target,
        local,
        verifier,
        options,
        transport,
        cancellation,
        lifetime,
    )
    .await
}

/// Authenticate a sealed Assistant dial from the platform's selected Arti
/// owner. The supplied publication is the exact reviewed Client Onion target.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_presentation_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantPresentationConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_presentation::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
}

/// Authenticate an already-dialed sealed Client Onion Assistant stream and
/// negotiate only the selected history capability.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_history_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantHistoryConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_history::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantHistoryConnection::new)
}

/// Authenticate a sealed dial from the selected platform owner and require
/// the exact Assistant history and submit negotiation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_conversation_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantConversationConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_conversation::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantHistoryConnection::new)
    .map(AssistantConversationConnection::new)
}

/// Authenticate a platform's sealed Assistant stream for an OBSERVE-only
/// submit status lookup on its exact pinned Client publication.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_submit_status_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantSubmitStatusConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_submit_receipt::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantSubmitStatusConnection::new)
}

/// Authenticate one sealed Assistant stream for an explicit cycle preview and start.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_cycle_start_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantCycleStartConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_cycle_start::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantCycleStartConnection::new)
}

/// Authenticate a platform's sealed stream for an OBSERVE-only activity visit.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_activity_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantActivityConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_activity::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantActivityConnection::new)
}

/// Authenticate a platform's sealed stream for an OBSERVE-only WorkDriver status visit.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_work_driver_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantWorkDriverConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_activity::work_driver_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantWorkDriverConnection::new)
}

/// Authenticate a platform's sealed stream for endpoint diagnostics only.
#[cfg(feature = "onion-files")]
pub async fn connect_endpoint_over(
    stream: harw_onion::DialedIsolatedOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<crate::EndpointConnection, ConnectFailure> {
    let node = target.node.clone();
    let fingerprint = target.key_fingerprint;
    let source = AssistantReceiptSource::pinned(&local.identity, target.locator);
    let channel = connect_onion_channel_over(
        IsolatedOnionChannel::Domain(ClientChannel::Endpoint, stream),
        target,
        local,
        verifier,
        crate::endpoint::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await?;
    Ok(crate::EndpointConnection::new(
        AssistantPresentationConnection::new(channel, node, fingerprint, source),
    ))
}

/// Authenticate a platform's sealed stream for one lifecycle request.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_lifecycle_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantLifecycleConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_lifecycle::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantLifecycleConnection::new)
}

/// Authenticate a platform's sealed stream for one settings request.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_settings_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantSettingsConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_settings::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantSettingsConnection::new)
}

/// Authenticate a platform's sealed stream for one inbox request.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_inbox_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantInboxConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_inbox::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantInboxConnection::new)
}

/// Authenticate a platform's sealed stream for one device permissions read.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_permissions_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantPermissionsConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_permissions::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantPermissionsConnection::new)
}

/// Authenticate a platform's sealed stream for one device setup read.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_setup_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantSetupConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_setup::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantSetupConnection::new)
}

/// Authenticate a platform's sealed stream for one personal notebook operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_workbench_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantWorkbenchConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_workbench::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantWorkbenchConnection::new)
}

/// Authenticate a platform's sealed stream for one personal learning operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_learning_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantLearningConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        AssistantLearningConnection::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantLearningConnection::new)
}

/// Authenticate a platform's sealed stream for one personal memory operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_memory_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantMemoryConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        AssistantMemoryConnection::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantMemoryConnection::new)
}

/// Authenticate a platform's sealed stream for one personal planning operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_planning_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantPlanningConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        AssistantPlanningConnection::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantPlanningConnection::new)
}

/// Authenticate a platform's sealed stream for one personal outreach operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_outreach_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantOutreachConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        AssistantOutreachConnection::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantOutreachConnection::new)
}

/// Authenticate a platform's sealed stream for one personal scheduling operation.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_scheduling_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantSchedulingConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        AssistantSchedulingConnection::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantSchedulingConnection::new)
}

macro_rules! assistant_connect_over {
    ($function:ident, $connection:ident) => {
        #[doc = concat!("Authenticate a platform's sealed stream as [`crate::", stringify!($connection), "`].")]
        #[cfg(feature = "onion-files")]
        pub async fn $function(
            stream: DialedAssistantOnionStream,
            target: PinnedOnionPublication<'_>,
            local: &LocalNode,
            verifier: &dyn NodeVerifier,
            transport: &ClientOptions,
            cancellation: &ConnectCancellation,
            lifetime: crate::ChannelLiveness,
        ) -> Result<crate::$connection, ConnectFailure> {
            connect_assistant_over(
                stream,
                target,
                local,
                verifier,
                crate::$connection::connect_options(),
                transport,
                cancellation,
                lifetime,
            )
            .await
            .map(crate::$connection::new)
        }
    };
}

assistant_connect_over!(
    connect_assistant_persona_editor_over,
    AssistantPersonaEditorConnection
);
assistant_connect_over!(
    connect_assistant_learning_control_over,
    AssistantLearningControlConnection
);
assistant_connect_over!(
    connect_assistant_chat_settings_over,
    AssistantChatSettingsConnection
);
assistant_connect_over!(connect_assistant_threads_over, AssistantThreadsConnection);
assistant_connect_over!(connect_assistant_intents_over, AssistantIntentsConnection);
assistant_connect_over!(
    connect_assistant_capabilities_over,
    AssistantCapabilitiesConnection
);
assistant_connect_over!(
    connect_assistant_provisioning_over,
    AssistantProvisioningConnection
);
assistant_connect_over!(connect_assistant_notices_over, AssistantNoticesConnection);
assistant_connect_over!(
    connect_assistant_approvals_over,
    AssistantApprovalsConnection
);
assistant_connect_over!(
    connect_assistant_work_list_over,
    AssistantWorkListConnection
);
assistant_connect_over!(
    connect_assistant_work_control_over,
    AssistantWorkControlConnection
);
assistant_connect_over!(connect_assistant_watches_over, AssistantWatchesConnection);
assistant_connect_over!(connect_assistant_contact_over, AssistantContactConnection);
assistant_connect_over!(connect_assistant_policy_over, AssistantPolicyConnection);
assistant_connect_over!(connect_assistant_devices_over, AssistantDevicesConnection);
assistant_connect_over!(
    connect_assistant_notebook2_over,
    AssistantNotebook2Connection
);
assistant_connect_over!(
    connect_assistant_automation_over,
    AssistantAutomationConnection
);
assistant_connect_over!(connect_assistant_topics_over, AssistantTopicsConnection);
assistant_connect_over!(
    connect_assistant_result_decision_over,
    AssistantResultDecisionConnection
);
assistant_connect_over!(
    connect_assistant_cooperation_over,
    AssistantCooperationConnection
);
assistant_connect_over!(connect_assistant_defense_over, AssistantDefenseConnection);
assistant_connect_over!(
    connect_assistant_session_control_over,
    AssistantSessionControlConnection
);
assistant_connect_over!(connect_assistant_project_over, AssistantProjectConnection);
assistant_connect_over!(
    connect_assistant_conversation_v2_over,
    AssistantConversationV2Connection
);

assistant_connect_over!(connect_assistant_live_over, AssistantLiveConnection);
assistant_connect_over!(
    connect_assistant_attachments_over,
    AssistantAttachmentConnection
);

/// Authenticate a platform's sealed stream for one Persona revision read.
#[cfg(feature = "onion-files")]
pub async fn connect_assistant_persona_revision_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantPersonaRevisionConnection, ConnectFailure> {
    connect_assistant_over(
        stream,
        target,
        local,
        verifier,
        assistant_persona_revision::connect_options(),
        transport,
        cancellation,
        lifetime,
    )
    .await
    .map(AssistantPersonaRevisionConnection::new)
}

#[cfg(feature = "onion-files")]
#[allow(clippy::too_many_arguments)]
async fn connect_assistant_over(
    stream: DialedAssistantOnionStream,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<AssistantPresentationConnection, ConnectFailure> {
    let node = target.node.clone();
    let fingerprint = target.key_fingerprint;
    let locator = stream.locator().clone();
    let connection = connect_isolated_channel(
        stream.into_io(),
        &locator,
        ClientChannel::Assistant,
        target,
        local,
        verifier,
        options,
        transport,
        cancellation,
        lifetime,
    )
    .await?;
    let source = AssistantReceiptSource::pinned(&local.identity, &locator);
    Ok(AssistantPresentationConnection::new(
        connection,
        node,
        fingerprint,
        source,
    ))
}

#[cfg(feature = "onion-files")]
#[allow(clippy::too_many_arguments)]
async fn connect_isolated_channel(
    stream: harw_onion::OnionStream,
    dialed: &OnionLocator,
    channel: ClientChannel,
    target: PinnedOnionPublication<'_>,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
    transport: &ClientOptions,
    cancellation: &ConnectCancellation,
    lifetime: crate::ChannelLiveness,
) -> Result<RemoteConnection, ConnectFailure> {
    if dialed != target.locator {
        return Err(ConnectFailure::new(
            ConnectStage::Trust,
            ConnectFailureKind::PinMismatch,
        ));
    }
    let deadline = checked_deadline(Instant::now(), options.limits.hello_timeout)?;
    let peer = SelectedPeer {
        node: target.node,
        fingerprint: Some(target.key_fingerprint),
    };
    let attempt = async {
        let client = during(
            ConnectStage::NodeHandshake,
            deadline,
            cancellation,
            NodeTransportClient::connect_over(stream, local, target.node, verifier, transport),
        )
        .await?
        .map_err(node_failure)?;
        finish(
            client,
            peer,
            channel,
            target.locator_generation,
            &options,
            deadline,
            cancellation,
            Some(lifetime.clone()),
        )
        .await
    };
    tokio::select! {
        biased;
        () = lifetime.retired() => Err(cancelled(ConnectStage::Dial)),
        result = attempt => result,
    }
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
    if crate::conn::wake::requested(&options) {
        return Err(ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::UnsupportedRoute,
        ));
    }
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
    finish(
        client,
        peer,
        ClientChannel::Session,
        LocatorGeneration::FIRST,
        &options,
        deadline,
        cancellation,
        None,
    )
    .await
}

async fn finish(
    client: NodeTransportClient,
    peer: SelectedPeer<'_>,
    channel: ClientChannel,
    locator_generation: LocatorGeneration,
    options: &ConnectOptions,
    deadline: Instant,
    cancellation: &ConnectCancellation,
    lifetime: Option<crate::ChannelLiveness>,
) -> Result<RemoteConnection, ConnectFailure> {
    let mut bounded;
    let wake = crate::conn::wake::requested(options);
    let bounds = if wake {
        if !cfg!(feature = "onion-files")
            || peer.fingerprint.is_none()
            || lifetime.is_none()
            || !channel.dod_wake_hello(
                harw_protocol::session_wire::SESSION_WIRE_MINOR,
                options.requested_caps,
                &options.features,
            )
        {
            return Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        Some((harw_protocol::dod::MAX_WAKE_MESSAGE_BYTES, 1))
    } else if let Some(bounds) = channel.domain_limits() {
        if !options.requested_caps.is_some_and(|caps| {
            channel.domain_hello(
                harw_protocol::session_wire::SESSION_WIRE_MINOR,
                caps,
                &options.features,
            )
        }) {
            return Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        Some(bounds)
    } else {
        None
    };
    let options = if let Some((bytes, items)) = bounds {
        bounded = options.clone();
        bounded.limits.max_message_bytes = bytes.min(options.limits.max_message_bytes);
        bounded.limits.max_frame_bytes = bytes.min(options.limits.max_frame_bytes);
        bounded.limits.max_in_flight = items.min(options.limits.max_in_flight);
        bounded.limits.response_buffer = (items + 1).min(options.limits.response_buffer);
        &bounded
    } else if channel == ClientChannel::Files {
        // Only here: channel keys were made from the caller's own options.
        bounded = options.clone();
        crate::conn::settle_files_offer(&mut bounded, channel);
        &bounded
    } else {
        options
    };
    // Bind profile connects to the exact key that verified the handshake.
    // The preflight snapshot alone is insufficient for a dynamic verifier.
    let authenticated_key = verified_node_key(&client, peer.node);
    if (peer.fingerprint.is_some() || channel != ClientChannel::Session)
        && !authenticated_key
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
        open_node_socket_for(client, options, channel, locator_generation),
    )
    .await?
    .map_err(upgrade_failure)?;
    let mut connection = during(
        ConnectStage::SessionHello,
        deadline,
        cancellation,
        crate::conn::start_with_liveness(
            ws,
            options,
            Some(node),
            channel == ClientChannel::Files,
            lifetime,
        ),
    )
    .await?
    .map_err(hello_failure)?;
    #[cfg(feature = "onion-files")]
    {
        connection.authenticated_key = authenticated_key;
    }
    #[cfg(feature = "onion-files")]
    if wake {
        // Inspect the unfiltered acknowledgement before publishing this
        // connection. A legacy read or a mixed grant is never a fallback.
        if !connection.wake_negotiated() {
            connection.abort_transport();
            return Err(ConnectFailure::new(
                ConnectStage::SessionHello,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        connection.isolated_domain = Some(channel);
        return Ok(connection);
    }
    if channel.domain_route().is_some() {
        connection.isolated_domain = Some(channel);
    }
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
    #[cfg(feature = "onion-files")]
    if channel.domain_route().is_some()
        && !connection.exact_hello_ack().is_some_and(|ack| {
            Some(ack.granted) == options.requested_caps
                && channel.domain_hello(ack.wire_minor, ack.granted, &ack.features)
                && ack
                    .features
                    .iter()
                    .all(|feature| options.features.contains(feature))
        })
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
            features::DOD_HISTORY_V1,
            features::DOD_FEED_V1,
            features::DOD_INBOX_V1,
            features::DOD_ANSWER_V1,
            features::DOD_ANSWER_RECEIPT_V1,
            features::DOD_INBOX_PAGES_V1,
            features::DOD_ASSIGNED_V1,
            features::DOD_ASSIGNED_DETAIL_V1,
            features::DOD_OVERVIEW_V1,
        ];
        let overview = ack
            .features
            .iter()
            .any(|feature| feature == features::DOD_OVERVIEW_V1);
        let requested_overview = options
            .features
            .iter()
            .any(|f| f == features::DOD_OVERVIEW_V1);
        if ack.granted != caps
            || requested_overview != overview
            || (overview
                && (!channel.dod_overview_hello(
                    harw_protocol::session_wire::SESSION_WIRE_MINOR,
                    options.requested_caps,
                    &options.features,
                ) || !channel
                    .negotiated_domain_method(harw_protocol::methods::METHOD_DOD_OVERVIEW, ack)
                    || !ack
                        .features
                        .iter()
                        .all(|feature| options.features.contains(feature))))
            || ack
                .features
                .iter()
                .any(|feature| !allowed.contains(&feature.as_str()))
            || (!ack.features.is_empty() && !caps.observe)
        {
            connection.abort_transport();
            return Err(ConnectFailure::new(
                ConnectStage::SessionHello,
                ConnectFailureKind::UnsupportedRoute,
            ));
        }
        if overview {
            connection.isolated_domain = Some(channel);
        }
    }
    #[cfg(feature = "onion-files")]
    if matches!(channel, ClientChannel::Assistant | ClientChannel::Endpoint)
        && ((channel == ClientChannel::Endpoint)
            != crate::endpoint::endpoint_features(&options.features)
            || !assistant_presentation::negotiated_connection(&connection, options))
    {
        connection.abort_transport();
        return Err(ConnectFailure::new(
            ConnectStage::SessionHello,
            ConnectFailureKind::UnsupportedRoute,
        ));
    }
    Ok(connection)
}

async fn during<F: Future>(
    stage: ConnectStage,
    deadline: Instant,
    cancellation: &ConnectCancellation,
    work: F,
) -> Result<F::Output, ConnectFailure> {
    let started = Instant::now();
    let result = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled(stage)),
        result = tokio::time::timeout_at(deadline, work) => {
            result.map_err(|error| ConnectFailure::caused_by(stage, ConnectFailureKind::Timeout, error))
        }
    };
    // The nested future may return its own error: completed means this wait
    // returned, not that authentication or a feature is ready. No route or key.
    tracing::trace!(?stage, elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX), wait_completed = result.is_ok(), wait_failure = ?result.as_ref().err().map(ConnectFailure::kind), "authenticated connection phase wait");
    result
}

pub(crate) fn checked_deadline(
    start: Instant,
    timeout: Duration,
) -> Result<Instant, ConnectFailure> {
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

pub(crate) fn check_cancelled(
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

pub(crate) fn cancelled(stage: ConnectStage) -> ConnectFailure {
    ConnectFailure::new(stage, ConnectFailureKind::Cancelled)
}

pub(crate) fn node_failure(error: TransportError) -> ConnectFailure {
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
            ConnectFailureKind::Unavailable
        }
        TransportError::Signer(_) | TransportError::TlsConfig(_) | TransportError::Crypto(_) => {
            ConnectFailureKind::Configuration
        }
        TransportError::HandshakeTimeout => ConnectFailureKind::Timeout,
        TransportError::InsufficientTransport { .. } => ConnectFailureKind::InsufficientTransport,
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
        NodeUpgradeError::Wire(crate::RemoteError::SourceIdentity) => {
            ConnectFailureKind::PinMismatch
        }
        NodeUpgradeError::Transport(UpgradeError::NotSwitched(401 | 403)) => {
            ConnectFailureKind::AuthorityDenied
        }
        NodeUpgradeError::Transport(UpgradeError::NotSwitched(404)) => {
            ConnectFailureKind::UnsupportedRoute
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

pub(crate) fn onion_failure(error: OnionError) -> ConnectFailure {
    let stage = match error.stage() {
        OnionStage::Bootstrap => ConnectStage::TorBootstrap,
        OnionStage::Dial => ConnectStage::Dial,
        _ => ConnectStage::Configuration,
    };
    let kind = onion_failure_kind(error.failure_kind());
    ConnectFailure::caused_by(stage, kind, error)
}

fn onion_failure_kind(kind: OnionFailureKind) -> ConnectFailureKind {
    match kind {
        OnionFailureKind::AuthorityDenied => ConnectFailureKind::AuthorityDenied,
        OnionFailureKind::Protocol => ConnectFailureKind::Protocol,
        OnionFailureKind::Unavailable => ConnectFailureKind::Unavailable,
        OnionFailureKind::Timeout => ConnectFailureKind::Timeout,
        _ => ConnectFailureKind::Configuration,
    }
}

#[cfg(all(test, feature = "onion-files"))]
#[path = "connector/optional_publication_tests.rs"]
mod optional_publication_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unqualified_handshake_close_is_unavailable_without_an_authority_verdict() {
        let error = node_failure(HandshakeError::RejectedByPeer.into());
        assert_eq!(error.stage(), ConnectStage::NodeHandshake);
        assert_eq!(error.kind(), ConnectFailureKind::Unavailable);
        assert!(error.is_retryable());
    }

    #[test]
    fn a_connection_below_the_required_class_is_not_redialed() {
        use harw_node_transport::TransportClass;

        let error = node_failure(TransportError::InsufficientTransport {
            required: TransportClass::RecipientE2ee,
            observed: TransportClass::RemoteTls,
        });
        assert_eq!(error.stage(), ConnectStage::NodeHandshake);
        assert_eq!(error.kind(), ConnectFailureKind::InsufficientTransport);
        assert!(!error.is_retryable());
    }

    #[test]
    fn files_lanes_with_separate_visit_numbers_never_share_a_channel()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::channel_manager::{ChannelKey, ClientChannelScope};
        use std::num::NonZeroU64;

        let options = ConnectOptions::new("Harw Cloud Files");
        let key = |visit: u64| -> Result<ChannelKey, Box<dyn std::error::Error>> {
            Ok(ChannelKey::client(
                [1; 32],
                NodeId::try_from_str("peer")?,
                [2; 32],
                "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?,
                ClientChannel::Files,
                ClientChannelScope {
                    profile_revision: NonZeroU64::MIN,
                    locator_generation: LocatorGeneration::FIRST,
                    network_generation: NonZeroU64::MIN,
                    purpose: &visit.to_be_bytes(),
                },
                &options,
            )?)
        };
        assert_eq!(key(1)?, key(1)?);
        assert_ne!(key(1)?, key(2)?);
        Ok(())
    }

    #[cfg(feature = "terminal")]
    #[test]
    fn the_host_selects_exactly_one_offered_terminal_version() {
        for version in [
            TerminalVersion::V1,
            TerminalVersion::V2,
            TerminalVersion::V3,
        ] {
            assert_eq!(
                selected_terminal_version(Some(version.subprotocol())),
                Some(version)
            );
        }
        for other in [
            None,
            Some(""),
            Some("harw.terminal.v4"),
            Some(TERMINAL_WS_OFFER),
        ] {
            assert_eq!(selected_terminal_version(other), None);
        }
    }

    #[cfg(feature = "onion")]
    #[test]
    fn only_availability_and_timeout_verdicts_allow_another_onion_dial() {
        for (verdict, expected, retryable) in [
            (
                OnionFailureKind::Unavailable,
                ConnectFailureKind::Unavailable,
                true,
            ),
            (OnionFailureKind::Timeout, ConnectFailureKind::Timeout, true),
            (
                OnionFailureKind::AuthorityDenied,
                ConnectFailureKind::AuthorityDenied,
                false,
            ),
            (
                OnionFailureKind::Protocol,
                ConnectFailureKind::Protocol,
                false,
            ),
        ] {
            let failure = ConnectFailure::new(ConnectStage::Dial, onion_failure_kind(verdict));
            assert_eq!(failure.kind(), expected);
            assert_eq!(failure.is_retryable(), retryable);
        }
    }

    #[cfg(feature = "onion")]
    #[test]
    fn untyped_onion_failure_does_not_claim_retryability() {
        let error = onion_failure(OnionError::Connect("network timeout".into()));
        assert_eq!(error.stage(), ConnectStage::Dial);
        assert!(!error.is_retryable());
        let error = onion_failure(OnionError::BootstrapTimeout(Duration::from_secs(3)));
        assert_eq!(error.stage(), ConnectStage::TorBootstrap);
        assert_eq!(error.kind(), ConnectFailureKind::Timeout);
        assert!(error.is_retryable());
    }
}
