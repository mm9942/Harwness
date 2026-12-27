//! Network route selection and dialing (direct TCP or embedded Tor onion).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use harw_node_transport::{ClientOptions, LocalNode, NodeTransportClient};
use harw_session_remote::{
    ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage, RemoteConnection,
    RemoteError, RemotePort, connect_node,
};

#[cfg(feature = "onion")]
use harw_onion::rotation::LocatorGeneration;
#[cfg(feature = "onion")]
use harw_protocol::channel::ClientChannel;
use harw_session_remote::ConnectCancellation;
#[cfg(feature = "onion")]
use harw_session_remote::channel_manager::{
    ChannelKey, ChannelManager, ClientChannelScope, UniqueChannelLease,
};
#[cfg(feature = "onion")]
use harw_session_remote::{ChannelLiveness, IsolatedOnionChannel, PinnedOnionPublication};

use crate::backend::Backend;
use crate::identity::ValidatedProfile;
use crate::{ConnectionRoute, MobileError, RoutePreference, TorBootstrap};

#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
pub(crate) mod managed;
#[cfg(feature = "onion")]
mod personal_reviews;

/// Bound for the Tor dial, including a cold bootstrap.
pub(crate) const ONION_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const ONION_DIAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound for the node handshake over an onion stream.
pub(crate) const ONION_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound for the HTTP upgrade plus `session.hello` over an onion stream.
pub(crate) const ONION_HELLO_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(not(feature = "onion"))]
const TOR_UNAVAILABLE: &str = "this build has no Tor support";

/// Ordered routes to try for `preference` against `profile`.
pub(crate) fn route_plan(
    preference: RoutePreference,
    profile: &ValidatedProfile,
) -> Result<Vec<ConnectionRoute>, MobileError> {
    let routes = match preference {
        RoutePreference::Onion => profile
            .onion
            .as_ref()
            .map(|_| vec![ConnectionRoute::Onion])
            .ok_or_else(|| MobileError::InvalidProfile {
                detail:
                    "Tor-only: this profile has no .onion locator; direct connection is disabled"
                        .into(),
            })?,
        RoutePreference::Direct => profile
            .direct_endpoint
            .as_ref()
            .map(|_| vec![ConnectionRoute::Direct])
            .ok_or_else(|| MobileError::InvalidProfile {
                detail: "This profile has no configured direct endpoint".into(),
            })?,
        RoutePreference::Auto => available_routes(profile),
    };
    Ok(routes)
}

/// Routes the profile advertises, onion first. This is not permission to dial direct.
pub(crate) fn available_routes(profile: &ValidatedProfile) -> Vec<ConnectionRoute> {
    let mut routes = Vec::with_capacity(2);
    if profile.onion.is_some() {
        routes.push(ConnectionRoute::Onion);
    }
    if profile.direct_endpoint.is_some() {
        routes.push(ConnectionRoute::Direct);
    }
    routes
}

/// Human-readable route name.
pub(crate) fn route_label(route: ConnectionRoute) -> &'static str {
    match route {
        ConnectionRoute::Direct => "Direct",
        ConnectionRoute::Onion => "Tor (.onion)",
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn create_private_dir(path: &Path) -> Result<(), MobileError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| MobileError::Internal {
            detail: format!("cannot create Tor directory: {error}"),
        })
}

// New unmanaged primary streams only. The managed carrier has its own
// admission and rollover protocol. No scope is sent to the remote node.
#[derive(Clone, Copy)]
enum PrimaryPurpose {
    Session,
    NodeHttp,
}

#[cfg(feature = "onion")]
impl PrimaryPurpose {
    fn isolation(
        self,
        profile: &ValidatedProfile,
        network: std::num::NonZeroU64,
    ) -> Result<harw_onion::IsolationScope, String> {
        let mut label = b"harw.mobile.primary/v1\0".to_vec();
        label.push(match self {
            Self::Session => 1,
            Self::NodeHttp => 2,
        });
        label.extend_from_slice(&profile.onion_instance.to_be_bytes());
        label.extend_from_slice(&network.get().to_be_bytes());
        harw_onion::IsolationScope::from_label(&label)
            .map_err(|_| "Invalid primary Onion partition".to_owned())
    }
}

// Keep the optional-domain anchor and primary I/O on the same VPN gate
// snapshot. Looking up the gate again can bind them to different owners.
struct PrimaryStream {
    io: harw_onion::OnionStream,
    #[cfg(all(feature = "onion", feature = "android-vpn", unix))]
    owner: ConnectCancellation,
}

#[cfg(all(feature = "onion", feature = "android-vpn", unix))]
impl PrimaryStream {
    fn scoped(io: harw_onion::OnionStream, owner: ConnectCancellation) -> Result<Self, String> {
        if owner.is_cancelled() {
            return Err("VPN session route changed".into());
        }
        Ok(Self {
            io: harw_onion::scope_onion_stream(io, &owner),
            owner,
        })
    }
}

struct DialerInner {
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    managed: Mutex<std::collections::BTreeMap<String, Arc<managed::ProfileRollover>>>,
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    managed_channels: harw_session_remote::channel_manager::ChannelManager<RemoteConnection>,
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    managed_network: Mutex<managed::ManagedNetwork>,
    dirs: Mutex<Option<(PathBuf, PathBuf)>>,
    #[cfg(feature = "onion")]
    tor: Mutex<Option<Arc<harw_onion::OnionClient>>>,
    #[cfg(feature = "onion")]
    channels: ChannelManager<RemoteConnection>,
    #[cfg(feature = "onion")]
    network: Mutex<ChannelEpoch>,
}

impl Default for DialerInner {
    fn default() -> Self {
        Self {
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            managed: Mutex::default(),
            // Optional negotiations must never occupy the last interactive
            // admission or dial permit during a managed Chat reconnect.
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            managed_channels: ChannelManager::reserving_session(),
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            managed_network: Mutex::default(),
            dirs: Mutex::default(),
            #[cfg(feature = "onion")]
            tor: Mutex::default(),
            #[cfg(feature = "onion")]
            channels: ChannelManager::default(),
            #[cfg(feature = "onion")]
            network: Mutex::default(),
        }
    }
}

