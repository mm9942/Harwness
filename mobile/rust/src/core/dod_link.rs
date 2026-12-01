//! A bounded observe-only DoD session under the active Onion bearer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harw_protocol::session_wire::HelloAck;
use harw_session_remote::RemotePort;
use tokio::sync::Mutex;

use super::{
    ClientCaps, ConnectOptions, Link, LinkIssue, MobileCore, MobileError, PortError, PortFuture,
    SessionPort, ValidatedProfile, features,
};
use crate::ConnectionRoute;

const DIAL_DEADLINE: Duration = Duration::from_secs(20);
const REQUEST_DEADLINE: Duration = Duration::from_secs(12);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) struct DodLink {
    generation: u64,
    profile: ValidatedProfile,
    port: Mutex<Option<RemotePort>>,
}

impl DodLink {
    pub(super) fn new(
        route: ConnectionRoute,
        profile: &ValidatedProfile,
        hello: &HelloAck,
    ) -> Option<Self> {
        if route != ConnectionRoute::Onion
            || profile.onion.is_none()
            || !has_feature(hello, features::DOD_READ_V1)
        {
            return None;
        }
        Some(Self {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            profile: profile.clone(),
            port: Mutex::new(None),
        })
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for DodLink {
    fn drop(&mut self) {
        retire(self.port.get_mut());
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
    features::DOD_FEED_V1,
    features::DOD_INBOX_V1,
    features::DOD_ANSWER_V1,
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
            if !has_feature(link.backend.ack(), feature) {
                return Err(denied());
            }
            link
        };
        let shared = self.shared.clone();
        let local = self.local.clone();
        let mut options = ConnectOptions::new(&self.enrollment.label);
        options.requested_caps = Some(ClientCaps::OBSERVE);
        options.features = DOD_FEATURES.iter().map(|name| (*name).to_owned()).collect();
        self.run(async move {
            let dod = link.dod.as_ref().ok_or(MobileError::Disconnected)?;
            let mut slot = dod.port.try_lock().map_err(|_| MobileError::Busy {
                detail: "DoD request already in progress".into(),
            })?;
            if let Some(port) = slot.as_ref() {
                report_bearer_revocation(&link, port)?;
            }
            if slot.is_none() {
                // This is a separate WS stream over the same protected/shared
                // Arti client, with the original node pin and device key.
                let connected = tokio::select! {
                    biased;
                    () = link.stop.cancelled() => return Err(MobileError::Disconnected),
                    result = tokio::time::timeout(DIAL_DEADLINE, shared.dialer.connect_dod_session(
                        &dod.profile, &local, options, dod.generation(), &link.stop,
                    )) => result,
                }
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
                let hello = connected.hello_ack();
                if hello.host_epoch != link.backend.host_epoch()
                    || !has_feature(hello, features::DOD_READ_V1)
                {
                    connected.abort_transport();
                    return Err(denied());
                }
                *slot = Some(RemotePort::from_shared(connected));
            }

            let port = slot.as_ref().ok_or_else(unavailable)?;
            let hello = port.connection().hello_ack();
            if !has_feature(hello, feature) {
                return Err(denied());
            }
            let result = tokio::select! {
                biased;
                () = link.stop.cancelled() => return Err(MobileError::Disconnected),
                result = tokio::time::timeout(REQUEST_DEADLINE, call(port, hello)) => result,
            };
            report_bearer_revocation(&link, port)?;
            let result = match result {
                Ok(Ok(reply)) => Ok(reply),
                // This RPC error can describe just the optional feature.
                Ok(Err(PortError::Revoked)) => Err(denied()),
                Ok(Err(error @ (PortError::Transport(_) | PortError::Protocol(_)))) => {
                    retire(&mut slot);
                    Err(error.into())
                }
                Ok(Err(error)) => Err(error.into()),
                Err(_) => {
                    // Dropping the optional stream bounds pending allocations
                    // without deleting live request IDs from the main session.
                    retire(&mut slot);
                    Err(unavailable())
                }
            };
            if !shared.state().same_link(&link) {
                retire(&mut slot);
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
