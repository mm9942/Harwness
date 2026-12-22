//! Private evidence for multi-host assignment-only views.

use super::{
    Arc, ClientCaps, ClientChannel, ConnectCancellation, ConnectOptions, DodClient, DodError,
    DodSnapshot, DodSocket, DodSourceIdentity, Instant, MAX_VIEW_AGE, RPC_TIMEOUT, SessionPort,
    features, has, wire,
};
use harw_protocol::PortError;
use harw_types::ContentDigest;

#[cfg(test)]
mod tests;

const FEATURES: &[&str] = &[
    features::DOD_READ_V1,
    features::DOD_OVERVIEW_V1,
    features::DOD_INBOX_V1,
    features::DOD_ASSIGNED_V1,
];

pub(super) fn options() -> ConnectOptions {
    let mut options = ConnectOptions::new("DoD assignment overview");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = FEATURES.iter().map(|name| (*name).to_owned()).collect();
    options
}

/// One active, independently authenticated overview visit. Bind all selected
/// sources before asking for assignments. Keep their owning clients alive.
#[derive(Clone)]
pub struct DodOverviewSource(Arc<Source>);

// Keep this visit's interface closed. There is deliberately no general
// SessionPort, transparent reconnect or human decision method on Source.
trait Channel: Send + Sync {
    fn current(&self) -> bool;
    fn assignments(&self) -> bool;
    fn epoch(&self) -> u64;
    fn query(
        &self,
        request: wire::OverviewRequest,
    ) -> harw_protocol::PortFuture<'_, wire::OverviewReply>;
}

impl Channel for DodSocket {
    fn current(&self) -> bool {
        let transport = self.connection();
        !transport.peer_revoked()
            && transport
                .check_session_link(std::time::Duration::from_secs(60))
                .is_ok()
    }

    fn assignments(&self) -> bool {
        has(self, features::DOD_ASSIGNED_V1) && has(self, features::DOD_INBOX_V1)
    }

    fn epoch(&self) -> u64 {
        self.connection().hello_ack().host_epoch
    }

    fn query(
        &self,
        request: wire::OverviewRequest,
    ) -> harw_protocol::PortFuture<'_, wire::OverviewReply> {
        self.dod_overview(request)
    }
}

struct Source {
    socket: Box<dyn Channel>,
    visit: DodSourceIdentity,
    stop: ConnectCancellation,
    scope: wire::OverviewScope,
    caller: String,
    node: String,
    pin: String,
    locator: String,
}

impl DodClient {
    /// Resolve an exact current DoD membership without reading findings or
    /// opening the ordinary inbox. This does not grant another host access.
    ///
    /// # Errors
    /// Older hosts, absent memberships and changed enrollments are unavailable.
    pub async fn overview_source(&self) -> Result<DodOverviewSource, DodError> {
        let _active = self.active.try_lock().map_err(|_| DodError::Busy)?;
        let port = self
            .connect_with_options(ClientChannel::Dod, options())
            .await?;
        let hello = port.connection().hello_ack();
        if hello.host_epoch == 0
            || !has(&port, features::DOD_OVERVIEW_V1)
            || hello
                .features
                .iter()
                .any(|name| !FEATURES.contains(&name.as_str()))
        {
            return Err(DodError::Unavailable);
        }
        let bound = self
            .rpc(&port, port.dod_overview(wire::OverviewRequest::Bind {}))
            .await?;
        if !bound.scope.matches_publisher(
            self.node_id(),
            ContentDigest::of(self.profile.public_key()).as_bytes(),
        ) {
            return Err(DodError::Invalid);
        }
        Ok(DodOverviewSource(Arc::new(Source {
            socket: Box::new(port),
            visit: self.visit.clone(),
            stop: self.stop.clone(),
            scope: bound.scope,
            caller: self.caller.clone(),
            node: self.node_id().to_owned(),
            pin: self.pin(),
            locator: ContentDigest::of(
                self.profile
                    .0
                    .onion()
                    .ok_or(DodError::Invalid)?
                    .host()
                    .as_bytes(),
            )
            .to_string(),
        })))
    }
}

impl DodOverviewSource {
    /// Local liveness only. Does not dial, refresh or extend the observation.
    #[must_use]
    pub fn is_current(&self) -> bool {
        !self.0.stop.is_cancelled() && self.0.socket.current()
    }