#[cfg(feature = "onion")]
#[derive(Default)]
struct ChannelEpoch {
    network: ConnectCancellation,
    owner: Option<ConnectCancellation>,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
pub(super) struct OptionalOnionRoute {
    pub(super) lifetime: ChannelLiveness,
    #[cfg(all(feature = "android-vpn", unix))]
    protected: Option<Arc<harw_onion::ProtectedOnionClient>>,
}

#[cfg(feature = "onion")]
pub(super) type DodChannelLease = Option<UniqueChannelLease<RemoteConnection>>;
#[cfg(not(feature = "onion"))]
pub(super) type DodChannelLease = ();

/// One platform selection for both isolated Owner status dials. Each stream
/// must enter authentication immediately, even when the other dial is cold.
#[cfg(feature = "onion")]
pub(super) enum StatusClient {
    Embedded(Arc<harw_onion::OnionClient>),
    #[cfg(all(feature = "android-vpn", unix))]
    Protected(Arc<harw_onion::ProtectedOnionClient>),
}

#[cfg(feature = "onion")]
fn status_unreachable() -> MobileError {
    MobileError::Connect {
        detail: "Could not reach both pinned Onion services for owner status".into(),
    }
}

#[cfg(feature = "onion")]
impl StatusClient {
    pub(super) async fn dial(
        &self,
        locator: &harw_onion::OnionLocator,
    ) -> Result<harw_onion::OnionStream, MobileError> {
        match self {
            Self::Embedded(client) => client.dial_owner_status(locator, ONION_DIAL_TIMEOUT).await,
            #[cfg(all(feature = "android-vpn", unix))]
            Self::Protected(client) => client.dial_owner_status(locator, ONION_DIAL_TIMEOUT).await,
        }
        .map_err(|_| status_unreachable())
    }
}

/// Dials the selected route; owns the lazily started embedded Tor client.
#[derive(Clone, Default)]
pub(crate) struct Dialer {
    inner: Arc<DialerInner>,
}

impl Dialer {
    /// Sets the Tor state and cache directories (absolute, created 0700).
    pub(crate) fn set_tor_directories(
        &self,
        state_dir: PathBuf,
        cache_dir: PathBuf,
    ) -> Result<(), MobileError> {
        if !state_dir.is_absolute() || !cache_dir.is_absolute() {
            return Err(MobileError::Internal {
                detail: "Tor directories must be absolute paths".into(),
            });
        }
        create_private_dir(&state_dir)?;
        create_private_dir(&cache_dir)?;
        let mut dirs = lock(&self.inner.dirs);
        let new = Some((state_dir, cache_dir));
        #[cfg(feature = "onion")]
        if *dirs != new && lock(&self.inner.tor).is_some() {
            return Err(MobileError::Internal {
                detail: "Tor storage cannot change while Tor runs".into(),
            });
        }
        *dirs = new;
        Ok(())
    }

    #[cfg(feature = "onion")]
    pub(super) fn retire_network_channels(&self) {
        self.advance_network(&mut lock(&self.inner.network));
    }

    #[cfg(feature = "onion")]
    pub(super) fn retire_platform_optional_routes(&self) {
        self.retire_network_channels();
        #[cfg(all(unix, feature = "android-vpn"))]
        self.inner.managed_channels.retire_managed_optional_routes();
    }

    #[cfg(feature = "onion")]
    fn advance_network(&self, epoch: &mut ChannelEpoch) {
        epoch.network.cancel();
        if let Some(next) = self.inner.channels.network_generation().checked_add(1)
            && self.inner.channels.advance_network(next).is_ok()
        {
            epoch.network = ConnectCancellation::new();
        }
    }

    #[cfg(feature = "onion")]
    fn channel_key(
        &self,
        channel: ClientChannel,
        profile: &ValidatedProfile,
        local: &LocalNode,
        scope: u64,
        options: &ConnectOptions,
    ) -> Result<ChannelKey, ConnectFailure> {
        use harw_node_transport::node_key_fingerprint;
        let local = node_key_fingerprint(&local.identity.public_key).ok_or_else(pin_mismatch)?;
        let peer = profile_key(profile)?;
        ChannelKey::client(
            local,
            profile.expected_node.clone(),
            peer,
            profile.onion.clone().ok_or_else(missing_onion)?,
            channel,
            ClientChannelScope {
                profile_revision: std::num::NonZeroU64::MIN,
                locator_generation: LocatorGeneration::FIRST,
                network_generation: self.inner.channels.network_generation(),
                purpose: &scope.to_be_bytes(),
            },
            options,
        )
    }

    #[cfg(feature = "onion")]
    fn optional_route(
        &self,
        channel: ClientChannel,
        anchor: &ValidatedProfile,
        profile: &ValidatedProfile,
        local: &LocalNode,
        scope: u64,
        options: &ConnectOptions,
    ) -> Result<(ChannelKey, OptionalOnionRoute), ConnectFailure> {
        let mut epoch = lock(&self.inner.network);
        let route = self.optional_onion_route(anchor, &mut epoch)?;
        let key = self.channel_key(channel, profile, local, scope, options)?;
        Ok((key, route))
    }

    #[cfg(feature = "onion")]
    fn optional_onion_route(
        &self,
        anchor: &ValidatedProfile,
        epoch: &mut ChannelEpoch,
    ) -> Result<OptionalOnionRoute, ConnectFailure> {
        #[cfg(all(feature = "android-vpn", unix))]
        let protected = {
            let route =
                crate::android_vpn_jni::hub_route(anchor).map_err(|_| onion_unavailable())?;
            if epoch
                .owner
                .as_ref()
                .is_some_and(ConnectCancellation::is_cancelled)
            {
                self.advance_network(epoch);
            }
            epoch.owner = Some(route.lifetime);
            route.client
        };
        #[cfg(not(all(feature = "android-vpn", unix)))]
        let _ = anchor;
        let lifetime = ChannelLiveness::new(epoch.network.clone(), epoch.owner.clone());
        let route = OptionalOnionRoute {
            lifetime,
            #[cfg(all(feature = "android-vpn", unix))]
            protected,
        };
        if route.lifetime.is_retired() {
            return Err(route_retired());
        }
        Ok(route)
    }

    #[cfg(feature = "onion")]
    pub(super) fn auxiliary_onion_route(
        &self,
        anchor: &ValidatedProfile,
    ) -> Result<OptionalOnionRoute, ConnectFailure> {
        self.optional_onion_route(anchor, &mut lock(&self.inner.network))
    }

