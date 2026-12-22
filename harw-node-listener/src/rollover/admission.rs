use super::*;
use crate::ListenerService;
use harw_protocol::channel::ClientChannel;
use harw_protocol::onion_rollover::{
    COMMITTED_PATH, CommittedAck, DecisionKind, HandoverState, MAX_RETAINED_DECISIONS,
    MAX_ROLLOVER_STATE, RecipientObservation, RecipientProgress, STATE_PATH, committed_receipt_id,
    handover_lineage, handover_offer_id,
};
use std::sync::PoisonError;
use tokio::sync::{mpsc, oneshot};

/// State published internally by the local controller after a verified read
/// of its durable journal. A listener uses it only on a sealed Onion ingress.
#[derive(Clone)]
pub struct CommittedRoutes {
    pub active: RouteVersion,
    pub admit_mutations: bool,
    pub candidate: Option<RouteVersion>,
    pub draining: Option<(RouteVersion, u64)>,
    pub handover: Option<HandoverState>,
    pub completed: Arc<[HandoverState]>,
}

enum HandoverQuery {
    Latest,
    Offer(Digest),
    After(Digest),
}

impl HandoverQuery {
    fn parse(query: Option<&str>) -> Option<Self> {
        let Some(query) = query else {
            return Some(Self::Latest);
        };
        handover_offer_id(query)
            .map(Self::Offer)
            .or_else(|| handover_lineage(query).map(Self::After))
    }

    fn get(self, routes: &CommittedRoutes) -> Option<&HandoverState> {
        let latest = routes.handover.as_ref();
        match self {
            Self::Latest => latest,
            Self::Offer(offer) => latest
                .into_iter()
                .chain(routes.completed.iter().rev())
                .find(|state| state.offer.offer.commitment().ok() == Some(offer)),
            Self::After(lineage) => routes
                .completed
                .iter()
                .chain(latest)
                .find(|state| state.offer.offer.prior_lineage == lineage)
                .or_else(|| {
                    latest.filter(|state| {
                        state.decision.as_ref().is_some_and(|decision| {
                            decision.decision.commitment().ok() == Some(lineage)
                        })
                    })
                }),
        }
    }
}

/// Publishing, signing and enrollment all remain with their current owner.
/// Dropping the sender closes admission for every attached physical stream.
pub struct RolloverAdmissionOwner {
    routes: watch::Sender<CommittedRoutes>,
    genesis_closed: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct RolloverAdmission {
    scope: Arc<RouteScope>,
    genesis: OnionLocator,
    routes: watch::Receiver<CommittedRoutes>,
    receipts: mpsc::Sender<CommitReceiptRequest>,
    pub(super) policy_revision: u64,
    others: Arc<[RequiredRecipient]>,
    pub(super) roster: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Shared by all clones for the local status only. No admission decision
    /// or response may depend on it.
    observed: Arc<Mutex<RecipientObservation>>,
    genesis_anchor: Option<Digest>,
    /// Set by the owner with the first Commit and never cleared.
    genesis_closed: Arc<AtomicBool>,
}

struct RequiredRecipient {
    admission: RolloverAdmission,
    probes: watch::Receiver<Vec<RolloverProbeRoute>>,
}

pub struct CommitReceiptRequest {
    scope: Arc<RouteScope>,
    action: CommitReceiptAction,
    result: oneshot::Sender<Result<Option<CommittedAck>, ()>>,
}

pub enum CommitReceiptAction {
    Read(Digest),
    Confirm(AuthenticatedCommitAck),
}

impl CommitReceiptRequest {
    pub fn scope(&self) -> &RouteScope {
        self.scope.as_ref()
    }

    pub fn into_parts(
        self,
    ) -> (
        CommitReceiptAction,
        oneshot::Sender<Result<Option<CommittedAck>, ()>>,
    ) {
        (self.action, self.result)
    }
}

/// Created solely from a current member's authenticated candidate request.
pub struct AuthenticatedCommitAck {
    ack: CommittedAck,
    route: ScopedPublication,
    listener: ListenerAdmission,
    witness: OwnerProcessChannelBinding,
    identity: ClientIdentity,
    host: Arc<SessionHost>,
}

impl AuthenticatedCommitAck {
    /// Recheck the exact request channel and publication at the journal write.
    pub fn is_live(&self) -> bool {
        self.listener.enabled()
            && self.route.mutating()
            && self.witness.is_live()
            && !self.witness.is_dialer()
            && !self.host.is_draining()
            && self
                .route
                .admission
                .roster
                .as_ref()
                .is_none_or(|check| check())
            && matches_version(&self.ack.candidate, &self.route.publication)
    }

