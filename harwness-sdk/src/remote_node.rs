use std::collections::HashMap;
use std::collections::hash_map::Entry;
#[cfg(feature = "onion")]
use std::path::PathBuf;
use std::sync::Arc;

use harw_node_transport::{
    LocalNode, NodeVerifier, PinnedPeers, TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, DirectConnector, RemoteConnection, RoutePolicy,
};
#[cfg(feature = "onion")]
use harw_session_remote::{OnionClientConfig, OnionConnector};
#[cfg(feature = "onion")]
use tokio::sync::OnceCell;

use crate::{
    ConnectionProfile, NodeCredentials, RemoteConnectError, RemoteConnectErrorKind,
    RemoteConnectStage, RemoteSource, Result, SdkError,
};

/// An enrolled caller and the reviewed pins of the nodes it can connect to.
///
/// Use one context across independently connected peers. With the optional
/// Onion runtime configured, the context and its clones share one Arti client.
#[derive(Clone)]
pub struct NodeContext {
    local: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
    #[cfg(feature = "onion")]
    onion: Option<Arc<OnionRuntime>>,
}

#[cfg(feature = "onion")]
enum OnionRuntime {
    Configured {
        config: OnionClientConfig,
        connector: OnceCell<OnionConnector>,
    },
    #[cfg(all(unix, feature = "fleet", feature = "operator-command-shared-carrier"))]
    Existing(OnionConnector),
}

impl NodeContext {
    #[cfg(feature = "onion")]
    pub(crate) fn rollover_identity(&self) -> &harw_node_transport::NodeIdentity {
        &self.local.identity
    }

    #[cfg(all(unix, feature = "fleet"))]
    pub(crate) fn fleet_caller(&self) -> &LocalNode {
        &self.local
    }

    #[cfg(all(unix, feature = "fleet"))]
    pub(crate) fn require_fleet_pin(&self, profile: &ConnectionProfile) -> Result<()> {
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(|error| RemoteConnectError::from_remote(error).into())
    }

