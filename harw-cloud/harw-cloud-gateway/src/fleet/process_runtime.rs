//! Authenticate fleet coordination without taking ownership of C1 execution.

use std::sync::Weak;

use harw_protocol::fleet_process::{
    C1Origin, PreparedProcess, ProcessAdmission, ProcessAuthorizer, ProcessCurrent, ProcessEffect,
    ProcessFuture, ProcessOffer, ProcessPlacement, ProcessRelease,
};
use harw_protocol::operator_command::{ProfileInfo, Receipt, Refusal};
use serde::{Deserialize, Serialize};

use super::turn_runtime::epoch_seconds;
use super::*;

const MAX_OFFERS: usize = 32;
const OFFER_TTL: Duration = Duration::from_secs(60);

pub(super) type LiveOffers = Mutex<BTreeMap<[u8; 32], Arc<LiveOffer>>>;

pub(super) struct LiveOffer {
    offer: ProcessOffer,
    actor: Member,
    deadline: Instant,
    current: ProcessCurrent,
    ready: ProcessCurrent,
}

impl LiveOffer {
    fn usable(&self) -> bool {
        Instant::now() < self.deadline && (self.current)()
    }
}

struct Ticket {
    runtime: Weak<FleetRuntime>,
    table: Arc<LiveOffers>,
    live: Arc<LiveOffer>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Ok(mut table) = self.table.lock() {
            table.remove(&self.live.offer.nonce);
        }
    }
}

impl PreparedProcess for Ticket {
    fn offer(&self) -> &ProcessOffer {
        &self.live.offer
    }

    fn current(&self) -> bool {
        self.live.usable()
            && self
                .runtime
                .upgrade()
                .is_some_and(|runtime| runtime.trust.role_is_current())
    }

    fn admit(&self) -> ProcessFuture<'_, ProcessAdmission> {
        Box::pin(async move {
            let runtime = self.runtime.upgrade().ok_or(Refusal::Unavailable)?;
            runtime
                .admit_process(self.live.clone())
                .await
                .map_err(refusal_code)
        })
    }
}

struct Permit {
    offer: Arc<LiveOffer>,
    checks: ProcessRelease,
}

impl ProcessEffect for Permit {
    fn current(&self) -> bool {
        self.offer.usable() && (self.checks.local)() && Instant::now() < self.checks.deadline
    }

    fn release_checks(&self) -> ProcessRelease {
        self.checks.clone()
    }
}

struct ProcessGate(Weak<FleetRuntime>);

