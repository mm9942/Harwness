//! One configuration read or CAS on a dedicated, authenticated visit.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{ASSISTANT_SETTINGS_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_SETTINGS,
    uia::{AssistantSettingsReply, AssistantSettingsRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant settings",
        ASSISTANT_SETTINGS_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options.requested_caps = Some(crate::assistant_conversation::SUBMIT_CAPS);
    options
}

/// One authenticated visit for a single selected Personal UIA.
pub struct AssistantSettingsConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantSettingsConnection {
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

    pub(crate) fn take_channel(&self) -> Result<AssistantPresentationConnection, PortError> {
        self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("settings visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("settings visit already used".into()))
    }

    /// Read the approved model menu or apply a reviewed choice. A lost
    /// mutation acknowledgement must be reconciled by reselection and a read.
    ///
    /// # Errors
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn settings(
        &self,
        request: AssistantSettingsRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSettingsReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self.take_channel()?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantSettingsReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_SETTINGS,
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
