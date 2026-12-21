//! One independent read of current grants without changing the presentation.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{ASSISTANT_PERMISSIONS_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_PERMISSIONS,
    uia::{AssistantPermissionsReply, AssistantPermissionsRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant permissions",
        ASSISTANT_PERMISSIONS_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

/// One authenticated, read-only visit for a single selected Personal UIA.
pub struct AssistantPermissionsConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantPermissionsConnection {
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

    /// Read effective device permissions for exactly the selected binding.
    ///
    /// # Errors
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn permissions(
        &self,
        request: AssistantPermissionsRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPermissionsReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("permissions visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("permissions visit already used".into()))?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantPermissionsReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_PERMISSIONS,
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
