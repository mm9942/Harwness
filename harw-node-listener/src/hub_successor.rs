//! Route a bounded Hub proof only through the committed Client Onion listener.

use std::{future::Future, pin::Pin, sync::Arc};

use harw_node_transport::{NodeBody, OwnerProcessChannelBinding, owner_process_channel_binding_of};
use harw_protocol::onion_rollover::{Digest, RouteScope, RouteVersion};
use harw_session_host::{SessionHost, listeners::ListenerAdmission};
use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;

use crate::{OnionIngress, box_response, rollover::ScopedPublication, status};

/// Optional proof handler provisioned with the separate Hub and Owner trust.
/// The handler must authenticate the exact Hub using the original request's
/// transport witness, limit body and signing time, and recheck the publication
/// before releasing any proof.
pub trait HubSuccessorProofHandler: Send + Sync {
    /// Handle one request without consulting the Session or device mapper.
    fn handle<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a HubSuccessorPublication,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + 'a>>;
}

/// Request-scoped witness of a signed committed Client successor on the
/// exact accepted channel. It carries no authority to enroll a Hub.
pub struct HubSuccessorPublication {
    listener: ListenerAdmission,
    host: Arc<SessionHost>,
    route: ScopedPublication,
    channel: OwnerProcessChannelBinding,
    scope: Arc<RouteScope>,
    active_route: RouteVersion,
    active_client_record: Digest,
}

impl HubSuccessorPublication {
    /// Client enrollment verified by the local rollover controller.
    #[must_use]
    pub fn client_scope(&self) -> &RouteScope {
        &self.scope
    }

    /// Exact active locator generation on the accepted publication.
    #[must_use]
    pub fn active_route(&self) -> &RouteVersion {
        &self.active_route
    }

    /// Digest of the verified signed Commit decision for the active route.
    #[must_use]
    pub fn active_client_record(&self) -> Digest {
        self.active_client_record
    }

    /// Whether this exact authenticated channel and publication still admit
    /// new proof work. An old publication's reply drain does not admit it.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.listener.enabled()
            && !self.host.is_draining()
            && self.channel.is_live()
            && self.route.with_hub_successor(|scope, active, record| {
                scope == &self.scope
                    && active == &self.active_route
                    && record == self.active_client_record
            }) == Some(true)
    }

    async fn retired(&self) {
        tokio::select! {
            () = self.listener.retired() => {}
            () = self.route.mutations_retired() => {}
        }
    }
}

pub(crate) async fn serve(
    request: Request<Incoming>,
    proof: Option<Arc<dyn HubSuccessorProofHandler>>,
    listener: ListenerAdmission,
    host: Arc<SessionHost>,
    onion: Option<Arc<OnionIngress>>,
    route: Option<ScopedPublication>,
) -> Response<NodeBody> {
    let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
    let refused = || box_response(status(StatusCode::FORBIDDEN, ""));
    let (Some(proof), Some(onion), Some(route)) = (proof, onion, route) else {
        return missing();
    };
    if !onion.is_client() || !route.is_same_launch(onion.publication()) {
        return missing();
    }
    let Some((scope, active_route, active_client_record)) = route.with_hub_successor(
        |scope, active, record| (Arc::clone(scope), active.clone(), record),
    ) else {
        return missing();
    };
    let Some(channel) = owner_process_channel_binding_of(&request)
        .filter(|channel| !channel.is_dialer())
    else {
        return refused();
    };
    if request.uri().query().is_some() || request.method() != Method::POST {
        return missing();
    }
    let publication = HubSuccessorPublication {
        listener,
        host,
        route,
        channel,
        scope,
        active_route,
        active_client_record,
    };
    if !publication.is_current() {
        return refused();
    }
    tokio::select! {
        biased;
        () = publication.retired() => refused(),
        answer = proof.handle(request, &publication) => {
            if publication.is_current() { answer } else { refused() }
        }
    }
}
