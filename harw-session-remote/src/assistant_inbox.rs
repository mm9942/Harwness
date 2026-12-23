//! One exact inbox query or explicit acknowledgement of a visible item.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::ASSISTANT_INBOX_FEATURE,
    methods::METHOD_ASSISTANT_INBOX,
    uia::MAX_ASSISTANT_INBOX_MESSAGE_BYTES,
    uia::{AssistantInboxReply, AssistantInboxRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant inbox",
        ASSISTANT_INBOX_FEATURE,
        MAX_ASSISTANT_INBOX_MESSAGE_BYTES,
    )
}

/// One authenticated inbox visit for a single selected Personal UIA.
pub struct AssistantInboxConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantInboxConnection {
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

    /// Read or acknowledge the exact inbox selected by the request.
    ///
    /// # Errors
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn inbox(
        &self,
        request: AssistantInboxRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantInboxReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("inbox visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("inbox visit already used".into()))?;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantInboxReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_INBOX,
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
