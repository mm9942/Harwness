//! Optional review of owner-authorized preference proposals.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantLearningAction, AssistantLearningRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantLearningReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Obtain pending explicit changes, then approve or reject one exact
    /// proposal. A lost response must be reconciled with a new list.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn learning(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        action: AssistantLearningAction,
    ) -> crate::Result<AssistantLearningReply> {
        self.learning_if_current(selection, grant_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the learning request.
    /// The coordinator still checks the current field-specific review policy.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal learning validation and transport errors apply.
    pub async fn learning_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        action: AssistantLearningAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantLearningReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantLearningRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid learning request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_learning(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_learning(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        if !current() {
            return Err(SdkError::invalid("assistant", "learning review expired"));
        }
        channel
            .learning(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
