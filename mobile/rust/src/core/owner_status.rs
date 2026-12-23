//! Explicit, read-only status; never an alternative route for normal sessions.

#[cfg(feature = "onion")]
use super::*;
#[cfg(not(feature = "onion"))]
use super::{MobileCore, MobileError, ServerProfile};
use crate::MobileOwnerStatus;
#[cfg(feature = "onion")]
use harw_session_remote::ChannelLiveness;

#[uniffi::export]
impl MobileCore {
    /// Local availability for offering an explicit read in the current chat.
    /// This does not open a transport or start Tor.
    pub fn can_read_fenced_owner_status(
        &self,
        expected: ServerProfile,
        session_id: String,
    ) -> bool {
        #[cfg(feature = "onion")]
        {
            let Ok(session) = parse_session_id(session_id) else {
                return false;
            };
            let (profile, managed_chat) = {
                let state = self.shared.state();
                let Some(profile) = state
                    .profile
                    .as_ref()
                    .filter(|profile| profile.profile == expected)
                else {
                    return false;
                };
                let Ok(link) = state.active() else {
                    return false;
                };
                if profile.onion.is_none()
                    || profile.owner_status_hub.is_none()
                    || !current(&state, &link, profile, &session)
                {
                    return false;
                }
                (profile.clone(), link.backend.managed_rollover())
            };
            if self.status_route(&profile, managed_chat).is_err() {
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
            let session = parse_session_id(session_id)?;
            let hub = profile
                .owner_status_hub
                .clone()
                .ok_or_else(not_configured)?;
            let owner = profile.onion.as_ref().ok_or_else(not_configured)?.clone();
            if &profile.expected_node == self.local.node_id()
                || &hub.node == self.local.node_id()
                || profile.profile.server_public_key_hex == self.enrollment.public_key_hex
                || profile
                    .profile
                    .owner_status_hub
                    .as_ref()
                    .is_some_and(|pin| pin.public_key_hex == self.enrollment.public_key_hex)
            {
                return Err(MobileError::InvalidProfile {
                    detail: "Owner status needs three distinct device, owner and Hub identities"
                        .into(),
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
                (
                    link,
                    scope,
                    worker.task.id(),
                    worker.stop.clone(),
                    view_scope,
                )
            };
            let route = self.status_route(&profile, link.backend.managed_rollover())?;
            let transport = match route {
                OwnerStatusRoute::Static => PreparedOwnerStatusRoute::Static(
                    self.shared
                        .dialer
                        .auxiliary_onion_route(&profile)
                        .map_err(|_| unavailable())?,
                ),
                #[cfg(all(unix, feature = "android-vpn"))]
                OwnerStatusRoute::Managed => {
                    let managed = self
                        .shared
                        .dialer
                        .managed_for(&profile, &self.local)
                        .ok_or_else(unavailable)?;
                    let (pinned, lifetime) = self
                        .shared
                        .dialer
                        .managed_owner_status_route(&profile, &managed)
                        .map_err(|_| unavailable())?;
                    PreparedOwnerStatusRoute::Managed {
                        managed,
                        pinned,
                        lifetime,
                    }
                }
            };
            let route_lifetime = transport.lifetime().clone();
            // Only one explicit status request per mobile core at a time.
            let slot = self
                .shared
                .owner_status_active
                .get_or_init(|| Arc::new(Semaphore::new(1)))
                .clone()
                .try_acquire_owned()
                .map_err(|_| MobileError::Denied {
                    detail: "There is already an owner status request".into(),
                })?;
            let local = self.local.clone();
            let shared = Arc::clone(&self.shared);
            let stop = link.stop.clone();
            let visit = CancellationToken::new();
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| internal("Runtime stopped"))?;
            let task_profile = profile.clone();
            let task_session = session.clone();
            let stops = [
                stop.clone(),
                scope.clone(),
                attachment_stop.clone(),
                view_scope.clone(),
            ];
            let still_current = move || {
                let state = shared.state();
                !route_lifetime.is_retired()
                    && [&stop, &scope, &attachment_stop, &view_scope]
                        .iter()
                        .all(|stop| !stop.is_cancelled())
                    && current(&state, &link, &profile, &session)
                    && state
                        .session(&session)
                        .ok()
                        .and_then(|view| view.worker.as_ref())
                        .is_some_and(|worker| worker.task.id() == attachment)
            };
            let worker_current = still_current.clone();
            let task_shared = Arc::clone(&self.shared);
            let task_visit = visit.clone();
            let work = runtime.spawn(async move {
                let _permit = slot;
                on_owner_status_route(transport.lifetime(), stops.each_ref(), &task_visit, async {
                    if !worker_current() {
                        return Err(MobileError::Disconnected);
                    }
                    let status = match &transport {
                        #[cfg(all(unix, feature = "android-vpn"))]
                        PreparedOwnerStatusRoute::Managed {
                            managed, pinned, ..
                        } => {
                            let deadline = tokio::time::Instant::now()
                                + route::ONION_DIAL_TIMEOUT
                                + route::ONION_HELLO_TIMEOUT;
                            managed
                                .owner
                                .read_managed_owner_status(
                                    pinned,
                                    task_session.clone(),
                                    deadline,
                                    &task_visit,
                                )
                                .await
                                .map_err(|_| unavailable())?
                        }
                        PreparedOwnerStatusRoute::Static(status_route) => {
                            let device =
                                harw_session_remote::OwnerStatusDevice::from_enrolled_node(&local)
                                    .map_err(|_| unavailable())?;
                            let client = task_shared.dialer.owner_status_client(status_route)?;
                            let transport = route::onion_transport_options();
                            let mut options = ConnectOptions::new("Harw Android owner status");
                            options.limits.hello_timeout =
                                options.limits.hello_timeout.max(route::ONION_HELLO_TIMEOUT);
                            // Each accepting service starts its own handshake clock. A slow
                            // circuit must not park the other service's connected stream.
                            let (mut owner_link, mut hub_link) = tokio::try_join!(
                                async {
                                    let stream = client.dial(&owner).await?;
                                    if !worker_current() {
                                        return Err(MobileError::Disconnected);
                                    }
                                    device
                                        .connect_owner_over(
                                            harw_onion::scope_onion_stream(stream, &task_visit),
                                            &task_profile.expected_node,
                                            &task_profile.verifier,
                                            options,
                                            &transport,
                                        )
                                        .await
                                        .map_err(|_| unavailable())
                                },
                                async {
                                    let stream = client.dial(&hub.onion).await?;
                                    if !worker_current() {
                                        return Err(MobileError::Disconnected);
                                    }
                                    device
                                        .connect_hub_over(
                                            harw_onion::scope_onion_stream(stream, &task_visit),
                                            &hub.node,
                                            &hub.verifier,
                                            &transport,
                                        )
                                        .await
                                        .map_err(|_| unavailable())
                                },
                            )?;
                            if !worker_current() {
                                return Err(MobileError::Disconnected);
                            }
                            hub_link.require_live().map_err(|_| unavailable())?;
                            let reservation = owner_link
                                .reserve(task_session)
                                .await
                                .map_err(|_| unavailable())?;
                            if !worker_current() {
                                return Err(MobileError::Disconnected);
                            }
                            reservation
                                .read(&mut hub_link)
                                .await
                                .map_err(|_| unavailable())?
                        }
                    };
                    if !worker_current() {
                        return Err(MobileError::Disconnected);
                    }
                    use harw_protocol::session_wire::OwnerObservationStatus as Wire;
                    Ok(match status {
                        Wire::Idle => MobileOwnerStatus::Idle,
                        Wire::Active => MobileOwnerStatus::Active,
                        Wire::Interrupted => MobileOwnerStatus::Interrupted,
                        Wire::Failed => MobileOwnerStatus::Failed,
                    })
                })
                .await
            });
            let status = tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Owner status task stopped"))??;
            if !still_current() {
                return Err(MobileError::Disconnected);
            }
            Ok(status)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected, session_id);
            Err(MobileError::Denied {
                detail: "Owner status requires Tor support".into(),
            })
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerStatusRoute {
    Static,
    #[cfg(all(unix, feature = "android-vpn"))]
    Managed,
}

#[cfg(feature = "onion")]
enum PreparedOwnerStatusRoute {
    Static(route::OptionalOnionRoute),
    #[cfg(all(unix, feature = "android-vpn"))]
    Managed {
        managed: Arc<route::managed::ProfileRollover>,
        pinned: harw_session_remote::ConnectionProfile,
        lifetime: ChannelLiveness,
    },
}

#[cfg(feature = "onion")]
impl PreparedOwnerStatusRoute {
    fn lifetime(&self) -> &ChannelLiveness {
        match self {
            Self::Static(route) => &route.lifetime,
            #[cfg(all(unix, feature = "android-vpn"))]
            Self::Managed { lifetime, .. } => lifetime,
        }
    }
}

#[cfg(feature = "onion")]
fn select_status_route(
    managed_chat: bool,
    mounted_role: bool,
) -> Result<OwnerStatusRoute, MobileError> {
    match (managed_chat, mounted_role) {
        (false, false) => Ok(OwnerStatusRoute::Static),
        #[cfg(all(unix, feature = "android-vpn"))]
        (true, true) => Ok(OwnerStatusRoute::Managed),
        _ => Err(unavailable()),
    }
}

#[cfg(feature = "onion")]
impl MobileCore {
    fn status_route(
        &self,
        profile: &ValidatedProfile,
        managed_chat: bool,
    ) -> Result<OwnerStatusRoute, MobileError> {
        #[cfg(all(unix, feature = "android-vpn"))]
        let mounted = self
            .shared
            .dialer
            .managed_for(profile, &self.local)
            .is_some();
        #[cfg(not(all(unix, feature = "android-vpn")))]
        let mounted = {
            let _ = profile;
            false
        };
        select_status_route(managed_chat, mounted)
    }
}

#[cfg(feature = "onion")]
fn current(
    state: &CoreState,
    link: &Arc<Link>,
    profile: &ValidatedProfile,
    session: &SessionId,
) -> bool {
    state.phase == ConnectionPhase::Connected
        && state.same_link(link)
        && link.backend.kind() == BackendKind::Remote
        && link.backend.granted().observe
        && state.route == Some(ConnectionRoute::Onion)
        && state
            .profile
            .as_ref()
            .is_some_and(|selected| selected.profile == profile.profile)
        && state
            .sessions
            .get(session)
            .is_some_and(SessionState::can_read_owner_status)
        && !state.detaching.contains(session)
}

#[cfg(feature = "onion")]
fn not_configured() -> MobileError {
    MobileError::InvalidProfile {
        detail: "No independently pinned Owner Status Hub in this profile".into(),
    }
}

#[cfg(feature = "onion")]
fn unavailable() -> MobileError {
    MobileError::Session {
        detail: "The pinned owner and Hub did not confirm owner status".into(),
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;
    use tokio::sync::Notify;

    #[test]
    fn managed_status_never_uses_static_on_role_or_chat_mismatch() {
        assert!(matches!(
            select_status_route(false, false),
            Ok(OwnerStatusRoute::Static)
        ));
        assert!(select_status_route(true, false).is_err());
        assert!(select_status_route(false, true).is_err());
        #[cfg(all(unix, feature = "android-vpn"))]
        assert!(matches!(
            select_status_route(true, true),
            Ok(OwnerStatusRoute::Managed)
        ));
    }

    #[tokio::test]
    async fn owner_status_suppresses_reply_after_view_retirement_without_stopping_chat() {
        let network = CancellationToken::new();
        let lifetime = ChannelLiveness::new(network.clone(), None);
        let chat = CancellationToken::new();
        let view = CancellationToken::new();
        let visit = CancellationToken::new();
        let result =
            on_owner_status_route(&lifetime, [&chat, &chat, &chat, &view], &visit, async {
                view.cancel();
                Ok(MobileOwnerStatus::Idle)
            })
            .await;
        assert!(matches!(result, Err(MobileError::Disconnected)));
        assert!(visit.is_cancelled());
        assert!(!network.is_cancelled());
        assert!(!chat.is_cancelled());
    }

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
