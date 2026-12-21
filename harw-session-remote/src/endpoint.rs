//! Exact Client Onion visit. No session attachment, fallback, background
//! reconnect or captured text can be requested by this handle.
use std::time::Duration;

use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    endpoint::{EndpointRequest, EndpointResponse, FEATURE, METHOD},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions,
    assistant_presentation::read_connect_options,
};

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
