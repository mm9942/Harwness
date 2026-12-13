//! Explicit, read-only status; never an alternative route for normal sessions.

#[cfg(feature = "onion")]
use super::*;
#[cfg(feature = "onion")]
use harw_session_remote::ChannelLiveness;
use crate::MobileOwnerStatus;
#[cfg(not(feature = "onion"))]
use super::{MobileCore, MobileError, ServerProfile};

#[uniffi::export]
impl MobileCore {
    /// Local availability for offering an explicit read in the current chat.
    /// This does not open a transport or start Tor.
    pub fn can_read_fenced_owner_status(&self, expected: ServerProfile, session_id: String) -> bool {
        #[cfg(feature = "onion")]
        {
            let Ok(session) = parse_session_id(session_id) else {
                return false;
            };
            let profile = {
                let state = self.shared.state();
                let Some(profile) = state.profile.as_ref().filter(|profile| profile.profile == expected) else {
                    return false;
                };
                if profile.onion.is_none()
                    || profile.owner_status_hub.is_none()
                    || !state.active().is_ok_and(|link| current(&state, &link, profile, &session))
                {
                    return false;
                }
                profile.clone()
            };
            if self.require_static_owner_status(&profile).is_err() {
                return false;
            }
            #[cfg(all(unix, feature = "android-vpn"))]
            if crate::android_vpn_jni::hub_route(&profile).is_err() {
                return false;
            }
            true
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected, session_id);
            false
        }
    }

    /// Read coarse status once following an explicit user request. Require the
    /// exact current saved pair and the open Onion session before using Tor.
    /// No V1, direct, ordinary RPC, or background retry fallback.
    pub async fn fenced_owner_status(
        &self,
        expected: ServerProfile,
        session_id: String,
    ) -> Result<MobileOwnerStatus, MobileError> {
        #[cfg(feature = "onion")]
        {
            let profile = ValidatedProfile::new(expected)?;
            self.require_static_owner_status(&profile)?;
            let session = parse_session_id(session_id)?;
            let hub = profile.owner_status_hub.clone().ok_or_else(not_configured)?;
            let owner = profile.onion.as_ref().ok_or_else(not_configured)?.clone();
            if &profile.expected_node == self.local.node_id()
                || &hub.node == self.local.node_id()
                || profile.profile.server_public_key_hex == self.enrollment.public_key_hex
                || profile.profile.owner_status_hub.as_ref().is_some_and(|pin|
                    pin.public_key_hex == self.enrollment.public_key_hex)
            {
                return Err(MobileError::InvalidProfile {
                    detail: "Owner status needs three distinct device, owner and Hub identities".into(),
                });
            }
            let (link, scope, attachment, attachment_stop, view_scope) = {
                let mut state = self.shared.state();
                let link = state.active()?;
                if !current(&state, &link, &profile, &session) {
                    return Err(MobileError::Disconnected);
                }
                let scope = state.owner_status_scope.clone();
                let view = state.session_mut(&session)?;
                let view_scope = view.owner_status_scope().ok_or(MobileError::Disconnected)?;
                let worker = view.worker.as_ref().ok_or_else(unopened)?;
                (link, scope, worker.task.id(), worker.stop.clone(), view_scope)
            };
            let status_route = self
                .shared
                .dialer
                .auxiliary_onion_route(&profile)
                .map_err(|_| unavailable())?;
            // Only one explicit status request per mobile core at a time.
            let slot = self.shared.owner_status_active
                .get_or_init(|| Arc::new(Semaphore::new(1))).clone()
                .try_acquire_owned().map_err(|_| MobileError::Denied {
                    detail: "There is already an owner status request".into(),
                })?;
            let local = self.local.clone();
            let shared = Arc::clone(&self.shared);
            let stop = link.stop.clone();
            let runtime = self.runtime.as_ref().ok_or_else(|| internal("Runtime stopped"))?;
            let work = runtime.spawn(async move {
                let _permit = slot;
                let still_current = || {
                    let state = shared.state();
                    !status_route.lifetime.is_retired()
                        && !scope.is_cancelled() && !attachment_stop.is_cancelled() && !view_scope.is_cancelled()
                        && current(&state, &link, &profile, &session)
                        && state.session(&session).ok().and_then(|view| view.worker.as_ref())
                            .is_some_and(|worker| worker.task.id() == attachment)
                };
                let visit = CancellationToken::new();
                on_owner_status_route(
                    &status_route.lifetime,
                    [&stop, &scope, &attachment_stop, &view_scope],
                    &visit,
                    async {
                        if !still_current() {
                            return Err(MobileError::Disconnected);
                        }
                        let device = harw_session_remote::OwnerStatusDevice::from_enrolled_node(&local)
                            .map_err(|_| unavailable())?;
                        let (owner_io, hub_io) = shared.dialer
                            .dial_owner_status_pair(&status_route, &owner, &hub.onion).await?;
                        let owner_io = harw_onion::scope_onion_stream(owner_io, &visit);
                        let hub_io = harw_onion::scope_onion_stream(hub_io, &visit);
                        if !still_current() {
                            return Err(MobileError::Disconnected);
                        }
                        let transport = route::onion_transport_options();
                        let mut options = ConnectOptions::new("Harw Android owner status");
                        options.limits.hello_timeout = options.limits.hello_timeout.max(route::ONION_HELLO_TIMEOUT);
                        let (mut owner_link, mut hub_link) = tokio::try_join!(
                            device.connect_owner_over(owner_io, &profile.expected_node, &profile.verifier, options, &transport),
                            device.connect_hub_over(hub_io, &hub.node, &hub.verifier, &transport),
                        ).map_err(|_| unavailable())?;
                        if !still_current() {
                            return Err(MobileError::Disconnected);
                        }
                        // Neither bootstrap nor the independent handshakes spend the
                        // short owner reservation, which is negotiated only once here.
                        let reservation = owner_link.reserve(session.clone()).await.map_err(|_| unavailable())?;
                        if !still_current() {
                            return Err(MobileError::Disconnected);
                        }
                        let status = reservation.read(&mut hub_link).await.map_err(|_| unavailable())?;
                        if !still_current() {
                            return Err(MobileError::Disconnected);
                        }
                        use harw_protocol::session_wire::OwnerObservationStatus as Wire;
                        Ok(match status {
                            Wire::Idle => MobileOwnerStatus::Idle,
                            Wire::Active => MobileOwnerStatus::Active,
                            Wire::Interrupted => MobileOwnerStatus::Interrupted,
                            Wire::Failed => MobileOwnerStatus::Failed,
                        })
                    },
                ).await
            });
            tokio_util::task::AbortOnDropHandle::new(work).await
                .map_err(|_| internal("Owner status task stopped"))?
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected, session_id);
            Err(MobileError::Denied { detail: "Owner status requires Tor support".into() })
        }
    }
}