    pub async fn verify(&self) -> Option<&CommittedAck> {
        if !self.is_live()
            || !self
                .host
                .verify_rollover_recipient(
                    &self.identity,
                    self.ack.scope.enrollment_revision,
                    self.route.admission.policy_revision,
                )
                .await
                .ok()?
            || !self.is_live()
        {
            return None;
        }
        Some(&self.ack)
    }
}

impl RolloverAdmissionOwner {
    pub fn from_durable_routes(
        scope: RouteScope,
        genesis: OnionLocator,
        routes: CommittedRoutes,
    ) -> Result<
        (
            Self,
            RolloverAdmission,
            mpsc::Receiver<CommitReceiptRequest>,
        ),
        ListenerError,
    > {
        scope.commitment().map_err(|_| ListenerError::UnknownPeer)?;
        if scope.plane != RolloverPlane::Client
            || scope.service != CLIENT_ONION_SERVICE
            || routes.active.generation == 0
        {
            return Err(ListenerError::UnknownPeer);
        }
        let genesis_closed = Arc::new(AtomicBool::new(!genesis_open(&routes)));
        let (owner, routes) = watch::channel(routes);
        let (receipts, requests) = mpsc::channel(8);
        Ok((
            Self {
                routes: owner,
                genesis_closed: Arc::clone(&genesis_closed),
            },
            RolloverAdmission {
                policy_revision: scope.policy_revision,
                others: Arc::from([]),
                roster: None,
                scope: Arc::new(scope),
                genesis,
                routes,
                receipts,
                observed: Arc::default(),
                genesis_anchor: None,
                genesis_closed,
            },
            requests,
        ))
    }

    /// Change all physical roles in one publication. The local composition
    /// calls this only after its signed journal transition is durable.
    pub fn replace_durable_routes(&self, routes: CommittedRoutes) {
        self.routes.send_modify(|current| {
            // Latched under the writer lock, so no later publication of
            // generation one can reopen the genesis lane in this process.
            if !genesis_open(&routes) {
                self.genesis_closed.store(true, Ordering::Release);
            }
            *current = routes;
        });
    }

    /// Fence new work immediately before the controller's irreversible write.
    /// The exact active publication can still finish already admitted replies.
    pub fn hold_current_mutations(&self) {
        self.routes
            .send_modify(|routes| routes.admit_mutations = false);
    }
}

impl RolloverAdmission {
    /// Name the anchor of the local controller's own enrolled journal. This is
    /// a fact only: without a mounted genesis handler no path uses it.
    #[must_use]
    pub fn with_genesis_anchor(mut self, anchor: Digest) -> Self {
        self.genesis_anchor = Some(anchor);
        self
    }

    /// Mount independently enrolled journals on one physical Client service.
    /// No client-provided selector can change its channel-bound recipient.
    pub fn with_required_recipients(
        mut self,
        policy_revision: u64,
        participants: Vec<(Self, watch::Receiver<Vec<RolloverProbeRoute>>)>,
        roster: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, ListenerError> {
        if participants.is_empty()
            || participants.len() > 8
            || !self.others.is_empty()
            || policy_revision < self.scope.policy_revision
        {
            return Err(ListenerError::UnknownPeer);
        }
        let mut others: Vec<RequiredRecipient> = Vec::new();
        for (mut child, probes) in participants {
            let scope = child.scope.as_ref();
            if !child.others.is_empty()
                || scope.deployment != self.scope.deployment
                || scope.node != self.scope.node
                || scope.tenant != self.scope.tenant
                || scope.service != self.scope.service
                || scope.plane != self.scope.plane
                || scope.transport_fingerprint != self.scope.transport_fingerprint
                || scope.policy_revision > policy_revision
                || self.routes.borrow().active != child.routes.borrow().active
                || std::iter::once(self.scope.as_ref())
                    .chain(others.iter().map(|r| r.admission.scope.as_ref()))
                    .any(|other| {
                        other.recipient_node == scope.recipient_node
                            || other.recipient_fingerprint == scope.recipient_fingerprint
                    })
            {
                return Err(ListenerError::UnknownPeer);
            }
            child.receipts = self.receipts.clone();
            child.policy_revision = policy_revision;
            child.roster = Some(Arc::clone(&roster));
            others.push(RequiredRecipient {
                admission: child,
                probes,
            });
        }
        self.policy_revision = policy_revision;
        self.roster = Some(roster);
        self.others = Arc::from(others);
        Ok(self)
    }

    /// Every enrolled recipient, primary first, whether or not it took part in
    /// the active cutover.
    pub fn required_scopes(&self) -> Vec<RouteScope> {
        self.recipients()
            .map(|recipient| recipient.scope.as_ref().clone())
            .collect()
    }

    /// Local status projection of the recipients that `generation` requires,
    /// primary first. It grants nothing.
    pub fn required_recipients(&self, generation: u64) -> Vec<RecipientProgress> {
        self.recipients()
            .filter_map(|recipient| {
                let (staged, committed) =
                    recipient_progress(&recipient.routes.borrow(), generation)?;
                Some(RecipientProgress {
                    scope: recipient.scope.as_ref().clone(),
                    staged,
                    committed,
                    observed: *recipient
                        .observed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                })
            })
            .collect()
    }

    fn recipients(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.others.iter().map(|other| &other.admission))
    }

    fn note(&self, update: impl FnOnce(&mut RecipientObservation, u64)) {
        if let Some(now) = now_ms() {
            let mut seen = self.observed.lock().unwrap_or_else(PoisonError::into_inner);
            update(&mut seen, now);
        }
    }

    fn note_control(&self) {
        self.note(|seen, now| seen.control_at_ms = Some(now));
    }

    fn observe_session(&self, node: &str, fingerprint: Digest, announced: Option<bool>) {
        if let Some(recipient) = self.recipients().find(|recipient| {
            recipient.scope.recipient_node == node
                && recipient.scope.recipient_fingerprint == fingerprint
        }) {
            recipient.note(|seen, now| {
                seen.session_since_ms.get_or_insert(now);
                seen.session_at_ms = Some(now);
                seen.announced = announced.or(seen.announced);
            });
        }
    }

