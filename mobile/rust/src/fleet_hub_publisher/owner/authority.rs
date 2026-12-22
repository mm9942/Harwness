//! A local monotonic lease over fresh, pinned TLS Owner evidence.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use harw_cloud_gateway::fleet::{
    FleetError, FleetTrust, Member, PeerBinding, Role, SurrenderVerifier,
    wire::{CandidateAuthorityView, CandidateGrant},
};
use harw_node_transport::{
    NodeIdentity, NodeVerifier, OwnerProcessChannelBinding, PinnedPeers, TranscriptWrappedVerifier,
    node_key_fingerprint,
};
use harw_onion::{OnionLocator, ProtectedOnionNetwork, rotation::LocatorGeneration};
use harw_protocol::onion_rollover::{CandidateChallenge, CandidateResponse};
use harw_types::NodeId;
use tokio_util::sync::CancellationToken;

use super::{Error, Result, Source, address::Change};

pub(super) const AUTHORITY_BUDGET: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Peer {
    identity: NodeIdentity,
    worker_epoch: Option<NonZeroU64>,
    surrender: Option<SurrenderVerifier>,
}

struct Lease {
    original_request_started: Instant,
    until: Instant,
    grant_issued: Option<NonZeroU64>,
    view: CandidateAuthorityView,
    members: BTreeSet<Member>,
    services: BTreeMap<(Role, PeerBinding), Peer>,
}

pub(in crate::fleet_hub_publisher) struct Trust {
    source: Source,
    local: PeerBinding,
    local_surrender: SurrenderVerifier,
    network: ProtectedOnionNetwork,
    stop: CancellationToken,
    address: Option<Arc<Change>>,
    prepared: AtomicBool,
    lease: Mutex<Option<Lease>>,
}

