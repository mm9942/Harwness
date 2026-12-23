//! Independent, foreground-only overview visits on selected managed Onion
//! profiles. A lease contains transport and admission evidence, never content.

#[cfg(test)]
mod tests;
mod transport;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use super::{
    ConnectionPhase, ConnectionRoute, Link, MobileCore, MobileError, ServerProfile, Shared,
    ValidatedProfile,
};
use crate::MobileDodSnapshot;
use harw_node_transport::LocalNode;
use harw_protocol::dod::Snapshot;
use harw_types::SessionId;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use transport::Socket;

const MAX_SOURCES: usize = 3;
const BUDGET: Duration = Duration::from_secs(100);
const MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Clone, uniffi::Record)]
pub struct MobileDodOverview {
    pub server_node_id: String,
    pub device_node_id: String,
    pub coordinator_epoch: u64,
    pub membership_scope: String,
    pub assignments_only: bool,
    pub snapshot: MobileDodSnapshot,
    /// Total validity measured from dispatch, including transit.
    pub valid_for_millis: u64,
    pub elapsed_millis: u64,
    /// Local release handle only. It cannot be used for any other RPC.
    pub lease_id: String,
}

fn unavailable() -> MobileError {
    MobileError::Transport {
        detail: "DoD overview unavailable".into(),
    }
}
fn denied() -> MobileError {
    MobileError::Denied {
        detail: "DoD overview not authorized".into(),
    }
}
fn busy() -> MobileError {
    MobileError::Busy {
        detail: "DoD overview visit already in use".into(),
    }
}

#[derive(Default)]
pub(super) struct Visits {
    retained: Mutex<HashMap<String, Lease>>,
    sources: Arc<Mutex<HashMap<String, Source>>>,
    // Concurrent peers reuse one identity-only visit. The issuer's own
    // summary uses a different socket with independent withdrawal.
    issuer: tokio::sync::Mutex<Weak<Socket>>,
}

#[derive(PartialEq, Eq)]
struct Source {
    node: String,
    key: String,
    locator: String,
    port: u16,
}

impl Source {
    fn new(profile: &ValidatedProfile) -> Result<Self, MobileError> {
        let onion = profile.onion.as_ref().ok_or_else(denied)?;
        Ok(Self {
            node: profile.expected_node.as_str().to_owned(),
            key: profile.profile.server_public_key_hex.clone(),
            locator: onion.host().to_owned(),
            port: onion.port(),
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.node == other.node || self.key == other.key || self.locator == other.locator
    }
}

struct Reservation {
    id: String,
    owners: Arc<Mutex<HashMap<String, Source>>>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Ok(mut owners) = self.owners.lock() {
            owners.remove(&self.id);
        }
    }
}

impl Visits {
    fn reserve(&self, source: Source) -> Result<Reservation, MobileError> {
        let id = SessionId::new().as_str().to_owned();
        let mut owners = self.sources.lock().map_err(|_| unavailable())?;
        if owners.len() >= MAX_SOURCES
            || owners.contains_key(&id)
            || owners.values().any(|other| source.overlaps(other))
        {
            return Err(busy());
        }
        owners.insert(id.clone(), source);
        Ok(Reservation {
            id,
            owners: Arc::clone(&self.sources),
        })
    }

    fn close(&self, id: &str) {
        if let Ok(mut leases) = self.retained.lock() {
            leases.remove(id);
        }
    }
}

pub(super) struct Anchor {
    pub(super) profile: ValidatedProfile,
    link: Weak<Link>,
    profile_epoch: u64,
    route_epoch: u64,
}

impl Anchor {
    pub(super) fn select(shared: &Shared) -> Result<(Self, Arc<Link>), MobileError> {
        let state = shared.state();
        let profile = state.profile.clone().ok_or(MobileError::Disconnected)?;
        let link = state.active()?;
        if state.phase != ConnectionPhase::Connected
            || state.route != Some(ConnectionRoute::Onion)
            || profile.onion.is_none()
            || !link.backend.managed_rollover()
            || link.backend.peer_revoked()
        {
            return Err(denied());
        }
        Ok((
            Self {
                profile,
                link: Arc::downgrade(&link),
                profile_epoch: state.profile_epoch,
                route_epoch: state.route_policy_epoch,
            },
            link,
        ))
    }