    async fn enrolled_group(&self) -> bool {
        let Some(check) = self.roster.clone() else {
            return true;
        };
        tokio::task::spawn_blocking(move || check())
            .await
            .unwrap_or(false)
    }

    /// Check the exact live publisher currently admitted for new work.
    pub fn current_publication(&self, publication: &OnionPublication) -> bool {
        self.with_current_publication(publication, || ()).is_some()
    }

    pub(super) fn committed_probe(&self, publication: &OnionPublication, offer: Digest) -> bool {
        with_mutating_routes(&self.routes, |routes| {
            if !self.matches_current(routes, publication) {
                return None;
            }
            Some(routes.completed.iter().rev().any(|state| {
                state.offer.offer.scope == *self.scope
                    && matches_version(&state.offer.offer.candidate, publication)
                    && state.decision.as_ref().is_some_and(|decision| {
                        decision.decision.offer_digest == offer
                            && matches!(decision.decision.kind, DecisionKind::Commit { .. })
                    })
            }))
        })
        .unwrap_or(false)
    }

    pub(super) fn staged_probe(&self, publication: &OnionPublication, offer: Digest) -> bool {
        if self.routes.has_changed().is_err() {
            return false;
        }
        let routes = self.routes.borrow();
        routes.admit_mutations
            && routes
                .candidate
                .as_ref()
                .is_some_and(|candidate| matches_version(candidate, publication))
            && routes.handover.as_ref().is_some_and(|state| {
                state.decision.is_none()
                    && state.offer.offer.scope == *self.scope
                    && state.offer.offer.commitment().ok() == Some(offer)
            })
    }

    fn matches_current(&self, routes: &CommittedRoutes, publication: &OnionPublication) -> bool {
        publication.is_live()
            && publication.plane() == harw_onion::OnionPlane::Client
            && publication.service_id().as_str() == self.scope.service
            && matches_version(&routes.active, publication)
    }

    /// The enrolled anchor while the first Client route has no signed Commit.
    fn client_genesis_record(&self, routes: &CommittedRoutes) -> Option<Digest> {
        self.genesis_anchor
            .filter(|anchor| *anchor != [0; 32])
            .filter(|_| {
                !self.genesis_closed.load(Ordering::Acquire)
                    && genesis_open(routes)
                    && routes.active.locator == self.genesis.to_string()
            })
    }

    fn with_current_publication<T>(
        &self,
        publication: &OnionPublication,
        effect: impl FnOnce() -> T,
    ) -> Option<T> {
        with_mutating_routes(&self.routes, |routes| {
            if !self.matches_current(routes, publication) {
                return None;
            }
            Some(effect())
        })
    }
}

/// Whether one recipient staged and confirmed `generation`. `None` means that
/// it joined on this route later and had no part in its Commit.
fn recipient_progress(routes: &CommittedRoutes, generation: u64) -> Option<(bool, bool)> {
    if routes.active.generation == generation {
        let progress = routes
            .completed
            .iter()
            .rev()
            .find(|state| {
                state.offer.offer.candidate == routes.active
                    && state.decision.as_ref().is_some_and(|decision| {
                        matches!(decision.decision.kind, DecisionKind::Commit { .. })
                    })
            })?
            .progress;
        return Some((
            progress.staged == progress.required,
            progress.committed == progress.required,
        ));
    }
    let staged = routes
        .candidate
        .as_ref()
        .is_some_and(|candidate| candidate.generation == generation)
        && routes.handover.as_ref().is_some_and(|state| {
            state.decision.is_none() && state.progress.staged == state.progress.required
        });
    Some((staged, false))
}

fn with_mutating_routes<T>(
    routes: &watch::Receiver<CommittedRoutes>,
    effect: impl FnOnce(&CommittedRoutes) -> Option<T>,
) -> Option<T> {
    routes.has_changed().ok()?;
    let active = routes.borrow();
    if !active.admit_mutations {
        return None;
    }
    let result = effect(&active);
    drop(active);
    result
}

#[derive(Clone)]
pub(crate) struct ScopedPublication {
    admission: RolloverAdmission,
    publication: OnionPublication,
    probe: Option<ProbeService>,
}

impl ScopedPublication {
    /// Remember a Session of an enrolled recipient. Any other peer is ignored.
    pub(crate) fn observe_session(&self, node: &str, fingerprint: Digest, announced: Option<bool>) {
        self.admission.observe_session(node, fingerprint, announced);
    }

    pub(crate) fn mutating(&self) -> bool {
        self.admission.current_publication(&self.publication)
    }

    /// Hold the active publication through an immediate local mutation.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_mutation<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        self.admission
            .with_current_publication(&self.publication, effect)
    }

    pub(crate) fn is_same_launch(&self, accepted: &OnionPublication) -> bool {
        self.publication.same_launch(accepted)
    }

    pub(crate) fn with_hub_successor<T>(
        &self,
        effect: impl FnOnce(&Arc<RouteScope>, &RouteVersion, Digest) -> T,
    ) -> Option<T> {
        with_mutating_routes(&self.admission.routes, |routes| {
            if !self.admission.matches_current(routes, &self.publication) {
                return None;
            }
            let record = hub_successor_record(routes, &self.admission.scope)?;
            Some(effect(&self.admission.scope, &routes.active, record))
        })
    }

