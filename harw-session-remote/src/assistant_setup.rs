//! One explicit read of approved local setup evidence.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{
        ASSISTANT_SETUP_FEATURE, ASSISTANT_SETUP_PROPOSAL_FEATURE, ASSISTANT_SETUP_STEPS_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    },
    methods::METHOD_ASSISTANT_SETUP,
    uia::{AssistantSetupReply, AssistantSetupRequest},
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant setup",
        ASSISTANT_SETUP_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options
        .features
        .push(ASSISTANT_SETUP_PROPOSAL_FEATURE.into());
    options.features.push(ASSISTANT_SETUP_STEPS_FEATURE.into());
    options
}

/// One authenticated, read-only visit for a single selected Personal UIA.
pub struct AssistantSetupConnection {
    epoch: u64,
    channel: Mutex<Option<AssistantPresentationConnection>>,
}

impl AssistantSetupConnection {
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

    /// Read a redacted historical setup handoff for exactly the selected binding.
    ///
    /// # Errors
    /// Refuses a recheck before any call if the host lacks the setup steps.
    /// A failed or cancelled attempt also consumes the visit. A different
    /// coordinator, instance, configuration or definition cannot be substituted.
    pub async fn setup(
        &self,
        mut request: AssistantSetupRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSetupReply, PortError> {
        // Own the visit before awaiting. Dropping this future also retires the
        // carrier and releases its managed lease, even if the handle survives.
        let channel = self
            .channel
            .lock()
            .map_err(|_| PortError::Transport("setup visit unavailable".into()))?
            .take()
            .ok_or_else(|| PortError::Denied("setup visit already used".into()))?;
        // Adapt before the only query. A refusal or a malformed response
        // never opens a second connection or triggers a historical retry.
        request.include_proposal &= channel.has_feature(ASSISTANT_SETUP_PROPOSAL_FEATURE);
        let steps = channel.has_feature(ASSISTANT_SETUP_STEPS_FEATURE);
        // A requested recheck never silently becomes an ordinary read.
        if request.recheck.is_some() && !steps {
            return Err(PortError::Denied("setup recheck unsupported".into()));
        }
        request.include_steps &= steps;
        request
            .validate()
            .map_err(|error| PortError::Protocol(error.to_string()))?;
        let reply: AssistantSetupReply = channel
            .call_assistant(
                &request.instance,
                METHOD_ASSISTANT_SETUP,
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
