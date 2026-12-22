//! Coordination routes import only the metadata owned by the fleet journal.
//! Worker execution remains owned by the local SessionHost/job runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use harw_node_transport::{NodeBody, NodeIdentity, OwnerProcessChannelBinding, node_key_fingerprint};
use harw_onion::AcceptedOnionIngress;
// Fleet has its own probe path, which is a different route.
use harw_protocol::onion_rollover::{
    CandidateChallenge, CandidateResponse, HUB_ADDRESS_PATH, HubAddressReply, HubAddressRequest,
    MAX_ROLLOVER_STATE, PROBE_PATH as ADDRESS_PROBE_PATH,
};
use http::{Request, Response};
use http_body_util::BodyExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;

use super::onion::{refusal, reply};
use super::store::MAX_BYTES;
use super::transport::{canonical_locator, decode, encode, hash};
use super::wire::*;
use super::*;

const CONTROL_LIMIT: usize = 16 * 1024;
const EVIDENCE_LIMIT: usize = 32 * 1024;
const CONTACT_LIMIT: Duration = Duration::from_secs(60);
const MAX_INFLIGHT: usize = 16;
const CANDIDATE_PROOF_SERVICES: usize = 66;

#[cfg(feature = "hub-fleet-compile")]
#[path = "compile_runtime.rs"]
pub(super) mod compile_runtime;
#[cfg(feature = "hub-fleet-hosted-turns")]
#[path = "process_runtime.rs"]
mod process_runtime;
#[cfg(feature = "hub-fleet-hosted-turns")]
#[path = "reservation_leases.rs"]
mod reservation_leases;
#[cfg(feature = "hub-fleet-hosted-turns")]
#[path = "turn_runtime.rs"]
mod turn_runtime;

pub struct FleetRuntime {
    pub(super) dialer: FleetDialer,
    trust: Arc<dyn FleetTrust>,
    authority: Authority,
    contact: Mutex<BTreeMap<PeerBinding, Instant>>,
    capacity: Semaphore,
    #[cfg(feature = "hub-fleet-hosted-turns")]
    hosted_turn_host: std::sync::OnceLock<turn_runtime::HostedTurnMount>,
    #[cfg(feature = "hub-fleet-hosted-turns")]
    reservation_leases: Arc<reservation_leases::ReservationLeases>,
    #[cfg(feature = "hub-fleet-hosted-turns")]
    process_offers: std::sync::OnceLock<Arc<process_runtime::LiveOffers>>,
    #[cfg(feature = "hub-fleet-compile")]
    compile_owner: std::sync::OnceLock<Arc<dyn compile_runtime::FleetCompileOwner>>,
    #[cfg(feature = "hub-fleet-compile")]
    compile_launches: Mutex<BTreeMap<Digest, compile_runtime::CompileLaunch>>,
}

enum Authority {
    Hub {
        store: Arc<HubStore>,
        predecessor: Option<HubBinding>,
        signer: Arc<dyn SurrenderSigner>,
    },
    Worker(Arc<WorkerStore>),
}

#[derive(Clone)]
struct Ingress {
    channel: OwnerProcessChannelBinding,
    onion: Arc<AcceptedOnionIngress>,
    plane: harw_onion::OnionPlane,
}

impl Ingress {
    fn live(&self) -> bool {
        self.onion.publication().plane() == self.plane
            && self.onion.publication().is_live()
            && !self.channel.is_dialer()
            && self.channel.is_live()
    }

    fn owner(&self, trust: &dyn FleetTrust, member: &Member) -> Result<()> {
        if !self.live() || !trust.role_is_current() || !trust.owner_is_current(member) {
            return Err(FleetError::Denied);
        }
        Ok(())
    }

    fn peer(&self, trust: &dyn FleetTrust, role: Role) -> Option<PeerBinding> {
        if !self.live() || !trust.role_is_current() {
            return None;
        }
        trust.service(
            self.channel.peer().node_id.as_str(),
            self.channel.verified_peer_key_fingerprint()?,
            role,
        )
    }

    fn require_peer(
        &self,
        trust: &dyn FleetTrust,
        role: Role,
        expected: &PeerBinding,
    ) -> Result<()> {
        if self.peer(trust, role).as_ref() != Some(expected) {
            return Err(FleetError::Denied);
        }
        Ok(())
    }
}

impl FleetRuntime {
    /// A standby/retired hub accepts preparation only from the actual current
    /// predecessor previously configured and independently pinned on this host.
    pub fn hub(
        store: HubStore,
        dialer: FleetDialer,
        trust: Arc<dyn FleetTrust>,
        predecessor: Option<HubBinding>,
        signer: Arc<dyn SurrenderSigner>,
    ) -> Result<Self> {
        if !trust
            .surrender_verifier(store.local())
            .is_some_and(|pin| pin.version() == signer.key_version())
        {
            return Err(FleetError::Denied);
        }
        if let Some(expected) = &predecessor {
            canonical_locator(&expected.endpoint)?;
            if expected.generation == 0
                || expected.revision == 0
                || expected.endpoint == *store.local()
                || trust
                    .service_identity(&expected.endpoint, Role::HubCandidate)
                    .is_none()
                || trust.surrender_verifier(&expected.endpoint).is_none()
            {
                return Err(FleetError::Denied);
            }
        }
        Self::new(
            Authority::Hub {
                store: Arc::new(store),
                predecessor,
                signer,
            },
            dialer,
            trust,
        )
    }

    pub fn worker(
        store: WorkerStore,
        dialer: FleetDialer,
        trust: Arc<dyn FleetTrust>,
    ) -> Result<Self> {
        Self::new(Authority::Worker(Arc::new(store)), dialer, trust)
    }

