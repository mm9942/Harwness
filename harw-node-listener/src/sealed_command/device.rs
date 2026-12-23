//! Commands of this machine itself for a device whose message this process
//! handles, for example with the assistant.
//!
//! There is no connection here that proves the device. The caller took its
//! tenant, id, node and key from the authenticated message. They only select
//! the enrolment, which is read again for each port and again directly before
//! each start. Everything else is the command authority of the ingress.

use std::sync::{Arc, OnceLock, Weak};

use harw_cloud_files::{HostCommandPort, HostPeer};
use harw_node_transport::{AuthenticatedPeer, PROTOCOL_VERSION};
use harw_session_host::listeners::ListenerAdmission;
use harw_session_host::{ClientIdentity, ConnectionId, SessionHost};
use tokio::sync::watch;

use super::SealedCommands;
use crate::operator_command::{CommandCaller, CommandConnection, caller_of};
use crate::owner_execution::OwnerConnection;
use crate::{ClientStreamScope, NodeListener, UpgradeHandler};

/// Commands of this machine for a device whose message this process handles.
#[derive(Clone)]
pub struct DeviceCommands {
    /// Weak: it must not keep the host or the locked command journal after the
    /// gateway.
    handler: Weak<UpgradeHandler>,
    admission: Arc<OnceLock<ListenerAdmission>>,
}

impl NodeListener {
    /// The mounted operator commands for devices without a connection of their
    /// own here. `None` without mounted operator commands.
    #[must_use]
    pub fn device_commands(&self) -> Option<DeviceCommands> {
        self.handler.commands.get()?;
        Some(DeviceCommands {
            handler: Arc::downgrade(&self.handler),
            admission: Arc::clone(&self.admission),
        })
    }
}

impl DeviceCommands {
    /// The commands that `sender` may run now. `sender` comes from the
    /// authenticated message, never from its text. Make a new port for each
    /// message.
    ///
    /// `None` if the gateway is not serving, has no operator commands or does
    /// not know exactly this device. Every call of the port asks for the
    /// command grants again. The right ends when the device is revoked or
    /// changes its role, and with the listener of this gateway. The port never
    /// offers or accepts a shell line.
    pub async fn port(&self, sender: &HostPeer) -> Option<Arc<dyn HostCommandPort>> {
        let handler = self.handler.upgrade()?;
        let service = Arc::clone(handler.commands.get()?);
        let admission = self.admission.get()?.clone();
        let (caller, identity) = device(&handler, service.requires_owner(), sender).await?;
        // The exact registration of this gateway, never one that replaces it.
        let scope = Arc::new(ClientStreamScope {
            admission,
            onion: None,
            #[cfg(feature = "onion-rollover")]
            rollover: None,
        });
        let (open, closed) = watch::channel(false);
        let fence = Arc::new(OnceLock::new());
        let visit = DeviceVisit {
            host: Arc::clone(&handler.host),
            identity: identity.clone(),
            _open: open,
            _fence: Arc::clone(&fence),
        };
        let connection = CommandConnection {
            service,
            caller,
            identity,
            host: Arc::clone(&handler.host),
            mapper: Arc::clone(&handler.mapper),
            scope,
            closed,
        };
        // The method call moves the whole visit into the closure. A field alone
        // would leave the rest here, and the authority would see it closed.
        let (commands, guard) = SealedCommands::new(connection, false, move || visit.is_current());
        if let Some(guard) = guard {
            let _ = fence.set(guard);
        }
        Some(commands)
    }
}

/// The present enrolment of `sender`. `None` unless it is exactly this human
/// device with exactly this pinned key.
async fn device(
    handler: &UpgradeHandler,
    requires_owner: bool,
    sender: &HostPeer,
) -> Option<(CommandCaller, ClientIdentity)> {
    // The device proved its node on the connection that brought the message.
    // Here the node only selects the enrolment.
    let peer = AuthenticatedPeer {
        node_id: sender.end.node.clone(),
        protocol_version: PROTOCOL_VERSION,
    };
    let connection = ConnectionId::next();
    let identity = handler.mapper.map(&peer, connection).await.ok()?;
    if identity.tenant.as_ref()?.as_str() != sender.tenant
        || identity.device.as_ref()?.as_str() != sender.device
        || identity.validate().is_err()
        || handler.host.identity_is_revoked(&identity)
    {
        return None;
    }
    let caller = caller_of(
        requires_owner,
        &sender.end.node,
        Some(sender.end.fingerprint),
        connection,
        &identity,
    )?;
    Some((caller, identity))
}

/// Stands in for the connection of a device that has none here. A command that
/// still runs holds it too, so it does not end with the message.
struct DeviceVisit {
    host: Arc<SessionHost>,
    identity: ClientIdentity,
    /// Without it the authority sees a closed connection.
    _open: watch::Sender<bool>,
    /// Fences a staged owner release once nobody holds the authority.
    _fence: Arc<OnceLock<OwnerConnection>>,
}

impl DeviceVisit {
    /// Asked while the grant policy is locked, so it must not take the decision
    /// lock of the host.
    fn is_current(&self) -> bool {
        !self.host.identity_is_revoked(&self.identity)
    }
}

#[cfg(test)]
mod tests;