    /// Internal platform composition using an already enrolled transport signer.
    /// Remote pins and their verification are identical to the regular constructor.
    #[cfg(any(
        feature = "operator-command-shared-carrier",
        feature = "terminal-shared-carrier"
    ))]
    #[doc(hidden)]
    pub fn from_transport_node(
        local: LocalNode,
        trusted_profiles: &[ConnectionProfile],
    ) -> Result<Self> {
        Self::new(NodeCredentials(local), trusted_profiles)
    }

    /// Internal composition using an already enrolled operator signer.
    #[cfg(feature = "operator-command")]
    #[doc(hidden)]
    pub fn from_operator_transport_node(
        local: LocalNode,
        trusted_profiles: &[ConnectionProfile],
    ) -> Result<Self> {
        Self::new(NodeCredentials(local), trusted_profiles)
    }

    #[cfg(any(
        feature = "operator-command-shared-carrier",
        feature = "terminal-shared-carrier"
    ))]
    pub(crate) fn shared_carrier_identity(&self) -> (&LocalNode, &dyn NodeVerifier) {
        (&self.local, self.verifier.as_ref())
    }

    /// Configures the enrolled caller and explicitly trusts the server key
    /// in each supplied profile. Use profiles whose keys you have verified
    /// through a trusted channel. Route selection still happens per connection.
    /// Descriptors for the same node and key can publish different routes.
    /// That key is stored once regardless of how many such descriptors are supplied.
    ///
    /// # Errors
    /// [`SdkError::RemoteConnect`] if a profile has an unusable key or the
    /// supplied profiles contain conflicting pins for the same node ID.
    pub fn new(
        credentials: NodeCredentials,
        trusted_profiles: &[ConnectionProfile],
    ) -> Result<Self> {
        let mut selected = HashMap::new();
        let mut pins = PinnedPeers::new();
        for profile in trusted_profiles {
            let node = profile.0.node_id();
            let key = profile.public_key();
            if node_key_fingerprint(key).is_none() {
                return Err(pin_mismatch());
            }
            match selected.entry(node) {
                Entry::Occupied(prior) if *prior.get() != key => return Err(pin_mismatch()),
                Entry::Occupied(_) => {}
                Entry::Vacant(slot) => {
                    slot.insert(key);
                    pins.pin(node.clone(), key.to_vec())
                        .map_err(|_| pin_mismatch())?;
                }
            }
        }
        Ok(Self {
            local: credentials.0,
            verifier: Arc::new(TranscriptWrappedVerifier::new(pins)),
            #[cfg(feature = "onion")]
            onion: None,
        })
    }

    /// Configures private, writable directories for the embedded Tor client's
    /// persistent state and directory cache. The first successful initialization
    /// happens on the multi-threaded Tokio runtime used for an Onion connect.
    /// Established Onion streams retain the client independently of this context.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn with_onion_storage(
        mut self,
        state_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        self.onion = Some(Arc::new(OnionRuntime::Configured {
            config: OnionClientConfig::new(state_dir, cache_dir),
            connector: OnceCell::new(),
        }));
        self
    }

    /// Internal platform composition using the application's existing Arti
    /// owner. Node authentication still uses this context's enrolled caller
    /// and reviewed peer pins.
    #[cfg(all(unix, feature = "fleet", feature = "operator-command-shared-carrier"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_existing_onion_client(mut self, client: Arc<harw_onion::OnionClient>) -> Self {
        let connector =
            OnionConnector::with_client(self.local.clone(), self.verifier.clone(), client);
        self.onion = Some(Arc::new(OnionRuntime::Existing(connector)));
        self
    }

    pub(crate) async fn connect(
        &self,
        profile: &ConnectionProfile,
        route: RoutePolicy,
        options: ConnectOptions,
    ) -> Result<(RemoteConnection, RemoteSource)> {
        let cancel = ConnectCancellation::new();
        let direct = DirectConnector::new(self.local.clone(), self.verifier.clone());
        let connection = match route {
            RoutePolicy::DirectOptIn => direct.connect(&profile.0, route, options, &cancel).await,
            #[cfg(feature = "onion")]
            RoutePolicy::OnionOnly => {
                if profile.0.onion().is_none() {
                    return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                        RemoteConnectStage::Configuration,
                        RemoteConnectErrorKind::MissingRoute,
                    )));
                }
                direct
                    .validate_profile_pin(&profile.0)
                    .map_err(RemoteConnectError::from_remote)?;
                let connector = self.onion_connector().await?;
                Box::pin(connector.connect(&profile.0, route, options, &cancel)).await
            }
            _ => {
                return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                    RemoteConnectStage::Configuration,
                    RemoteConnectErrorKind::UnsupportedRoute,
                )));
            }
        }
        .map_err(RemoteConnectError::from_remote)?;
        let node = connection
            .authenticated_node()
            .filter(|node| *node == profile.0.node_id())
            .ok_or_else(pin_mismatch)?;
        let fingerprint = node_key_fingerprint(profile.public_key()).ok_or_else(pin_mismatch)?;
        let source = RemoteSource::authenticated(node.as_str().to_owned(), fingerprint);
        Ok((connection, source))
    }

    /// Select a pinned client-plane node for independently admitted human commands.
    /// The selected connection profile must declare an Onion locator and match the context pin.
    #[cfg(feature = "operator-command")]
    pub fn operator_commands(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<crate::OperatorCommandClient> {
        if profile.0.onion().is_none() {
            return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingRoute,
            )));
        }
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(RemoteConnectError::from_remote)?;
        let source = crate::operator_command::ReceiptSource::new(
            profile.node_id(),
            node_key_fingerprint(profile.public_key()).ok_or_else(pin_mismatch)?,
            self.local.node_id().as_str(),
            node_key_fingerprint(&self.local.identity.public_key).ok_or_else(pin_mismatch)?,
        )
        .map_err(|_| pin_mismatch())?;
        Ok(crate::operator_command::OperatorCommandClient::new(
            self.clone(),
            profile.clone(),
            source,
        ))
    }

    /// Selects one pinned Onion node and this context's enrolled identity for
    /// independently authorized terminal connections. Clones of the returned
    /// client can use terminal references observed by that client.
    ///
    /// # Errors
    /// The profile must publish an Onion locator and match the trusted pin.
    #[cfg(feature = "terminal")]
    pub fn terminal(&self, profile: &ConnectionProfile) -> Result<crate::TerminalClient> {
        if profile.0.onion().is_none() {
            return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingRoute,
            )));
        }
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(RemoteConnectError::from_remote)?;
        Ok(crate::terminal::TerminalClient::new(
            self.clone(),
            profile.clone(),
        ))
    }

    /// Select an isolated DoD client for this reviewed Onion profile.
    /// The connection negotiates only observation and explicitly granted DoD features.
    ///
    /// # Errors
    /// The profile must declare an Onion locator and match the current context pin.
    #[cfg(feature = "onion")]
    pub fn dod(&self, profile: &ConnectionProfile) -> Result<crate::DodClient> {
        if profile.0.onion().is_none() {
            return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingRoute,
            )));
        }
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(RemoteConnectError::from_remote)?;
        Ok(crate::DodClient::new(profile.clone(), self.clone()))
    }

    /// Select a separately granted presentation reader on this pinned Client
    /// Onion profile.
    #[cfg(feature = "onion")]
    pub fn assistant_presentation(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<crate::AssistantPresentationClient> {
        if profile.0.onion().is_none() {
            return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingRoute,
            )));
        }
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(RemoteConnectError::from_remote)?;
        Ok(crate::AssistantPresentationClient::new(
            self.clone(),
            profile.clone(),
        ))
    }

    /// Select a pinned Onion publisher for independently granted Cloud Files.
    ///
    /// # Errors
    /// The profile must declare an Onion locator and match the current context pin.
    #[cfg(feature = "cloud-files")]
    pub fn cloud_files(&self, profile: &ConnectionProfile) -> Result<crate::CloudFilesClient> {
        if profile.0.onion().is_none() {
            return Err(SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingRoute,
            )));
        }
        DirectConnector::new(self.local.clone(), self.verifier.clone())
            .validate_profile_pin(&profile.0)
            .map_err(RemoteConnectError::from_remote)?;
        Ok(crate::CloudFilesClient::new(profile.clone(), self.clone()))
    }

    #[cfg(feature = "onion")]
    pub(crate) async fn onion_connector(&self) -> Result<&OnionConnector> {
        let runtime = self.onion.as_ref().ok_or_else(|| {
            SdkError::RemoteConnect(RemoteConnectError::new(
                RemoteConnectStage::Configuration,
                RemoteConnectErrorKind::MissingOnionStorage,
            ))
        })?;
        match runtime.as_ref() {
            OnionRuntime::Configured { config, connector } => {
                connector
                    .get_or_try_init(|| async {
                        OnionConnector::launch(self.local.clone(), self.verifier.clone(), config)
                            .map_err(RemoteConnectError::from_remote)
                    })
                    .await
            }
            #[cfg(all(unix, feature = "fleet", feature = "operator-command-shared-carrier"))]
            OnionRuntime::Existing(connector) => Ok(connector),
        }
    }
}

impl std::fmt::Debug for NodeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeContext")
            .field("node_id", &self.local.node_id().as_str())
            .finish_non_exhaustive()
    }
}

fn pin_mismatch() -> SdkError {
    SdkError::RemoteConnect(RemoteConnectError::new(
        RemoteConnectStage::Trust,
        RemoteConnectErrorKind::PinMismatch,
    ))
}