    fn new(authority: Authority, dialer: FleetDialer, trust: Arc<dyn FleetTrust>) -> Result<Self> {
        let runtime = Self {
            dialer,
            trust,
            authority,
            contact: Mutex::new(BTreeMap::new()),
            capacity: Semaphore::new(MAX_INFLIGHT),
            #[cfg(feature = "hub-fleet-hosted-turns")]
            hosted_turn_host: std::sync::OnceLock::new(),
            #[cfg(feature = "hub-fleet-hosted-turns")]
            reservation_leases: Arc::new(reservation_leases::ReservationLeases::default()),
            #[cfg(feature = "hub-fleet-hosted-turns")]
            process_offers: std::sync::OnceLock::new(),
            #[cfg(feature = "hub-fleet-compile")]
            compile_owner: std::sync::OnceLock::new(),
            #[cfg(feature = "hub-fleet-compile")]
            compile_launches: Mutex::new(BTreeMap::new()),
        };
        let peer = runtime.local();
        canonical_locator(peer)?;
        if runtime.dialer.local.node_id().as_str() != peer.node
            || node_key_fingerprint(&runtime.dialer.local.identity.public_key)
                != Some(peer.fingerprint)
        {
            return Err(FleetError::Denied);
        }
        Ok(runtime)
    }

    pub(super) fn local(&self) -> &PeerBinding {
        match &self.authority {
            Authority::Hub { store, .. } => store.local(),
            Authority::Worker(store) => store.local(),
        }
    }

    pub(super) fn has_current_worker_authority(&self) -> bool {
        matches!(&self.authority, Authority::Worker(_)) && self.trust.role_is_current()
    }

    fn fleet(&self) -> &str {
        match &self.authority {
            Authority::Hub { store, .. } => store.fleet(),
            Authority::Worker(store) => store.fleet(),
        }
    }

