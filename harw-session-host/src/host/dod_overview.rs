//! The regular DoD read grant remains authoritative. This optional visit
//! exposes only a narrow overview after resolving the live membership and
//! comparing the exact local commitment, never a caller-provided identity.

use harw_protocol::{
    PortError,
    dod::{
        AssignedIncident, MAX_OVERVIEW_PEERS, OverviewReply, OverviewRequest, OverviewScope,
        OverviewSummary, SnapshotRequest,
    },
};
use harw_types::{ContentDigest, NodeId};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use super::{HostConnection, SessionHost};
use crate::{
    HostError,
    dod_read::{DodOverviewDelivery, DodReadOptions},
    membership::VerifiedUserMembership as Member,
};

type Proof = (ContentDigest, DodOverviewDelivery);
type VerifyRows = dyn Fn(&Member, &[AssignedIncident]) -> Option<Proof> + Send + Sync;

pub(super) struct Publisher {
    node: NodeId,
    pin: [u8; 32],
    peers: Option<Peers>,
    verify: Arc<VerifyRows>,
}

struct Peers {
    owner: String,
    targets: Vec<String>,
}

impl Peers {
    fn parse(raw: &str) -> Result<Self, HostError> {
        let invalid = || HostError::Denied("invalid DoD overview bindings".into());
        if raw.len() > 1024 {
            return Err(invalid());
        }
        let mut fields = raw.split_ascii_whitespace();
        let owner = fields.next().ok_or_else(invalid)?.to_owned();
        let targets: Vec<_> = fields.map(str::to_owned).collect();
        let valid = |id: &str| {
            id.len() == 64
                && id.bytes().any(|b| b != b'0')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        };
        if !valid(&owner)
            || targets.is_empty()
            || targets.len() > MAX_OVERVIEW_PEERS
            || targets
                .iter()
                .enumerate()
                .any(|(i, id)| !valid(id) || id == &owner || targets[..i].contains(id))
        {
            return Err(invalid());
        }
        Ok(Self { owner, targets })
    }
}

impl Publisher {
    fn scope(&self, member: &Member) -> Result<OverviewScope, PortError> {
        let scope = OverviewScope::from_membership(
            (self.node.as_str(), &self.pin),
            (member.tenant.as_str(), &member.user_id),
            (
                member.device.as_str(),
                member.node.as_str(),
                &member.key_fingerprint,
            ),
            member.issued_revision,
        )
        .ok_or(PortError::Revoked)?;
        match &self.peers {
            Some(peers) => scope.with_peers(&peers.owner, &peers.targets),
            None => Ok(scope),
        }
    }
}

impl SessionHost {
    /// Mount after installing the independent, exact Onion read grant.
    /// The optional first commitment identifies this server's issued owner,
    /// followed by up to seven selected peer commitments. Stale first entries
    /// authorize no overview. A missing list permits only standalone use.
    pub fn install_dod_overview(
        &self,
        node: NodeId,
        pin: [u8; 32],
        peers: Option<&str>,
        verify: impl Fn(&Member, &[AssignedIncident]) -> Option<(ContentDigest, DodOverviewDelivery)>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), HostError> {
        if self.inner.dod_read.get().is_none()
            || self.inner.user_memberships.get().is_none()
            || pin == [0; 32]
        {
            return Err(HostError::Revoked);
        }
        let peers = peers.map(Peers::parse).transpose()?;
        self.inner
            .dod_overview
            .set(Publisher {
                node,
                pin,
                peers,
                verify: Arc::new(verify),
            })
            .map_err(|_| HostError::Denied("DoD overview already installed".into()))
    }
}

const LIFETIME: Duration = Duration::from_secs(30);
const OBSERVATIONS: usize = 8;
#[derive(Clone)]
struct Observation {
    at: Instant,
    rows: Arc<[AssignedIncident]>,
    authority: ContentDigest,
    delivery: DodOverviewDelivery,
}

#[derive(Default)]
pub(super) struct Visit {
    pub(super) negotiated: AtomicBool,
    member: OnceLock<Member>,
    observations: Mutex<Vec<Observation>>,
}

