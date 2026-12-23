//! A bounded observe-only DoD session under the active Onion bearer.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harw_protocol::channel::ClientChannel;
use harw_protocol::session_wire::HelloAck;
use harw_session_remote::{ConnectFailureKind, RemotePort};

use super::route::DodChannelLease;
use tokio::sync::Mutex;

use super::{
    Backend, ClientCaps, ConnectOptions, Link, LinkIssue, MobileCore, MobileError, PortError,
    PortFuture, SessionPort, ValidatedProfile, features,
};
use crate::ConnectionRoute;

#[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
pub(crate) mod wake;

const DIAL_DEADLINE: Duration = Duration::from_secs(20);
const REQUEST_DEADLINE: Duration = Duration::from_secs(12);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) struct DodLink {
    generation: u64,
    profile: ValidatedProfile,
    dedicated_only: bool,
    connection: Mutex<DodConnection>,
    decision: Mutex<DodConnection>,
    #[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
    wake: Mutex<()>,
}

#[derive(Default)]
struct DodConnection {
    port: Option<RemotePort>,
    lease: DodChannelLease,
}

impl DodLink {
    pub(super) fn new(
        route: ConnectionRoute,
        profile: &ValidatedProfile,
        backend: &Backend,
    ) -> Option<Self> {
        let dedicated_only = backend.managed_rollover();
        if route != ConnectionRoute::Onion
            || profile.onion.is_none()
            || (!dedicated_only && !has_feature(backend.ack(), features::DOD_READ_V1))
        {
            return None;
        }
        Some(Self {
            generation: NEXT_GENERATION
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                    value.checked_add(1)
                })
                .ok()?,
            profile: profile.clone(),
            dedicated_only,
            connection: Mutex::new(DodConnection::default()),
            decision: Mutex::new(DodConnection::default()),
            #[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
            wake: Mutex::new(()),
        })
    }

    /// The DoD side of a planned Session successor. It keeps the generation
    /// and the open streams while they belong to the same route authority, so
    /// DoD screens do not reload.
    pub(super) fn renewed(
        previous: Option<&Arc<Self>>,
        route: ConnectionRoute,
        profile: &ValidatedProfile,
        backend: &Backend,
    ) -> Option<Arc<Self>> {
        let next = Self::new(route, profile, backend)?;
        Some(
            previous
                .filter(|previous| {
                    previous.dedicated_only == next.dedicated_only
                        && previous.profile.same_route_authority(&next.profile)
                })
                .cloned()
                .unwrap_or_else(|| Arc::new(next)),
        )
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for DodLink {
    fn drop(&mut self) {
        retire(&mut self.connection.get_mut().port);
        retire(&mut self.decision.get_mut().port);
    }
}

fn retire(slot: &mut Option<RemotePort>) {
    if let Some(port) = slot.take() {
        port.connection().abort_transport();
    }
}

fn has_feature(hello: &HelloAck, feature: &str) -> bool {
    hello.features.iter().any(|name| name == feature)
}

pub(super) const DOD_FEATURES: &[&str] = &[
    features::DOD_READ_V1,
    features::DOD_VERDICTS_V1,
    features::DOD_HISTORY_V1,
    features::DOD_FEED_V1,
    features::DOD_INBOX_V1,
    features::DOD_ASSIGNED_V1,
    features::DOD_ASSIGNED_DETAIL_V1,
    features::DOD_ANSWER_V1,
    features::DOD_ANSWER_RECEIPT_V1,
    features::DOD_INBOX_PAGES_V1,
];

fn unavailable() -> MobileError {
    MobileError::Transport {
        detail: "DoD stream unavailable".into(),
    }
}

fn denied() -> MobileError {
    MobileError::Denied {
        detail: "DoD capability unavailable".into(),
    }
}

impl MobileCore {
    pub(crate) fn dod_call<T, F>(
        &self,
        generation: u64,
        feature: &'static str,
        call: F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort, &'a HelloAck) -> PortFuture<'a, T> + Send + 'static,
    {
        let link = {
            let state = self.shared.state();
            let link = state.active()?;
            let dod = link
                .dod
                .as_ref()
                .filter(|dod| dod.generation() == generation)
                .ok_or(MobileError::Disconnected)?;
            // Check the expected publication and profile under the same lock
            // that owns the actual authenticated primary link.
            if !state
                .profile
                .as_ref()
                .is_some_and(|profile| profile.same_route_authority(&dod.profile))
            {
                return Err(MobileError::Disconnected);
            }
            // The managed Session listener deliberately omits DoD from its hello.
            // Its dedicated authenticated channel must grant every requested feature.
            if !dod.dedicated_only && !has_feature(link.backend.ack(), feature) {
                return Err(denied());
            }
            link
        };
        let shared = self.shared.clone();
        let local = self.local.clone();
        let mut options = ConnectOptions::new(&self.enrollment.label);
        options.requested_caps = Some(ClientCaps::OBSERVE);
        let action = matches!(
            feature,
            features::DOD_ANSWER_V1 | features::DOD_ANSWER_RECEIPT_V1
        );
        let offered = if action {
            ClientChannel::DodAction.domain_features()
        } else {
            DOD_FEATURES
        };
        options.features = offered.iter().map(|name| (*name).to_owned()).collect();
        self.run(async move {
            let dod = link.dod.as_ref().ok_or(MobileError::Disconnected)?;
            let slot = if action { &dod.decision } else { &dod.connection };
            let mut connection = slot.try_lock().map_err(|_| MobileError::Busy {
                detail: "DoD request already in progress".into(),
            })?;
            if let Some(port) = connection.port.as_ref() {
                if port.connection().route_retired() {
                    retire(&mut connection.port);
                } else {
                    report_bearer_revocation(&link, port)?;
                }
            }
            let current = &mut *connection;
            if let Some(port) = current.port.as_ref().filter(|port| {
                port.connection().renewal_due() || port.connection().superseded()
            }) {
                // The channel manager may still answer with this connection.
                // Only a proven successor replaces it, and a failed one says
                // nothing about the stream that still works. The replaced port
                // has no call pending: this slot is locked.
                let renewed = tokio::select! {
                    biased;
                    () = link.stop.cancelled() => return Err(MobileError::Disconnected),
                    result = tokio::time::timeout(DIAL_DEADLINE, shared.dialer.connect_dod_session(
                        &dod.profile, &local, options.clone(), dod.generation(), &link.stop, &mut current.lease, action,
                    )) => result,
                };
                let successor = renewed.ok().and_then(Result::ok).filter(|next| {
                    !std::ptr::eq(Arc::as_ptr(next), port.connection())
                        && next.hello_ack().host_epoch == link.backend.host_epoch()
                        && has_feature(next.hello_ack(), features::DOD_READ_V1)
                });
                match successor {
                    Some(next) => current.port = Some(RemotePort::from_shared(next)),
                    None => port.connection().renewal_failed(),
                }
            }
            if connection.port.is_none() {
                // This is a separate WS stream over the same protected/shared
                // Arti client, with the original node pin and device key.
                let connected = tokio::select! {
                    biased;
                    () = link.stop.cancelled() => return Err(MobileError::Disconnected),
                    result = tokio::time::timeout(DIAL_DEADLINE, shared.dialer.connect_dod_session(
                        &dod.profile, &local, options, dod.generation(), &link.stop, &mut connection.lease, action,
                    )) => result,
                }
                .map_err(|_| unavailable())?;
                let connected = match connected {
                    Ok(connected) => connected,
                    Err(error) => match error.kind() {
                        // Failed negotiation cannot attest revocation of the
                        // primary bearer. Its own authenticated link owns that lifecycle.
                        ConnectFailureKind::AuthorityRevoked | ConnectFailureKind::AuthorityDenied |
                        ConnectFailureKind::UnsupportedRoute => return Err(denied()),
                        ConnectFailureKind::Cancelled => return Err(MobileError::Disconnected),
                        _ => return Err(unavailable()),
                    },
                };
                let hello = connected.hello_ack();
                if hello.host_epoch != link.backend.host_epoch()
                    || !has_feature(hello, features::DOD_READ_V1)
                {
                    connected.abort_transport();
                    return Err(denied());
                }
                connection.port = Some(RemotePort::from_shared(connected));
            }

            let port = connection.port.as_ref().ok_or_else(unavailable)?;
            let hello = port.connection().hello_ack();
            if !has_feature(hello, feature) {
                return Err(denied());
            }
            let result = tokio::select! {
                biased;
                () = link.stop.cancelled() => return Err(MobileError::Disconnected),
                result = tokio::time::timeout(REQUEST_DEADLINE, call(port, hello)) => result,
            };
            if !shared.state().same_link(&link) || port.connection().route_retired() {
                retire(&mut connection.port);
                return Err(MobileError::Disconnected);
            }
            report_bearer_revocation(&link, port)?;
            let result = match result {
                Ok(Ok(reply)) => Ok(reply),
                // This RPC error can describe just the optional feature.
                Ok(Err(PortError::Revoked)) => Err(denied()),
                Ok(Err(error @ (PortError::Transport(_) | PortError::Protocol(_)))) => {
                    retire(&mut connection.port);
                    Err(error.into())
                }
                Ok(Err(error)) => Err(error.into()),
                Err(_) => {
                    // Dropping the optional stream bounds pending allocations
                    // without deleting live request IDs from the main session.
                    retire(&mut connection.port);
                    Err(unavailable())
                }
            };
            if !shared.state().same_link(&link) {
                retire(&mut connection.port);
                return Err(MobileError::Disconnected);
            }
            result
        })
    }
}

fn report_bearer_revocation(link: &Link, port: &RemotePort) -> Result<(), MobileError> {
    if port.connection().peer_revoked() {
        link.fail(LinkIssue::revoked());
        return Err(MobileError::Revoked);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The action visit is a closed list and would lose its whole hello.
    #[test]
    fn history_is_offered_once_and_only_on_the_read_visit() {
        let offered = |names: &[&str]| {
            names
                .iter()
                .filter(|name| **name == features::DOD_HISTORY_V1)
                .count()
        };
        assert_eq!(offered(DOD_FEATURES), 1);
        assert_eq!(offered(ClientChannel::DodAction.domain_features()), 0);
    }
}