    pub(super) async fn route<B>(
        self: &Arc<Self>,
        request: Request<B>,
        channel: OwnerProcessChannelBinding,
        onion: Arc<AcceptedOnionIngress>,
        plane: harw_onion::OnionPlane,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Send + Unpin + 'static,
        B::Data: AsRef<[u8]> + Send,
    {
        let Ok(_permit) = self.capacity.try_acquire() else {
            return reply::<()>(Err(FleetError::Unavailable));
        };
        let ingress = Ingress {
            channel,
            onion,
            plane,
        };
        let path = request.uri().path().to_owned();
        if path != PROBE_PATH && !self.trust.role_is_current() {
            return refusal();
        }
        if !answers(&path, self.serves_address(&ingress).await) {
            return refusal();
        }
        #[cfg(feature = "hub-fleet-compile")]
        if matches!(
            path.as_str(),
            COMPILE_START_PATH | COMPILE_ADMIT_PATH | COMPILE_LOOKUP_PATH | COMPILE_CONFIRM_PATH
        ) {
            let response = self
                .route_compile(&path, request.into_body(), ingress.clone())
                .await;
            return if ingress.live() { response } else { refusal() };
        }
        #[cfg(feature = "hub-fleet-hosted-turns")]
        if matches!(
            path.as_str(),
            PROCESS_RESERVE_PATH | PROCESS_OFFER_PATH | PROCESS_LOOKUP_PATH
        ) {
            let response = self
                .route_process(&path, request.into_body(), ingress.clone())
                .await;
            return if ingress.live() && self.trust.role_is_current() {
                response
            } else {
                refusal()
            };
        }
        #[cfg(feature = "hub-fleet-hosted-turns")]
        if matches!(
            path.as_str(),
            HOSTED_TURN_PLACEMENT_PATH
                | HOSTED_TURN_RESERVE_PATH
                | HOSTED_TURN_OBSERVE_PATH
                | HOSTED_TURN_LOOKUP_PATH
        ) {
            let response = self
                .route_hosted_turn(&path, request.into_body(), ingress.clone())
                .await;
            return if ingress.live() && self.trust.role_is_current() {
                response
            } else {
                refusal()
            };
        }
        let response = match path.as_str() {
            STATUS_PATH
            | MEMBERSHIP_PATH
            | BEGIN_PATH
            | ADVANCE_PATH
            | OUTCOME_PATH
            | CANDIDATE_AUTHORITY_PATH => {
                if !matches!(self.authority, Authority::Hub { .. }) {
                    return refusal();
                }
                let trust = self.trust.clone();
                let channel = ingress.channel.clone();
                let Ok(Some(actor)) =
                    tokio::task::spawn_blocking(move || trust.current_owner(&channel)).await
                else {
                    return refusal();
                };
                if !ingress.live() || !actor.valid() {
                    return refusal();
                }
                self.from_owner(&path, request.into_body(), ingress.clone(), actor)
                    .await
            }
            PROBE_PATH | PREPARE_PATH | FENCE_PATH | STAGE_PATH | COMMIT_PATH | ADOPT_PATH => {
                let Some(peer) = self
                    .authenticate_service(&ingress, Role::HubCandidate, path == PROBE_PATH)
                    .await
                else {
                    return refusal();
                };
                self.from_hub(&path, request.into_body(), ingress.clone(), peer)
                    .await
            }
            ASSIGNMENT_PATH => {
                let Some(peer) = self
                    .authenticate_service(&ingress, Role::Worker, false)
                    .await
                else {
                    return refusal();
                };
                self.from_worker(&path, request.into_body(), ingress.clone(), peer)
                    .await
            }
            HUB_ADDRESS_PATH => {
                let Some(peer) = self
                    .authenticate_service(&ingress, Role::HubCandidate, false)
                    .await
                else {
                    return refusal();
                };
                match decode::<HubAddressRequest, _>(request.into_body(), MAX_ROLLOVER_STATE).await
                {
                    Ok(request) => {
                        // The body may arrive slowly. Check the Hub again.
                        let current = self
                            .authenticate_service(&ingress, Role::HubCandidate, false)
                            .await;
                        if current.as_ref() != Some(&peer) {
                            return refusal();
                        }
                        reply(self.change_address(&peer, request).await)
                    }
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            ADDRESS_PROBE_PATH => {
                if !matches!(self.authority, Authority::Hub { .. }) {
                    return refusal();
                }
                let Some((role, peer)) = self.authenticate_address_peer(&ingress).await else {
                    return refusal();
                };
                match decode(request.into_body(), MAX_ROLLOVER_STATE).await {
                    Ok(challenge) => reply(
                        self.answer_address_probe(ingress.clone(), role, peer, challenge)
                            .await,
                    ),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            _ => return refusal(),
        };
        if ingress.live() && (path == PROBE_PATH || self.trust.role_is_current()) {
            response
        } else {
            refusal()
        }
    }

    /// Ask trust about the accepted publication. The answer can wait for a
    /// lock, and a failed check does not serve.
    async fn serves_address(&self, ingress: &Ingress) -> bool {
        let trust = self.trust.clone();
        let ingress = ingress.clone();
        let local = self.local().clone();
        tokio::task::spawn_blocking(move || {
            let publication = ingress.onion.publication();
            trust.serves_address(
                &local,
                publication.locator_generation(),
                publication.locator(),
            )
        })
        .await
        .unwrap_or(false)
    }

    /// Every enrolled service can check the reachability of a new address.
    async fn authenticate_address_peer(&self, ingress: &Ingress) -> Option<(Role, PeerBinding)> {
        for role in [Role::Worker, Role::HubCandidate] {
            if let Some(peer) = self.authenticate_service(ingress, role, false).await {
                return Some((role, peer));
            }
        }
        None
    }

    /// Generation and locator come from the accepted publication, never from
    /// the request.
    async fn answer_address_probe(
        &self,
        ingress: Ingress,
        role: Role,
        peer: PeerBinding,
        challenge: CandidateChallenge,
    ) -> Result<CandidateResponse> {
        let trust = self.trust.clone();
        tokio::task::spawn_blocking(move || -> Result<CandidateResponse> {
            ingress.require_peer(trust.as_ref(), role, &peer)?;
            let publication = ingress.onion.publication();
            trust.address_probe(
                &peer,
                challenge,
                publication.locator_generation(),
                publication.locator(),
            )
        })
        .await
        .map_err(|_| FleetError::Unavailable)?
    }

    /// The step may already be durable when its answer is unusable, so that is
    /// never reported as a denial.
    async fn change_address(
        &self,
        peer: &PeerBinding,
        request: HubAddressRequest,
    ) -> Result<HubAddressReply> {
        request.validate().map_err(|_| FleetError::Invalid)?;
        let reply = self
            .trust
            .address_change(peer, request, &self.dialer)
            .await?;
        reply.validate().map_err(|_| FleetError::Unavailable)?;
        Ok(reply)
    }

    async fn authenticate_service(
        &self,
        ingress: &Ingress,
        role: Role,
        probe: bool,
    ) -> Option<PeerBinding> {
        let trust = self.trust.clone();
        let ingress = ingress.clone();
        tokio::task::spawn_blocking(move || {
            if probe && ingress.live() {
                trust.probe_service(
                    ingress.channel.peer().node_id.as_str(),
                    ingress.channel.verified_peer_key_fingerprint()?,
                )
            } else {
                ingress.peer(trust.as_ref(), role)
            }
        })
        .await
        .ok()
        .flatten()
    }

    async fn from_owner<B>(
        self: &Arc<Self>,
        path: &str,
        body: B,
        ingress: Ingress,
        actor: Member,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin,
        B::Data: AsRef<[u8]>,
    {
        match path {
            STATUS_PATH => {
                if let Err(error) = decode::<(), _>(body, CONTROL_LIMIT).await {
                    return reply::<()>(Err(error));
                }
                reply(self.status(ingress, actor).await)
            }
            CANDIDATE_AUTHORITY_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(request) => reply(self.candidate_authority(ingress, actor, request).await),
                Err(error) => reply::<()>(Err(error)),
            },
            MEMBERSHIP_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(request) => reply(self.membership(ingress, actor, request).await),
                Err(error) => reply::<()>(Err(error)),
            },
            BEGIN_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(request) => reply(self.begin(ingress, actor, request).await),
                Err(error) => reply::<()>(Err(error)),
            },
            ADVANCE_PATH => match decode::<AdvanceRequest, _>(body, CONTROL_LIMIT).await {
                Ok(request)
                    if super::machine::valid_id(&request.id) && request.digest != [0; 32] =>
                {
                    reply(self.advance(ingress, actor, request).await)
                }
                Ok(_) => reply::<()>(Err(FleetError::Invalid)),
                Err(error) => reply::<()>(Err(error)),
            },
            OUTCOME_PATH => match decode::<OutcomeRequest, _>(body, CONTROL_LIMIT).await {
                Ok(request) if super::machine::valid_id(&request.id) => {
                    reply(self.read_outcome(ingress, actor, request.id).await)
                }
                Ok(_) => reply::<()>(Err(FleetError::Invalid)),
                Err(error) => reply::<()>(Err(error)),
            },
            _ => refusal(),
        }
    }

    async fn status(self: &Arc<Self>, ingress: Ingress, actor: Member) -> Result<FleetStatus> {
        let runtime = self.clone();
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.owner(trust, &actor)?;
                let snapshot = state.snapshot(&actor)?;
                let view = runtime.status_view(state, snapshot)?;
                ingress.owner(trust, &actor)?;
                Ok(view)
            })
        })
        .await
    }

    fn status_view(&self, state: &HubJournal, snapshot: &FleetSnapshot) -> Result<FleetStatus> {
        let coordinator = match state.active() {
            Ok(current) => CoordinatorStatus::Active(current.clone()),
            Err(FleetError::Frozen) => CoordinatorStatus::Fencing,
            Err(FleetError::Withdrawn) => CoordinatorStatus::Withdrawn,
            _ => CoordinatorStatus::Standby,
        };
        let mut candidates = Vec::new();
        let mut workers = Vec::new();
        let contact = self.contact.lock().map_err(|_| FleetError::Unavailable)?;
        for membership in &snapshot.grants {
            let endpoint = &membership.grant.endpoint;
            match membership.grant.role {
                Role::HubCandidate => candidates.push(membership.clone()),
                Role::Worker => workers.push(WorkerStatus {
                    membership: membership.clone(),
                    adopted_generation: match &coordinator {
                        CoordinatorStatus::Active(hub) if state.worker_adopted(endpoint) => {
                            Some(hub.generation)
                        }
                        _ => None,
                    },
                    contact_age_seconds: contact
                        .get(endpoint)
                        .map(Instant::elapsed)
                        .filter(|age| *age <= CONTACT_LIMIT)
                        .map(|age| age.as_secs()),
                }),
            }
        }
        Ok(FleetStatus {
            fleet: snapshot.fleet.clone(),
            local_service: state.local().clone(),
            coordinator,
            membership_revision: snapshot.revision,
            candidates,
            workers,
        })
    }

    async fn candidate_authority(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        request: CandidateAuthorityRequest,
    ) -> Result<CandidateAuthorityView> {
        canonical_locator(&request.predecessor)?;
        canonical_locator(&request.candidate)?;
        if request.nonce == [0; 32]
            || request.fleet != self.fleet()
            || &request.predecessor != self.local()
            || request.candidate == request.predecessor
            || request.candidate.node == actor.node
            || request.candidate.fingerprint == actor.fingerprint
        {
            return Err(FleetError::Denied);
        }
        let runtime = self.clone();
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.owner(trust, &actor)?;
                let snapshot = state.snapshot(&actor)?;
                let original = state
                    .candidate_authority_origin(&request.candidate)?
                    .clone();
                if original.endpoint != request.predecessor
                    || original.generation != request.generation
                {
                    return Err(FleetError::Stale);
                }
                let mut selected = BTreeSet::from([
                    (Role::HubCandidate, request.predecessor.clone()),
                    (Role::HubCandidate, request.candidate.clone()),
                ]);
                let mut hosts = BTreeSet::from([actor.clone()]);
                for row in &snapshot.grants {
                    if row.revoked.is_none()
                        || (row.grant.role == Role::Worker && row.retirement.is_none())
                    {
                        selected.insert((row.grant.role, row.grant.endpoint.clone()));
                        hosts.insert(row.grant.host.clone());
                    }
                }
                if selected.len() > CANDIDATE_PROOF_SERVICES {
                    return Err(FleetError::Capacity);
                }
                let services: Vec<_> = selected
                    .into_iter()
                    .filter_map(|(role, endpoint)| current_candidate_service(trust, endpoint, role))
                    .collect();
                if ![&request.predecessor, &request.candidate]
                    .into_iter()
                    .all(|required| {
                        services
                            .iter()
                            .any(|row| row.role == Role::HubCandidate && &row.endpoint == required)
                    })
                {
                    return Err(FleetError::Denied);
                }
                let grant = match state.current_role(Role::HubCandidate, &request.candidate) {
                    Some(grant) if grant.host == actor => {
                        validate_grant(trust, grant)?;
                        CandidateGrant::Current(grant.clone())
                    }
                    Some(_) => return Err(FleetError::Denied),
                    None if snapshot.grants.iter().any(|row| {
                        row.grant.role == Role::HubCandidate
                            && row.grant.endpoint == request.candidate
                            && row.revoked.is_some()
                    }) =>
                    {
                        CandidateGrant::Revoked
                    }
                    None => CandidateGrant::AwaitingExternalGrant,
                };
                let current_members = hosts
                    .into_iter()
                    .filter(|host| trust.member_is_current(host))
                    .collect();
                let status = runtime.status_view(state, snapshot)?;
                ingress.owner(trust, &actor)?;
                // The exact enrolled candidate and origin must remain independently pinned.
                if ![&request.predecessor, &request.candidate]
                    .into_iter()
                    .all(|required| {
                        services
                            .iter()
                            .find(|row| row.role == Role::HubCandidate && &row.endpoint == required)
                            .is_some_and(|earlier| {
                                current_candidate_service(
                                    trust,
                                    required.clone(),
                                    Role::HubCandidate,
                                )
                                .as_ref()
                                    == Some(earlier)
                            })
                    })
                {
                    return Err(FleetError::Denied);
                }
                let can_request_candidate_grant = grant == CandidateGrant::AwaitingExternalGrant
                    && state.active().is_ok_and(|active| active == &original);
                let enrollment_recorded_revision =
                    if let Some(receipt) = &request.enrollment_receipt {
                        match &receipt.change {
                            MembershipChange::Grant(grant)
                                if grant.host == actor
                                    && grant.role == Role::HubCandidate
                                    && grant.endpoint == request.candidate
                                    && grant.worker_epoch.is_none() => {}
                            _ => return Err(FleetError::Denied),
                        }
                        state.membership_retry(&actor, &receipt.id, receipt.digest()?)?
                    } else {
                        None
                    };
                ingress.owner(trust, &actor)?;
                Ok(CandidateAuthorityView {
                    request,
                    owner: actor,
                    original,
                    status,
                    grant,
                    can_request_candidate_grant,
                    enrollment_recorded_revision,
                    current_members,
                    services,
                })
            })
        })
        .await
    }

    async fn membership(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        request: MembershipRequest,
    ) -> Result<u64> {
        let digest = request.digest()?;
        let prior = self
            .with_hub({
                let (ingress, actor, id) = (ingress.clone(), actor.clone(), request.id.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        let retry = state.membership_retry(&actor, &id, digest)?;
                        let binding = if retry.is_none() {
                            Some(state.active()?.clone())
                        } else {
                            None
                        };
                        Ok((retry, binding))
                    })
                }
            })
            .await?;
        if let Some(revision) = prior.0 {
            return Ok(revision);
        }
        let current = prior.1.ok_or(FleetError::Unavailable)?;
        if current.revision != request.expected_revision {
            return Err(FleetError::Stale);
        }
        let work = match &request.change {
            MembershipChange::Grant(grant) | MembershipChange::Rotate { grant, .. } => {
                Some(grant.clone())
            }
            MembershipChange::Revoke(..) => None,
        };
        let probe = if let Some(grant) = &work {
            let probe = Probe {
                fleet: self.fleet().into(),
                tenant: grant.host.tenant.clone(),
                nonce: nonce()?,
            };
            let response: ProbeReply = self
                .call(&grant.endpoint, grant.role, PROBE_PATH, &probe)
                .await?;
            if response.probe != probe
                || response.endpoint != grant.endpoint
                || response.role != grant.role
                || (grant.role == Role::Worker && response.enrolled_hub.is_none())
            {
                return Err(FleetError::Denied);
            }
            Some(response)
        } else {
            None
        };
        let revision = self
            .with_hub(move |store, trust| {
                store.update(|state| {
                    ingress.owner(trust, &actor)?;
                    if let Some(revision) = state.membership_retry(&actor, &request.id, digest)? {
                        return Ok(revision);
                    }
                    if let Some(grant) = &work {
                        validate_grant(trust, grant)?;
                    }
                    let revision = state.apply_membership(
                        &actor,
                        request.expected_revision,
                        &request.id,
                        digest,
                        request.change,
                    )?;
                    if let Some(ProbeReply {
                        role: Role::Worker,
                        enrolled_hub: Some(enrolled),
                        endpoint,
                        ..
                    }) = &probe
                    {
                        state.record_enrollment(endpoint, enrolled)?;
                    }
                    Ok(revision)
                })
            })
            .await?;
        Ok(revision)
    }

    async fn begin(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        request: BeginRequest,
    ) -> Result<TransferOutcome> {
        let digest = request.digest()?;
        let retry = self
            .with_hub({
                let (ingress, actor, request) = (ingress.clone(), actor.clone(), request.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        if let Some(retry) = state.transfer_retry(&actor, &request.id, digest)? {
                            return Ok(Some(retry));
                        }
                        if state.active()? != &request.preparation.previous {
                            return Err(FleetError::Stale);
                        }
                        let grant = state
                            .current_role(Role::HubCandidate, &request.preparation.endpoint)
                            .ok_or(FleetError::Denied)?;
                        if grant.host != actor
                            || request.preparation.actor != actor
                            || request.preparation.fleet != state.fleet()
                        {
                            return Err(FleetError::Denied);
                        }
                        validate_grant(trust, grant)?;
                        Ok(None)
                    })
                }
            })
            .await?;
        if let Some(outcome) = retry {
            return Ok(outcome);
        }
        let prepared: PreparedCandidate = self
            .call(
                &request.preparation.endpoint,
                Role::HubCandidate,
                PREPARE_PATH,
                &request.preparation,
            )
            .await?;
        if prepared != request.preparation {
            return Err(FleetError::Denied);
        }
        self.with_hub(move |store, trust| {
            store.update(|state| {
                ingress.owner(trust, &actor)?;
                if let Some(retry) = state.transfer_retry(&actor, &request.id, digest)? {
                    return Ok(retry);
                }
                validate_grant(
                    trust,
                    state
                        .current_role(Role::HubCandidate, &request.preparation.endpoint)
                        .ok_or(FleetError::Denied)?,
                )?;
                let intent = state.reserve(
                    &actor,
                    TransferRequest {
                        id: request.id,
                        digest,
                        expected: request.preparation.previous,
                        preparation: prepared,
                    },
                )?;
                Ok(TransferOutcome::Pending((&intent).into()))
            })
        })
        .await
    }

    async fn read_outcome(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        operation: String,
    ) -> Result<TransferOutcome> {
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.owner(trust, &actor)?;
                state.outcome(&actor, &operation)
            })
        })
        .await
    }

    async fn advance(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        request: AdvanceRequest,
    ) -> Result<TransferOutcome> {
        let outcome = self
            .read_outcome(ingress.clone(), actor.clone(), request.id.clone())
            .await?;
        let original_digest = match &outcome {
            TransferOutcome::Unknown => return Ok(outcome),
            TransferOutcome::Pending(transition) => transition.digest,
            TransferOutcome::Surrendered(decision) => decision.stage.transition.digest,
            TransferOutcome::Committed(receipt) => {
                receipt.surrender.decision.stage.transition.digest
            }
        };
        if original_digest != request.digest {
            return Err(FleetError::Conflict);
        }
        match &outcome {
            TransferOutcome::Unknown => Ok(outcome),
            TransferOutcome::Pending(transition) => {
                self.advance_fencing(ingress, actor, transition.clone(), outcome)
                    .await
            }
            TransferOutcome::Surrendered(decision) => {
                let artifact = self.release_surrender(&ingress, &actor, decision).await?;
                let receipt: CommitReceipt = self
                    .call(
                        &decision.candidate,
                        Role::HubCandidate,
                        COMMIT_PATH,
                        &artifact,
                    )
                    .await?;
                let candidate = decision.candidate.clone();
                self.with_hub(move |store, trust| {
                    store.update(|state| {
                        ingress.owner(trust, &actor)?;
                        state.record_commit(&actor, &candidate, receipt.clone())?;
                        Ok(TransferOutcome::Committed(receipt))
                    })
                })
                .await
            }
            TransferOutcome::Committed(receipt) => {
                if &receipt.current.endpoint == self.local() {
                    self.advance_adoption(ingress, actor, receipt.clone())
                        .await?;
                }
                Ok(outcome)
            }
        }
    }

    async fn release_surrender(
        &self,
        ingress: &Ingress,
        actor: &Member,
        decision: &SurrenderDecision,
    ) -> Result<SurrenderArtifact> {
        let current = self
            .with_hub({
                let (ingress, actor, id) = (
                    ingress.clone(),
                    actor.clone(),
                    decision.stage.transition.operation.clone(),
                );
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        state.surrender_artifact(&actor, &id)
                    })
                }
            })
            .await?;
        if let Some(artifact) = current {
            return Ok(artifact);
        }
        let Authority::Hub { signer, .. } = &self.authority else {
            return Err(FleetError::Denied);
        };
        let key_version = signer.key_version();
        let transcript = SurrenderTranscript::new(decision, key_version)?;
        let signature = signer.sign(&transcript).await?;
        let artifact = SurrenderArtifact {
            decision: decision.clone(),
            proof: SurrenderProof {
                key_version,
                signature,
            },
        };
        let (ingress, actor) = (ingress.clone(), actor.clone());
        self.with_hub(move |store, trust| {
            store.update(|state| {
                ingress.owner(trust, &actor)?;
                verify_surrender(trust, &artifact)?;
                state.record_surrender_proof(&actor, &artifact.decision, artifact.proof)
            })
        })
        .await
    }

    async fn advance_fencing(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        transition: Transition,
        outcome: TransferOutcome,
    ) -> Result<TransferOutcome> {
        let fence = self
            .with_hub({
                let (ingress, actor, id) =
                    (ingress.clone(), actor.clone(), transition.operation.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        state.next_fence(&actor, &id)
                    })
                }
            })
            .await?;
        if let Some((worker, intent)) = fence {
            let ack: FenceAck = self
                .call(&worker, Role::Worker, FENCE_PATH, &intent)
                .await
                .map_err(|error| {
                    if error == FleetError::Unavailable {
                        FleetError::AwaitingWorkerFence
                    } else {
                        error
                    }
                })?;
            self.observe(&worker);
            return self
                .with_hub(move |store, trust| {
                    store.update(|state| {
                        ingress.owner(trust, &actor)?;
                        state.record_fence(&worker, ack)?;
                        Ok(outcome)
                    })
                })
                .await;
        }
        let checkpoint = self
            .with_hub({
                let (ingress, actor) = (ingress.clone(), actor.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        let checkpoint = state.checkpoint()?;
                        if Transition::from(&checkpoint.intent) != transition {
                            return Err(FleetError::Stale);
                        }
                        validate_snapshot(trust, &checkpoint.snapshot)?;
                        Ok(checkpoint)
                    })
                }
            })
            .await?;
        let candidate = checkpoint.intent.preparation.endpoint.clone();
        let stage: StageAck = self
            .call(&candidate, Role::HubCandidate, STAGE_PATH, &checkpoint)
            .await?;
        let checkpoint_digest = hash(b"checkpoint", &checkpoint)?;
        let worker_obligations_digest =
            hash(b"worker-obligations", &checkpoint.intent.obligations)?;
        self.with_hub(move |store, trust| {
            store.update(|state| {
                ingress.owner(trust, &actor)?;
                validate_snapshot(trust, &checkpoint.snapshot)?;
                state
                    .surrender(
                        &candidate,
                        stage,
                        checkpoint_digest,
                        worker_obligations_digest,
                    )
                    .map(TransferOutcome::Surrendered)
            })
        })
        .await
    }

    async fn advance_adoption(
        self: &Arc<Self>,
        ingress: Ingress,
        actor: Member,
        receipt: CommitReceipt,
    ) -> Result<()> {
        let worker = self
            .with_hub({
                let (ingress, actor, receipt) = (ingress.clone(), actor.clone(), receipt.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        state.next_adoption(&actor, &receipt)
                    })
                }
            })
            .await?;
        if let Some(worker) = worker {
            let ack: AdoptionAck = self
                .call(&worker, Role::Worker, ADOPT_PATH, &receipt)
                .await
                .map_err(|error| {
                    if error == FleetError::Unavailable {
                        FleetError::AwaitingWorkerAdoption
                    } else {
                        error
                    }
                })?;
            self.observe(&worker);
            self.with_hub(move |store, trust| {
                store.update(|state| {
                    ingress.owner(trust, &actor)?;
                    if !ack.worker.retire {
                        validate_grant(
                            trust,
                            state
                                .current_role(Role::Worker, &worker)
                                .ok_or(FleetError::Denied)?,
                        )?;
                    }
                    state.record_adoption(&worker, &ack)
                })
            })
            .await?;
        }
        Ok(())
    }

    async fn from_hub<B>(
        self: &Arc<Self>,
        path: &str,
        body: B,
        ingress: Ingress,
        peer: PeerBinding,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin,
        B::Data: AsRef<[u8]>,
    {
        match path {
            PROBE_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(probe) => reply(self.probe(ingress, peer, probe).await),
                Err(e) => reply::<()>(Err(e)),
            },
            PREPARE_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(request) => reply(self.prepare(ingress, peer, request).await),
                Err(e) => reply::<()>(Err(e)),
            },
            FENCE_PATH => match decode::<HandoverIntent, _>(body, MAX_BYTES).await {
                Ok(intent) => reply(
                    self.with_worker(move |store, trust| {
                        store.update(|state| {
                            ingress.require_peer(trust, Role::HubCandidate, &peer)?;
                            state.pre_fence(&peer, &intent)
                        })
                    })
                    .await,
                ),
                Err(e) => reply::<()>(Err(e)),
            },
            STAGE_PATH => match decode::<Checkpoint, _>(body, MAX_BYTES).await {
                Ok(checkpoint) => reply(
                    self.with_hub(move |store, trust| {
                        store.update(|state| {
                            ingress.require_peer(trust, Role::HubCandidate, &peer)?;
                            validate_snapshot(trust, &checkpoint.snapshot)?;
                            let digest = hash(b"checkpoint", &checkpoint)?;
                            let obligations =
                                hash(b"worker-obligations", &checkpoint.intent.obligations)?;
                            state.stage(&peer, checkpoint, digest, obligations)
                        })
                    })
                    .await,
                ),
                Err(e) => reply::<()>(Err(e)),
            },
            COMMIT_PATH => match decode::<SurrenderArtifact, _>(body, EVIDENCE_LIMIT).await {
                Ok(artifact) => reply(
                    self.with_hub(move |store, trust| {
                        store.update(|state| {
                            ingress.require_peer(trust, Role::HubCandidate, &peer)?;
                            verify_surrender(trust, &artifact)?;
                            state.commit(&peer, &artifact, |snapshot| {
                                validate_snapshot(trust, snapshot)
                            })
                        })
                    })
                    .await,
                ),
                Err(e) => reply::<()>(Err(e)),
            },
            ADOPT_PATH => match decode(body, EVIDENCE_LIMIT).await {
                Ok(receipt) => reply(self.adopt(ingress, peer, receipt).await),
                Err(e) => reply::<()>(Err(e)),
            },
            _ => refusal(),
        }
    }

    async fn probe(
        self: &Arc<Self>,
        ingress: Ingress,
        peer: PeerBinding,
        probe: Probe,
    ) -> Result<ProbeReply> {
        if probe.fleet != self.fleet() || probe.nonce == [0; 32] {
            return Err(FleetError::Denied);
        }
        let endpoint = self.local().clone();
        match &self.authority {
            Authority::Hub {
                predecessor: Some(predecessor),
                ..
            } if predecessor.endpoint == peer => {
                let trust = self.trust.clone();
                let peer = peer.clone();
                tokio::task::spawn_blocking(move || {
                    if !ingress.live()
                        || trust.probe_service(&peer.node, peer.fingerprint).as_ref() != Some(&peer)
                    {
                        return Err(FleetError::Denied);
                    }
                    Ok(ProbeReply {
                        probe,
                        endpoint,
                        role: Role::HubCandidate,
                        enrolled_hub: None,
                    })
                })
                .await
                .map_err(|_| FleetError::Unavailable)?
            }
            Authority::Hub { .. } => Err(FleetError::Denied),
            Authority::Worker(_) => {
                self.with_worker(move |store, trust| {
                    store.read(|state| {
                        ingress.require_peer(trust, Role::HubCandidate, &peer)?;
                        worker_probe_reply(state, &peer, probe, trust.worker_epoch(state.local()))
                    })
                })
                .await
            }
        }
    }

    async fn prepare(
        self: &Arc<Self>,
        ingress: Ingress,
        peer: PeerBinding,
        request: PreparedCandidate,
    ) -> Result<PreparedCandidate> {
        let Authority::Hub {
            predecessor: Some(previous),
            ..
        } = &self.authority
        else {
            return Err(FleetError::Denied);
        };
        if previous.endpoint != peer
            || request.previous.endpoint != peer
            || previous.generation != request.previous.generation
            || previous.revision > request.previous.revision
        {
            return Err(FleetError::Denied);
        }
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.require_peer(trust, Role::HubCandidate, &peer)?;
                if !trust.owner_is_current(&request.actor) {
                    return Err(FleetError::Denied);
                }
                state.confirm_preparation(&request)
            })
        })
        .await
    }

    async fn adopt(
        self: &Arc<Self>,
        ingress: Ingress,
        candidate: PeerBinding,
        receipt: CommitReceipt,
    ) -> Result<AdoptionAck> {
        if receipt.current.endpoint != candidate || !matches!(self.authority, Authority::Worker(_))
        {
            return Err(FleetError::Denied);
        }
        let assignment: WorkerAssignment = self
            .call(&candidate, Role::HubCandidate, ASSIGNMENT_PATH, &receipt)
            .await?;
        self.with_worker(move |store, trust| {
            store.update(|state| {
                ingress.require_peer(trust, Role::HubCandidate, &candidate)?;
                verify_surrender(trust, &receipt.surrender)?;
                if let Some(grant) = &assignment.grant {
                    if &grant.endpoint != state.local()
                        || assignment.obligation.retire
                        || grant.worker_epoch != Some(assignment.obligation.epoch)
                    {
                        return Err(FleetError::Denied);
                    }
                    validate_grant(trust, grant)?;
                } else if !assignment.obligation.retire {
                    return Err(FleetError::Denied);
                }
                state.adopt(
                    &candidate,
                    &receipt,
                    &assignment.obligation,
                    |obligations| hash(b"worker-obligations", obligations),
                )
            })
        })
        .await
    }

    async fn from_worker<B>(
        self: &Arc<Self>,
        path: &str,
        body: B,
        ingress: Ingress,
        peer: PeerBinding,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin,
        B::Data: AsRef<[u8]>,
    {
        match path {
            ASSIGNMENT_PATH => match decode::<CommitReceipt, _>(body, EVIDENCE_LIMIT).await {
                Ok(receipt) => reply(
                    self.with_hub(move |store, trust| {
                        store.read(|state| {
                            ingress.require_peer(trust, Role::Worker, &peer)?;
                            let (obligation, grant) = state.adoption_assignment(&peer, &receipt)?;
                            if let Some(grant) = &grant {
                                validate_grant(trust, grant)?;
                            }
                            Ok(WorkerAssignment { obligation, grant })
                        })
                    })
                    .await,
                ),
                Err(e) => reply::<()>(Err(e)),
            },
            _ => refusal(),
        }
    }

    async fn with_hub<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&HubStore, &dyn FleetTrust) -> Result<T> + Send + 'static,
    {
        let Authority::Hub { store, .. } = &self.authority else {
            return Err(FleetError::Denied);
        };
        let (store, trust) = (store.clone(), self.trust.clone());
        tokio::task::spawn_blocking(move || work(&store, trust.as_ref()))
            .await
            .map_err(|_| FleetError::Unavailable)?
    }

    async fn with_worker<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&WorkerStore, &dyn FleetTrust) -> Result<T> + Send + 'static,
    {
        let Authority::Worker(store) = &self.authority else {
            return Err(FleetError::Denied);
        };
        let (store, trust) = (store.clone(), self.trust.clone());
        tokio::task::spawn_blocking(move || work(&store, trust.as_ref()))
            .await
            .map_err(|_| FleetError::Unavailable)?
    }

    async fn call<I: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        target: &PeerBinding,
        role: Role,
        path: &'static str,
        input: &I,
    ) -> Result<O> {
        let (remote, endpoint) = self.dial_target(target, role).await?;
        self.dialer
            .call_while(&endpoint, &remote, path, input, || {
                self.trust.role_is_current()
                    && self.trust.service_identity(target, role).as_ref() == Some(&remote)
            })
            .await
    }

    /// The pinned identity of a peer and the address to dial it at. Only the
    /// Onion locator may differ from the paired binding.
    async fn dial_target(
        &self,
        target: &PeerBinding,
        role: Role,
    ) -> Result<(NodeIdentity, PeerBinding)> {
        let (trust, binding) = (self.trust.clone(), target.clone());
        tokio::task::spawn_blocking(move || -> Result<(NodeIdentity, PeerBinding)> {
            let remote = trust
                .service_identity(&binding, role)
                .ok_or(FleetError::Denied)?;
            let endpoint = trust
                .dial_endpoint(&binding)
                .ok_or(FleetError::Unavailable)?;
            if endpoint.node != binding.node || endpoint.fingerprint != binding.fingerprint {
                return Err(FleetError::Denied);
            }
            Ok((remote, endpoint))
        })
        .await
        .map_err(|_| FleetError::Unavailable)?
    }

    fn observe(&self, peer: &PeerBinding) {
        if let Ok(mut contact) = self.contact.lock() {
            contact.retain(|_, seen| seen.elapsed() <= CONTACT_LIMIT);
            contact.insert(peer.clone(), Instant::now());
        }
    }
}

