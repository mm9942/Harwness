//! HTTP adapter for one authenticated, owner-granted ChildInfo attempt.

use std::{
    future::{Future, ready},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use harw_node_transport::{
    NodeBody, OwnerProcessChannelBinding, owner_process_channel_binding_of, peer_of,
};
use harw_onion::OnionPublication;
use harw_protocol::{
    channel::{
        INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE, INTERNAL_CHILD_INFO_RECEIPT_PATH,
        INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE, INTERNAL_SEALED_CHILD_INFO_PATH,
    },
    e2ee::{MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlFrame, receipt::SignedChildInfoReceipt},
};
use harw_types::{ContentDigest, NodeId};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use tokio::sync::watch;

use super::attempt_child_info::{AttemptPeer, Attempts};
use super::intake_limits::IntakeLimits;
use harw_protocol::internal_probe::runtime;

mod channels;

/// Exact channel, accepted publication, and independently registered attempt.
#[derive(Clone)]
pub struct InternalPeerAdmission {
    publication: OnionPublication,
    draining: watch::Receiver<bool>,
    channel: OwnerProcessChannelBinding,
    local_node: NodeId,
    local_key: [u8; 32],
    key: [u8; 32],
    attempt: Arc<AttemptPeer>,
}

/// Submission to the recipient inbox. Acceptance is distinct from a
/// durable transcript receipt or completion of any agent turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SealedChildInfoIntakeOutcome {
    Accepted,
    Rejected,
    Uncertain,
}

pub enum SealedChildInfoReceiptOutcome {
    Found(bytes::Bytes),
    Pending,
    Rejected,
    Unavailable,
}

/// Trusted composition installs a fixed recipient adapter on this route.
/// The application must separately resolve the recipient and current grant.
pub trait InternalSealedChildInfoHandler: Send + Sync {
    /// Opaque commitment to the granted tenant for the shared intake budget.
    /// Routes without one share a single budget and are never unlimited.
    fn tenant_scope(&self) -> Option<ContentDigest> {
        None
    }

    /// No extra capability is implied by a ChildInfo enrollment. Only a
    /// separately registered, direct per-attempt policy can opt in.
    fn allows_route(&self, _route: runtime::Route) -> bool {
        false
    }

    fn runtime_operation<'a>(
        &'a self,
        _admission: &'a InternalPeerAdmission,
        _request: runtime::Signed<runtime::Request>,
    ) -> Pin<Box<dyn Future<Output = Option<runtime::Signed<runtime::Reply>>> + Send + 'a>> {
        Box::pin(ready(None))
    }

    fn accept<'a>(
        &'a self,
        admission: &'a InternalPeerAdmission,
        ciphertext: bytes::Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoIntakeOutcome> + Send + 'a>>;

    fn receipt<'a>(
        &'a self,
        _admission: &'a InternalPeerAdmission,
        _ciphertext: bytes::Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoReceiptOutcome> + Send + 'a>> {
        Box::pin(ready(SealedChildInfoReceiptOutcome::Unavailable))
    }
}

impl InternalPeerAdmission {
    /// Proof for the runtime's independently verified direct credential.
    pub fn channel(&self) -> &OwnerProcessChannelBinding {
        &self.channel
    }

    pub fn publication(&self) -> &OnionPublication {
        &self.publication
    }

    pub fn node_id(&self) -> &NodeId {
        &self.channel.peer().node_id
    }

    pub fn key_fingerprint(&self) -> [u8; 32] {
        self.key
    }

    pub fn local_node_id(&self) -> &NodeId {
        &self.local_node
    }

    pub fn local_key_fingerprint(&self) -> [u8; 32] {
        self.local_key
    }

    /// Check the exact transport while the caller independently holds the
    /// durable owner and attempt fence. The dynamic owner check can acquire
    /// that same fence, so use `is_live` outside it.
    pub fn transport_is_live(&self) -> bool {
        !*self.draining.borrow()
            && self.publication.is_live()
            && self.channel.is_live()
            && !self.attempt.is_withdrawn()
    }

    pub fn is_live(&self) -> bool {
        self.transport_is_live() && self.attempt.live()
    }

    async fn retired(&self) {
        let mut draining = self.draining.clone();
        let drained = async move {
            let _ = draining.wait_for(|requested| *requested).await;
        };
        let channel_closed = async {
            while self.channel.is_live() {
                tokio::time::sleep(super::PIN_RECHECK).await;
            }
        };
        tokio::select! {
            biased;
            () = drained => {}
            () = self.publication.retired() => {}
            () = self.attempt.retired() => {}
            () = channel_closed => {}
        }
    }
}

#[derive(Clone)]
pub(super) struct Service {
    attempts: Arc<Attempts>,
    limits: Arc<IntakeLimits>,
    publication: OnionPublication,
    draining: watch::Receiver<bool>,
    local_node: NodeId,
    local_key: [u8; 32],
    probed: Arc<OnceLock<Arc<AttemptPeer>>>,
    used_application_route: Arc<AtomicBool>,
    runtime: Arc<channels::Connection>,
}

impl Service {
    pub(super) fn new(
        attempts: Arc<Attempts>,
        limits: Arc<IntakeLimits>,
        publication: OnionPublication,
        draining: watch::Receiver<bool>,
        local_node: NodeId,
        local_key: [u8; 32],
    ) -> Self {
        Self {
            attempts,
            limits,
            publication,
            draining,
            local_node,
            local_key,
            probed: Arc::default(),
            used_application_route: Arc::default(),
            runtime: Arc::default(),
        }
    }

    pub(super) fn matches(path: &str) -> bool {
        matches!(
            path,
            INTERNAL_SEALED_CHILD_INFO_PATH | INTERNAL_CHILD_INFO_RECEIPT_PATH
        ) || runtime::Route::from_path(path).is_some()
    }

