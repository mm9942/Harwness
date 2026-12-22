//! Dial a read-only Client DoD carrier under an installed managed role.
//! The lease is unique per visit. Dropping it retires only that socket.

use harw_node_transport::LocalNode;
use harw_protocol::{
    ClientCaps, PortError, SessionPort,
    channel::ClientChannel,
    dod::{OverviewReply as Reply, OverviewRequest as Request, OverviewScope, Snapshot},
    session_wire::features,
};
use harw_session_remote::{
    ChannelLiveness, ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions,
    RemotePort,
};
use harw_types::SessionId;
use std::{sync::Arc, time::Duration};

use super::{Anchor, MobileError, Shared, ValidatedProfile, busy, denied, unavailable};
use crate::core::route::{DodChannelLease, managed::ProfileRollover};

const DIAL: Duration = Duration::from_secs(75);
const RPC: Duration = Duration::from_secs(12);

pub(super) struct Socket {
    pub(super) profile: ValidatedProfile,
    pub(super) scope: OverviewScope,
    port: RemotePort,
    mount: Arc<ProfileRollover>,
    route: ChannelLiveness,
    link: std::sync::Weak<crate::core::Link>,
    _lease: DodChannelLease,
}

impl Socket {
    pub(super) async fn issuer(
        shared: &Shared,
        local: &LocalNode,
        anchor: &Anchor,
    ) -> Result<Arc<Self>, MobileError> {
        let mut slot = shared.dod_overview.issuer.lock().await;
        if let Some(retained) = slot.upgrade().filter(|s| s.current(shared, local, anchor)) {
            return Ok(retained);
        }
        let issuer = Self::open(shared, local, anchor, anchor.profile.clone(), true).await?;
        *slot = Arc::downgrade(&issuer);
        Ok(issuer)
    }

    pub(super) async fn open(
        shared: &Shared,
        local: &LocalNode,
        anchor: &Anchor,
        profile: ValidatedProfile,
        binding_only: bool,
    ) -> Result<Arc<Self>, MobileError> {
        let mount = shared
            .dialer
            .managed_for(&profile, local)
            .ok_or_else(denied)?;
        let route = shared
            .dialer
            .auxiliary_onion_route(&anchor.profile)
            .map_err(connect_error)?
            .lifetime;
        if route.is_retired() || !anchor.current(shared) {
            return Err(MobileError::Disconnected);
        }
        let mut options = ConnectOptions::new("DoD overview");
        options.requested_caps = Some(ClientCaps::OBSERVE);
        options.features = vec![
            features::DOD_READ_V1.into(),
            features::DOD_OVERVIEW_V1.into(),
        ];
        if !binding_only {
            options.features.extend([
                features::DOD_INBOX_V1.to_owned(),
                features::DOD_ASSIGNED_V1.to_owned(),
            ]);
        }
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let mut lease = None;
        let purpose = SessionId::new();
        let connection = shared
            .dialer
            .acquire_managed(
                &anchor.profile,
                &mount,
                ClientChannel::Dod,
                purpose.as_str().as_bytes(),
                options,
                DIAL,
                &cancellation,
                Some(&mut lease),
            )
            .await
            .map_err(connect_error)?;
        let hello = connection.hello_ack();
        let supported = |feature: &str| hello.features.iter().any(|name| name == feature);
        if connection.authenticated_node() != Some(&profile.expected_node)
            || hello.granted != ClientCaps::OBSERVE
            || hello.host_epoch == 0
            || !supported(features::DOD_OVERVIEW_V1)
            || !supported(features::DOD_READ_V1)
            || hello.features.iter().any(|name| {
                !matches!(
                    name.as_str(),
                    features::DOD_READ_V1
                        | features::DOD_OVERVIEW_V1
                        | features::DOD_INBOX_V1
                        | features::DOD_ASSIGNED_V1
                )
            })
            || route.is_retired()
            || lease.is_none()
            || !anchor.current(shared)
        {
            return Err(denied());
        }
        let port = RemotePort::from_rollover(connection, mount.owner.clone());
        let reply = call(&port, Request::Bind {}).await?;
        let key = hex::decode(&profile.profile.server_public_key_hex).map_err(|_| denied())?;
        let pin = harw_node_transport::node_key_fingerprint(&key).ok_or_else(denied)?;
        if !reply
            .scope
            .matches_publisher(profile.expected_node.as_str(), &pin)
        {
            return Err(denied());
        }
        let socket = Arc::new(Self {
            scope: reply.scope,
            profile,
            port,
            mount,
            route,
            link: anchor.link.clone(),
            _lease: lease,
        });
        if !socket.current(shared, local, anchor) {
            return Err(MobileError::Disconnected);
        }
        Ok(socket)
    }

    pub(super) fn current(&self, shared: &Shared, local: &LocalNode, anchor: &Anchor) -> bool {
        let conn = self.port.connection();
        self.link.ptr_eq(&anchor.link)
            && !self.route.is_retired()
            && !conn.peer_revoked()
            && conn
                .check_session_link(crate::core::SESSION_SILENCE)
                .is_ok()
            && conn.authenticated_node() == Some(&self.profile.expected_node)
            && shared
                .dialer
                .managed_for(&self.profile, local)
                .is_some_and(|mounted| Arc::ptr_eq(&self.mount, &mounted))
            && (self.profile.expected_node != anchor.profile.expected_node
                || anchor
                    .link
                    .upgrade()
                    .is_some_and(|link| link.backend.host_epoch() == self.epoch()))
    }

    pub(super) fn epoch(&self) -> u64 {
        self.port.connection().hello_ack().host_epoch
    }

    pub(super) async fn recheck(&self) -> Result<(), MobileError> {
        if call(&self.port, Request::Bind {}).await?.scope != self.scope {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) async fn read(&self, assignments_only: bool) -> Result<Snapshot, MobileError> {
        let query = Request::Read {
            expected: self.scope.reference(),
            assignments_only,
        };
        let reply = call(&self.port, query).await?;
        if reply.scope != self.scope {
            return Err(denied());
        }
        reply
            .summary
            .ok_or_else(unavailable)?
            .into_display(assignments_only)
            .map_err(|_| unavailable())
    }
}

async fn call(port: &RemotePort, request: Request) -> Result<Reply, MobileError> {
    tokio::time::timeout(RPC, port.dod_overview(request))
        .await
        .map_err(|_| unavailable())?
        .map_err(|e| match e {
            PortError::Denied(_) | PortError::Revoked => denied(),
            PortError::Busy(_) => busy(),
            _ => unavailable(),
        })
}

fn connect_error(failure: ConnectFailure) -> MobileError {
    match failure.kind() {
        ConnectFailureKind::PinMismatch
        | ConnectFailureKind::AuthorityDenied
        | ConnectFailureKind::AuthorityRevoked
        | ConnectFailureKind::UnknownPeer
        | ConnectFailureKind::UnsupportedRoute => denied(),
        ConnectFailureKind::Cancelled => MobileError::Disconnected,
        _ => unavailable(),
    }
}