impl Visit {
    fn observe(
        &self,
        publisher: &Publisher,
        member: &Member,
        started: Instant,
        mut rows: Vec<AssignedIncident>,
    ) -> Result<(), PortError> {
        if rows.is_empty() {
            return Ok(());
        }
        for row in &mut rows {
            row.ticket = None;
        }
        rows.sort_unstable_by(|a, b| (&a.sentinel, a.sequence).cmp(&(&b.sentinel, b.sequence)));
        let (authority, delivery) = (publisher.verify)(member, &rows).ok_or(PortError::Revoked)?;
        delivery(&mut || Ok(()))?;
        let mut retained = self
            .observations
            .try_lock()
            .map_err(|_| PortError::Revoked)?;
        retained.retain(|p| p.at.elapsed() < LIFETIME);
        // The CLI re-reads on the same connection immediately before render.
        // An identical proof only needs to be held once, until the newest
        // read expires. Every reply keeps its own original age bound.
        if let Some(previous) = retained
            .iter_mut()
            .find(|p| p.authority == authority && p.rows.as_ref() == rows.as_slice())
        {
            previous.at = previous.at.max(started);
            return Ok(());
        }
        if retained.len() >= OBSERVATIONS
            || rows.len() + retained.iter().map(|p| p.rows.len()).sum::<usize>()
                > harw_protocol::dod::MAX_ASSIGNED_INCIDENTS
        {
            return Err(PortError::Busy("DoD overview visit full".into()));
        }
        retained.push(Observation {
            at: started,
            authority,
            rows: rows.into(),
            delivery,
        });
        Ok(())
    }

    fn release(&self, write: &mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> {
        fn under_all(
            proofs: &[Observation],
            write: &mut dyn FnMut() -> Result<(), PortError>,
        ) -> Result<(), PortError> {
            let Some((first, rest)) = proofs.split_first() else {
                return write();
            };
            (first.delivery)(&mut || under_all(rest, write))
        }
        let retained = {
            let mut rows = self
                .observations
                .try_lock()
                .map_err(|_| PortError::Revoked)?;
            rows.retain(|p| p.at.elapsed() < LIFETIME);
            rows.clone()
        };
        under_all(&retained, write)
    }
}

impl HostConnection {
    fn overview_available(&self) -> bool {
        self.dod_overview.negotiated.load(Ordering::Acquire)
            && self.dod_projection_visit
            && self.dod_read_negotiated.load(Ordering::Acquire)
            && self.dod_read_service().is_some()
            && self.granted().is_ok_and(|caps| caps.observe)
            && !self.host.is_draining()
            && self.host.dod_overview.get().is_some()
    }

    /// Ordinary alerts and idle sockets need no periodic membership lookup.
    #[doc(hidden)]
    pub fn dod_overview_armed(&self) -> bool {
        self.dod_overview.member.get().is_some()
    }

    /// The listener watches only this optional read visit. Membership loss
    /// retires this socket, independent of Chat and ordinary owner actions.
    #[doc(hidden)]
    pub fn dod_overview_current(&self) -> bool {
        let Some(member) = self.dod_overview.member.get() else {
            return true;
        };
        self.overview_available()
            && self.identity_is_current()
            && self
                .host
                .user_memberships
                .get()
                .is_some_and(|registry| registry.binding_is_current(member).unwrap_or(false))
            && self.dod_overview.release(&mut || Ok(())).is_ok()
    }

    pub(super) fn guard_overview(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let member = self.dod_overview.member.get().ok_or(PortError::Revoked)?;
        if !self.overview_available() || !self.identity_is_current() {
            return Err(PortError::Revoked);
        }
        let registry = self.host.user_memberships.get().ok_or(PortError::Revoked)?;
        let policy = self.dod_policy_gate.as_ref().ok_or(PortError::Revoked)?;
        policy(&mut || {
            registry.with_endpoint_members(std::slice::from_ref(member), &mut || {
                self.dod_overview.release(write)
            })
        })
    }