#[cfg(feature = "onion")]
async fn on_owner_status_route<T>(
    lifetime: &ChannelLiveness,
    stops: [&CancellationToken; 4],
    visit: &CancellationToken,
    request: impl std::future::Future<Output = Result<T, MobileError>>,
) -> Result<T, MobileError> {
    let [link, profile, attachment, view] = stops;
    let _close_streams = visit.clone().drop_guard();
    let result = tokio::select! {
        biased;
        () = lifetime.retired() => return Err(MobileError::Disconnected),
        () = link.cancelled() => return Err(MobileError::Disconnected),
        () = profile.cancelled() => return Err(MobileError::Disconnected),
        () = attachment.cancelled() => return Err(MobileError::Disconnected),
        () = view.cancelled() => return Err(MobileError::Disconnected),
        result = request => result,
    };
    if lifetime.is_retired() || stops.iter().any(|stop| stop.is_cancelled()) {
        return Err(MobileError::Disconnected);
    }
    result
}

#[cfg(feature = "onion")]
impl MobileCore {
    fn require_static_owner_status(&self, profile: &ValidatedProfile) -> Result<(), MobileError> {
        #[cfg(all(unix, feature = "android-vpn"))]
        {
            if self.shared.dialer.managed_for(profile, &self.local).is_some() {
                return Err(MobileError::Denied {
                    detail: "Owner status is unavailable on the managed client route".into(),
                });
            }
        }
        #[cfg(not(all(unix, feature = "android-vpn")))]
        let _ = profile;
        Ok(())
    }
}

#[cfg(feature = "onion")]
fn current(state: &CoreState, link: &Arc<Link>, profile: &ValidatedProfile, session: &SessionId) -> bool {
    state.phase == ConnectionPhase::Connected
        && state.same_link(link)
        && link.backend.kind() == BackendKind::Remote
        && link.backend.granted().observe
        && state.route == Some(ConnectionRoute::Onion)
        && state.profile.as_ref().is_some_and(|selected| selected.profile == profile.profile)
        && state.sessions.get(session).is_some_and(SessionState::can_read_owner_status)
        && !state.detaching.contains(session)
}

#[cfg(feature = "onion")]
fn not_configured() -> MobileError {
    MobileError::InvalidProfile { detail: "No independently pinned Owner Status Hub in this profile".into() }
}

#[cfg(feature = "onion")]
fn unavailable() -> MobileError {
    MobileError::Session { detail: "The pinned owner and Hub did not confirm owner status".into() }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn owner_status_failure_closes_both_visit_streams_without_stopping_chat() {
        let network = CancellationToken::new();
        let vpn = CancellationToken::new();
        let lifetime = ChannelLiveness::new(network.clone(), Some(vpn.clone()));
        let chat = CancellationToken::new();
        let visit = CancellationToken::new();
        let (owner, _owner_peer) = tokio::io::duplex(16);
        let (hub, _hub_peer) = tokio::io::duplex(16);
        let mut owner = harw_onion::scope_onion_stream(Box::pin(owner), &visit);
        let mut hub = harw_onion::scope_onion_stream(Box::pin(hub), &visit);
        let result = on_owner_status_route(&lifetime, [&chat; 4], &visit, async {
            Err::<(), _>(unavailable())
        })
        .await;
        assert!(matches!(result, Err(MobileError::Session { .. })));
        for result in [owner.write_all(b"owner").await, hub.write_all(b"hub").await] {
            assert!(
                matches!(result, Err(error) if error.kind() == std::io::ErrorKind::NotConnected)
            );
        }
        assert!(!network.is_cancelled());
        assert!(!vpn.is_cancelled());
        assert!(!chat.is_cancelled());
    }

    #[tokio::test]
    async fn owner_status_cancels_on_network_or_vpn_change_without_stopping_chat() {
        for retire_network in [true, false] {
            let network = CancellationToken::new();
            let vpn = CancellationToken::new();
            let lifetime = ChannelLiveness::new(network.clone(), Some(vpn.clone()));
            let chat = CancellationToken::new();
            let visit = CancellationToken::new();
            let started = Notify::new();
            let update = async {
                started.notified().await;
                if retire_network {
                    network.cancel();
                } else {
                    vpn.cancel();
                }
            };
            let (result, ()) = tokio::join!(
                on_owner_status_route(&lifetime, [&chat; 4], &visit, async {
                    started.notify_one();
                    std::future::pending::<Result<(), MobileError>>().await
                }),
                update,
            );
            assert!(matches!(result, Err(MobileError::Disconnected)));
            assert!(visit.is_cancelled());
            assert!(!chat.is_cancelled());
        }
    }
}