    fn accepts(&self, source: &Self) -> bool {
        let issuer = &self.0;
        let target = &source.0;
        self.is_current()
            && source.is_current()
            && (Arc::ptr_eq(issuer, target)
                || (issuer.caller == target.caller
                    && issuer.pin != target.pin
                    && issuer.node != target.node
                    && issuer.locator != target.locator
                    && issuer.scope.admits_peer(&target.scope)))
    }

    async fn call(&self, request: wire::OverviewRequest) -> Result<wire::OverviewReply, DodError> {
        if !self.is_current() {
            return Err(DodError::Retired);
        }
        let reply = tokio::select! {
            biased;
            ()=self.0.stop.cancelled()=>return Err(DodError::Retired),
            result=tokio::time::timeout(RPC_TIMEOUT,self.0.socket.query(request))=>{
                result.map_err(|_|DodError::Unavailable)?.map_err(|error|match error{
                    PortError::Denied(_)=>DodError::Denied,
                    PortError::Revoked=>DodError::PeerRevoked,
                    PortError::Busy(_)=>DodError::Busy,
                    PortError::Protocol(_)=>DodError::Invalid,
                    _=>DodError::Unavailable,
                })?
            },
        };
        if !self.is_current() || reply.scope != self.0.scope {
            return Err(DodError::Retired);
        }
        Ok(reply)
    }

    /// Read only the assigned advisory identities allowed on this source.
    /// The issuer is an independently selected, still authenticated source.
    /// A returned view carries no ticket, receipt or answer capability.
    ///
    /// # Errors
    /// Rejects unlisted profiles, mixed tenants, mismatched device pins,
    /// expired visits and hosts lacking a granted assignment projection.
    pub async fn read_assignments(&self, issuer: &Self) -> Result<DodSnapshot, DodError> {
        if !issuer.accepts(self) {
            return Err(DodError::Denied);
        }
        if !self.0.socket.assignments() {
            return Err(DodError::Unavailable);
        }
        if !Arc::ptr_eq(&self.0, &issuer.0) {
            issuer.call(wire::OverviewRequest::Bind {}).await?;
        }
        if !issuer.accepts(self) {
            return Err(DodError::Denied);
        }
        let started = Instant::now();
        let reply = self
            .call(wire::OverviewRequest::Read {
                expected: self.0.scope.reference(),
                assignments_only: true,
            })
            .await?;
        let view = reply
            .summary
            .ok_or(DodError::Invalid)?
            .into_display(true)
            .map_err(|_| DodError::Invalid)?;
        if !Arc::ptr_eq(&self.0, &issuer.0) {
            issuer.call(wire::OverviewRequest::Bind {}).await?;
        }
        if !issuer.accepts(self)
            || started.elapsed() >= MAX_VIEW_AGE
            || view
                .assignments
                .iter()
                .any(|row| row.ticket.is_some() || row.coordinator_epoch != self.0.socket.epoch())
        {
            return Err(DodError::Stale);
        }
        let evidence = Evidence {
            issuer: issuer.clone(),
            source: self.clone(),
            rows: view.assignments.clone().into(),
            published: view.as_of_unix,
            health_at: view.health_written_unix,
        };
        let mut snapshot = DodSnapshot::from_wire(view, &self.0.visit, None, None, false);
        snapshot.assignments_supported = true;
        snapshot.overview = Some(evidence);
        snapshot.bind_observation(started, self.0.stop.clone());
        Ok(snapshot)
    }
}

#[derive(Clone)]
pub(super) struct Evidence {
    issuer: DodOverviewSource,
    source: DodOverviewSource,
    rows: Arc<[wire::AssignedIncident]>,
    published: i64,
    health_at: Option<i64>,
}

impl std::fmt::Debug for Evidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DodOverviewAdmission")
    }
}

impl Evidence {
    pub(super) fn live(&self, snapshot: &DodSnapshot) -> bool {
        self.issuer.accepts(&self.source)
            && self.source.0.visit == snapshot.source
            && self.rows.as_ref() == snapshot.assignments.as_slice()
            && self.published == snapshot.as_of_unix
            && self.health_at == snapshot.health_written_unix
    }

    pub(super) fn distinct_sibling(&self, other: &Self) -> bool {
        let one = &self.source.0;
        let two = &other.source.0;
        Arc::ptr_eq(&self.issuer.0, &other.issuer.0)
            && one.node != two.node
            && one.pin != two.pin
            && one.locator != two.locator
    }
}