    pub(super) fn current(&self, shared: &Shared) -> bool {
        let Some(link) = self.link.upgrade() else {
            return false;
        };
        let state = shared.state();
        state.same_link(&link)
            && state.phase == ConnectionPhase::Connected
            && state.profile_epoch == self.profile_epoch
            && state.route_policy_epoch == self.route_epoch
            && state.route == Some(ConnectionRoute::Onion)
            && state
                .profile
                .as_ref()
                .is_some_and(|p| p.same_route_authority(&self.profile))
            && link.backend.managed_rollover()
            && !link.backend.peer_revoked()
            && link.backend.isolated_anchor().is_some_and(|connection| {
                connection.authenticated_node() == Some(&self.profile.expected_node)
                    && connection
                        .check_session_link(super::SESSION_SILENCE)
                        .is_ok()
            })
    }
}

struct Lease {
    _reservation: Reservation,
    anchor: Anchor,
    issuer: Option<Arc<Socket>>,
    source: Arc<Socket>,
    started: Instant,
    valid_for: Duration,
    retired: CancellationToken,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.retired.cancel();
    }
}

impl Lease {
    fn current(&self, shared: &Shared, local: &LocalNode) -> bool {
        self.started.elapsed() < self.valid_for
            && self.anchor.current(shared)
            && self.source.current(shared, local, &self.anchor)
            && self.issuer.as_ref().is_none_or(|issuer| {
                issuer.current(shared, local, &self.anchor)
                    && issuer.scope.admits_peer(&self.source.scope)
            })
    }
}

#[uniffi::export]
impl MobileCore {
    /// One explicit profile, one independently cancellable visit. The active
    /// Chat is never switched and there is no direct or static fallback.
    pub async fn read_dod_overview(
        &self,
        profile: ServerProfile,
        assigned_only: bool,
    ) -> Result<MobileDodOverview, MobileError> {
        let target = ValidatedProfile::new(profile)?;
        let shared = Arc::clone(&self.shared);
        let local = self.local.clone();
        let (anchor, link) = Anchor::select(&shared)?;
        let selected = Source::new(&target)?;
        let active = Source::new(&anchor.profile)?;
        if (selected != active && selected.overlaps(&active))
            || (selected == active && !target.same_route_authority(&anchor.profile))
            || selected.node == self.enrollment.node_id
            || active.node == self.enrollment.node_id
            || selected.key == self.enrollment.public_key_hex
            || active.key == self.enrollment.public_key_hex
            || !anchor.current(&shared)
            || shared.dialer.managed_for(&target, &local).is_none()
            || shared.dialer.managed_for(&anchor.profile, &local).is_none()
        {
            return Err(denied());
        }
        let reservation = shared.dod_overview.reserve(selected)?;
        let runtime = self.runtime.as_ref().ok_or_else(unavailable)?;
        AbortOnDropHandle::new(runtime.spawn(async move {
            tokio::select!{
                biased;
                ()=link.stop.cancelled()=>Err(MobileError::Disconnected),
                result=tokio::time::timeout(BUDGET,read(&shared,&local,anchor,target,assigned_only,reservation))=>
                    result.map_err(|_|unavailable())?,
            }
        })).await.map_err(|_|unavailable())?
    }

    /// Synchronous local liveness check. It cannot renew the visit or dial.
    pub fn dod_overview_current(&self, lease_id: String) -> bool {
        if lease_id.len() > 64 {
            return false;
        }
        let Ok(mut leases) = self.shared.dod_overview.retained.lock() else {
            return false;
        };
        if leases
            .get(&lease_id)
            .is_some_and(|lease| lease.current(&self.shared, &self.local))
        {
            return true;
        }
        leases.remove(&lease_id);
        false
    }