    /// Separate generation-one witness. It never yields a Commit record and
    /// closes with the same mutation hold as every other new work.
    pub(crate) fn with_client_genesis<T>(
        &self,
        effect: impl FnOnce(&Arc<RouteScope>, &RouteVersion, Digest) -> T,
    ) -> Option<T> {
        with_mutating_routes(&self.admission.routes, |routes| {
            if !self.admission.matches_current(routes, &self.publication) {
                return None;
            }
            let record = self.admission.client_genesis_record(routes)?;
            Some(effect(&self.admission.scope, &routes.active, record))
        })
    }

    pub(crate) fn logical_locator(&self) -> Option<&OnionLocator> {
        self.mutating().then_some(&self.admission.genesis)
    }

    pub(crate) fn replying(&self) -> bool {
        (self.open() && matches_version(&self.admission.routes.borrow().active, &self.publication))
            || self.drain_remaining().is_some()
    }

    fn open(&self) -> bool {
        self.admission.routes.has_changed().is_ok() && self.publication.is_live()
    }

    fn drain_remaining(&self) -> Option<Duration> {
        if !self.open() {
            return None;
        }
        let routes = self.admission.routes.borrow();
        let (prior, deadline) = routes.draining.as_ref()?;
        if !matches_version(prior, &self.publication) {
            return None;
        }
        let remaining = deadline.checked_sub(now_ms()?)?;
        (remaining > 0).then_some(Duration::from_millis(remaining))
    }

    fn controls(&self) -> bool {
        self.replying()
            || (self.open()
                && self
                    .admission
                    .routes
                    .borrow()
                    .candidate
                    .as_ref()
                    .is_some_and(|candidate| matches_version(candidate, &self.publication)))
    }

