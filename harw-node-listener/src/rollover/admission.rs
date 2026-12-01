use super::*;
use harw_protocol::onion_rollover::{HandoverState, MAX_ROLLOVER_STATE, STATE_PATH};

/// State published internally by the local controller after a verified read
/// of its durable journal. A listener uses it only on a sealed Onion ingress.
#[derive(Clone)]
pub struct CommittedRoutes {
    pub active: RouteVersion,
    pub admit_mutations: bool,
    pub candidate: Option<RouteVersion>,
    pub draining: Option<(RouteVersion, u64)>,
    pub handover: Option<HandoverState>,
}

/// Publishing, signing and enrollment all remain with their current owner.
/// Dropping the sender closes admission for every attached physical stream.
pub struct RolloverAdmissionOwner(watch::Sender<CommittedRoutes>);

#[derive(Clone)]
pub struct RolloverAdmission {
    scope: Arc<RouteScope>,
    routes: watch::Receiver<CommittedRoutes>,
}

impl RolloverAdmissionOwner {
    pub fn from_durable_routes(
        scope: RouteScope,
        routes: CommittedRoutes,
    ) -> Result<(Self, RolloverAdmission), ListenerError> {
        scope.commitment().map_err(|_| ListenerError::UnknownPeer)?;
        if scope.plane != RolloverPlane::Client
            || scope.service != CLIENT_ONION_SERVICE
            || routes.active.generation == 0
        {
            return Err(ListenerError::UnknownPeer);
        }
        let (owner, routes) = watch::channel(routes);
        Ok((
            Self(owner),
            RolloverAdmission {
                scope: Arc::new(scope),
                routes,
            },
        ))
    }

    /// Change all physical roles in one publication. The local composition
    /// calls this only after its signed journal transition is durable.
    pub fn replace_durable_routes(&self, routes: CommittedRoutes) {
        self.0.send_replace(routes);
    }

    /// Fence new work immediately before the controller's irreversible write.
    /// The exact active publication can still finish already admitted replies.
    pub fn hold_current_mutations(&self) {
        self.0.send_modify(|routes| routes.admit_mutations = false);
    }
}

#[derive(Clone)]
pub(crate) struct ScopedPublication {
    admission: RolloverAdmission,
    publication: OnionPublication,
    probe: Option<ProbeService>,
}

impl ScopedPublication {
    pub(crate) fn mutating(&self) -> bool {
        if !self.open() {
            return false;
        }
        let routes = self.admission.routes.borrow();
        routes.admit_mutations && matches_version(&routes.active, &self.publication)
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

    pub(crate) async fn control_request(
        &self,
        handler: &UpgradeHandler,
        listener: &ListenerAdmission,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
        let refusal = || box_response(status(StatusCode::FORBIDDEN, ""));
        if !self.controls() || !listener.enabled() {
            return missing();
        }
        if request.uri().path() == PROBE_PATH {
            return match &self.probe {
                Some(probe) => probe.probe(request).await,
                None => missing(),
            };
        }
        if request.method() != Method::GET
            || request
                .uri()
                .path_and_query()
                .is_none_or(|uri| uri.as_str() != STATE_PATH)
        {
            return missing();
        }
        let scope = &self.admission.scope;
        let Some(witness) = owner_process_channel_binding_of(&request) else {
            return refusal();
        };
        if !member_is_current(handler, scope, &witness).await
            || !self.controls()
            || !listener.enabled()
        {
            return refusal();
        }
        let state = self.admission.routes.borrow().handover.clone();
        let Some(state) = state.filter(|state| &state.offer.offer.scope == scope.as_ref()) else {
            return missing();
        };
        let Ok(body) = serde_json::to_vec(&state) else {
            return missing();
        };
        if body.len() > MAX_ROLLOVER_STATE {
            return missing();
        }
        json_response(body)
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
            .filter(|route| route.current(&publication))
            .map(|route| {
                ProbeService::new(
                    route,
                    publication.clone(),
                    listener.clone(),
                    Arc::clone(&self.service.handler),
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
        service.rollover = Some(controlled);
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

fn matches_version(version: &RouteVersion, publication: &OnionPublication) -> bool {
    publication.locator_generation().get() == version.generation
        && publication.locator().to_string() == version.locator
}
