//! Direct attempt-channel client. One authenticated stream per channel,
//! serial bounded requests, no automatic replay or cross-channel fallback.
use std::time::Duration;

use harw_node_transport::{LocalNode, NodeTransportClient, full_body, node_key_fingerprint};
use harw_onion::IsolationScope;
use harw_protocol::internal_probe::runtime::{
    HEADER, MAX_REQUESTS, MEDIA, REQUEST_BYTES, Reply, Request, Route, Signed,
};
use harw_types::ContentDigest;
use http::{HeaderValue, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use tokio::time::{Instant, timeout, timeout_at};

use super::{
    InternalProbeDialer, InternalProbeError, InternalProbeTarget, authenticate_transport,
    negotiate_probe,
};
use crate::{ConnectCancellation, endpoint_credentials::AttemptEndpoints};

pub struct AttemptChannel {
    transport: NodeTransportClient,
    scope: ContentDigest,
    route: Route,
    remaining: usize,
    until: Instant,
    stop: ConnectCancellation,
}

impl AttemptChannel {
    /// Connection lifetime is measured from the start of authentication.
    /// The listener has a separate, slightly longer, absolute timeout.
    pub const LIFETIME: Duration = Duration::from_secs(28);
    /// One signed exchange must finish inside both limits.
    pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(8);

    /// Connection-owned liveness for a mounted worker. A witness cannot
    /// keep the transport alive after its owner drops this channel.
    #[must_use]
    pub fn binding(&self) -> Option<harw_node_transport::OwnerProcessChannelBinding> {
        if self.remaining == 0 || self.stop.is_cancelled() || Instant::now() >= self.until {
            return None;
        }
        self.transport
            .owner_process_channel_binding()
            .filter(|binding| binding.is_live())
    }

    #[must_use]
    pub fn remaining_lifetime(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Exchanges left on this stream. Zero once it is spent.
    #[must_use]
    pub const fn remaining_requests(&self) -> usize {
        self.remaining
    }

    /// Authentication and a positive same-connection negotiation are
    /// mandatory even if the caller already knows this server's version.
    pub async fn open(
        dialer: &InternalProbeDialer<'_>,
        target: &InternalProbeTarget,
        local: &LocalNode,
        scope: ContentDigest,
        route: Route,
        budget: Duration,
        stop: &ConnectCancellation,
    ) -> Result<Self, InternalProbeError> {
        use InternalProbeError::{Authentication, Cancelled, Configuration, Timeout};
        let key = node_key_fingerprint(&local.identity.public_key).ok_or(Configuration)?;
        if local.node_id() == &target.node
            || key == target.fingerprint
            || scope.as_bytes() == &[0; 32]
            || budget.is_zero()
            || budget > Duration::from_secs(120)
        {
            return Err(Configuration);
        }
        let mut label = Vec::from(b"harw.agent-internal.attempt/v1\0".as_slice());
        label.extend_from_slice(&key);
        label.extend_from_slice(&target.fingerprint);
        label.extend_from_slice(&target.locator.generation().get().to_be_bytes());
        label.extend_from_slice(scope.as_bytes());
        label.extend_from_slice(route.path().as_bytes());
        let isolation = IsolationScope::from_label(&label).map_err(|_| Configuration)?;
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(Cancelled),
            result = timeout(budget, async {
                let io = dialer.dial(target.locator.locator(), isolation, budget).await?;
                let until = Instant::now() + Self::LIFETIME;
                let mut transport = authenticate_transport(io, target, local).await?;
                negotiate_probe(&mut transport, target, Some((HEADER, route.path()))).await?;
                if crate::conn::verified_node_key(&transport, &target.node) != Some(target.fingerprint) {
                    return Err(Authentication);
                }
                Ok(Self { transport, scope, route, remaining: MAX_REQUESTS, until, stop: stop.clone() })
            }) => result.map_err(|_| Timeout)?,
        }
    }

    /// The caller retains its durable outbox. Any interrupted send leaves
    /// this stream spent until a new explicit authenticated acquisition.
    pub async fn send(
        &mut self,
        command: Request,
        endpoints: &AttemptEndpoints<'_>,
        current: impl Fn() -> Option<u64>,
    ) -> Result<Reply, InternalProbeError> {
        use InternalProbeError::{Cancelled, Configuration, Response, Timeout};
        let binding = self
            .transport
            .owner_process_channel_binding()
            .ok_or(Configuration)?;
        if command.route != self.route
            || command.scope != self.scope
            || !binding.is_live()
            || self.remaining == 0
            || Instant::now() >= self.until
        {
            return Err(Configuration);
        }
        let frame = endpoints
            .sign_request(&binding, current().ok_or(Configuration)?, command)
            .and_then(|frame| frame.encode(REQUEST_BYTES))
            .ok_or(Configuration)?;
        current().ok_or(Configuration)?;
        let request = http::Request::post(self.route.path())
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, MEDIA)
            .body(full_body(frame))
            .map_err(|_| Configuration)?;
        let remaining = std::mem::take(&mut self.remaining);
        let deadline = self.until.min(Instant::now() + Self::EXCHANGE_TIMEOUT);
        let result = tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(Cancelled),
            result = timeout_at(deadline, async {
                let response = self.transport.send_request(request).await.map_err(|_| Response)?;
                if response.status() != StatusCode::OK
                    || response.headers().get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static(MEDIA))
                    || response.headers().get_all(header::CONTENT_TYPE).iter().count() != 1
                    || response.headers().contains_key(header::CONTENT_ENCODING)
                {
                    return Err(Response);
                }
                let body = Limited::new(response.into_body(), self.route.response_limit())
                    .collect().await.map_err(|_| Response)?;
                if body.trailers().is_some() || !binding.is_live() { return Err(Response); }
                let reply = Signed::<Reply>::decode(&body.to_bytes(), self.route.response_limit()).ok_or(Response)?;
                if !endpoints.verifies_reply(&binding, current().ok_or(Response)?, &command, &reply) {
                    return Err(Response);
                }
                current().ok_or(Response)?;
                Ok(reply.payload)
            }) => result.map_err(|_| Timeout)?,
        };
        if result.is_ok() {
            self.remaining = remaining - 1;
        }
        result
    }
}
