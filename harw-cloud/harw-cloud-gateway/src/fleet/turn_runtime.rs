//! Sealed fleet control routes and exact worker-to-SessionHost admission.

use std::sync::Weak;
use std::time::{SystemTime, UNIX_EPOCH};

use harw_protocol::fleet_turn::{
    FleetTurnReceipt, FleetTurnReceiptRef, FleetTurnRequest, FleetTurnRoute, FleetWorkerPeer,
};
use harw_protocol::session_wire::SubmitResult;
use harw_protocol::{PortError, PortFuture};
use harw_session_host::membership::VerifiedUserMembership;
use harw_session_host::{
    FleetTurnAdmission, FleetTurnAuthority, FleetTurnCompletion, FleetTurnCurrent, FleetTurnOwner,
    SessionHost,
};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    fleet: String,
    actor: Member,
    session: String,
    hub: HubBinding,
    worker_epoch: NonZeroU64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    actor: Member,
    id: String,
    digest: Digest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupReply {
    reservation: HostedTurnReservation,
    valid_for_seconds: u64,
}

#[derive(Clone)]
pub(super) struct HostedTurnMount {
    pub(super) host: SessionHost,
    pub(super) live: FleetTurnCurrent,
    pub(super) owner: FleetTurnOwner,
}

pub(super) fn epoch_seconds() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|age| age.as_secs())
        .map_err(|_| FleetError::Unavailable)
}

fn as_worker(peer: &PeerBinding) -> FleetWorkerPeer {
    FleetWorkerPeer {
        node: peer.node.clone(),
        fingerprint: peer.fingerprint,
        onion: peer.onion.clone(),
    }
}

fn member_binding(member: VerifiedUserMembership) -> Member {
    Member {
        tenant: member.tenant.as_str().into(),
        user: member.user_id,
        device: member.device.as_str().into(),
        node: member.node.as_str().into(),
        fingerprint: member.key_fingerprint,
        issued_revision: member.issued_revision,
    }
}

impl FleetRuntime {
    /// Connects this Worker role to the SessionHost the normal gateway already
    /// owns. The gateway must compare its actual node key and selected client
    /// publication before mounting. Only a sealed session ingress can submit.
    pub fn mount_hosted_turns(
        self: &Arc<Self>,
        host: SessionHost,
        instance: String,
        onion: String,
        live: FleetTurnCurrent,
    ) -> Result<()> {
        self.mount_hosted_turns_with_gate(host, instance, onion, live, Arc::new(|| true))
    }

    /// Verify the actual publication before installing the authority. For a
    /// gateway with multiple publishers, every subsequent turn must also
    /// observe the one-time release of all configured ingress handlers.
    pub fn mount_hosted_turns_with_gate(
        self: &Arc<Self>,
        host: SessionHost,
        instance: String,
        onion: String,
        live: FleetTurnCurrent,
        dispatch: FleetTurnCurrent,
    ) -> Result<()> {
        let Authority::Worker(store) = &self.authority else {
            return Err(FleetError::Denied);
        };
        let publication: harw_onion::OnionLocator =
            onion.parse().map_err(|_| FleetError::Invalid)?;
        if publication.to_string() != onion
            || !super::super::machine::valid_id(&instance)
            || self.hosted_turn_host.get().is_some()
            || !live()
        {
            return Err(FleetError::Invalid);
        }
        let (tenant, epoch) = store.read(|state| Ok((state.tenant().to_owned(), state.epoch())))?;
        if self.trust.worker_epoch(self.local()) != Some(epoch) {
            return Err(FleetError::Denied);
        }
        let owner = FleetTurnOwner {
            fleet: self.fleet().into(),
            tenant,
            worker: as_worker(self.local()),
            worker_epoch: epoch,
            instance,
            onion,
        };
        host.install_fleet_turns(
            owner.clone(),
            Arc::new(WorkerAuthority(Arc::downgrade(self))),
        )
        .map_err(|_| FleetError::Unavailable)?;
        let live: FleetTurnCurrent = Arc::new(move || dispatch() && live());
        self.hosted_turn_host
            .set(HostedTurnMount { host, live, owner })
            .map_err(|_| FleetError::Conflict)
    }