    pub(super) fn authenticate(
        &self,
        request: &Request<Incoming>,
    ) -> Option<InternalPeerAdmission> {
        let peer = peer_of(request).ok()?;
        let channel = owner_process_channel_binding_of(request)?;
        let key = channel.verified_peer_key_fingerprint()?;
        if channel.is_dialer() || channel.peer() != &peer {
            return None;
        }
        let admission = InternalPeerAdmission {
            publication: self.publication.clone(),
            draining: self.draining.clone(),
            channel,
            local_node: self.local_node.clone(),
            local_key: self.local_key,
            key,
            attempt: self.attempts.get(&peer.node_id, key)?,
        };
        admission.is_live().then_some(admission)
    }

    pub(super) fn record_probe(&self, admission: &InternalPeerAdmission) {
        if admission.is_live() {
            let _ = self.probed.set(admission.attempt.clone());
        }
    }

    /// Whether the budget currently admits one more sealed message.
    pub(super) fn intake_ready(&self, admission: &InternalPeerAdmission) -> bool {
        self.limits.ready(
            admission.key_fingerprint(),
            admission.attempt.handler.tenant_scope(),
            Instant::now(),
        )
    }

    pub(super) async fn receive(&self, request: Request<Incoming>) -> Response<NodeBody> {
        if let Some(route) = runtime::Route::from_path(request.uri().path()) {
            return self.receive_runtime(request, route).await;
        }
        let receipt_request = request.uri().path() == INTERNAL_CHILD_INFO_RECEIPT_PATH;
        let Some(admission) = self.authenticate(&request) else {
            return child_info_reply(StatusCode::FORBIDDEN);
        };
        if request.uri().query().is_some() {
            return child_info_reply(StatusCode::NOT_FOUND);
        }
        let handler = &admission.attempt.handler;
        if request.method() != Method::POST {
            return child_info_reply(StatusCode::METHOD_NOT_ALLOWED);
        }
        let headers = request.headers();
        if headers.get(http::header::CONTENT_TYPE)
            != Some(&http::HeaderValue::from_static(
                INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
            ))
            || headers.contains_key(http::header::CONTENT_ENCODING)
            || headers.contains_key(http::header::UPGRADE)
        {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        if !self
            .probed
            .get()
            .is_some_and(|peer| Arc::ptr_eq(peer, &admission.attempt))
            || self.used_application_route.swap(true, Ordering::AcqRel)
        {
            return child_info_reply(StatusCode::FORBIDDEN);
        }
        let collected = tokio::select! {
            biased;
            _ = admission.retired() => return child_info_reply(StatusCode::FORBIDDEN),
            result = Limited::new(request.into_body(), MAX_SEALED_CONTROL_FRAME_BYTES).collect() => result,
        };
        let Ok(collected) = collected else {
            return child_info_reply(StatusCode::BAD_REQUEST);
        };
        if collected.trailers().is_some() {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        let bytes = collected.to_bytes();
        if !SealedControlFrame::decode(&bytes)
            .is_ok_and(|frame| admission.attempt.admits_context(frame.header()))
        {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        if !admission.is_live() {
            return child_info_reply(StatusCode::FORBIDDEN);
        }
        if receipt_request {
            use SealedChildInfoReceiptOutcome::{Found, Pending, Rejected, Unavailable};
            // A lookup reads the ledger and signs, but uses no message budget.
            if let Err(limit) = self
                .limits
                .admit_receipt(admission.key_fingerprint(), Instant::now())
            {
                tracing::debug!(
                    limit = limit.label(),
                    "sealed child information receipt limited"
                );
                return child_info_reply(StatusCode::TOO_MANY_REQUESTS);
            }
            let result = tokio::select! {
                biased;
                _ = admission.retired() => Unavailable,
                result = handler.receipt(&admission, bytes) => result,
            };
            return match result {
                Found(receipt)
                    if admission.is_live() && SignedChildInfoReceipt::decode(&receipt).is_ok() =>
                {
                    let mut response = child_info_reply(StatusCode::OK);
                    *response.body_mut() = harw_node_transport::full_body(receipt);
                    response.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static(INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE),
                    );
                    response
                }
                Pending if admission.is_live() => child_info_reply(StatusCode::ACCEPTED),
                Rejected => child_info_reply(StatusCode::FORBIDDEN),
                _ => child_info_reply(StatusCode::SERVICE_UNAVAILABLE),
            };
        }
        // Charge the authenticated transport key before the handler verifies
        // any signature. Fields of the unverified frame select no budget.
        if let Err(limit) = self.limits.admit(
            admission.key_fingerprint(),
            handler.tenant_scope(),
            bytes.len(),
            Instant::now(),
        ) {
            tracing::debug!(
                limit = limit.label(),
                "sealed child information intake limited"
            );
            return child_info_reply(StatusCode::TOO_MANY_REQUESTS);
        }
        let result = tokio::select! {
            biased;
            _ = admission.retired() => SealedChildInfoIntakeOutcome::Uncertain,
            result = handler.accept(&admission, bytes) => result,
        };
        child_info_reply(match result {
            SealedChildInfoIntakeOutcome::Accepted if admission.is_live() => StatusCode::NO_CONTENT,
            SealedChildInfoIntakeOutcome::Rejected => StatusCode::FORBIDDEN,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })
    }
}

fn child_info_reply(status_code: StatusCode) -> Response<NodeBody> {
    let mut response = Response::new(harw_node_transport::empty_body());
    *response.status_mut() = status_code;
    response.headers_mut().insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("close"),
    );
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    response
}