/// A publication that does not serve answers only the reachability probe of an
/// address change. Fleet's own probe is ordinary work here.
fn answers(path: &str, serves: bool) -> bool {
    serves || path == ADDRESS_PROBE_PATH
}

fn current_candidate_service(
    trust: &dyn FleetTrust,
    endpoint: PeerBinding,
    role: Role,
) -> Option<CandidateServiceProof> {
    let identity = trust.service_identity(&endpoint, role)?;
    if identity.node_id.as_str() != endpoint.node
        || node_key_fingerprint(&identity.public_key) != Some(endpoint.fingerprint)
    {
        return None;
    }
    let (worker_epoch, surrender) = match role {
        Role::HubCandidate => {
            let key = trust.surrender_verifier(&endpoint)?;
            (
                None,
                Some(CandidateSurrenderPin {
                    version: key.version(),
                    public_key: key.public_key().to_vec(),
                }),
            )
        }
        Role::Worker => (trust.worker_epoch(&endpoint), None),
    };
    Some(CandidateServiceProof {
        endpoint,
        role,
        public_key: identity.public_key,
        worker_epoch,
        surrender,
    })
}

pub(super) fn worker_probe_reply(
    state: &WorkerJournal,
    peer: &PeerBinding,
    probe: Probe,
    live_epoch: Option<NonZeroU64>,
) -> Result<ProbeReply> {
    let enrolled = state.enrollment()?;
    if probe.fleet != state.fleet()
        || probe.tenant != enrolled.tenant
        || probe.nonce == [0; 32]
        || &enrolled.hub.endpoint != peer
        || live_epoch != Some(enrolled.epoch)
    {
        return Err(FleetError::Denied);
    }
    Ok(ProbeReply {
        probe,
        endpoint: state.local().clone(),
        role: Role::Worker,
        enrolled_hub: Some(enrolled),
    })
}