    pub(super) async fn route_hosted_turn<B>(
        self: &Arc<Self>,
        path: &str,
        body: B,
        ingress: Ingress,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin,
        B::Data: AsRef<[u8]>,
    {
        match path {
            HOSTED_TURN_PLACEMENT_PATH | HOSTED_TURN_RESERVE_PATH => {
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
                if path == HOSTED_TURN_PLACEMENT_PATH {
                    match decode(body, CONTROL_LIMIT).await {
                        Ok(input) => reply(self.resolve_hosted_turn(ingress, actor, input).await),
                        Err(error) => reply::<()>(Err(error)),
                    }
                } else {
                    match decode(body, CONTROL_LIMIT).await {
                        Ok(input) => reply(self.reserve_hosted_turn(ingress, actor, input).await),
                        Err(error) => reply::<()>(Err(error)),
                    }
                }
            }
            HOSTED_TURN_OBSERVE_PATH => {
                let Some(hub) = self
                    .authenticate_service(&ingress, Role::HubCandidate, false)
                    .await
                else {
                    return refusal();
                };
                match decode(body, CONTROL_LIMIT).await {
                    Ok(input) => reply(self.observe_hosted_turn(ingress, hub, input).await),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            HOSTED_TURN_LOOKUP_PATH => {
                let Some(worker) = self
                    .authenticate_service(&ingress, Role::Worker, false)
                    .await
                else {
                    return refusal();
                };
                match decode(body, CONTROL_LIMIT).await {
                    Ok(input) => reply(self.lookup_hosted_turn(ingress, worker, input).await),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            _ => refusal(),
        }
    }

    async fn resolve_hosted_turn(
        &self,
        ingress: Ingress,
        actor: Member,
        request: HostedTurnPlacementRequest,
    ) -> Result<FleetTurnRoute> {
        if !super::super::machine::valid_id(&request.session) {
            return Err(FleetError::Invalid);
        }
        let worker = request.worker;
        let (hub, epoch) = self
            .with_hub({
                let (ingress, actor, worker) = (ingress.clone(), actor.clone(), worker.clone());
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        state.snapshot(&actor)?;
                        let epoch = trust.worker_epoch(&worker).ok_or(FleetError::Denied)?;
                        let grant = state
                            .current_role(Role::Worker, &worker)
                            .ok_or(FleetError::Denied)?;
                        if !grant.matches_worker_epoch(Some(epoch))
                            || !state.worker_adopted(&worker)
                        {
                            return Err(FleetError::Denied);
                        }
                        Ok((state.active()?.clone(), epoch))
                    })
                }
            })
            .await?;
        let input = Observe {
            fleet: self.fleet().into(),
            actor: actor.clone(),
            session: request.session,
            hub: hub.clone(),
            worker_epoch: epoch,
        };
        let report: PlacementObservation = self
            .call(&worker, Role::Worker, HOSTED_TURN_OBSERVE_PATH, &input)
            .await?;
        if report.worker != as_worker(&worker)
            || report.worker_epoch != epoch
            || report.session != input.session
        {
            return Err(FleetError::Denied);
        }
        let route = self
            .with_hub({
                let worker = worker.clone();
                move |store, trust| {
                    store.update(|state| {
                        ingress.owner(trust, &actor)?;
                        if state.active()? != &hub
                            || trust.worker_epoch(&worker) != Some(epoch)
                            || trust.service_identity(&worker, Role::Worker).is_none()
                        {
                            return Err(FleetError::Stale);
                        }
                        state.record_hosted_placement(&actor, &report)
                    })
                }
            })
            .await?;
        self.observe(&worker);
        Ok(route)
    }

    async fn reserve_hosted_turn(
        &self,
        ingress: Ingress,
        actor: Member,
        request: HostedTurnReserveRequest,
    ) -> Result<HostedTurnReservation> {
        let leases = self.reservation_leases.clone();
        self.with_hub(move |store, trust| {
            let started = Instant::now();
            let durable = store.update(|state| {
                ingress.owner(trust, &actor)?;
                let worker = PeerBinding::from(&request.route.worker);
                if trust.worker_epoch(&worker) != Some(request.route.worker_epoch)
                    || trust.service_identity(&worker, Role::Worker).is_none()
                {
                    return Err(FleetError::Denied);
                }
                let admission = if state.has_hosted_turn(&actor, &request.id)? {
                    Admission::Existing
                } else {
                    Admission::New
                };
                let reservation = state.reserve_hosted_turn(
                    &actor,
                    &request.route,
                    &request.id,
                    request.digest,
                    epoch_seconds()?,
                )?;
                Ok((reservation.clone(), reservation.control, admission))
            });
            leases.after_persist(started, Duration::from_secs(120), durable)
        })
        .await
    }

    async fn observe_hosted_turn(
        &self,
        ingress: Ingress,
        hub: PeerBinding,
        request: Observe,
    ) -> Result<PlacementObservation> {
        let mounted = self
            .hosted_turn_host
            .get()
            .cloned()
            .ok_or(FleetError::Unavailable)?;
        self.with_worker(move |store, trust| {
            store.read(|state| {
                ingress.require_peer(trust, Role::HubCandidate, &hub)?;
                if !(mounted.live)() {
                    return Err(FleetError::Unavailable);
                }
                let enrollment = state.enrollment()?;
                if hub != request.hub.endpoint
                    || request.hub.endpoint != enrollment.hub.endpoint
                    || request.hub.generation != enrollment.hub.generation
                    || request.hub.revision < enrollment.hub.revision
                    || request.worker_epoch != enrollment.epoch
                    || request.fleet != state.fleet()
                    || request.actor.tenant != enrollment.tenant
                    || !trust.owner_is_current(&request.actor)
                    || trust.worker_epoch(state.local()) != Some(enrollment.epoch)
                {
                    return Err(FleetError::Denied);
                }
                let session = request
                    .session
                    .as_str()
                    .try_into()
                    .map_err(|_| FleetError::Invalid)?;
                let (owner, owner_epoch) = mounted
                    .host
                    .fleet_turn_owner(&enrollment.tenant, &session)
                    .map_err(|_| FleetError::Unavailable)?;
                Ok(PlacementObservation {
                    worker: owner.worker,
                    worker_epoch: owner.worker_epoch,
                    session: request.session,
                    instance: owner.instance,
                    owner_epoch,
                    onion: owner.onion,
                })
            })
        })
        .await
    }

    async fn lookup_hosted_turn(
        &self,
        ingress: Ingress,
        worker: PeerBinding,
        request: Lookup,
    ) -> Result<LookupReply> {
        let leases = self.reservation_leases.clone();
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.require_peer(trust, Role::Worker, &worker)?;
                if !trust.owner_is_current(&request.actor) {
                    return Err(FleetError::Denied);
                }
                let now = epoch_seconds()?;
                let reservation = state.lookup_hosted_turn(
                    &worker,
                    &request.actor,
                    &request.id,
                    request.digest,
                    now,
                )?;
                if trust.worker_epoch(&worker) != Some(reservation.control.worker_epoch) {
                    return Err(FleetError::Stale);
                }
                // This deadline exists only in the issuing hub process. The
                // recipient measures from before its lookup, including transit.
                let valid_for_seconds =
                    leases.remaining_seconds(&reservation.control, Instant::now())?;
                Ok(LookupReply {
                    reservation,
                    valid_for_seconds,
                })
            })
        })
        .await
    }

    async fn accept_turn(
        self: &Arc<Self>,
        member: VerifiedUserMembership,
        request: &FleetTurnRequest,
        current: FleetTurnCurrent,
    ) -> Result<FleetTurnAdmission> {
        let actor = member_binding(member);
        let digest = request.payload_digest().ok_or(FleetError::Invalid)?;
        let live = self
            .hosted_turn_host
            .get()
            .ok_or(FleetError::Unavailable)?
            .live
            .clone();
        let current: FleetTurnCurrent = Arc::new(move || current() && live());
        let (hub, existing) = self
            .with_worker({
                let (actor, id, current) = (actor.clone(), request.id.clone(), current.clone());
                move |store, trust| {
                    store.read(|state| {
                        if !current()
                            || !trust.owner_is_current(&actor)
                            || trust.worker_epoch(state.local()) != Some(state.epoch())
                        {
                            return Err(FleetError::Denied);
                        }
                        Ok((
                            state.active_hub()?.clone(),
                            state.hosted_turn_result(&actor, &id, digest)?,
                        ))
                    })
                }
            })
            .await?;
        if let Some(receipt) = existing {
            return Ok(FleetTurnAdmission::Existing(receipt));
        }
        let requested_at = Instant::now();
        let lookup = Lookup {
            actor: actor.clone(),
            id: request.id.clone(),
            digest,
        };
        let reply: LookupReply = self
            .call(
                &hub.endpoint,
                Role::HubCandidate,
                HOSTED_TURN_LOOKUP_PATH,
                &lookup,
            )
            .await?;
        let reservation = reply.reservation;
        if reply.valid_for_seconds == 0
            || reply.valid_for_seconds > 120
            || reservation.route != request.route
            || reservation.control.actor != actor
            || reservation.control.id != request.id
            || reservation.control.digest != digest
            || reservation.control.hub.endpoint != hub.endpoint
            || reservation.control.hub.generation != hub.generation
            || reservation.control.hub.revision < hub.revision
        {
            return Err(FleetError::Stale);
        }
        let lease = Duration::from_secs(reply.valid_for_seconds);
        let Authority::Worker(store) = &self.authority else {
            return Err(FleetError::Denied);
        };
        let control = reservation.control.clone();
        let effect_current = current.clone();
        let admitted = self
            .with_worker(move |store, trust| {
                store.update(|state| {
                    let allowed = requested_at.elapsed() < lease
                        && current()
                        && trust.owner_is_current(&actor)
                        && trust.worker_epoch(state.local()) == Some(state.epoch())
                        && trust
                            .service_identity(&hub.endpoint, Role::HubCandidate)
                            .is_some();
                    state.accept_hosted_turn(&hub.endpoint, &reservation, allowed)
                })
            })
            .await?;
        Ok(match admitted {
            Ok(()) => FleetTurnAdmission::Fresh(Box::new(WorkerCompletion {
                store: store.clone(),
                control,
                requested_at,
                lease,
                current: effect_current,
            })),
            Err(receipt) => FleetTurnAdmission::Existing(receipt),
        })
    }

    async fn read_turn_receipt(
        &self,
        member: VerifiedUserMembership,
        prior: FleetTurnReceiptRef,
        current: FleetTurnCurrent,
    ) -> Result<Option<FleetTurnReceipt>> {
        let actor = member_binding(member);
        let live = self
            .hosted_turn_host
            .get()
            .ok_or(FleetError::Unavailable)?
            .live
            .clone();
        self.with_worker(move |store, trust| {
            store.read(|state| {
                if !current()
                    || !live()
                    || !trust.owner_is_current(&actor)
                    || trust.worker_epoch(state.local()) != Some(state.epoch())
                    || prior.fleet != state.fleet()
                    || prior.tenant != actor.tenant
                    || prior.worker_epoch != state.epoch()
                    || &PeerBinding::from(&prior.worker) != state.local()
                {
                    return Err(FleetError::Denied);
                }
                state.read_hosted_turn_result(&actor, &prior.id, prior.digest)
            })
        })
        .await
    }
}