impl Trust {
    pub(super) fn new(
        source: Source,
        local: PeerBinding,
        local_surrender: SurrenderVerifier,
        network: ProtectedOnionNetwork,
        stop: CancellationToken,
        address: Option<Arc<Change>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            local,
            local_surrender,
            network,
            stop,
            address,
            prepared: AtomicBool::new(false),
            lease: Mutex::new(None),
        })
    }

    pub(super) fn network_current(&self) -> bool {
        !self.stop.is_cancelled() && self.network.is_current()
    }

    /// A durable preparation belongs to the exact grant that existed when
    /// the predecessor revision was selected. A replacement using identical
    /// public keys must not inherit a prior preparation after a restart.
    pub(super) fn prepared_at(&self, revision: u64) -> Result<()> {
        self.granted(|lease| {
            if lease.grant_issued?.get() > revision || revision > lease.view.original.revision {
                return None;
            }
            self.prepared.store(true, Ordering::Release);
            Some(())
        })
        .ok_or(Error::Denied)
    }

    pub(super) fn revoke(&self) {
        self.stop.cancel();
    }

    pub(super) fn view(&self) -> Option<CandidateAuthorityView> {
        self.live(|lease| Some(lease.view.clone()))
    }

    pub(in crate::fleet_hub_publisher) fn original_network(&self) -> ProtectedOnionNetwork {
        self.network.clone()
    }

    pub(in crate::fleet_hub_publisher) fn pinned_verifier(
        &self,
        phone: &NodeIdentity,
    ) -> Option<Arc<dyn NodeVerifier>> {
        self.live(|lease| {
            if lease.view.grant == CandidateGrant::Revoked {
                return None;
            }
            let mut pins = PinnedPeers::new();
            pins.pin_identity(&self.source.identity).ok()?;
            if self.prepared.load(Ordering::Acquire)
                && matches!(lease.view.grant, CandidateGrant::Current(_))
            {
                pins.pin_identity(phone).ok()?;
                for ((_, binding), peer) in &lease.services {
                    if binding == &self.local || binding == &self.source.previous.endpoint {
                        continue;
                    }
                    if peer.identity.node_id == phone.node_id {
                        return None;
                    }
                    pins.pin_identity(&peer.identity).ok()?;
                }
            }
            Some(Arc::new(TranscriptWrappedVerifier::new(pins)) as Arc<dyn NodeVerifier>)
        })
    }

    pub(super) fn install(&self, started: Instant, view: CandidateAuthorityView) -> Result<()> {
        let until = lease_deadline(started, Instant::now()).ok_or(Error::AuthorityExpired)?;
        let mut services = BTreeMap::new();
        let mut nodes = BTreeSet::new();
        for row in &view.services {
            let node_id = NodeId::try_from_str(&row.endpoint.node).map_err(|_| Error::Denied)?;
            if !nodes.insert(node_id.as_str().to_owned())
                || node_key_fingerprint(&row.public_key) != Some(row.endpoint.fingerprint)
            {
                return Err(Error::Denied);
            }
            let locator: harw_onion::OnionLocator =
                row.endpoint.onion.parse().map_err(|_| Error::Denied)?;
            if locator.to_string() != row.endpoint.onion {
                return Err(Error::Denied);
            }
            let surrender = match (row.role, &row.surrender, row.worker_epoch) {
                (Role::HubCandidate, Some(key), None) => Some(
                    SurrenderVerifier::new(key.version, key.public_key.clone())
                        .map_err(|_| Error::Denied)?,
                ),
                (Role::Worker, None, _) => None,
                _ => return Err(Error::Denied),
            };
            let peer = Peer {
                identity: NodeIdentity {
                    node_id,
                    public_key: row.public_key.clone(),
                    key_ref: String::new(),
                },
                surrender,
                worker_epoch: row.worker_epoch,
            };
            if services
                .insert((row.role, row.endpoint.clone()), peer)
                .is_some()
            {
                return Err(Error::Denied);
            }
        }
        let original = services.get(&(Role::HubCandidate, self.source.previous.endpoint.clone()));
        let local = services.get(&(Role::HubCandidate, self.local.clone()));
        if !original.is_some_and(|peer| {
            peer.identity.node_id == self.source.identity.node_id
                && peer.identity.public_key == self.source.identity.public_key
                && same_surrender(peer.surrender.as_ref(), &self.source.surrender)
        }) || !local
            .is_some_and(|peer| same_surrender(peer.surrender.as_ref(), &self.local_surrender))
            || view.original.revision < self.source.previous.revision
        {
            return Err(Error::Denied);
        }
        let members: BTreeSet<_> = view.current_members.iter().cloned().collect();
        if !members.contains(&view.owner) {
            return Err(Error::Denied);
        }
        let mut active = view.status.candidates.iter().filter(|row| {
            row.grant.endpoint == self.local
                && row.grant.role == Role::HubCandidate
                && row.revoked.is_none()
        });
        let grant_issued = if let CandidateGrant::Current(grant) = &view.grant {
            let membership = active.next().ok_or(Error::Denied)?;
            if grant.role != Role::HubCandidate
                || grant.host != view.owner
                || grant.endpoint != self.local
                || grant.worker_epoch.is_some()
                || &membership.grant != grant
                || membership.issued > view.original.revision
                || active.next().is_some()
            {
                return Err(Error::Denied);
            }
            Some(NonZeroU64::new(membership.issued).ok_or(Error::Denied)?)
        } else {
            if active.next().is_some() {
                return Err(Error::Denied);
            }
            None
        };
        let mut lease = self.lease.lock().map_err(|_| Error::Unavailable)?;
        if !self.network_current() || Instant::now() >= until {
            return Err(Error::AuthorityExpired);
        }
        if let Some(old) = lease.as_ref() {
            if old.grant_issued.is_some() && old.grant_issued != grant_issued {
                // This covers withdrawal and revocation followed by reissue
                // between refreshes, even if the role and keys look identical.
                self.revoke();
                return Err(Error::Denied);
            }
            if old.view.owner != view.owner
                || old.original_request_started >= started
                || old.view.original.revision > view.original.revision
                || matches!(old.view.grant, CandidateGrant::Revoked)
            {
                return Err(Error::Denied);
            }
        }
        *lease = Some(Lease {
            original_request_started: started,
            until,
            grant_issued,
            view,
            members,
            services,
        });
        Ok(())
    }

    fn live<T>(&self, read: impl FnOnce(&Lease) -> Option<T>) -> Option<T> {
        let lease = self.lease.lock().ok()?;
        let lease = lease.as_ref()?;
        if !self.network_current() || Instant::now() >= lease.until {
            return None;
        }
        let answer = read(lease)?;
        (self.network_current() && Instant::now() < lease.until).then_some(answer)
    }

    fn granted<T>(&self, read: impl FnOnce(&Lease) -> Option<T>) -> Option<T> {
        self.live(|lease| match lease.view.grant {
            CandidateGrant::Current(_) => read(lease),
            CandidateGrant::AwaitingExternalGrant | CandidateGrant::Revoked => None,
        })
    }
}

