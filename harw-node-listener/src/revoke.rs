//! Revocation (W00 §7, REV-01/REV-02, S08).
//!
//! Revocation closes current authority: mark the registry record revoked,
//! refuse new handshakes, close the active WS connection(s), drop queued
//! inputs of that device, revoke SecurityHub contexts, audit. A test that
//! only proves "reconnect is refused" is insufficient.
//!
//! [`HostRevoker`] does, in this order: (1) `SessionHost::revoke_device`
//! (refuse new calls, close attached streams with `Revoked`, drop queued
//! inputs, cancel tool calls), (2) mark the registry record revoked when a
//! registry is configured, (3) close the device's live WebSocket
//! connections through the [`LiveConnections`] table the listener shares,
//! including connections that have no session attached (the host alone only
//! closes attached streams).
//!
//! Honest limits: the host does not report how many queued inputs it
//! dropped, and the listener owns no SecurityHub contexts, so
//! [`RevocationReport::inputs_dropped`] and
//! [`RevocationReport::contexts_revoked`] are `0` here. Audit emission is
//! the caller's (the report is what it audits).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use harw_protocol::channel::ClientChannel;
use harw_session_host::{ConnectionId, SessionHost};
use harw_types::DeviceId;
use tokio::sync::watch;

use crate::ListenerError;
use crate::identity::DeviceRegistry;

#[cfg(test)]
mod client_domains;

/// How long a still-open connection is given to receive the host's own
/// `Revoked` close (attached streams) before the listener closes it.
pub const REVOKE_GRACE: Duration = Duration::from_millis(250);

/// Client connections of one device over all channels.
const CONNECTIONS_PER_DEVICE: usize = 24;
/// Four attached windows, the directory and their planned renewals. This table
/// also exists in builds without the optional broker that shares the limit.
const TERMINAL_CONNECTIONS: usize = 8;
#[cfg(all(target_os = "linux", feature = "onion-terminal"))]
const _: () = assert!(TERMINAL_CONNECTIONS == harw_terminal::TerminalService::SOCKETS_PER_DEVICE);

/// What one revocation did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevocationReport {
    /// Live connections closed with `Revoked`.
    pub connections_closed: usize,
    /// Queued inputs of the device dropped.
    pub inputs_dropped: usize,
    /// Security contexts revoked.
    pub contexts_revoked: usize,
}

/// Revokes a device's authority everywhere it is live.
pub trait RevocationSink: Send + Sync {
    /// Revoke `device`.
    ///
    /// # Errors
    /// Registry, host or audit failures.
    fn revoke_device(&self, device: &DeviceId) -> Result<RevocationReport, ListenerError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveLane {
    Client(ClientChannel),
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    ManagedOwnerStatus,
}

struct Live {
    device: DeviceId,
    lane: LiveLane,
    close: Arc<watch::Sender<bool>>,
}

/// Live WebSocket connections of this listener, by device. Cheap to clone;
/// clones share the table.
#[derive(Clone, Default)]
pub struct LiveConnections {
    inner: Arc<Mutex<HashMap<ConnectionId, Live>>>,
}

impl std::fmt::Debug for LiveConnections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveConnections")
            .field("len", &self.len())
            .finish()
    }
}

impl LiveConnections {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn table(&self) -> MutexGuard<'_, HashMap<ConnectionId, Live>> {
        match self.inner.lock() {
            Ok(guard) => guard,
            // A poisoned table is still a correct table of senders.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Track `connection` of `device`; the receiver flips to `true` when it
    /// must close.
    #[must_use]
    pub fn register(&self, connection: ConnectionId, device: DeviceId) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        self.table().insert(
            connection,
            Live {
                device,
                lane: LiveLane::Client(ClientChannel::Session),
                close: Arc::new(tx),
            },
        );
        rx
    }

    /// Reserve an authenticated device/channel slot through actual upgrade
    /// lifetime. Counts share the existing exact revocation table.
    pub(crate) fn register_channel(
        &self,
        connection: ConnectionId,
        device: DeviceId,
        channel: ClientChannel,
    ) -> Option<watch::Receiver<bool>> {
        let mut table = self.table();
        let mut total = 0;
        let mut selected = 0;
        let mut sessions = 0usize;
        let mut job_control = false;
        let mut decision = false;
        for row in table.values().filter(|row| row.device == device) {
            match row.lane {
                LiveLane::Client(current) => {
                    total += 1;
                    selected += usize::from(current == channel);
                    sessions += usize::from(current == ClientChannel::Session);
                    job_control |= current == ClientChannel::JobControl;
                    decision |= current == ClientChannel::DodAction;
                }
                #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
                LiveLane::ManagedOwnerStatus => {}
            }
        }
        let channel_limit = match channel {
            // Live alerts, issuer binding, a local summary and a short-lived
            // wake visit can overlap. Keep the aggregate cap and reserves.
            ClientChannel::Dod => 4,
            ClientChannel::DodAction => 2,
            ClientChannel::Files => 4,
            ClientChannel::Session => 8,
            ClientChannel::Terminal => TERMINAL_CONNECTIONS,
            _ => 2,
        };
        // Account for this new visit before reserving any missing interactive
        // capacity. Bulk readers cannot lock out control or decision receipts.
        let remaining = 2usize
            .saturating_sub(sessions + usize::from(channel == ClientChannel::Session))
            + usize::from(!job_control && channel != ClientChannel::JobControl)
            + usize::from(!decision && channel != ClientChannel::DodAction);
        if total + 1 + remaining > CONNECTIONS_PER_DEVICE
            || selected >= channel_limit
            || table.contains_key(&connection)
        {
            return None;
        }
        let (tx, rx) = watch::channel(false);
        table.insert(
            connection,
            Live {
                device,
                lane: LiveLane::Client(channel),
                close: Arc::new(tx),
            },
        );
        Some(rx)
    }