impl ProcessAuthorizer for ProcessGate {
    fn offer(
        &self,
        origin: C1Origin,
        profile: ProfileInfo,
        receipt: Receipt,
        current: ProcessCurrent,
        ready: ProcessCurrent,
    ) -> ProcessFuture<'_, Box<dyn PreparedProcess>> {
        Box::pin(async move {
            let runtime = self.0.upgrade().ok_or(Refusal::Unavailable)?;
            runtime
                .offer_process(origin, profile, receipt, current, ready)
                .await
                .map(|ticket| Box::new(ticket) as Box<dyn PreparedProcess>)
                .map_err(refusal_code)
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferQuery {
    offer: ProcessOffer,
    actor: Member,
    hub: HubBinding,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    placement: ProcessPlacement,
    actor: Member,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupReply {
    reservation: ProcessReservation,
    valid_for_seconds: u64,
}

impl FleetRuntime {
    /// The caller mounts this only in the actual separate C1 route, after
    /// binding the Worker identity to its active gateway and publication.
    pub fn enable_fixed_processes(self: &Arc<Self>) -> Result<Arc<dyn ProcessAuthorizer>> {
        if self.hosted_turn_host.get().is_none() || !self.trust.role_is_current() {
            return Err(FleetError::Denied);
        }
        self.process_offers
            .set(Arc::new(Mutex::new(BTreeMap::new())))
            .map_err(|_| FleetError::Conflict)?;
        Ok(Arc::new(ProcessGate(Arc::downgrade(self))))
    }

    async fn offer_process(
        self: &Arc<Self>,
        origin: C1Origin,
        profile: ProfileInfo,
        receipt: Receipt,
        current: ProcessCurrent,
        ready: ProcessCurrent,
    ) -> Result<Ticket> {
        let mount = self.hosted_turn_host.get().ok_or(FleetError::Unavailable)?;
        let table = self
            .process_offers
            .get()
            .cloned()
            .ok_or(FleetError::Unavailable)?;
        let live = mount.live.clone();
        let role = self.trust.clone();
        let current: ProcessCurrent =
            Arc::new(move || current() && live() && role.role_is_current());
        let actor = self
            .with_worker({
                let current = current.clone();
                move |store, trust| {
                    store.read(|state| {
                        let actor = trust.command_owner(&origin).ok_or(FleetError::Denied)?;
                        if !current()
                            || actor.tenant != state.tenant()
                            || trust.worker_epoch(state.local()) != Some(state.epoch())
                        {
                            return Err(FleetError::Denied);
                        }
                        state.active_hub()?;
                        Ok(actor)
                    })
                }
            })
            .await?;
        let owner = &mount.owner;
        let profile_fingerprint = profile.fingerprint().map_err(|_| FleetError::Invalid)?;
        let spec = harw_protocol::operator_command::CommandSpec {
            node: owner
                .worker
                .node
                .as_str()
                .try_into()
                .map_err(|_| FleetError::Invalid)?,
            profile: profile.id.clone(),
            cwd: profile.cwd.clone(),
            argv: profile.argv,
        };
        if spec.digest().map_err(|_| FleetError::Invalid)? != receipt.digest {
            return Err(FleetError::Denied);
        }
        let placement = ProcessPlacement {
            fleet: owner.fleet.clone(),
            tenant: actor.tenant.clone(),
            worker: owner.worker.clone(),
            worker_epoch: owner.worker_epoch,
            owner_epoch: NonZeroU64::new(mount.host.epoch()).ok_or(FleetError::Invalid)?,
            owner_instance: owner.instance.clone(),
            owner_onion: owner.onion.clone(),
            profile: profile.id,
            account: profile.account,
            profile_fingerprint,
            receipt,
        };
        placement.digest().map_err(|_| FleetError::Invalid)?;
        let mut nonce = [0; 32];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| FleetError::Unavailable)?;
        let entry = Arc::new(LiveOffer {
            offer: ProcessOffer { placement, nonce },
            actor,
            deadline: Instant::now() + OFFER_TTL,
            current,
            ready,
        });
        {
            let mut rows = table.lock().map_err(|_| FleetError::Unavailable)?;
            rows.retain(|_, old| Instant::now() < old.deadline);
            if rows.len() >= MAX_OFFERS || rows.contains_key(&nonce) {
                return Err(FleetError::Capacity);
            }
            rows.insert(nonce, entry.clone());
        }
        Ok(Ticket {
            runtime: Arc::downgrade(self),
            table,
            live: entry,
        })
    }

    pub(super) async fn route_process<B>(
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
            PROCESS_RESERVE_PATH => {
                let trust = self.trust.clone();
                let witness = ingress.channel.clone();
                let Ok(Some(actor)) =
                    tokio::task::spawn_blocking(move || trust.current_owner(&witness)).await
                else {
                    return refusal();
                };
                match decode(body, CONTROL_LIMIT).await {
                    Ok(offer) => reply(self.reserve_process(ingress, actor, offer).await),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            PROCESS_OFFER_PATH => {
                let Some(hub) = self
                    .authenticate_service(&ingress, Role::HubCandidate, false)
                    .await
                else {
                    return refusal();
                };
                match decode(body, CONTROL_LIMIT).await {
                    Ok(query) => reply(self.check_process_offer(ingress, hub, query).await),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            PROCESS_LOOKUP_PATH => {
                let Some(worker) = self
                    .authenticate_service(&ingress, Role::Worker, false)
                    .await
                else {
                    return refusal();
                };
                match decode(body, CONTROL_LIMIT).await {
                    Ok(lookup) => reply(self.lookup_process(ingress, worker, lookup).await),
                    Err(error) => reply::<()>(Err(error)),
                }
            }
            _ => refusal(),
        }
    }

    async fn reserve_process(
        &self,
        ingress: Ingress,
        actor: Member,
        offer: ProcessOffer,
    ) -> Result<ProcessReservation> {
        let worker = PeerBinding::from(&offer.placement.worker);
        let expected = self
            .with_hub({
                let (ingress, actor, worker) = (ingress.clone(), actor.clone(), worker.clone());
                let epoch = offer.placement.worker_epoch;
                move |store, trust| {
                    store.read(|state| {
                        ingress.owner(trust, &actor)?;
                        state.snapshot(&actor)?;
                        if trust.worker_epoch(&worker) != Some(epoch)
                            || !state
                                .current_role(Role::Worker, &worker)
                                .is_some_and(|grant| grant.matches_worker_epoch(Some(epoch)))
                            || !state.worker_adopted(&worker)
                        {
                            return Err(FleetError::Denied);
                        }
                        Ok(state.active()?.clone())
                    })
                }
            })
            .await?;
        let _: () = self
            .call(
                &worker,
                Role::Worker,
                PROCESS_OFFER_PATH,
                &OfferQuery {
                    offer: offer.clone(),
                    actor: actor.clone(),
                    hub: expected.clone(),
                },
            )
            .await?;
        let leases = self.reservation_leases.clone();
        self.with_hub(move |store, trust| {
            let started = Instant::now();
            let durable = store.update(|state| {
                ingress.owner(trust, &actor)?;
                if state.active()? != &expected
                    || trust.worker_epoch(&worker) != Some(offer.placement.worker_epoch)
                {
                    return Err(FleetError::Stale);
                }
                let admission =
                    if state.has_reserved_process(&actor, &offer.placement.receipt.request_id)? {
                        Admission::Existing
                    } else {
                        Admission::New
                    };
                let reservation =
                    state.reserve_process(&actor, &offer.placement, epoch_seconds()?)?;
                Ok((reservation.clone(), reservation.control, admission))
            });
            leases.after_persist(started, OFFER_TTL, durable)
        })
        .await
    }

    async fn check_process_offer(
        &self,
        ingress: Ingress,
        hub: PeerBinding,
        query: OfferQuery,
    ) -> Result<()> {
        let entry = self
            .process_offers
            .get()
            .ok_or(FleetError::Unavailable)?
            .lock()
            .map_err(|_| FleetError::Unavailable)?
            .get(&query.offer.nonce)
            .cloned()
            .ok_or(FleetError::Denied)?;
        self.with_worker(move |store, trust| {
            // Only the already authenticated caller's live offer can reach
            // the actual command grant and launcher readiness check.
            ingress.require_peer(trust, Role::HubCandidate, &hub)?;
            if entry.offer != query.offer || entry.actor != query.actor || !entry.usable() {
                return Err(FleetError::Denied);
            }
            store.read(|state| check_process_hub(state, trust, &hub, &query, &entry))?;
            if !(entry.ready)() {
                return Err(FleetError::Unavailable);
            }
            store.read(|state| {
                ingress.require_peer(trust, Role::HubCandidate, &hub)?;
                check_process_hub(state, trust, &hub, &query, &entry)
            })
        })
        .await
    }

    async fn lookup_process(
        &self,
        ingress: Ingress,
        worker: PeerBinding,
        lookup: Lookup,
    ) -> Result<LookupReply> {
        let leases = self.reservation_leases.clone();
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.require_peer(trust, Role::Worker, &worker)?;
                if !trust.owner_is_current(&lookup.actor)
                    || trust.worker_epoch(&worker) != Some(lookup.placement.worker_epoch)
                {
                    return Err(FleetError::Denied);
                }
                let now = epoch_seconds()?;
                let reservation =
                    state.lookup_process(&worker, &lookup.actor, &lookup.placement, now)?;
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

    async fn admit_process(&self, offer: Arc<LiveOffer>) -> Result<ProcessAdmission> {
        let placement = &offer.offer.placement;
        let digest = placement.digest().map_err(|_| FleetError::Invalid)?;
        let (hub, existing) = self
            .with_worker({
                let offer = offer.clone();
                move |store, trust| {
                    store.read(|state| {
                        if !offer.usable()
                            || !trust.owner_is_current(&offer.actor)
                            || trust.worker_epoch(state.local()) != Some(state.epoch())
                        {
                            return Err(FleetError::Denied);
                        }
                        let request = &offer.offer.placement.receipt;
                        let prior = state.accepted(&offer.actor, &request.request_id);
                        if prior.is_some_and(|prior| prior.digest != digest) {
                            return Err(FleetError::Conflict);
                        }
                        Ok((state.active_hub()?.clone(), prior.is_some()))
                    })
                }
            })
            .await?;
        if existing {
            return Ok(ProcessAdmission::Existing);
        }
        let start = Instant::now();
        let reply: LookupReply = self
            .call(
                &hub.endpoint,
                Role::HubCandidate,
                PROCESS_LOOKUP_PATH,
                &Lookup {
                    actor: offer.actor.clone(),
                    placement: placement.clone(),
                },
            )
            .await?;
        let control = reply.reservation.control;
        if reply.valid_for_seconds == 0
            || reply.valid_for_seconds > OFFER_TTL.as_secs()
            || control.actor != offer.actor
            || control.digest != digest
            || control.id != placement.receipt.request_id
            || control.worker != PeerBinding::from(&placement.worker)
            || control.worker_epoch != placement.worker_epoch
            || control.hub.endpoint != hub.endpoint
            || control.hub.generation != hub.generation
            || control.hub.revision < hub.revision
        {
            return Err(FleetError::Stale);
        }
        let deadline = start + Duration::from_secs(reply.valid_for_seconds);
        let accepted_control = control.clone();
        let accepted = self
            .with_worker({
                let offer = offer.clone();
                move |store, trust| {
                    store.update(|state| {
                        let current = Instant::now() < deadline
                            && offer.usable()
                            && trust.owner_is_current(&offer.actor)
                            && trust.worker_epoch(state.local()) == Some(state.epoch())
                            && trust
                                .service_identity(&hub.endpoint, Role::HubCandidate)
                                .is_some();
                        state.accept(&hub.endpoint, &control, current)
                    })
                }
            })
            .await?;
        Ok(match accepted {
            Admission::New => {
                let Authority::Worker(store) = &self.authority else {
                    return Err(FleetError::Denied);
                };
                let store = Arc::clone(store);
                let hub = accepted_control.hub.endpoint.clone();
                let actor = accepted_control.actor.clone();
                let deadline = deadline.min(offer.deadline);
                let worker_trust = Arc::clone(&self.trust);
                let trust = Arc::clone(&self.trust);
                let checks = ProcessRelease {
                    deadline,
                    preflight: Arc::new(move || {
                        Instant::now() < deadline
                            && worker_trust.role_is_current()
                            && worker_trust.worker_epoch(&accepted_control.worker)
                                == Some(accepted_control.worker_epoch)
                            && store.read(|state| {
                                Ok(state.local() == &accepted_control.worker
                                    && state.epoch() == accepted_control.worker_epoch
                                    && state.active_hub()? == &accepted_control.hub
                                    && state
                                        .accepted(&accepted_control.actor, &accepted_control.id)
                                        == Some(&accepted_control))
                            }) == Ok(true)
                    }),
                    local: Arc::new(move || {
                        trust.role_is_current()
                            && trust.owner_is_current(&actor)
                            && trust.service_identity(&hub, Role::HubCandidate).is_some()
                            && trust.role_is_current()
                            && Instant::now() < deadline
                    }),
                };
                ProcessAdmission::Fresh(Box::new(Permit { offer, checks }))
            }
            Admission::Existing => ProcessAdmission::Existing,
        })
    }
}

fn check_process_hub(
    state: &WorkerJournal,
    trust: &dyn FleetTrust,
    hub: &PeerBinding,
    query: &OfferQuery,
    entry: &LiveOffer,
) -> Result<()> {
    let current = state.active_hub()?;
    if &query.hub.endpoint != hub
        || &current.endpoint != hub
        || current.generation != query.hub.generation
        || current.revision > query.hub.revision
        || !entry.usable()
        || entry.offer.placement.worker_epoch != state.epoch()
        || !trust.owner_is_current(&entry.actor)
        || trust.worker_epoch(state.local()) != Some(state.epoch())
    {
        return Err(FleetError::Denied);
    }
    Ok(())
}

fn refusal_code(error: FleetError) -> Refusal {
    match error {
        FleetError::Denied => Refusal::Denied,
        FleetError::Invalid => Refusal::Invalid,
        FleetError::Conflict => Refusal::Conflict,
        FleetError::Capacity => Refusal::Busy,
        _ => Refusal::Unavailable,
    }
}