struct WorkerAuthority(Weak<FleetRuntime>);

impl FleetTurnAuthority for WorkerAuthority {
    fn accept<'a>(
        &'a self,
        member: VerifiedUserMembership,
        request: &'a FleetTurnRequest,
        current: FleetTurnCurrent,
    ) -> PortFuture<'a, FleetTurnAdmission> {
        Box::pin(async move {
            let runtime = self
                .0
                .upgrade()
                .ok_or_else(|| port_error(FleetError::Unavailable))?;
            runtime
                .accept_turn(member, request, current)
                .await
                .map_err(port_error)
        })
    }

    fn read_receipt<'a>(
        &'a self,
        member: VerifiedUserMembership,
        prior: &'a FleetTurnReceiptRef,
        current: FleetTurnCurrent,
    ) -> PortFuture<'a, Option<FleetTurnReceipt>> {
        Box::pin(async move {
            let runtime = self
                .0
                .upgrade()
                .ok_or_else(|| port_error(FleetError::Unavailable))?;
            runtime
                .read_turn_receipt(member, prior.clone(), current)
                .await
                .map_err(port_error)
        })
    }
}

struct WorkerCompletion {
    store: Arc<WorkerStore>,
    control: Control,
    requested_at: Instant,
    lease: Duration,
    current: FleetTurnCurrent,
}

impl FleetTurnCompletion for WorkerCompletion {
    fn can_submit(&self) -> bool {
        self.requested_at.elapsed() < self.lease && (self.current)()
    }

    fn record(self: Box<Self>, result: SubmitResult) -> PortFuture<'static, FleetTurnReceipt> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                self.store
                    .update(|state| state.finish_hosted_turn(&self.control, result.clone()))
                    .map(|()| FleetTurnReceipt::Recorded(result))
                    .map_err(port_error)
            })
            .await
            .map_err(|_| port_error(FleetError::DurabilityUncertain))?
        })
    }
}

fn port_error(error: FleetError) -> PortError {
    PortError::Denied(error.to_string())
}