    pub(crate) async fn retired(&self) {
        let mut routes = self.admission.routes.clone();
        loop {
            drop(routes.borrow_and_update());
            if !self.replying() {
                return;
            }
            let wait = self.drain_remaining();
            tokio::select! {
                () = self.publication.retired() => return,
                result = routes.changed() => if result.is_err() { return; },
                () = async {
                    if let Some(wait) = wait {
                        tokio::time::sleep(wait).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => return,
            }
        }
    }

    /// New terminal work and owner proofs cannot use an old publication during reply drain.
    pub(crate) async fn mutations_retired(&self) {
        let mut routes = self.admission.routes.clone();
        loop {
            drop(routes.borrow_and_update());
            if !self.mutating() {
                return;
            }
            tokio::select! {
                () = self.publication.retired() => return,
                result = routes.changed() => if result.is_err() { return; },
            }
        }
    }

    /// Resolves as soon as the generation-one witness is gone.
    pub(crate) async fn genesis_retired(&self) {
        let mut routes = self.admission.routes.clone();
        loop {
            drop(routes.borrow_and_update());
            if self.with_client_genesis(|_, _, _| ()).is_none() {
                return;
            }
            tokio::select! {
                () = self.publication.retired() => return,
                result = routes.changed() => if result.is_err() { return; },
            }
        }
    }

    pub(crate) async fn control_request(
        &self,
        handler: &UpgradeHandler,
        listener: &ListenerAdmission,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        if !self.admission.others.is_empty() {
            if !self.controls() {
                return box_response(status(StatusCode::NOT_FOUND, ""));
            }
            if let Some(witness) = owner_process_channel_binding_of(&request)
                && let Some(other) = self.admission.others.iter().find(|recipient| {
                    let scope = &recipient.admission.scope;
                    witness.peer().node_id.as_str() == scope.recipient_node
                        && witness.verified_peer_key_fingerprint()
                            == Some(scope.recipient_fingerprint)
                })
            {
                let mut selected = self.clone();
                selected.admission = other.admission.clone();
                selected.probe = self.probe.as_ref().and_then(|probe| {
                    let mut probe = probe.clone();
                    probe.route = other
                        .probes
                        .borrow()
                        .iter()
                        .find(|route| route.matches_publication(&self.publication))?
                        .clone();
                    probe.rollover = Some(selected.admission.clone());
                    Some(probe)
                });
                return selected.scoped_control(handler, listener, request).await;
            }
        }
        self.scoped_control(handler, listener, request).await
    }

    async fn scoped_control(
        &self,
        handler: &UpgradeHandler,
        listener: &ListenerAdmission,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
        let refusal = || box_response(status(StatusCode::FORBIDDEN, ""));
        if !self.controls() || !listener.enabled() || !self.admission.enrolled_group().await {
            return missing();
        }
        if request.uri().path() == PROBE_PATH {
            return match &self.probe {
                Some(probe) => {
                    let response = probe.probe(request).await;
                    if response.status() == StatusCode::OK {
                        self.admission.note_control();
                    }
                    response
                }
                None => missing(),
            };
        }
        if request.uri().path() == COMMITTED_PATH {
            return self.receipt_request(handler, listener, request).await;
        }
        if request.method() != Method::GET || request.uri().path() != STATE_PATH {
            return missing();
        }
        let Some(query) = HandoverQuery::parse(request.uri().query()) else {
            return missing();
        };
        let scope = &self.admission.scope;
        let Some(witness) = owner_process_channel_binding_of(&request) else {
            return refusal();
        };
        if !member_is_current(handler, scope, &witness, self.admission.policy_revision).await
            || !self.controls()
            || !listener.enabled()
        {
            return refusal();
        }
        self.admission.note_control();
        let state = {
            let routes = self.admission.routes.borrow();
            query.get(&routes).cloned()
        };
        let Some(state) = state.filter(|state| &state.offer.offer.scope == scope.as_ref()) else {
            return missing();
        };
        let Ok(body) = serde_json::to_vec(&state) else {
            return missing();
        };
        if body.len() > MAX_ROLLOVER_STATE {
            return missing();
        }
        if !self.admission.enrolled_group().await || !self.controls() || !listener.enabled() {
            return refusal();
        }
        json_response(body)
    }

    async fn receipt_request(
        &self,
        handler: &UpgradeHandler,
        listener: &ListenerAdmission,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
        let denied = || box_response(status(StatusCode::FORBIDDEN, ""));
        let unavailable = || box_response(status(StatusCode::SERVICE_UNAVAILABLE, ""));
        let scope = &self.admission.scope;
        let Some(witness) = owner_process_channel_binding_of(&request) else {
            return denied();
        };
        let Some(identity) =
            current_member(handler, scope, &witness, self.admission.policy_revision).await
        else {
            return denied();
        };
        self.admission.note_control();
        let action = if request.method() == Method::GET {
            let Some(id) = request.uri().query().and_then(committed_receipt_id) else {
                return missing();
            };
            CommitReceiptAction::Read(id)
        } else if request.method() == Method::POST && request.uri().query().is_none() {
            if !self.mutating() {
                return denied();
            }
            let collect = Limited::new(request.into_body(), MAX_ROLLOVER_MESSAGE).collect();
            let Ok(Ok(bytes)) = tokio::time::timeout(PROBE_BUDGET, collect).await else {
                return box_response(status(StatusCode::BAD_REQUEST, ""));
            };
            let Ok(ack) = CommittedAck::from_wire(&bytes.to_bytes()) else {
                return box_response(status(StatusCode::BAD_REQUEST, ""));
            };
            if &ack.scope != scope.as_ref()
                || !matches_version(&ack.candidate, &self.publication)
                || !witness.is_live()
                || !self.mutating()
                || !listener.enabled()
            {
                return denied();
            }
            CommitReceiptAction::Confirm(AuthenticatedCommitAck {
                ack,
                route: self.clone(),
                listener: listener.clone(),
                witness: witness.clone(),
                identity,
                host: Arc::clone(&handler.host),
            })
        } else {
            return missing();
        };
        let (result, outcome) = oneshot::channel();
        if self
            .admission
            .receipts
            .try_send(CommitReceiptRequest {
                scope: Arc::clone(scope),
                action,
                result,
            })
            .is_err()
        {
            return unavailable();
        }
        match tokio::time::timeout(PROBE_BUDGET, outcome).await {
            Ok(Ok(Ok(Some(ack)))) => {
                if !self.controls()
                    || !listener.enabled()
                    || !self.admission.enrolled_group().await
                    || !member_is_current(handler, scope, &witness, self.admission.policy_revision)
                        .await
                {
                    return denied();
                }
                serde_json::to_vec(&ack).map_or_else(|_| unavailable(), json_response)
            }
            Ok(Ok(Ok(None))) => missing(),
            _ => unavailable(),
        }
    }
}

/// The unchanged listener service plus a local note about each accepted
/// Session upgrade.
#[derive(Clone)]
struct ObservedService {
    inner: ListenerService,
    route: ScopedPublication,
}

impl tower_service::Service<Request<Incoming>> for ObservedService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        tower_service::Service::<Request<Incoming>>::poll_ready(&mut self.inner, context)
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let witness = (ClientChannel::from_session_path(request.uri().path())
            == Some(ClientChannel::Session))
        .then(|| owner_process_channel_binding_of(&request))
        .flatten();
        let answer = tower_service::Service::call(&mut self.inner, request);
        let Some(witness) = witness else {
            return answer;
        };
        let route = self.route.clone();
        Box::pin(async move {
            let response = answer.await?;
            if response.status() == StatusCode::SWITCHING_PROTOCOLS
                && let Some(fingerprint) = witness.verified_peer_key_fingerprint()
            {
                // The hello follows inside the upgraded socket.
                route.observe_session(witness.peer().node_id.as_str(), fingerprint, None);
            }
            Ok(response)
        })
    }
}

