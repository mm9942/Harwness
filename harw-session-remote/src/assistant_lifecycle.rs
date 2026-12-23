//! Reuse the one-use settings carrier, negotiated only for pause and resume.

use harw_protocol::{
    PortError,
    channel::{ASSISTANT_LIFECYCLE_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_LIFECYCLE,
    uia::{AssistantLifecycleReply, AssistantLifecycleRequest},
};

use crate::{
    AssistantPresentationConnection, AssistantSettingsConnection, ConnectCancellation,
    ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant lifecycle",
        ASSISTANT_LIFECYCLE_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options.requested_caps = Some(crate::assistant_conversation::SUBMIT_CAPS);
    options
}

/// One independently negotiated read or compare-and-set. No settings,
/// history, ownership transfers or session methods are exposed here.
pub struct AssistantLifecycleConnection(AssistantSettingsConnection);

impl AssistantLifecycleConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self(AssistantSettingsConnection::new(channel))
    }

    /// The pinned coordinator's epoch at negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.0.coordinator_epoch()
    }

    /// Exchange exactly one request. Reconcile an unknown outcome with a
    /// separate read on a new authenticated visit.
    ///
    /// # Errors
    /// Rejects consumed visits, malformed requests and uncorrelated replies.
    pub async fn lifecycle(
        &self,
        request: AssistantLifecycleRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLifecycleReply, PortError> {
        let channel = self.0.take_channel()?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantLifecycleReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_LIFECYCLE,
                &request,
                cancellation,
            )
            .await?;
        reply
            .validate_for(&request)
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        channel.require_live()?;
        Ok(reply)
    }
}
