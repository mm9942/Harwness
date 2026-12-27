use std::any::Any;
use std::sync::Arc;

use harw_protocol::SessionPort;
use harw_protocol::session_wire::{ClientCaps, HelloAck};
use harw_session_remote::RemotePort;

/// Which kind of host a [`Backend`] talks to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackendKind {
    Remote,
    #[cfg_attr(not(feature = "local-host"), allow(dead_code))]
    Local,
}

/// A connected session host: the port used for requests plus the handshake
/// result. Field order is drop order: the port drops before the guard, so the
/// guard (for example an on-device host handle) outlives every user of the port.
pub(crate) struct Backend {
    port: Arc<dyn SessionPort>,
    remote: Option<Arc<RemotePort>>,
    ack: HelloAck,
    kind: BackendKind,
    managed_rollover: bool,
    #[cfg(feature = "local-host")]
    pub(crate) hybrid_model: Option<Arc<crate::local::SwitchingModel>>,
    #[cfg(feature = "local-host")]
    pub(crate) local_home: Option<crate::home::AppHome>,
    _guard: Option<Box<dyn Any + Send + Sync>>,
}

impl Backend {
    /// Wraps an established remote connection.
    pub(crate) fn remote(port: RemotePort) -> Self {
        let ack = port.connection().hello_ack().clone();
        let port = Arc::new(port);
        Self {
            port: port.clone(),
            remote: Some(port),
            ack,
            kind: BackendKind::Remote,
            managed_rollover: false,
            #[cfg(feature = "local-host")]
            hybrid_model: None,
            #[cfg(feature = "local-host")]
            local_home: None,
            _guard: None,
        }
    }

    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    pub(crate) fn remote_managed(port: RemotePort) -> Self {
        let ack = port.connection().hello_ack().clone();
        let port = Arc::new(port);
        Self {
            port: port.clone(),
            remote: Some(port),
            ack,
            kind: BackendKind::Remote,
            managed_rollover: true,
            #[cfg(feature = "local-host")]
            hybrid_model: None,
            #[cfg(feature = "local-host")]
            local_home: None,
            _guard: None,
        }
    }

    /// Wraps an on-device host port. `guard` keeps the host alive until the
    /// backend drops.
    #[cfg_attr(not(feature = "local-host"), allow(dead_code))]
    pub(crate) fn local(
        port: Arc<dyn SessionPort>,
        ack: HelloAck,
        guard: Box<dyn Any + Send + Sync>,
    ) -> Self {
        Self {
            port,
            remote: None,
            ack,
            kind: BackendKind::Local,
            managed_rollover: false,
            #[cfg(feature = "local-host")]
            hybrid_model: None,
            #[cfg(feature = "local-host")]
            local_home: None,
            _guard: Some(guard),
        }
    }

    pub(crate) fn port(&self) -> &dyn SessionPort {
        self.port.as_ref()
    }

    // Crate-private. The application owner also checks the active Link by
    // pointer, profile/policy epochs, installation and authenticated server.
    #[cfg(feature = "paired-app-owner")]
    pub(crate) fn app_owner_port(&self) -> Option<Arc<RemotePort>> {
        self.remote.as_ref().filter(|port| port.uses_isolated_domains()).cloned()
    }

    /// Only authenticated Onion visits opt into separate application ports.
    pub(crate) fn isolated_anchor(&self) -> Option<&harw_session_remote::RemoteConnection> {
        self.remote
            .as_ref()
            .filter(|port| port.uses_isolated_domains())
            .map(|port| port.connection())
    }

    pub(crate) fn peer_revoked(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|port| port.connection().peer_revoked())
    }

    /// Largest request the remote connection sends; `None` for the on-device host.
    pub(crate) fn max_message_bytes(&self) -> Option<usize> {
        self.remote
            .as_ref()
            .map(|port| port.connection().max_message_bytes())
    }

    pub(crate) async fn wait_for_peer_revocation(&self) {
        match &self.remote {
            Some(port) => port.connection().wait_for_peer_revocation().await,
            None => std::future::pending().await,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn ack(&self) -> &HelloAck {
        &self.ack
    }

    pub(crate) fn managed_rollover(&self) -> bool {
        self.managed_rollover
    }

    pub(crate) fn granted(&self) -> ClientCaps {
        self.ack.granted
    }

    pub(crate) fn host_epoch(&self) -> u64 {
        self.ack.host_epoch
    }

    pub(crate) fn features(&self) -> &[String] {
        &self.ack.features
    }

    pub(crate) fn kind(&self) -> BackendKind {
        self.kind
    }
}