fn lease_deadline(sent: Instant, received: Instant) -> Option<Instant> {
    let until = sent.checked_add(AUTHORITY_BUDGET)?;
    (sent <= received && received < until).then_some(until)
}

fn same_surrender(actual: Option<&SurrenderVerifier>, expected: &SurrenderVerifier) -> bool {
    actual.is_some_and(|actual| {
        actual.version() == expected.version() && actual.public_key() == expected.public_key()
    })
}

impl FleetTrust for Trust {
    fn role_is_current(&self) -> bool {
        self.prepared.load(Ordering::Acquire) && self.granted(|_| Some(())).is_some()
    }

    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member> {
        if witness.is_dialer() || !witness.is_live() {
            return None;
        }
        let fingerprint = witness.verified_peer_key_fingerprint()?;
        self.granted(|lease| {
            let actor = &lease.view.owner;
            (witness.peer().node_id.as_str() == actor.node && fingerprint == actor.fingerprint)
                .then(|| actor.clone())
        })
    }

    fn owner_is_current(&self, member: &Member) -> bool {
        self.granted(|lease| (member == &lease.view.owner).then_some(()))
            .is_some()
    }

    fn member_is_current(&self, member: &Member) -> bool {
        self.granted(|lease| lease.members.contains(member).then_some(()))
            .is_some()
    }

    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
        self.granted(|lease| {
            lease
                .services
                .keys()
                .find(|(kind, identity)| {
                    *kind == role && identity.node == node && identity.fingerprint == fingerprint
                })
                .map(|(_, binding)| binding.clone())
        })
    }

    fn probe_service(&self, node: &str, fingerprint: [u8; 32]) -> Option<PeerBinding> {
        let old = &self.source.previous.endpoint;
        self.live(|lease| {
            (lease.view.grant != CandidateGrant::Revoked
                && old.node == node
                && old.fingerprint == fingerprint)
                .then(|| old.clone())
        })
    }

    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity> {
        if self.network_current()
            && role == Role::HubCandidate
            && binding == &self.source.previous.endpoint
        {
            return Some(self.source.identity.clone());
        }
        self.granted(|lease| {
            lease
                .services
                .get(&(role, binding.clone()))
                .map(|peer| peer.identity.clone())
        })
    }

    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64> {
        self.granted(|lease| {
            lease
                .services
                .get(&(Role::Worker, binding.clone()))?
                .worker_epoch
        })
    }

    /// Without an address key only the paired address serves. A candidate
    /// serves nothing until the change to it is durable.
    fn serves_address(
        &self,
        local: &PeerBinding,
        generation: LocatorGeneration,
        locator: &OnionLocator,
    ) -> bool {
        local == &self.local
            && match &self.address {
                Some(change) => change
                    .book()
                    .is_ok_and(|book| book.serves(generation, locator)),
                None => locator.to_string() == local.onion,
            }
    }

    fn address_probe(
        &self,
        peer: &PeerBinding,
        challenge: CandidateChallenge,
        generation: LocatorGeneration,
        locator: &OnionLocator,
    ) -> std::result::Result<CandidateResponse, FleetError> {
        if !self.role_is_current()
            || ![Role::Worker, Role::HubCandidate]
                .into_iter()
                .any(|role| self.service_identity(peer, role).is_some())
        {
            return Err(FleetError::Denied);
        }
        let change = self.address.as_ref().ok_or(FleetError::Denied)?;
        let book = change.book().map_err(|_| FleetError::Unavailable)?;
        book.controller
            .answer_probe(challenge, generation, locator)
            .map_err(|_| FleetError::Denied)
    }

    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<SurrenderVerifier> {
        if !self.network_current() {
            return None;
        }
        if binding == &self.local {
            return Some(self.local_surrender.clone());
        }
        if binding == &self.source.previous.endpoint {
            return Some(self.source.surrender.clone());
        }
        self.granted(|lease| {
            lease
                .services
                .get(&(Role::HubCandidate, binding.clone()))?
                .surrender
                .clone()
        })
    }
}

#[cfg(test)]
mod tests;