    pub(super) async fn serve_overview(
        &self,
        request: OverviewRequest,
    ) -> Result<OverviewReply, PortError> {
        request.validate()?;
        if !self.overview_available() {
            return Err(PortError::Denied("DoD overview unavailable".into()));
        }
        let publisher = self.host.dod_overview.get().ok_or(PortError::Revoked)?;
        let member = self
            .authenticated_membership()
            .await?
            .ok_or(PortError::Revoked)?;
        let scope = publisher.scope(&member)?;
        let started = Instant::now();
        let summary = match &request {
            OverviewRequest::Bind {} => {
                if self.dod_overview.member.get_or_init(|| member.clone()) != &member {
                    return Err(PortError::Revoked);
                }
                None
            }
            OverviewRequest::Read {
                expected,
                assignments_only,
            } => {
                if self.dod_overview.member.get() != Some(&member) || *expected != scope.reference()
                {
                    return Err(PortError::Revoked);
                }
                let include_inbox = self.dod_inbox_negotiated.load(Ordering::Acquire);
                let assigned =
                    include_inbox && self.dod_assigned_negotiated.load(Ordering::Acquire);
                if *assignments_only && !assigned {
                    return Err(PortError::Denied("DoD assignments not negotiated".into()));
                }
                let query = if *assignments_only {
                    SnapshotRequest::assigned()
                } else {
                    SnapshotRequest {
                        include_inbox,
                        ..Default::default()
                    }
                };
                let options = DodReadOptions {
                    assignment_reader: assigned.then(|| member.clone()),
                    question_paging: false,
                    actor: None,
                };
                static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
                let permit = READS
                    .try_acquire()
                    .map_err(|_| PortError::Busy("DoD overview busy".into()))?;
                let read = Arc::clone(self.dod_read_service().ok_or(PortError::Revoked)?.read());
                let host = Arc::clone(&self.host);
                let visit = Arc::clone(&self.dod_overview);
                let assignments_only = *assignments_only;
                let summary = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let snapshot = read(query, options)?;
                    if !assigned && !snapshot.assignments.is_empty()
                        || !include_inbox && snapshot.inbox.is_some()
                    {
                        return Err(PortError::Revoked);
                    }
                    let rows = snapshot.assignments.clone();
                    let summary = OverviewSummary::from_snapshot(snapshot, assignments_only)?;
                    let publisher = host.dod_overview.get().ok_or(PortError::Revoked)?;
                    visit.observe(publisher, &member, started, rows)?;
                    Ok(summary)
                })
                .await
                .map_err(|_| PortError::Busy("DoD overview unavailable".into()))??;
                Some(summary)
            }
        };
        let reply = OverviewReply { scope, summary };
        reply.validate_for(&request)?;
        if started.elapsed() >= LIFETIME || !self.dod_overview_current() {
            return Err(PortError::Revoked);
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(at: Instant, allowed: Arc<AtomicBool>, held: Arc<AtomicBool>) -> Observation {
        Observation {
            at,
            rows: Arc::from([]),
            authority: ContentDigest::of(b"test"),
            delivery: Arc::new(move |write| {
                if !allowed.load(Ordering::Acquire) {
                    return Err(PortError::Revoked);
                }
                assert!(!held.swap(true, Ordering::AcqRel));
                let result = write();
                held.store(false, Ordering::Release);
                result
            }),
        }
    }

    #[test]
    fn every_poll_reacquires_each_authority_and_a_revoked_row_blocks_the_socket()
    -> Result<(), PortError> {
        let visit = Visit::default();
        let allowed = Arc::new(AtomicBool::new(true));
        let first = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicBool::new(false));
        let now = Instant::now();
        visit
            .observations
            .try_lock()
            .map_err(|_| PortError::Revoked)?
            .extend([
                observed(now, Arc::new(AtomicBool::new(true)), first.clone()),
                observed(now, allowed.clone(), next.clone()),
                // A lease which has already expired contributes no authority.
                observed(
                    now - LIFETIME,
                    Arc::new(AtomicBool::new(false)),
                    next.clone(),
                ),
            ]);
        let mut writes = 0;
        visit.release(&mut || {
            assert!(first.load(Ordering::Acquire) && next.load(Ordering::Acquire));
            writes += 1;
            Ok(())
        })?;
        assert!(!first.load(Ordering::Acquire) && !next.load(Ordering::Acquire));
        allowed.store(false, Ordering::Release);
        assert!(
            visit
                .release(&mut || {
                    writes += 1;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(writes, 1);
        assert!(!first.load(Ordering::Acquire) && !next.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn peer_set_requires_an_exact_issuer_and_unique_distinct_bindings() {
        let a = "aa".repeat(32);
        let b = "bb".repeat(32);
        assert!(Peers::parse(&format!("{a} {b}")).is_ok());
        assert!(Peers::parse(&a).is_err());
        assert!(Peers::parse(&format!("{a} {a}")).is_err());
        assert!(Peers::parse(&format!("{a} {b} {b}")).is_err());
        assert!(Peers::parse(&format!("{a} {}", "00".repeat(32))).is_err());
        assert!(Peers::parse(&format!("{a} {}", "AB".repeat(32))).is_err());
        let too_many = (1..=8)
            .map(|id| format!("{id:064x}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(Peers::parse(&format!("{a} {too_many}")).is_err());
    }
}