    /// One independent read-only visit per device, outside the Chat slots.
    #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
    pub(crate) fn register_managed_owner_status(
        &self,
        connection: ConnectionId,
        device: DeviceId,
    ) -> Option<watch::Receiver<bool>> {
        let mut table = self.table();
        if table.contains_key(&connection)
            || table
                .values()
                .any(|entry| entry.device == device && entry.lane == LiveLane::ManagedOwnerStatus)
        {
            return None;
        }
        let (sender, receiver) = watch::channel(false);
        table.insert(
            connection,
            Live {
                device,
                lane: LiveLane::ManagedOwnerStatus,
                close: Arc::new(sender),
            },
        );
        Some(receiver)
    }

    /// Forget `connection`.
    pub fn unregister(&self, connection: ConnectionId) {
        self.table().remove(&connection);
    }

    /// Tracked client connections by channel. It names no device.
    pub(crate) fn open_by_channel(&self) -> HashMap<ClientChannel, u64> {
        let mut open = HashMap::new();
        for row in self.table().values() {
            match row.lane {
                LiveLane::Client(channel) => *open.entry(channel).or_insert(0) += 1,
                #[cfg(all(target_os = "linux", feature = "onion-rollover"))]
                LiveLane::ManagedOwnerStatus => {}
            }
        }
        open
    }

    /// Number of tracked connections.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table().len()
    }

    /// True when nothing is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table().is_empty()
    }

    /// Tracked connections of `device`.
    #[must_use]
    pub fn count_for(&self, device: &DeviceId) -> usize {
        self.table()
            .values()
            .filter(|live| &live.device == device)
            .count()
    }

    fn senders_for(&self, device: &DeviceId) -> Vec<Arc<watch::Sender<bool>>> {
        self.table()
            .values()
            .filter(|live| &live.device == device)
            .map(|live| Arc::clone(&live.close))
            .collect()
    }

    /// Close every tracked connection (listener shutdown).
    pub fn close_all(&self) {
        for live in self.table().values() {
            live.close.send_replace(true);
        }
    }
}

/// Revoker that drives a [`SessionHost`] (live streams, queued inputs) and
/// the device registry.
pub struct HostRevoker {
    host: Arc<SessionHost>,
    live: LiveConnections,
    registry: Option<DeviceRegistry>,
    grace: Duration,
}

impl HostRevoker {
    /// Revoker for `host`. It tracks no listener connections of its own;
    /// use [`HostRevoker::with_live`] (or `NodeListener::revoker`) to also
    /// close unattached WebSocket connections.
    #[must_use]
    pub fn new(host: Arc<SessionHost>) -> Self {
        Self {
            host,
            live: LiveConnections::new(),
            registry: None,
            grace: REVOKE_GRACE,
        }
    }

    /// Share the listener's live-connection table.
    #[must_use]
    pub fn with_live(mut self, live: LiveConnections) -> Self {
        self.live = live;
        self
    }

    /// Also mark the device revoked in the registry under `state_dir`, so
    /// new handshakes are refused by the mapper.
    #[must_use]
    pub fn with_registry(mut self, state_dir: &Path) -> Self {
        self.registry = Some(DeviceRegistry::new(state_dir));
        self
    }

    /// Authenticated live and detached creator identities retained by the host.
    #[must_use]
    pub fn authenticated_identities(&self) -> Vec<harw_session_host::ClientIdentity> {
        self.host.authenticated_identities()
    }

    /// Cut existing authority after a policy edit, without banning the device
    /// or changing its registry. A fresh authentication may use its new policy.
    pub fn invalidate_device_policy(&self, device: &DeviceId) -> usize {
        self.host.invalidate_device_policy(device);
        let senders = self.live.senders_for(device);
        for sender in &senders {
            sender.send_replace(true);
        }
        senders.len()
    }

    /// Override the close grace (tests).
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }
}

impl RevocationSink for HostRevoker {
    fn revoke_device(&self, device: &DeviceId) -> Result<RevocationReport, ListenerError> {
        // Host first: authority is cut before anything fallible runs.
        self.host.revoke_device(device);
        let registry_result = match &self.registry {
            Some(registry) => registry.mark_revoked(device).map(|_| ()),
            None => Ok(()),
        };
        let senders = self.live.senders_for(device);
        let connections_closed = senders.len();
        let close = move || {
            for sender in &senders {
                sender.send_replace(true);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if !self.grace.is_zero() => {
                let grace = self.grace;
                handle.spawn(async move {
                    tokio::time::sleep(grace).await;
                    close();
                });
            }
            _ => close(),
        }
        registry_result?;
        Ok(RevocationReport {
            connections_closed,
            inputs_dropped: 0,
            contexts_revoked: 0,
        })
    }
}