impl StreamIntake {
    /// Use the same SessionHost on an explicitly generation-managed Onion
    /// publication. Direct and legacy streams cannot supply this provenance.
    pub async fn serve_managed_rollover(
        &self,
        stream: AcceptedOnionStream,
        authority: RolloverAdmission,
        probe: Option<RolloverProbeRoute>,
        handshake_timeout: Duration,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        let listener = self
            .service
            .admission
            .get()
            .filter(|listener| listener.enabled())
            .ok_or(ListenerError::UnknownPeer)?;
        let publication = ingress.publication().clone();
        if !ingress.is_client()
            || publication.service_id().as_str() != authority.scope.service
            || self.server.node_id().as_str() != authority.scope.node
            || node_key_fingerprint(self.server.local_public_key())
                != Some(authority.scope.transport_fingerprint)
        {
            return Err(ListenerError::UnknownPeer);
        }
        let probe = probe
            .filter(|route| route.matches_publication(&publication))
            .map(|route| {
                ProbeService::new(
                    route,
                    publication.clone(),
                    listener.clone(),
                    Arc::clone(&self.service.handler),
                    Some(authority.clone()),
                )
            });
        let controlled = ScopedPublication {
            admission: authority,
            publication: publication.clone(),
            probe,
        };
        if !controlled.controls() {
            return Err(ListenerError::UnknownPeer);
        }
        let mut service = self.service.clone();
        service.onion = Some(Arc::new(ingress));
        service.rollover = Some(controlled.clone());
        let managed = service
            .managed_owner_status
            .is_some()
            .then(crate::managed_status::Carrier::new);
        let genesis = service
            .genesis_owner_status
            .is_some()
            .then(super::managed_status::Carrier::new);
        if managed.is_some() || genesis.is_some() {
            service.managed_status_carrier = managed.clone();
            service.genesis_status_carrier = genesis.clone();
            let service = ObservedService {
                inner: service,
                route: controlled,
            };
            // Dispatch lets at most one carrier claim the stream. The route
            // state is therefore borrowed once at most for a single write.
            let (managed_guard, genesis_guard) = (managed.clone(), genesis.clone());
            let io = crate::managed_status::FencedIo::new(io, move |write: &mut dyn FnMut()| {
                let mut allowed = false;
                let mut pass = || {
                    allowed = match &managed_guard {
                        Some(guard) => guard.write(write),
                        None => {
                            write();
                            true
                        }
                    };
                };
                match &genesis_guard {
                    Some(guard) => guard.write(&mut pass) && allowed,
                    None => {
                        pass();
                        allowed
                    }
                }
            });
            let managed_retired = async {
                match &managed {
                    Some(carrier) => carrier.retired().await,
                    None => std::future::pending().await,
                }
            };
            let genesis_retired = async {
                match &genesis {
                    Some(carrier) => carrier.retired().await,
                    None => std::future::pending().await,
                }
            };
            return tokio::select! {
                biased;
                () = listener.retired() => Ok(()),
                () = publication.retired() => Ok(()),
                () = managed_retired => Ok(()),
                () = genesis_retired => Ok(()),
                result = self.server.serve_upgradable_io(io, service, handshake_timeout) =>
                    result.map_err(map_upgrade_error),
            };
        }
        let service = ObservedService {
            inner: service,
            route: controlled,
        };
        let on_publication = publication.clone();
        tokio::select! {
            biased;
            () = listener.retired() => Ok(()),
            () = on_publication.retired() => Ok(()),
            result = self.server.serve_upgradable_io(io, service, handshake_timeout) =>
                result.map_err(map_upgrade_error),
        }
    }
}

/// Take the exact Commit from the trusted controller's durable route state.
/// A candidate or an uncommitted handover cannot provide this record.
fn hub_successor_record(routes: &CommittedRoutes, scope: &RouteScope) -> Option<Digest> {
    if routes.active.generation <= 1
        || routes.completed.len() > harw_protocol::onion_rollover::MAX_RETAINED_DECISIONS
    {
        return None;
    }
    let mut record = None;
    for state in routes.completed.iter() {
        let offer = &state.offer.offer;
        if offer.scope != *scope || offer.candidate != routes.active {
            continue;
        }
        let decision = &state.decision.as_ref()?.decision;
        if !matches!(decision.kind, DecisionKind::Commit { .. }) {
            continue;
        }
        if decision.candidate_generation != routes.active.generation
            || decision.rotation_id != offer.rotation_id
            || decision.offer_digest != offer.commitment().ok()?
            || record.is_some()
        {
            return None;
        }
        record = Some(decision.commitment().ok()?);
    }
    record
}

/// Whether the durable route state still is the enrolled first generation
/// without any signed Commit. Aborts and a pending offer keep it open.
fn genesis_open(routes: &CommittedRoutes) -> bool {
    routes.active.generation == 1
        && routes.draining.is_none()
        && routes.completed.len() <= MAX_RETAINED_DECISIONS
        && !routes
            .completed
            .iter()
            .chain(routes.handover.as_ref())
            .any(|state| {
                state.decision.as_ref().is_some_and(|decision| {
                    matches!(decision.decision.kind, DecisionKind::Commit { .. })
                })
            })
}

