//! One visit to the selected owner's separately released reminder and schedule controls.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantSchedulingAction, AssistantSchedulingRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantSchedulingReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError,
    SdkError,
};

impl AssistantPresentationClient {
    /// Start with Inspect and retain the returned sharing revision through
    /// Preview and explicit confirmation. An uncertain Apply requires fresh
    /// inspection. Never replay a change automatically.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn scheduling(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantSchedulingAction,
    ) -> crate::Result<AssistantSchedulingReply> {
        self.scheduling_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the scheduling request.
    /// The coordinator still enforces the current independent sharing grant.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal scheduling validation and transport errors apply.
    pub async fn scheduling_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantSchedulingAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantSchedulingReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantSchedulingRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid scheduling request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_scheduling(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_scheduling(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        if !current()
            || matches!(&request.action,
                AssistantSchedulingAction::Apply { review_until, .. } if jiff::Timestamp::now() >= *review_until
            )
        {
            return Err(SdkError::invalid("assistant", "scheduling review expired"));
        }
        channel
            .scheduling(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
