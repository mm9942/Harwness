//! A single human review per connection. Each topic has a separate typed API,
//! an exclusive mandatory feature, and a response bound to the exact request.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{AssistantReview, MAX_ASSISTANT_REVIEW_MESSAGE_BYTES},
    uia::{
        AssistantLearningReply, AssistantLearningRequest, AssistantMemoryReply,
        AssistantMemoryRequest, AssistantOutreachReply, AssistantOutreachRequest,
        AssistantPlanningReply, AssistantPlanningRequest, AssistantSchedulingReply,
        AssistantSchedulingRequest,
    },
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

macro_rules! review_connection {
    ($name:ident, $kind:ident, $op:ident, $request:ty, $reply:ty) => {
        /// An authenticated visit for one explicitly reviewed personal operation.
        pub struct $name {
            epoch: u64,
            channel: Mutex<Option<AssistantPresentationConnection>>,
        }

        impl $name {
            pub(crate) fn connect_options() -> ConnectOptions {
                let mut options = assistant_presentation::read_connect_options(
                    concat!("Harwness Assistant ", stringify!($op)),
                    AssistantReview::$kind.feature(),
                    MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
                );
                options.requested_caps = Some(crate::assistant_conversation::SUBMIT_CAPS);
                options
            }

            pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
                Self {
                    epoch: channel.coordinator_epoch(),
                    channel: Mutex::new(Some(channel)),
                }
            }

            /// Coordinator epoch verified by this pinned connection.
            #[must_use]
            pub fn coordinator_epoch(&self) -> u64 {
                self.epoch
            }

            /// Send the exact reviewed request once, even on a lost response.
            ///
            /// # Errors
            /// Refuses reused, cancelled or stale visits and mismatched responses.
            pub async fn $op(
                &self,
                request: $request,
                cancellation: &ConnectCancellation,
            ) -> Result<$reply, PortError> {
                let channel = self
                    .channel
                    .lock()
                    .map_err(|_| PortError::Transport("review visit unavailable".into()))?
                    .take()
                    .ok_or_else(|| PortError::Denied("review visit already used".into()))?;
                request
                    .validate()
                    .map_err(|error| PortError::Protocol(error.to_string()))?;
                let reply: $reply = channel
                    .call_assistant(
                        &request.instance,
                        AssistantReview::$kind.method(),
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
    };
}

review_connection!(
    AssistantLearningConnection,
    Learning,
    learning,
    AssistantLearningRequest,
    AssistantLearningReply
);
review_connection!(
    AssistantMemoryConnection,
    Memory,
    memory,
    AssistantMemoryRequest,
    AssistantMemoryReply
);
review_connection!(
    AssistantPlanningConnection,
    Planning,
    planning,
    AssistantPlanningRequest,
    AssistantPlanningReply
);
review_connection!(
    AssistantOutreachConnection,
    Outreach,
    outreach,
    AssistantOutreachRequest,
    AssistantOutreachReply
);
review_connection!(
    AssistantSchedulingConnection,
    Scheduling,
    scheduling,
    AssistantSchedulingRequest,
    AssistantSchedulingReply
);
