//! Pause and resume use a dedicated Owner permission. Even an active
//! configuration grant cannot change the coordinator or lifecycle.

use std::time::Duration;

use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantLifecycleAction, AssistantLifecycleReply, AssistantLifecycleRequest,
    PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Read the authoritative state, including paused instances whose model
    /// route is offline. Discovery alone does not permit this operation.
    ///
    /// # Errors
    /// Requires a current selection, a supporting coordinator and an exact
    /// expiring Owner lifecycle grant.
    pub async fn lifecycle(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantLifecycleReply> {
        self.lifecycle_request(selected_request(selection)?).await
    }

    /// Apply a reviewed pause or resume once. Refresh the selection before
    /// further use. If the reply is lost, re-read the current state without
    /// retrying this change.
    ///
    /// # Errors
    /// Rejects substituted selections, no-ops, stale revisions and changed
    /// grants, coordinator, device or authority.
    pub async fn apply_lifecycle(
        &self,
        selection: &PersonalUiaSelection,
        reviewed: &AssistantLifecycleReply,
        action: AssistantLifecycleAction,
    ) -> crate::Result<AssistantLifecycleReply> {
        let expected = selected_request(selection)?;
        reviewed
            .validate_for(&expected)
            .map_err(|_| SdkError::invalid("assistant", "stale lifecycle review"))?;
        let request = reviewed
            .change_request(action)
            .map_err(|_| SdkError::invalid("assistant", "invalid lifecycle change"))?;
        self.lifecycle_request(request).await
    }

    async fn lifecycle_request(
        &self,
        request: AssistantLifecycleRequest,
    ) -> crate::Result<AssistantLifecycleReply> {
        self.validate_target(&request.instance)?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_lifecycle(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_lifecycle(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        channel
            .lifecycle(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}

fn selected_request(selection: &PersonalUiaSelection) -> crate::Result<AssistantLifecycleRequest> {
    let selected = selection
        .presentation()
        .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
    Ok(AssistantLifecycleRequest {
        instance: selected.instance.clone(),
        definition: selected.definition.clone(),
        config_revision: selected.config_revision,
        change: None,
    })
}