    #[cfg(feature = "onion")]
    pub(super) async fn dial_operator_command(
        &self,
        route: &OptionalOnionRoute,
        target: &ValidatedProfile,
    ) -> Result<harw_onion::DialedOperatorCommandOnionStream, ConnectFailure> {
        if route.lifetime.is_retired() {
            return Err(route_retired());
        }
        let locator = target.onion.as_ref().ok_or_else(missing_onion)?;
        #[cfg(all(feature = "android-vpn", unix))]
        if let Some(client) = route.protected.as_ref() {
            return client
                .dial_hub_operator_command(locator, ONION_DIAL_TIMEOUT)
                .await
                .map_err(ConnectFailure::from_onion);
        }
        // The current authenticated Onion link already owns this Arti client.
        // C1 never starts Tor or requests a change to the primary route.
        let client = lock(&self.inner.tor)
            .clone()
            .ok_or_else(onion_unavailable)?;
        client
            .dial_operator_command_retaining_client(
                locator,
                ONION_BOOTSTRAP_TIMEOUT,
                ONION_DIAL_TIMEOUT,
            )
            .await
            .map_err(ConnectFailure::from_onion)
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_presentation(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantPresentationConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_presentation_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_persona_revision(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        managed_rollover: bool,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantPersonaRevisionConnection, ConnectFailure> {
        // Use the active visit's transport. Never bind a new network or fall
        // back to the original locator on a managed enrollment.
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            if !managed_rollover {
                return Err(route_retired());
            }
            return managed::on_bound_route(
                &route.lifetime,
                cancellation,
                deadline,
                managed
                    .owner
                    .connect_assistant_persona_revision(deadline, cancellation),
            )
            .await;
        }
        if managed_rollover {
            return Err(route_retired());
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_persona_revision_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    /// Open the live view on its own visit. A refusal for which
    /// `AssistantLiveConnection::is_unavailable` is true keeps the ordinary
    /// submit path.
    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_live(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        managed_rollover: bool,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantLiveConnection, ConnectFailure> {
        // Use the active visit's transport. Never bind a new network or fall
        // back to the original locator on a managed enrollment.
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            if !managed_rollover {
                return Err(route_retired());
            }
            return managed::on_bound_route(
                &route.lifetime,
                cancellation,
                deadline,
                managed.owner.connect_assistant_live(deadline, cancellation),
            )
            .await;
        }
        if managed_rollover {
            return Err(route_retired());
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_live_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    /// Open the files of a conversation on their own visit. A refusal for which
    /// `AssistantAttachmentConnection::is_unavailable` is true keeps the text
    /// conversation.
    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_attachments(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        managed_rollover: bool,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantAttachmentConnection, ConnectFailure> {
        // Use the active visit's transport. Never bind a new network or fall
        // back to the original locator on a managed enrollment.
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            if !managed_rollover {
                return Err(route_retired());
            }
            return managed::on_bound_route(
                &route.lifetime,
                cancellation,
                deadline,
                managed
                    .owner
                    .connect_assistant_attachments(deadline, cancellation),
            )
            .await;
        }
        if managed_rollover {
            return Err(route_retired());
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_attachments_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_endpoint(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        managed_rollover: bool,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::EndpointConnection, ConnectFailure> {
        // Use the active visit's transport. Never bind a new network or fall
        // back to the original locator on a managed enrollment.
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            if !managed_rollover {
                return Err(route_retired());
            }
            return managed::on_bound_route(
                &route.lifetime,
                cancellation,
                deadline,
                managed.owner.connect_endpoint(deadline, cancellation),
            )
            .await;
        }
        if managed_rollover {
            return Err(route_retired());
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_isolated(
                route,
                target.locator,
                harw_session_remote::domain_isolation(ClientChannel::Endpoint)?,
                cancellation,
            )
            .await?;
        harw_session_remote::connect_endpoint_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_history(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantHistoryConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_history(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_history_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_conversation(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantConversationConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_conversation(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_conversation_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_submit_status(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantSubmitStatusConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_submit_status(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_submit_status_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_cycle_start(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantCycleStartConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_cycle_start(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_cycle_start_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_activity(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantActivityConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_activity(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_activity_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn connect_assistant_work_driver(
        &self,
        route: &OptionalOnionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantWorkDriverConnection, ConnectFailure> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if let Some(managed) = self.managed_for(profile, local) {
            return self
                .connect_managed_assistant_work_driver(profile, &managed, deadline, cancellation)
                .await;
        }
        let _ = deadline;
        let target = assistant_target(profile)?;
        let stream = self
            .dial_assistant(route, target.locator, cancellation)
            .await?;
        harw_session_remote::connect_assistant_work_driver_over(
            stream,
            target,
            local,
            &profile.verifier,
            &onion_transport_options(),
            cancellation,
            route.lifetime.clone(),
        )
        .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn dial_isolated(
        &self,
        route: &OptionalOnionRoute,
        locator: &harw_onion::OnionLocator,
        scope: harw_onion::IsolationScope,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_onion::DialedIsolatedOnionStream, ConnectFailure> {
        let dial = async {
            #[cfg(all(unix, feature = "android-vpn"))]
            if let Some(client) = route.protected.as_ref() {
                return client
                    .dial_hub_sealed(locator, scope, ONION_DIAL_TIMEOUT)
                    .await
                    .map_err(ConnectFailure::from_onion);
            }
            let client = lock(&self.inner.tor)
                .clone()
                .ok_or_else(onion_unavailable)?;
            client
                .dial_sealed_retaining_client(
                    locator,
                    scope,
                    ONION_BOOTSTRAP_TIMEOUT,
                    ONION_DIAL_TIMEOUT,
                )
                .await
                .map_err(ConnectFailure::from_onion)
        };
        tokio::select! {
            biased;
            () = route.lifetime.retired() => Err(route_retired()),
            () = cancellation.cancelled() => Err(route_retired()),
            result = dial => result,
        }
    }

    #[cfg(feature = "onion")]
    async fn dial_assistant(
        &self,
        route: &OptionalOnionRoute,
        locator: &harw_onion::OnionLocator,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_onion::DialedAssistantOnionStream, ConnectFailure> {
        let dial = async {
            #[cfg(all(unix, feature = "android-vpn"))]
            if let Some(client) = route.protected.as_ref() {
                return client
                    .dial_hub_assistant(locator, ONION_DIAL_TIMEOUT)
                    .await
                    .map_err(ConnectFailure::from_onion);
            }
            let client = lock(&self.inner.tor)
                .clone()
                .ok_or_else(onion_unavailable)?;
            client
                .dial_assistant_retaining_client(
                    locator,
                    ONION_BOOTSTRAP_TIMEOUT,
                    ONION_DIAL_TIMEOUT,
                )
                .await
                .map_err(ConnectFailure::from_onion)
        };
        tokio::select! {
            biased;
            () = route.lifetime.retired() => Err(route_retired()),
            () = cancellation.cancelled() => Err(route_retired()),
            result = dial => result,
        }
    }

    #[cfg(feature = "onion")]
    pub(super) async fn dial_terminal(
        &self,
        route: &OptionalOnionRoute,
        target: &ValidatedProfile,
    ) -> Result<harw_onion::DialedTerminalOnionStream, ConnectFailure> {
        if route.lifetime.is_retired() {
            return Err(route_retired());
        }
        let locator = target.onion.as_ref().ok_or_else(missing_onion)?;
        #[cfg(all(feature = "android-vpn", unix))]
        if let Some(client) = route.protected.as_ref() {
            return client
                .dial_hub_terminal(locator, ONION_DIAL_TIMEOUT)
                .await
                .map_err(ConnectFailure::from_onion);
        }
        let client = lock(&self.inner.tor)
            .clone()
            .ok_or_else(onion_unavailable)?;
        client
            .dial_terminal_retaining_client(locator, ONION_BOOTSTRAP_TIMEOUT, ONION_DIAL_TIMEOUT)
            .await
            .map_err(ConnectFailure::from_onion)
    }

    #[cfg(all(feature = "android-vpn", feature = "onion", unix))]
    pub(crate) fn retire_ordinary_tor(&self) {
        self.retire_network_channels();
        lock(&self.inner.tor).take();
    }

    /// Live Tor bootstrap progress, or `None` until Tor was started.
    pub(crate) fn tor_status(&self) -> Option<TorBootstrap> {
        #[cfg(all(feature = "android-vpn", unix))]
        if crate::android_vpn_jni::hub_is_held() {
            return crate::android_vpn_jni::hub_progress().map(|progress| TorBootstrap {
                percent: u32::from(progress.percent),
                ready: progress.ready,
                blocked: progress.blocked,
                summary: progress.summary,
            });
        }

        #[cfg(feature = "onion")]
        {
            let client = lock(&self.inner.tor).clone()?;
            let progress = client.progress();
            Some(TorBootstrap {
                percent: u32::from(progress.percent),
                ready: progress.ready,
                blocked: progress.blocked,
                summary: progress.summary,
            })
        }
        #[cfg(not(feature = "onion"))]
        {
            None
        }
    }

    pub(super) fn session_routes(
        &self,
        preference: RoutePreference,
        profile: &ValidatedProfile,
        local: &LocalNode,
    ) -> Result<Vec<ConnectionRoute>, MobileError> {
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if self.managed_for(profile, local).is_some() {
            if preference == RoutePreference::Direct {
                return Err(MobileError::InvalidProfile {
                    detail: "This profile uses managed Onion rollover.".into(),
                });
            }
            return route_plan(RoutePreference::Onion, profile);
        }
        let _ = local;
        route_plan(preference, profile)
    }

    /// Dials the node and completes `session.hello` over `route`. An unmanaged
    /// connection is also returned on its own: a direct one has a renewal
    /// policy too, but its backend has no isolated anchor to reach it by.
    pub(crate) async fn connect_session(
        &self,
        route: ConnectionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
        mut options: ConnectOptions,
    ) -> Result<(Backend, Option<Arc<RemoteConnection>>), RemoteError> {
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if let Some(managed) = self.managed_for(profile, local) {
            if route != ConnectionRoute::Onion {
                return Err(RemoteError::State(
                    "Managed Onion enrollment requires its Onion route".into(),
                ));
            }
            options.limits.hello_timeout = options.limits.hello_timeout.max(ONION_HELLO_TIMEOUT);
            return self
                .connect_managed_session(profile, &managed, options)
                .await
                .map(|backend| (backend, None));
        }
        #[cfg(all(feature = "android-vpn", unix))]
        if route == ConnectionRoute::Direct && crate::android_vpn_jni::hub_is_held() {
            return Err(RemoteError::Connect(
                "VPN requires the hub Onion route".into(),
            ));
        }
        match route {
            ConnectionRoute::Direct => {
                let direct = profile
                    .direct_endpoint
                    .clone()
                    .ok_or_else(|| RemoteError::Connect("no configured direct endpoint".into()))?;
                connect_node(direct, local, &profile.verifier, options).await
            }
            ConnectionRoute::Onion => {
                let stream = self
                    .dial_onion(profile, PrimaryPurpose::Session)
                    .await
                    .map_err(|detail| RemoteError::Connect(format!("tor: {detail}")))?;
                #[cfg(all(feature = "onion", unix, feature = "android-vpn"))]
                let anchor_owner = stream.owner;
                options.limits.hello_timeout =
                    options.limits.hello_timeout.max(ONION_HELLO_TIMEOUT);
                let connection = harw_session_remote::conn::connect_node_over(
                    stream.io,
                    &profile.expected_node,
                    local,
                    &profile.verifier,
                    options,
                    &onion_transport_options(),
                )
                .await?;
                #[cfg(feature = "onion")]
                let connection = {
                    let dialer = self.clone();
                    let profile = profile.clone();
                    let local = local.clone();
                    connection.with_pinned_domains(
                        move |channel, scope, options, deadline, cancel| {
                            let dialer = dialer.clone();
                            let profile = profile.clone();
                            let local = local.clone();
                            let network = dialer.inner.channels.network_generation();
                            #[cfg(all(unix, feature = "android-vpn"))]
                            let owner = anchor_owner.clone();
                            async move {
                                let (key, route) = dialer.optional_route(
                                    channel,
                                    &profile,
                                    &profile,
                                    &local,
                                    scope.purpose(),
                                    &options,
                                )?;
                                #[cfg(all(unix, feature = "android-vpn"))]
                                if owner.is_cancelled() {
                                    return Err(route_retired());
                                }
                                if network != dialer.inner.channels.network_generation() {
                                    return Err(route_retired());
                                }
                                scope.retain_after_platform_change(
                                    channel,
                                    &dialer.inner.channels,
                                    &key,
                                )?;
                                let budget =
                                    deadline.saturating_duration_since(tokio::time::Instant::now());
                                dialer
                                    .acquire_optional(
                                        key, route, channel, 0, &profile, &local, options, budget,
                                        &cancel,
                                    )
                                    .await
                            }
                        },
                    )
                };
                Ok(connection)
            }
        }
        .map(|connection| {
            let connection = Arc::new(connection);
            let port = RemotePort::from_shared(Arc::clone(&connection));
            (Backend::remote(port), Some(connection))
        })
    }

    /// Optional DoD uses the running network context and a separate channel.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn connect_dod_session(
        &self,
        profile: &ValidatedProfile,
        local: &LocalNode,
        options: ConnectOptions,
        scope: u64,
        cancellation: &ConnectCancellation,
        lease: &mut DodChannelLease,
        action: bool,
    ) -> Result<Arc<RemoteConnection>, ConnectFailure> {
        #[cfg(feature = "onion")]
        {
            let channel = if action {
                ClientChannel::DodAction
            } else {
                ClientChannel::Dod
            };
            #[cfg(all(unix, feature = "android-vpn"))]
            if let Some(managed) = self.managed_for(profile, local) {
                return self
                    .acquire_managed(
                        profile,
                        &managed,
                        channel,
                        &scope.to_be_bytes(),
                        options,
                        Duration::from_secs(20),
                        cancellation,
                        Some(lease),
                    )
                    .await;
            }
            let (key, route) =
                self.optional_route(channel, profile, profile, local, scope, &options)?;
            if lease.as_ref().is_none_or(|lease| lease.key() != &key) {
                *lease = Some(self.inner.channels.lease_unique(key.clone()));
            }
            self.acquire_optional(
                key,
                route,
                channel,
                0,
                profile,
                local,
                options,
                Duration::from_secs(20),
                cancellation,
            )
            .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (profile, local, options, scope, cancellation, lease, action);
            Err(ConnectFailure::new(
                ConnectStage::Configuration,
                ConnectFailureKind::UnsupportedRoute,
            ))
        }
    }

    /// Acquire one of the Files lanes of a visit, each on its own circuits.
    /// Downloads keep the resulting exact connection, so a reconnect cannot
    /// reuse connection-bound tickets.
    ///
    /// Every lane needs its own visit number as `scope`, because the scope is
    /// part of the channel key: two lanes with one scope would share a
    /// connection. The owner of the visit retires every scope and ends the
    /// whole visit on `IdentityChanged`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn connect_file_lane(
        &self,
        anchor: &ValidatedProfile,
        target: &ValidatedProfile,
        local: &LocalNode,
        options: ConnectOptions,
        scope: u64,
        lane: u8,
        cancellation: &ConnectCancellation,
    ) -> Result<Arc<RemoteConnection>, super::cloud_files::CloudBrowseError> {
        use super::cloud_files::CloudBrowseError as Error;
        #[cfg(feature = "onion")]
        {
            let result = async {
                // An unknown lane dials nothing on any route.
                harw_onion::IsolationScope::files_lane(lane).map_err(ConnectFailure::from_onion)?;
                #[cfg(all(unix, feature = "android-vpn"))]
                if let Some(managed) = self.managed_for(target, local) {
                    return self
                        .acquire_managed(
                            anchor,
                            &managed,
                            ClientChannel::Files,
                            &scope.to_be_bytes(),
                            options,
                            Duration::from_secs(330),
                            cancellation,
                            None,
                        )
                        .await;
                }
                let (key, route) = self.optional_route(
                    ClientChannel::Files,
                    anchor,
                    target,
                    local,
                    scope,
                    &options,
                )?;
                self.acquire_optional(
                    key,
                    route,
                    ClientChannel::Files,
                    lane,
                    target,
                    local,
                    options,
                    Duration::from_secs(330),
                    cancellation,
                )
                .await
            }
            .await;
            result.map_err(|error| match error.kind() {
                ConnectFailureKind::PinMismatch => Error::IdentityChanged,
                ConnectFailureKind::Cancelled => Error::Cancelled,
                ConnectFailureKind::AuthorityDenied => Error::NotShared,
                ConnectFailureKind::AuthorityRevoked => Error::Revoked,
                ConnectFailureKind::UnsupportedRoute => Error::Unsupported,
                _ => Error::Offline,
            })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (anchor, target, local, options, scope, lane, cancellation);
            Err(Error::OnionRequired)
        }
    }

    pub(super) fn retire_file_source(
        &self,
        target: &ValidatedProfile,
        local: &LocalNode,
        scope: u64,
        options: &ConnectOptions,
    ) {
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if let Some(managed) = self.managed_for(target, local) {
            managed
                .owner
                .retire_visit(ClientChannel::Files, &scope.to_be_bytes(), options);
            return;
        }
        #[cfg(feature = "onion")]
        if let Ok(key) = self.channel_key(ClientChannel::Files, target, local, scope, options) {
            self.inner.channels.retire(&key);
        }
        #[cfg(not(feature = "onion"))]
        let _ = (target, local, scope, options);
    }

    /// `files_lane` selects the circuits of a Files channel, also when the
    /// connection is renewed. Every other channel ignores it.
    #[cfg(feature = "onion")]
    #[allow(clippy::too_many_arguments)]
    async fn acquire_optional(
        &self,
        key: ChannelKey,
        route: OptionalOnionRoute,
        channel: ClientChannel,
        files_lane: u8,
        profile: &ValidatedProfile,
        local: &LocalNode,
        options: ConnectOptions,
        budget: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<Arc<RemoteConnection>, ConnectFailure> {
        let lifetime = route.lifetime.clone();
        let dialer = self.clone();
        let profile = profile.clone();
        let local = local.clone();
        let acquisition = self.inner.channels.acquire(
            key,
            tokio::time::Instant::now() + budget,
            cancellation,
            move |attempt| {
                let dialer = dialer.clone();
                let route = route.clone();
                let profile = profile.clone();
                let local = local.clone();
                let options = options.clone();
                async move {
                    dialer
                        .dial_optional(
                            route, channel, files_lane, &profile, &local, options, &attempt,
                        )
                        .await
                }
            },
        );
        let connection = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(route_retired()),
            result = acquisition => result?,
        };
        if lifetime.is_retired() {
            connection.abort_transport();
            return Err(route_retired());
        }
        Ok(connection)
    }

    #[cfg(feature = "onion")]
    #[allow(clippy::too_many_arguments)]
    async fn dial_optional(
        &self,
        route: OptionalOnionRoute,
        channel: ClientChannel,
        files_lane: u8,
        profile: &ValidatedProfile,
        local: &LocalNode,
        mut options: ConnectOptions,
        cancellation: &ConnectCancellation,
    ) -> Result<RemoteConnection, ConnectFailure> {
        let locator = profile.onion.as_ref().ok_or_else(missing_onion)?;
        let dial = async {
            #[cfg(all(feature = "android-vpn", unix))]
            if let Some(client) = route.protected.as_ref() {
                return match channel {
                    ClientChannel::Files => client
                        .dial_hub_files_lane(locator, files_lane, ONION_DIAL_TIMEOUT)
                        .await
                        .map(IsolatedOnionChannel::Files),
                    ClientChannel::Dod => client
                        .dial_hub_dod(locator, ONION_DIAL_TIMEOUT)
                        .await
                        .map(IsolatedOnionChannel::Dod),
                    domain if domain.domain_route().is_some() => client
                        .dial_hub_sealed(
                            locator,
                            harw_session_remote::domain_isolation(channel)?,
                            ONION_DIAL_TIMEOUT,
                        )
                        .await
                        .map(|stream| IsolatedOnionChannel::Domain(channel, stream)),
                    _ => unreachable!("optional channel selected by the caller"),
                }
                .map_err(ConnectFailure::from_onion);
            }
            match channel {
                ClientChannel::Files => self
                    .tor_client()
                    .map_err(|_| onion_unavailable())?
                    .dial_files_lane_retaining_client(
                        locator,
                        files_lane,
                        ONION_BOOTSTRAP_TIMEOUT,
                        ONION_DIAL_TIMEOUT,
                    )
                    .await
                    .map(IsolatedOnionChannel::Files),
                ClientChannel::Dod => {
                    let client = lock(&self.inner.tor)
                        .clone()
                        .ok_or_else(onion_unavailable)?;
                    client
                        .dial_dod_retaining_client(
                            locator,
                            ONION_BOOTSTRAP_TIMEOUT,
                            ONION_DIAL_TIMEOUT,
                        )
                        .await
                        .map(IsolatedOnionChannel::Dod)
                }
                domain if domain.domain_route().is_some() => {
                    let client = lock(&self.inner.tor)
                        .clone()
                        .ok_or_else(onion_unavailable)?;
                    client
                        .dial_sealed_retaining_client(
                            locator,
                            harw_session_remote::domain_isolation(channel)?,
                            ONION_BOOTSTRAP_TIMEOUT,
                            ONION_DIAL_TIMEOUT,
                        )
                        .await
                        .map(|stream| IsolatedOnionChannel::Domain(channel, stream))
                }
                _ => unreachable!("optional channel selected by the caller"),
            }
            .map_err(ConnectFailure::from_onion)
        };
        let stream = tokio::select! {
            biased;
            () = route.lifetime.retired() => return Err(route_retired()),
            () = cancellation.cancelled() => return Err(route_retired()),
            result = dial => result?,
        };
        options.limits.hello_timeout = ONION_HELLO_TIMEOUT;
        let target = PinnedOnionPublication {
            locator,
            locator_generation: LocatorGeneration::FIRST,
            node: &profile.expected_node,
            key_fingerprint: profile_key(profile)?,
        };
        harw_session_remote::connect_onion_channel_over(
            stream,
            target,
            local,
            &profile.verifier,
            options,
            &onion_transport_options(),
            cancellation,
            route.lifetime,
        )
        .await
    }

    /// Opens an authenticated HTTP transport to the node over `route`.
    pub(crate) async fn connect_transport(
        &self,
        route: ConnectionRoute,
        profile: &ValidatedProfile,
        local: &LocalNode,
    ) -> Result<NodeTransportClient, MobileError> {
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if self.managed_for(profile, local).is_some() {
            return Err(MobileError::Denied {
                detail: "This operation cannot use an unverified managed Onion route".into(),
            });
        }
        #[cfg(all(feature = "android-vpn", unix))]
        if route == ConnectionRoute::Direct && crate::android_vpn_jni::hub_is_held() {
            return Err(MobileError::Connect {
                detail: "VPN requires the hub Onion route".into(),
            });
        }
        let connected = match route {
            ConnectionRoute::Direct => {
                let direct = profile.direct_endpoint.as_ref().ok_or_else(|| {
                    MobileError::InvalidProfile {
                        detail: "This profile has no configured direct endpoint".into(),
                    }
                })?;
                NodeTransportClient::connect(
                    direct.addr,
                    local,
                    &profile.expected_node,
                    &profile.verifier,
                )
                .await
                .map_err(drop)
            }
            ConnectionRoute::Onion => {
                match self.dial_onion(profile, PrimaryPurpose::NodeHttp).await {
                    Ok(stream) => NodeTransportClient::connect_over(
                        stream.io,
                        local,
                        &profile.expected_node,
                        &profile.verifier,
                        &onion_transport_options(),
                    )
                    .await
                    .map_err(drop),
                    Err(_) => Err(()),
                }
            }
        };
        connected.map_err(|()| MobileError::Connect {
            detail: "Could not authenticate the selected server for ChatGPT access".into(),
        })
    }

    #[cfg(feature = "onion")]
    async fn dial_onion(
        &self,
        profile: &ValidatedProfile,
        purpose: PrimaryPurpose,
    ) -> Result<PrimaryStream, String> {
        let locator = profile
            .onion
            .as_ref()
            .ok_or_else(|| "this server profile has no .onion route".to_owned())?;
        // The optional-channel epoch partitions future attempts only.
        // It must not disconnect a healthy primary Session or trigger a
        // replacement dial. A protected owner's lifetime is a hard fence.
        let network = self.inner.channels.network_generation();
        let scope = purpose.isolation(profile, network)?;
        let embedded = || async {
            let stream = self
                .tor_client()?
                .dial_sealed_retaining_client(
                    locator,
                    scope,
                    ONION_BOOTSTRAP_TIMEOUT,
                    ONION_DIAL_TIMEOUT,
                )
                .await
                .map_err(|error| error.to_string())?;
            if stream.locator() != locator || stream.scope() != scope {
                return Err("Onion stream partition mismatch".to_owned());
            }
            Ok::<_, String>(stream.into_io())
        };
        #[cfg(all(feature = "android-vpn", unix))]
        {
            let route = crate::android_vpn_jni::hub_route(profile)?;
            let dial = async {
                if let Some(client) = route.client.as_ref() {
                    lock(&self.inner.tor).take();
                    client
                        .dial_hub_scoped_once(locator, scope, ONION_DIAL_TIMEOUT)
                        .await
                        .map_err(|error| error.to_string())
                } else {
                    embedded().await
                }
            };
            let stream = tokio::select! {
                biased;
                () = route.lifetime.cancelled() => return Err("VPN session route changed".into()),
                result = dial => result?,
            };
            PrimaryStream::scoped(stream, route.lifetime)
        }
        #[cfg(not(all(feature = "android-vpn", unix)))]
        {
            Ok(PrimaryStream {
                io: embedded().await?,
            })
        }
    }

    /// Prepare both pinned status destinations using only the selected Tor
    /// runtime. Neither status circuit shares the ordinary Chat group.
    #[cfg(feature = "onion")]
    pub(super) fn owner_status_client(
        &self,
        route: &OptionalOnionRoute,
    ) -> Result<StatusClient, MobileError> {
        if route.lifetime.is_retired() {
            return Err(MobileError::Disconnected);
        }
        #[cfg(all(feature = "android-vpn", unix))]
        if let Some(client) = route.protected.as_ref() {
            return Ok(StatusClient::Protected(Arc::clone(client)));
        }
        self.tor_client()
            .map(StatusClient::Embedded)
            .map_err(|_| status_unreachable())
    }

    /// Without Tor support there is no stream; the placeholder type is never produced.
    #[cfg(not(feature = "onion"))]
    async fn dial_onion(
        &self,
        _profile: &ValidatedProfile,
        _purpose: PrimaryPurpose,
    ) -> Result<PrimaryStream, String> {
        Err(TOR_UNAVAILABLE.to_owned())
    }

    /// Returns the running Tor client, starting it on first use.
    #[cfg(feature = "onion")]
    fn tor_client(&self) -> Result<Arc<harw_onion::OnionClient>, String> {
        #[cfg(all(feature = "android-vpn", unix))]
        if crate::android_vpn_jni::hub_is_held() {
            return Err("VPN owns the active Tor transport".into());
        }
        if let Some(client) = lock(&self.inner.tor).as_ref() {
            return Ok(Arc::clone(client));
        }
        // Serialize cold starts and directory changes without holding the
        // status mutex during disk I/O. A discarded second launch can still
        // open the same Arti state/cache and start bootstrap tasks.
        let dirs = lock(&self.inner.dirs);
        if let Some(client) = lock(&self.inner.tor).as_ref() {
            return Ok(Arc::clone(client));
        }
        let (state, cache) = dirs
            .as_ref()
            .ok_or_else(|| "Tor storage is not configured".to_owned())?;
        let config = harw_onion::OnionClientConfig::new(state.clone(), cache.clone());
        let client =
            Arc::new(harw_onion::OnionClient::launch(&config).map_err(|error| error.to_string())?);
        *lock(&self.inner.tor) = Some(Arc::clone(&client));
        Ok(client)
    }
}

pub(super) fn onion_transport_options() -> ClientOptions {
    ClientOptions {
        handshake_timeout: ONION_HANDSHAKE_TIMEOUT,
        ..ClientOptions::default()
    }
}

#[cfg(feature = "onion")]
fn assistant_target(
    profile: &ValidatedProfile,
) -> Result<PinnedOnionPublication<'_>, ConnectFailure> {
    Ok(PinnedOnionPublication {
        locator: profile.onion.as_ref().ok_or_else(missing_onion)?,
        locator_generation: LocatorGeneration::FIRST,
        node: &profile.expected_node,
        key_fingerprint: profile_key(profile)?,
    })
}

#[cfg(feature = "onion")]
pub(super) fn profile_key(profile: &ValidatedProfile) -> Result<[u8; 32], ConnectFailure> {
    let peer = hex::decode(&profile.profile.server_public_key_hex).map_err(|_| pin_mismatch())?;
    harw_node_transport::node_key_fingerprint(&peer).ok_or_else(pin_mismatch)
}

#[cfg(feature = "onion")]
fn pin_mismatch() -> ConnectFailure {
    ConnectFailure::new(ConnectStage::Trust, ConnectFailureKind::PinMismatch)
}

#[cfg(feature = "onion")]
fn missing_onion() -> ConnectFailure {
    ConnectFailure::new(
        ConnectStage::Configuration,
        ConnectFailureKind::MissingRoute,
    )
}

#[cfg(feature = "onion")]
fn onion_unavailable() -> ConnectFailure {
    ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Unavailable)
}

#[cfg(feature = "onion")]
fn route_retired() -> ConnectFailure {
    ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Cancelled)
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use crate::core::cloud_files::CloudBrowseError;
    use crate::identity::restore_identity;
    use crate::{OwnerStatusHubPin, ServerProfile};
    use harw_protocol::session_wire::{ClientCaps, features};

    #[cfg(all(feature = "android-vpn", unix))]
    #[tokio::test]
    async fn primary_stream_and_domain_anchor_retire_together()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let owner = ConnectCancellation::new();
        let (io, mut peer) = tokio::io::duplex(8);
        let mut stream = PrimaryStream::scoped(Box::pin(io), owner.clone())?;
        stream.io.write_u8(7).await?;
        assert_eq!(peer.read_u8().await?, 7);

        owner.cancel();
        assert!(stream.owner.is_cancelled());
        assert!(matches!(
            stream.io.write_u8(8).await,
            Err(error) if error.kind() == std::io::ErrorKind::NotConnected
        ));
        let (other, _) = tokio::io::duplex(8);
        assert!(PrimaryStream::scoped(Box::pin(other), owner).is_err());
        Ok(())
    }

    #[test]
    fn primary_onion_partitions_follow_instance_network_and_purpose()
    -> Result<(), Box<dyn std::error::Error>> {
        let (owner, _) = restore_identity(&[1; 32], "Owner".into())?;
        let document = ServerProfile {
            version: 1,
            label: "Owner".into(),
            endpoint: String::new(),
            server_node_id: owner.node_id,
            server_public_key_hex: owner.public_key_hex,
            onion: Some(
                "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
            ),
            admin_url: None,
            owner_status_hub: None,
        };
        let first = ValidatedProfile::new(document.clone())?;
        let second = ValidatedProfile::new(document)?;
        assert!(first.same_route_authority(&second));
        let dialer = Dialer::default();
        let network = dialer.inner.channels.network_generation();
        let session = PrimaryPurpose::Session.isolation(&first, network)?;
        let reconnect = first.clone();
        assert_eq!(session, PrimaryPurpose::Session.isolation(&reconnect, network)?);
        assert_ne!(session, PrimaryPurpose::Session.isolation(&second, network)?);
        assert_ne!(session, PrimaryPurpose::NodeHttp.isolation(&first, network)?);
        assert_ne!(session, harw_onion::IsolationScope::SESSION);
        dialer.retire_network_channels();
        let next = dialer.inner.channels.network_generation();
        assert_ne!(session, PrimaryPurpose::Session.isolation(&first, next)?);
        Ok(())
    }

    #[tokio::test]
    async fn strict_onion_failure_never_dials_the_advertised_direct_alternate()
    -> Result<(), Box<dyn std::error::Error>> {
        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (owner, _) = restore_identity(&[1; 32], "Owner".into())?;
        let (hub, _) = restore_identity(&[2; 32], "Status Hub".into())?;
        let (_, device) = restore_identity(&[3; 32], "Phone".into())?;
        let profile = ValidatedProfile::new(ServerProfile {
            version: 1,
            label: "Owner".into(),
            endpoint: direct.local_addr()?.to_string(),
            server_node_id: owner.node_id,
            server_public_key_hex: owner.public_key_hex,
            onion: Some(
                "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
            ),
            admin_url: None,
            owner_status_hub: Some(OwnerStatusHubPin {
                node_id: hub.node_id,
                public_key_hex: hub.public_key_hex,
                onion: "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443".into(),
            }),
        })?;
        // No Tor storage or client is provisioned. The advertised alternate is listening.
        let dialer = Dialer::default();
        assert_eq!(
            available_routes(&profile),
            vec![ConnectionRoute::Onion, ConnectionRoute::Direct]
        );
        let chat_routes = dialer.session_routes(RoutePreference::Onion, &profile, &device)?;
        assert_eq!(chat_routes, vec![ConnectionRoute::Onion]);
        let assistant_route = dialer.auxiliary_onion_route(&profile)?;
        let status_route = dialer.auxiliary_onion_route(&profile)?;
        let owner_locator = profile.onion.as_ref().ok_or("missing pinned owner")?;
        let hub_locator = &profile
            .owner_status_hub
            .as_ref()
            .ok_or("missing pinned hub")?
            .onion;
        let cancel = ConnectCancellation::new();
        let budget = Duration::from_secs(5);
        let mut files_options = ConnectOptions::new("Harw Cloud Files");
        files_options.requested_caps = Some(ClientCaps::NONE);
        files_options.features = vec![features::CLOUD_FILES_V1.to_owned()];

        let visits = async {
            tokio::join!(
                dialer.connect_session(
                    chat_routes[0],
                    &profile,
                    &device,
                    ConnectOptions::new("Phone"),
                ),
                Box::pin(dialer.connect_transport(chat_routes[0], &profile, &device)),
                dialer.connect_assistant_presentation(
                    &assistant_route,
                    &profile,
                    &device,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                ),
                Box::pin(dialer.connect_assistant_persona_revision(
                    &assistant_route,
                    &profile,
                    &device,
                    false,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_persona_revision(
                    &assistant_route,
                    &profile,
                    &device,
                    true,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_settings(
                    &assistant_route,
                    &profile,
                    &device,
                    false,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_settings(
                    &assistant_route,
                    &profile,
                    &device,
                    true,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_live(
                    &assistant_route,
                    &profile,
                    &device,
                    false,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_live(
                    &assistant_route,
                    &profile,
                    &device,
                    true,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_attachments(
                    &assistant_route,
                    &profile,
                    &device,
                    false,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                Box::pin(dialer.connect_assistant_attachments(
                    &assistant_route,
                    &profile,
                    &device,
                    true,
                    tokio::time::Instant::now() + budget,
                    &cancel,
                )),
                dialer.connect_file_lane(&profile, &profile, &device, files_options, 1, 0, &cancel),
                async {
                    let client = dialer.owner_status_client(&status_route)?;
                    tokio::try_join!(client.dial(owner_locator), client.dial(hub_locator))
                },
            )
        };
        let (
            chat,
            node_http,
            assistant,
            persona,
            missing_mount,
            settings,
            missing_settings_mount,
            live,
            missing_live_mount,
            attachments,
            missing_attachments_mount,
            files,
            status,
        ) = tokio::select! {
            result = tokio::time::timeout(budget, visits) => result?,
            connection = direct.accept() => {
                let (_, peer) = connection?;
                return Err(format!("a visit dialed the direct alternate from {peer}").into());
            }
        };
        assert!(matches!(chat, Err(RemoteError::Connect(detail)) if detail.starts_with("tor:")));
        assert!(matches!(node_http, Err(MobileError::Connect { .. })));
        assert!(matches!(assistant, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        assert!(matches!(persona, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        assert!(
            matches!(missing_mount, Err(error) if error.kind() == ConnectFailureKind::Cancelled)
        );
        assert!(matches!(settings, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        assert!(
            matches!(missing_settings_mount, Err(error) if error.kind() == ConnectFailureKind::Cancelled)
        );
        assert!(matches!(live, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        assert!(
            matches!(missing_live_mount, Err(error) if error.kind() == ConnectFailureKind::Cancelled)
        );
        assert!(
            matches!(attachments, Err(error) if error.kind() == ConnectFailureKind::Unavailable)
        );
        assert!(
            matches!(missing_attachments_mount, Err(error) if error.kind() == ConnectFailureKind::Cancelled)
        );
        assert!(matches!(files, Err(CloudBrowseError::Offline)));
        assert!(matches!(status, Err(MobileError::Connect { .. })));
        assert!(
            tokio::time::timeout(Duration::from_millis(300), direct.accept())
                .await
                .is_err(),
            "a visit left a queued direct connection"
        );
        Ok(())
    }

    /// A pinned Files target. `Dialer::default()` has no Tor storage, so every
    /// lane to it ends as `Offline` after its retry pause.
    fn files_target()
    -> Result<(ValidatedProfile, LocalNode, ConnectOptions), Box<dyn std::error::Error>> {
        let (owner, _) = restore_identity(&[1; 32], "Owner".into())?;
        let (_, device) = restore_identity(&[3; 32], "Phone".into())?;
        let profile = ValidatedProfile::new(ServerProfile {
            version: 1,
            label: "Owner".into(),
            endpoint: "127.0.0.1:9".into(),
            server_node_id: owner.node_id,
            server_public_key_hex: owner.public_key_hex,
            onion: Some(
                "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
            ),
            admin_url: None,
            owner_status_hub: None,
        })?;
        let mut options = ConnectOptions::new("Harw Cloud Files");
        options.requested_caps = Some(ClientCaps::NONE);
        options.features = vec![features::CLOUD_FILES_V1.to_owned()];
        Ok((profile, device, options))
    }

    #[tokio::test]
    async fn retiring_one_files_lane_leaves_the_other_and_the_visit_can_end_both()
    -> Result<(), Box<dyn std::error::Error>> {
        let (target, device, options) = files_target()?;
        let dialer = Dialer::default();
        let cancel = ConnectCancellation::new();
        let lane = |scope: u64, lane: u8| {
            dialer.connect_file_lane(
                &target,
                &target,
                &device,
                options.clone(),
                scope,
                lane,
                &cancel,
            )
        };

        let (first, second, ()) = tokio::join!(lane(1, 0), lane(2, 1), async {
            dialer.retire_file_source(&target, &device, 1, &options);
        });
        assert!(matches!(first, Err(CloudBrowseError::Cancelled)));
        assert!(matches!(second, Err(CloudBrowseError::Offline)));

        let (first, second, ()) = tokio::join!(lane(1, 0), lane(2, 1), async {
            dialer.retire_file_source(&target, &device, 1, &options);
            dialer.retire_file_source(&target, &device, 2, &options);
        });
        assert!(matches!(first, Err(CloudBrowseError::Cancelled)));
        assert!(matches!(second, Err(CloudBrowseError::Cancelled)));
        Ok(())
    }

    #[tokio::test]
    async fn a_network_change_ends_every_dialing_files_lane()
    -> Result<(), Box<dyn std::error::Error>> {
        let (target, device, options) = files_target()?;
        let dialer = Dialer::default();
        let cancel = ConnectCancellation::new();
        let lane = |scope: u64, lane: u8| {
            dialer.connect_file_lane(
                &target,
                &target,
                &device,
                options.clone(),
                scope,
                lane,
                &cancel,
            )
        };

        let (first, second, ()) = tokio::join!(lane(1, 0), lane(2, 1), async {
            dialer.retire_network_channels();
        });
        assert!(matches!(first, Err(CloudBrowseError::Cancelled)));
        assert!(matches!(second, Err(CloudBrowseError::Cancelled)));
        // The new network admits the same visit number again.
        assert!(matches!(lane(1, 0).await, Err(CloudBrowseError::Offline)));
        Ok(())
    }

    #[tokio::test]
    async fn a_files_lane_reports_a_changed_pin_and_refuses_an_unknown_number()
    -> Result<(), Box<dyn std::error::Error>> {
        let (target, device, options) = files_target()?;
        let mut changed = target.clone();
        changed.profile.server_public_key_hex = "00".into();
        let dialer = Dialer::default();
        let cancel = ConnectCancellation::new();

        let (intact, mismatch) = tokio::join!(
            dialer.connect_file_lane(&target, &target, &device, options.clone(), 1, 0, &cancel),
            dialer.connect_file_lane(&target, &changed, &device, options.clone(), 2, 1, &cancel),
        );
        assert!(matches!(intact, Err(CloudBrowseError::Offline)));
        assert!(matches!(mismatch, Err(CloudBrowseError::IdentityChanged)));

        let unknown = harw_onion::IsolationScope::FILES_LANES;
        assert!(matches!(
            dialer
                .connect_file_lane(&target, &target, &device, options, 3, unknown, &cancel)
                .await,
            Err(CloudBrowseError::Offline)
        ));
        Ok(())
    }
}