fn validate_snapshot(trust: &dyn FleetTrust, snapshot: &FleetSnapshot) -> Result<()> {
    if !trust.owner_is_current(&snapshot.manager) {
        return Err(FleetError::Denied);
    }
    for membership in snapshot.grants.iter().filter(|row| row.revoked.is_none()) {
        validate_grant(trust, &membership.grant)?;
    }
    Ok(())
}

pub(super) fn validate_grant(trust: &dyn FleetTrust, grant: &RoleGrant) -> Result<()> {
    canonical_locator(&grant.endpoint)?;
    if !trust.member_is_current(&grant.host)
        || trust
            .service_identity(&grant.endpoint, grant.role)
            .is_none()
        || (grant.role == Role::HubCandidate && trust.surrender_verifier(&grant.endpoint).is_none())
        || (grant.role == Role::Worker
            && !grant.matches_worker_epoch(trust.worker_epoch(&grant.endpoint)))
    {
        return Err(FleetError::Denied);
    }
    Ok(())
}

fn verify_surrender(trust: &dyn FleetTrust, artifact: &SurrenderArtifact) -> Result<()> {
    trust
        .surrender_verifier(&artifact.decision.previous.endpoint)
        .ok_or(FleetError::Denied)?
        .verify(artifact)
}

fn nonce() -> Result<Digest> {
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| FleetError::Unavailable)?;
    Ok(nonce)
}

#[cfg(all(test, feature = "hub-fleet-protected-service"))]
#[path = "runtime_tests.rs"]
mod tests;