fn matches_version(version: &RouteVersion, publication: &OnionPublication) -> bool {
    publication.locator_generation().get() == version.generation
        && publication.locator().to_string() == version.locator
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const GENESIS: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";

    fn recipient_scope(node: &str, fingerprint: u8) -> RouteScope {
        RouteScope {
            deployment: "deployment".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "owner".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: node.into(),
            recipient_fingerprint: [fingerprint; 32],
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "authority".into(),
            authority_version: 1,
        }
    }

    fn genesis_routes() -> CommittedRoutes {
        CommittedRoutes {
            active: RouteVersion {
                generation: 1,
                locator: GENESIS.into(),
            },
            admit_mutations: true,
            candidate: None,
            draining: None,
            handover: None,
            completed: Arc::from([]),
        }
    }

    #[test]
    fn observations_stay_with_the_exact_enrolled_recipient() -> Result<(), ListenerError> {
        let open = |node, fingerprint| {
            RolloverAdmissionOwner::from_durable_routes(
                recipient_scope(node, fingerprint),
                GENESIS.parse().map_err(|_| ListenerError::UnknownPeer)?,
                genesis_routes(),
            )
        };
        let (_primary, gate, _receipts) = open("first", 2)?;
        let (_second, child, _unused) = open("second", 3)?;
        let (_probes, probes) = watch::channel(Vec::new());
        let gate = gate.with_required_recipients(1, vec![(child, probes)], Arc::new(|| true))?;
        let seen = || {
            gate.required_recipients(2)
                .into_iter()
                .map(|row| row.observed)
                .collect::<Vec<_>>()
        };
        gate.observe_session("second", [2; 32], Some(true));
        gate.observe_session("unknown", [3; 32], Some(true));
        assert_eq!(seen(), [RecipientObservation::default(); 2]);

        gate.clone().observe_session("second", [3; 32], None);
        let first = seen();
        assert_eq!(first[0], RecipientObservation::default());
        assert!(first[1].session_since_ms.is_some());
        assert_eq!(first[1].session_since_ms, first[1].session_at_ms);
        assert_eq!((first[1].announced, first[1].control_at_ms), (None, None));
        gate.observe_session("second", [3; 32], Some(true));
        gate.observe_session("second", [3; 32], None);
        gate.note_control();
        let later = seen();
        assert_eq!(later[1].session_since_ms, first[1].session_since_ms);
        assert_eq!(later[1].announced, Some(true));
        assert!(later[0].control_at_ms.is_some() && later[0].session_at_ms.is_none());
        assert!(later[1].control_at_ms.is_none());
        let nodes = gate
            .required_scopes()
            .into_iter()
            .map(|scope| scope.recipient_node)
            .collect::<Vec<_>>();
        assert_eq!(nodes, ["first", "second"]);
        Ok(())
    }

    #[test]
    fn hub_successor_requires_the_exact_completed_commit() {
        use harw_protocol::onion_rollover::{
            HandoverProgress, RouteDecision, RouteOffer, SignedDecision,
        };

        let scope = recipient_scope("recipient", 2);
        let prior = RouteVersion {
            generation: 1,
            locator: format!("{}.onion:443", "a".repeat(56)),
        };
        let active = RouteVersion {
            generation: 2,
            locator: format!("{}.onion:443", "b".repeat(56)),
        };
        let offer = RouteOffer {
            version: VERSION,
            scope: scope.clone(),
            prior: prior.clone(),
            prior_record: [3; 32],
            prior_lineage: [4; 32],
            prior_high_water: 1,
            candidate: active.clone(),
            rotation_id: [5; 16],
            probe_nonce: [6; 32],
            not_before_ms: 10,
            expires_at_ms: 50,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment().expect("offer"),
            rotation_id: offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 20,
            decision_epoch: 1,
            kind: DecisionKind::Commit { drain_until_ms: 30 },
        };
        let record = decision.commitment().expect("decision");
        let commit = HandoverState {
            offer: SignedOffer {
                offer,
                signature: Vec::new(),
            },
            decision: Some(SignedDecision {
                decision,
                signature: Vec::new(),
            }),
            progress: HandoverProgress {
                required: 1,
                staged: 1,
                committed: 1,
            },
        };
        let mut routes = CommittedRoutes {
            active: active.clone(),
            admit_mutations: true,
            candidate: None,
            draining: None,
            handover: Some(commit.clone()),
            completed: Arc::from([]),
        };
        assert_eq!(hub_successor_record(&routes, &scope), None);
        // Without its Commit the recipient joined on this route later.
        assert_eq!(recipient_progress(&routes, 2), None);
        assert_eq!(recipient_progress(&routes, 3), Some((false, false)));
        routes.completed = Arc::from([commit.clone()]);
        assert_eq!(recipient_progress(&routes, 2), Some((true, true)));
        let mut pending = commit.clone();
        pending.decision = None;
        pending.progress.staged = 0;
        pending.progress.committed = 0;
        let mut offered = CommittedRoutes {
            active: prior.clone(),
            admit_mutations: true,
            candidate: Some(active.clone()),
            draining: None,
            handover: Some(pending),
            completed: Arc::from([]),
        };
        assert_eq!(recipient_progress(&offered, 2), Some((false, false)));
        if let Some(state) = &mut offered.handover {
            state.progress.staged = 1;
        }
        assert_eq!(recipient_progress(&offered, 2), Some((true, false)));
        assert_eq!(recipient_progress(&offered, 3), Some((false, false)));
        assert_eq!(hub_successor_record(&routes, &scope), Some(record));
        routes.active = prior;
        assert_eq!(hub_successor_record(&routes, &scope), None);
        routes.active = active;
        let mut other_scope = scope.clone();
        other_scope.recipient_node = "different".into();
        assert_eq!(hub_successor_record(&routes, &other_scope), None);
        routes.completed = Arc::from([commit.clone(), commit.clone()]);
        assert_eq!(hub_successor_record(&routes, &scope), None);
        let mut aborted = commit;
        aborted
            .decision
            .as_mut()
            .expect("existing decision")
            .decision
            .kind = DecisionKind::Abort;
        routes.completed = Arc::from([aborted]);
        assert_eq!(hub_successor_record(&routes, &scope), None);
    }

    fn decided(kind: Option<DecisionKind>) -> HandoverState {
        use harw_protocol::onion_rollover::{
            HandoverProgress, RouteDecision, RouteOffer, SignedDecision,
        };

        HandoverState {
            offer: SignedOffer {
                offer: RouteOffer {
                    version: VERSION,
                    scope: recipient_scope("recipient", 2),
                    prior: genesis_routes().active,
                    prior_record: [3; 32],
                    prior_lineage: [4; 32],
                    prior_high_water: 1,
                    candidate: RouteVersion {
                        generation: 2,
                        locator: format!("{}.onion:443", "b".repeat(56)),
                    },
                    rotation_id: [5; 16],
                    probe_nonce: [6; 32],
                    not_before_ms: 10,
                    expires_at_ms: 50,
                },
                signature: Vec::new(),
            },
            decision: kind.map(|kind| SignedDecision {
                decision: RouteDecision {
                    version: VERSION,
                    offer_digest: [7; 32],
                    rotation_id: [5; 16],
                    candidate_generation: 2,
                    decided_at_ms: 20,
                    decision_epoch: 1,
                    kind,
                },
                signature: Vec::new(),
            }),
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        }
    }

    const COMMIT: DecisionKind = DecisionKind::Commit { drain_until_ms: 30 };

    fn genesis_gate() -> Result<(RolloverAdmissionOwner, RolloverAdmission), ListenerError> {
        let (owner, gate, _receipts) = RolloverAdmissionOwner::from_durable_routes(
            recipient_scope("recipient", 2),
            GENESIS.parse().map_err(|_| ListenerError::UnknownPeer)?,
            genesis_routes(),
        )?;
        Ok((owner, gate))
    }

    #[test]
    fn genesis_record_needs_the_named_anchor_and_no_signed_commit() -> Result<(), ListenerError> {
        let (_owner, gate) = genesis_gate()?;
        assert_eq!(gate.client_genesis_record(&genesis_routes()), None);
        let unnamed = gate.clone().with_genesis_anchor([0; 32]);
        assert_eq!(unnamed.client_genesis_record(&genesis_routes()), None);
        let gate = gate.with_genesis_anchor([9; 32]);
        assert_eq!(gate.client_genesis_record(&genesis_routes()), Some([9; 32]));

        let mut routes = genesis_routes();
        routes.completed = Arc::from([decided(Some(DecisionKind::Abort))]);
        routes.handover = Some(decided(None));
        assert_eq!(gate.client_genesis_record(&routes), Some([9; 32]));

        let changes: [fn(&mut CommittedRoutes); 5] = [
            |routes| routes.completed = Arc::from([decided(Some(COMMIT))]),
            |routes| routes.handover = Some(decided(Some(COMMIT))),
            |routes| routes.active.generation = 2,
            |routes| routes.draining = Some((genesis_routes().active, 30)),
            |routes| routes.active.locator = format!("{}.onion:443", "b".repeat(56)),
        ];
        for change in changes {
            let mut routes = genesis_routes();
            change(&mut routes);
            assert_eq!(gate.client_genesis_record(&routes), None);
        }
        // The managed witness still never accepts generation one.
        let scope = recipient_scope("recipient", 2);
        assert_eq!(hub_successor_record(&genesis_routes(), &scope), None);
        Ok(())
    }

    #[test]
    fn first_commit_closes_the_genesis_lane_for_good() -> Result<(), ListenerError> {
        let (owner, gate) = genesis_gate()?;
        let gate = gate.with_genesis_anchor([9; 32]);
        let record = || with_mutating_routes(&gate.routes, |now| gate.client_genesis_record(now));
        assert_eq!(record(), Some([9; 32]));

        // A mutation hold closes it only until the next durable route state.
        owner.hold_current_mutations();
        assert_eq!(record(), None);
        let mut aborted = genesis_routes();
        aborted.completed = Arc::from([decided(Some(DecisionKind::Abort))]);
        owner.replace_durable_routes(aborted);
        assert_eq!(record(), Some([9; 32]));

        let mut committed = genesis_routes();
        committed.completed = Arc::from([decided(Some(COMMIT))]);
        owner.replace_durable_routes(committed);
        assert_eq!(record(), None);
        owner.replace_durable_routes(genesis_routes());
        assert_eq!(record(), None);
        Ok(())
    }

    #[test]
    fn rollover_hold_waits_for_current_mutation_and_refuses_the_next() {
        let (sender, routes) = watch::channel(CommittedRoutes {
            active: RouteVersion {
                generation: 1,
                locator: "fixture".into(),
            },
            admit_mutations: true,
            candidate: None,
            draining: None,
            handover: None,
            completed: Arc::from([]),
        });
        let owner = RolloverAdmissionOwner {
            routes: sender,
            genesis_closed: Arc::default(),
        };
        let timeout = Duration::from_secs(2);
        std::thread::scope(|threads| {
            let (paused, pause_seen) = mpsc::channel();
            let (resume, decision_released) = mpsc::channel();
            let active = routes.clone();
            let decision = threads.spawn(move || {
                with_mutating_routes(&active, |route| {
                    paused.send(()).expect("decision reached its effect");
                    decision_released
                        .recv_timeout(timeout)
                        .expect("test released decision");
                    Some(route.active.generation)
                })
            });
            pause_seen
                .recv_timeout(timeout)
                .expect("decision paused under route guard");

            let (attempting, hold_started) = mpsc::channel();
            let (finished, hold_finished) = mpsc::channel();
            let owner = &owner;
            let hold = threads.spawn(move || {
                attempting.send(()).expect("rollover hold started");
                owner.hold_current_mutations();
                finished.send(()).expect("rollover hold finished");
            });
            hold_started
                .recv_timeout(timeout)
                .expect("hold reached its entry");
            assert!(matches!(
                hold_finished.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            resume.send(()).expect("decision still paused");
            assert_eq!(decision.join().expect("decision thread"), Some(1));
            hold.join().expect("hold thread");
            hold_finished.recv_timeout(timeout).expect("hold completed");
            assert_eq!(with_mutating_routes(&routes, |_| Some(())), None);
        });
    }
}
