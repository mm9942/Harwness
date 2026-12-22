//! Explicit per-device wake consent on a fresh managed Onion DoD visit.
//! Neither normal reads nor Session negotiation acquire this capability.

use std::{future::Future, sync::Arc};

use harw_protocol::{
    ClientCaps, PortError, SessionPort,
    channel::ClientChannel,
    dod::{WakeReply, WakeRequest},
    methods::METHOD_DOD_WAKE,
    session_wire::{HelloAck, features},
};
use harw_session_remote::{
    ConnectFailure, ConnectFailureKind, ConnectOptions, GuardedWakeRequest, RemotePort,
};
use harw_types::SessionId;

use super::{DIAL_DEADLINE, REQUEST_DEADLINE, report_bearer_revocation};
use crate::{
    MobileCore, MobileError,
    core::{SESSION_SILENCE, dod_overview::Anchor},
};

#[cfg(test)]
mod tests;

/// Opaque registration state. No bearer or peer-provided description leaves Rust.
#[derive(Clone, uniffi::Record)]
pub struct MobileDodWakeState {
    pub authority: String,
    pub revision: u64,
    pub expires_unix: Option<i64>,
    /// The node knows consents without an end.
    #[uniffi(default = false)]
    pub standing: bool,
}

impl From<WakeReply> for MobileDodWakeState {
    fn from(reply: WakeReply) -> Self {
        Self {
            authority: reply.authority,
            revision: reply.revision,
            expires_unix: reply.expires_unix,
            standing: false,
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// Read the current grant and registration without registering a device.
    pub fn dod_wake_inspect(&self, expected_link: u64) -> Result<MobileDodWakeState, MobileError> {
        self.dod_wake(expected_link, WakeRequest::InspectStanding)
    }

    /// Register or rotate once, after explicit consent for the inspected grant.
    pub fn dod_wake_register(
        &self,
        expected_link: u64,
        expected_revision: u64,
        expected_authority: String,
        token: String,
    ) -> Result<MobileDodWakeState, MobileError> {
        self.dod_wake(
            expected_link,
            WakeRequest::Register {
                expected_authority,
                expected_revision,
                token,
            },
        )
    }

    /// Register or rotate a consent without an end, after explicit consent for
    /// the inspected grant.
    pub fn dod_wake_register_standing(
        &self,
        expected_link: u64,
        expected_revision: u64,
        expected_authority: String,
        token: String,
    ) -> Result<MobileDodWakeState, MobileError> {
        self.dod_wake(
            expected_link,
            WakeRequest::RegisterStanding {
                expected_authority,
                expected_revision,
                token,
            },
        )
    }

    /// Withdraw this exact registration. A newer consent cannot be removed by a stale call.
    pub fn dod_wake_withdraw(
        &self,
        expected_link: u64,
        expected_revision: u64,
        expected_authority: String,
    ) -> Result<MobileDodWakeState, MobileError> {
        self.dod_wake(
            expected_link,
            WakeRequest::Withdraw {
                expected_authority,
                expected_revision,
            },
        )
    }
}

impl MobileCore {
    fn dod_wake(
        &self,
        expected_link: u64,
        request: WakeRequest,
    ) -> Result<MobileDodWakeState, MobileError> {
        let guarded = GuardedWakeRequest::new(request);
        guarded.query().validate().map_err(|_| denied())?;
        let shared = Arc::clone(&self.shared);
        let local = self.local.clone();
        let (anchor, link) = Anchor::select(&shared).map_err(|error| match error {
            MobileError::Denied { .. } => denied(),
            other => other,
        })?;
        if !link.dod.as_ref().is_some_and(|dod| {
            dod.generation() == expected_link
                && dod.dedicated_only
                && dod.profile.same_route_authority(&anchor.profile)
        }) || !anchor.current(&shared)
        {
            return Err(MobileError::Disconnected);
        }
        if link.backend.host_epoch() == 0
            || anchor.profile.expected_node.as_str() == self.enrollment.node_id
            || anchor.profile.profile.server_public_key_hex == self.enrollment.public_key_hex
        {
            return Err(denied());
        }

        self.run(async move {
            let dod = link.dod.as_ref().ok_or(MobileError::Disconnected)?;
            let _active = dod.wake.try_lock().map_err(|_| busy())?;
            let mount = shared
                .dialer
                .managed_for(&anchor.profile, &local)
                .ok_or_else(denied)?;
            if !mount.owner.matches_recipient(&local.identity) || !anchor.current(&shared) {
                return Err(MobileError::Disconnected);
            }
            let route = shared
                .dialer
                .auxiliary_onion_route(&anchor.profile)
                .map_err(connect_error)?
                .lifetime;
            let cancellation = link.stop.child_token();
            let _stop = cancellation.clone().drop_guard();

            let visit = async {
                let mut lease = None;
                let purpose = SessionId::new();
                let connection = shared
                    .dialer
                    .acquire_managed(
                        &anchor.profile,
                        &mount,
                        ClientChannel::Dod,
                        purpose.as_str().as_bytes(),
                        options(),
                        DIAL_DEADLINE,
                        &cancellation,
                        Some(&mut lease),
                    )
                    .await
                    .map_err(connect_error)?;
                // Retire only this visit on every return, timeout or cancellation.
                let _lease = lease.ok_or_else(denied)?;
                if connection.authenticated_node() != Some(&anchor.profile.expected_node)
                    || !admitted(connection.hello_ack(), link.backend.host_epoch())
                {
                    return Err(denied());
                }
                let port = RemotePort::from_rollover(connection, Arc::clone(&mount.owner));
                let current = || {
                    report_bearer_revocation(&link, &port)?;
                    if route.is_retired()
                        || !anchor.current(&shared)
                        || !shared
                            .dialer
                            .managed_for(&anchor.profile, &local)
                            .is_some_and(|active| Arc::ptr_eq(&active, &mount))
                        || port
                            .connection()
                            .check_session_link(SESSION_SILENCE)
                            .is_err()
                    {
                        return Err(MobileError::Disconnected);
                    }
                    Ok(())
                };
                if matches!(guarded.query(), WakeRequest::InspectStanding) {
                    inspect(current, |query| port.dod_wake(query)).await
                } else {
                    exchange(guarded, current, |query| port.dod_wake(query))
                        .await
                        .map(Into::into)
                }
            };
            tokio::select! {
                biased;
                () = link.stop.cancelled() => Err(MobileError::Disconnected),
                () = route.retired() => Err(MobileError::Disconnected),
                result = visit => result,
            }
        })
    }
}

fn options() -> ConnectOptions {
    let mut options = ConnectOptions::new("DoD wake");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = vec![features::DOD_WAKE_V1.into()];
    options
}

fn admitted(ack: &HelloAck, active_epoch: u64) -> bool {
    ack.host_epoch == active_epoch
        && ClientChannel::Dod.negotiated_domain_method(METHOD_DOD_WAKE, ack)
}

/// Ask as a client that knows standing consents. An older host refuses the
/// unknown kind before any effect, so the plain inspection follows on the same
/// visit.
async fn inspect<F>(
    current: impl Fn() -> Result<(), MobileError>,
    mut call: impl FnMut(WakeRequest) -> F,
) -> Result<MobileDodWakeState, MobileError>
where
    F: Future<Output = Result<WakeReply, PortError>>,
{
    current()?;
    let read = tokio::time::timeout(REQUEST_DEADLINE, call(WakeRequest::InspectStanding)).await;
    current()?;
    match read {
        Ok(Ok(reply)) => {
            reply
                .validate_for(&WakeRequest::InspectStanding)
                .map_err(|_| unavailable())?;
            Ok(MobileDodWakeState {
                standing: true,
                ..reply.into()
            })
        }
        Ok(Err(PortError::Protocol(_))) => {
            let request = GuardedWakeRequest::new(WakeRequest::Inspect);
            exchange(request, current, call).await.map(Into::into)
        }
        Ok(Err(PortError::Denied(_) | PortError::Revoked)) => Err(denied()),
        Ok(Err(PortError::Busy(_))) => Err(busy()),
        _ => Err(unavailable()),
    }
}

/// Inspect again on the very socket that will carry the bearer. Never
/// substitute the newest revision for the one approved by the caller.
async fn exchange<F>(
    request: GuardedWakeRequest,
    current: impl Fn() -> Result<(), MobileError>,
    mut call: impl FnMut(WakeRequest) -> F,
) -> Result<WakeReply, MobileError>
where
    F: Future<Output = Result<WakeReply, PortError>>,
{
    current()?;
    let probe = if matches!(request.query(), WakeRequest::RegisterStanding { .. }) {
        WakeRequest::InspectStanding
    } else {
        WakeRequest::Inspect
    };
    let read = tokio::time::timeout(REQUEST_DEADLINE, call(probe)).await;
    current()?;
    let inspected = read
        .map_err(|_| unavailable())?
        .map_err(|error| match error {
            PortError::Denied(_) | PortError::Revoked => denied(),
            PortError::Busy(_) => busy(),
            _ => unavailable(),
        })?;
    inspected
        .validate_for(&WakeRequest::Inspect)
        .map_err(|_| unavailable())?;
    if request.query().is_inspection() {
        return Ok(inspected);
    }
    if !request.query().matches_inspection(&inspected) {
        return Err(denied());
    }
    // RemotePort validates the response against the original guarded request
    // before erasing it. Do not retain a second token copy across the RPC.
    let registering = request.query().registers();
    current()?;
    let reply = tokio::time::timeout(REQUEST_DEADLINE, call(request.into_inner())).await;
    current()?;
    match reply {
        Ok(Ok(reply)) if reply.validate_change_after(&inspected, registering).is_ok() => Ok(reply),
        Ok(Err(PortError::Denied(_) | PortError::Revoked)) => Err(denied()),
        Ok(Err(PortError::Busy(_))) => Err(busy()),
        _ => Err(MobileError::Ambiguous {
            detail: "Inspect DoD wake registration before any further change".into(),
        }),
    }
}

fn connect_error(error: ConnectFailure) -> MobileError {
    match error.kind() {
        ConnectFailureKind::PinMismatch
        | ConnectFailureKind::AuthorityDenied
        | ConnectFailureKind::AuthorityRevoked
        | ConnectFailureKind::UnknownPeer
        | ConnectFailureKind::UnsupportedRoute => denied(),
        ConnectFailureKind::Cancelled => MobileError::Disconnected,
        _ => unavailable(),
    }
}

fn denied() -> MobileError {
    MobileError::Denied {
        detail: "DoD wake grant or registration unavailable".into(),
    }
}

fn unavailable() -> MobileError {
    MobileError::Transport {
        detail: "DoD wake visit unavailable".into(),
    }
}

fn busy() -> MobileError {
    MobileError::Busy {
        detail: "DoD wake operation in progress".into(),
    }
}
