//! Exact Client Onion visit. No session attachment, fallback, background
//! reconnect or captured text can be requested by this handle.
use std::time::Duration;

use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    endpoint::{EndpointRequest, EndpointResponse, FEATURE, METHOD, context},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions,
    assistant_presentation::read_connect_options,
};

pub(crate) fn endpoint_features(features: &[String]) -> bool {
    features == [FEATURE] || features == [context::FEATURE]
}

pub(crate) fn context_options() -> ConnectOptions {
    read_connect_options(
        "Harwness single-session context",
        context::FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

/// One observation under the separate, issuer-approved context grant.
/// This handle cannot attach, enumerate, trace, send, or offer invitations.
pub struct SessionContextConnection(AssistantPresentationConnection);

impl SessionContextConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self(channel)
    }

    /// Consume the one-shot visit. A new read always negotiates afresh.
    ///
    /// # Errors
    /// Returns an error on expiry, mismatched authorization or an invalid reply.
    pub async fn read(
        self,
        session: harw_types::SessionId,
        cancellation: &ConnectCancellation,
    ) -> Result<context::Reply, PortError> {
        self.0.require_live()?;
        let request = context::Request {
            session,
            runtime_epoch: self.0.coordinator_epoch(),
        };
        if !request.valid() || !self.0.has_feature(context::FEATURE) {
            return Err(PortError::NotFound);
        }
        let reply: context::Reply = self
            .0
            .call_channel(
                context::METHOD,
                &request,
                Duration::from_secs(15),
                cancellation,
            )
            .await?;
        if !reply.valid_for(&request) || &reply.target.node != self.0.authenticated_node() {
            return Err(PortError::Protocol("invalid context response".into()));
        }
        self.0.require_live()?;
        Ok(reply)
    }
}

impl Drop for SessionContextConnection {
    fn drop(&mut self) {
        self.0.retire();
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    read_connect_options(
        "Harwness endpoint diagnostics",
        FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

pub struct EndpointConnection {
    channel: AssistantPresentationConnection,
    visit: tokio::sync::Mutex<()>,
}

impl EndpointConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            channel,
            visit: tokio::sync::Mutex::new(()),
        }
    }

    /// Retire the channel and cancel outstanding reverse polling.
    pub fn close(&self) {
        self.channel.retire();
    }

    /// Issue one serialized exchange on this authenticated visit.
    ///
    /// # Errors
    /// A lost acknowledgement must be reconciled by status, never by
    /// automatically issuing another capture or opening a new visit.
    pub async fn exchange(
        &self,
        request: EndpointRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<EndpointResponse, PortError> {
        let _visit = self
            .visit
            .try_lock()
            .map_err(|_| PortError::Denied("endpoint visit in use".into()))?;
        self.channel.require_live()?;
        if !request.valid() || !self.channel.has_feature(FEATURE) {
            return Err(PortError::NotFound);
        }
        let response: EndpointResponse = self
            .channel
            .call_channel(METHOD, &request, Duration::from_secs(20), cancellation)
            .await?;
        if !response.valid_for(&request) {
            self.close();
            return Err(PortError::Protocol("invalid diagnostic response".into()));
        }
        self.channel.require_live()?;
        Ok(response)
    }
}