    /// Idempotent release on navigation, failed review or lease expiry.
    pub fn close_dod_overview(&self, lease_id: String) {
        if lease_id.len() <= 64 {
            self.shared.dod_overview.close(&lease_id);
        }
    }
}

async fn read(
    shared: &Arc<Shared>,
    local: &LocalNode,
    anchor: Anchor,
    target: ValidatedProfile,
    assigned_only: bool,
    reservation: Reservation,
) -> Result<MobileDodOverview, MobileError> {
    let same = target.expected_node == anchor.profile.expected_node;
    let (source, issuer) =
        tokio::try_join!(Socket::open(shared, local, &anchor, target, false), async {
            if same {
                Ok(None)
            } else {
                Socket::issuer(shared, local, &anchor).await.map(Some)
            }
        })?;
    if !anchor.current(shared) || !source.current(shared, local, &anchor) {
        return Err(MobileError::Disconnected);
    }
    let authority = issuer.as_ref().unwrap_or(&source);
    if !same
        && (!authority.current(shared, local, &anchor)
            || !authority.scope.admits_peer(&source.scope))
    {
        return Err(denied());
    }
    // A cold second dial may have outlived the first binding. Re-attest on
    // the same socket before the first request capable of returning facts.
    if !same {
        authority.recheck().await?;
    }
    let started = Instant::now();
    let snapshot = source.read(assigned_only).await?;
    if !same {
        authority.recheck().await?;
    }
    let epoch = source.epoch();
    let valid_for = lifetime(&snapshot, epoch).ok_or_else(unavailable)?;
    let lease_id = reservation.id.clone();
    let mut result = MobileDodOverview {
        lease_id: lease_id.clone(),
        server_node_id: source.profile.expected_node.as_str().to_owned(),
        device_node_id: local.node_id().as_str().to_owned(),
        coordinator_epoch: epoch,
        membership_scope: authority.scope.reference(),
        assignments_only: assigned_only,
        snapshot: snapshot.into(),
        valid_for_millis: valid_for.as_millis() as u64,
        elapsed_millis: 0,
    };
    let retired = CancellationToken::new();
    let lease = Lease {
        _reservation: reservation,
        source,
        issuer,
        anchor,
        started,
        valid_for,
        retired: retired.clone(),
    };
    if !lease.current(shared, local) {
        return Err(MobileError::Disconnected);
    }
    result.elapsed_millis = started.elapsed().as_millis() as u64 + 1;
    if result.elapsed_millis >= result.valid_for_millis {
        return Err(unavailable());
    }
    let link = lease
        .anchor
        .link
        .upgrade()
        .ok_or(MobileError::Disconnected)?;
    shared
        .dod_overview
        .retained
        .lock()
        .map_err(|_| unavailable())?
        .insert(lease_id.clone(), lease);
    let weak = Arc::downgrade(shared);
    let stop = link.stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            ()=retired.cancelled()=>return,
            ()=stop.cancelled()=>{},
            ()=tokio::time::sleep_until((started+valid_for).into())=>{},
        }
        if let Some(shared) = weak.upgrade() {
            shared.dod_overview.close(&lease_id);
        }
    });
    Ok(result)
}

fn lifetime(snapshot: &Snapshot, epoch: u64) -> Option<Duration> {
    let mut seconds = MAX_AGE.as_secs();
    let now = snapshot.inbox.as_ref().map_or(snapshot.as_of_unix, |i| {
        i.as_of_unix.max(snapshot.as_of_unix)
    });
    if snapshot.health_stale == Some(false) {
        let at = snapshot
            .health_written_unix
            .filter(|at| *at > 0 && *at <= now)?;
        seconds =
            seconds.min(harw_types::dod_health::MAX_HEALTH_AGE_SECS.checked_sub(now.abs_diff(at))?);
    }
    for row in &snapshot.assignments {
        if row.coordinator_epoch != epoch || row.ticket.is_some() || row.expires_unix <= now {
            return None;
        }
        seconds = seconds.min(row.expires_unix.abs_diff(now));
    }
    (epoch != 0 && seconds > 0).then_some(Duration::from_secs(seconds))
}
