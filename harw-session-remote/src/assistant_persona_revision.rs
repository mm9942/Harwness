//! A single read of the effective Persona name and revision on a dedicated visit.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{ASSISTANT_PERSONA_REVISION_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_PERSONA_REVISION,
    uia::{AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant Persona revision",
        ASSISTANT_PERSONA_REVISION_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

/// One authenticated, read-only visit for a single selected Personal UIA.
pub struct AssistantPersonaRevisionConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantPersonaRevisionConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            epoch: channel.coordinator_epoch(),
            channel: Mutex::new(Some(channel)),
        }
    }

    /// The pinned coordinator's epoch at negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.epoch
    }

    /// Read the effective name and revision for the selected binding. Revision
    /// zero denotes the installed base. Consumers must reselect if the returned
    /// name differs from the name they presented to the user.
    ///
    /// # Errors
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn persona_revision(
        &self,
        request: AssistantPersonaRevisionRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPersonaRevisionReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("Persona revision visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("Persona revision visit already used".into()))?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantPersonaRevisionReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_PERSONA_REVISION,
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
