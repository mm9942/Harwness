//! One dedicated notebook query or revision-bound edit.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{ASSISTANT_WORKBENCH_FEATURE, MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_WORKBENCH,
    uia::{AssistantWorkbenchReply, AssistantWorkbenchRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant workbench",
        ASSISTANT_WORKBENCH_FEATURE,
        MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES,
    );
    options.requested_caps = Some(crate::assistant_conversation::SUBMIT_CAPS);
    options
}

/// One authenticated, single-request visit for a single selected Personal UIA.
pub struct AssistantWorkbenchConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantWorkbenchConnection {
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

    /// Run the reviewed notebook request for exactly the selected binding.
    ///
    /// # Errors
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn workbench(
        &self,
        request: AssistantWorkbenchRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantWorkbenchReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("workbench visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("workbench visit already used".into()))?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantWorkbenchReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_WORKBENCH,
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
