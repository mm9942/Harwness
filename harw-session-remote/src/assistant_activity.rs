//! Read one scoped background job status on an exact Assistant visit.

use harw_protocol::{
    PortError,
    channel::{
        ASSISTANT_ACTIVITY_FEATURE, ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    },
    methods::{METHOD_ASSISTANT_JOB_STATUS, METHOD_ASSISTANT_WORK_DRIVER_STATUS},
    uia::{
        AssistantJobStatusReply, AssistantJobStatusRequest, AssistantWorkDriverStatusRequest,
        AssistantWorkDriverStatusReply,
    },
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub struct AssistantActivityConnection(AssistantPresentationConnection);

impl AssistantActivityConnection {
    pub(crate) fn new(connection: AssistantPresentationConnection) -> Self {
        Self(connection)
    }

    /// Authority epoch reported by the pinned coordinator on this carrier.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.0.coordinator_epoch()
    }

    pub async fn job_status(
        &self,
        request: AssistantJobStatusRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantJobStatusReply, PortError> {
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantJobStatusReply = self
            .0
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_JOB_STATUS,
                &request,
                cancellation,
            )
            .await?;
        reply
            .validate_for(&request)
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        Ok(reply)
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant activity status",
        ASSISTANT_ACTIVITY_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

/// A WorkDriver observation is negotiated separately. This handle cannot
/// submit messages or reinterpret a WorkDriver reference as an Intent Cycle.
pub struct AssistantWorkDriverConnection(AssistantPresentationConnection);

impl AssistantWorkDriverConnection {
    pub(crate) fn new(connection: AssistantPresentationConnection) -> Self {
        Self(connection)
    }

    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.0.coordinator_epoch()
    }

    /// Check the exact owner-issued admission and one-attempt revision.
    pub async fn work_driver_status(
        &self,
        request: AssistantWorkDriverStatusRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantWorkDriverStatusReply, PortError> {
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantWorkDriverStatusReply = self
            .0
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_WORK_DRIVER_STATUS,
                &request,
                cancellation,
            )
            .await?;
        reply
            .validate_for(&request)
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        Ok(reply)
    }
}

pub(crate) fn work_driver_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant WorkDriver status",
        ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}

#[cfg(all(test, unix))]
mod tests;
