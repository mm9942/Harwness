//! Pause and resume use a dedicated Owner permission. Even an active
//! configuration grant cannot change the coordinator or lifecycle. The same
//! permission covers pausing only the intake of new work.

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
    /// `work_paused` and `work_revision` are `None` when the host did not
    /// report them, because it is older or cannot read that state. This does
    /// not mean that new work is not paused.
    ///
    /// # Errors
    /// Requires a current selection, a supporting coordinator and an exact
    /// expiring Owner lifecycle grant.
    pub async fn lifecycle(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantLifecycleReply> {
        let mut request = selected_request(selection, true)?;
        match self.lifecycle_request(request.clone()).await {
            // An older host refuses the unknown field, and an unreadable work
            // state fails the whole reply. This is a read, so ask once more
            // without the work state.
            Err(SdkError::RemoteCall(
                RemoteCallErrorKind::Protocol | RemoteCallErrorKind::Transport,
            )) => {
                request.include_work = false;
                self.lifecycle_request(request).await
            }
            result => result,
        }
    }

    /// Apply a reviewed pause or resume once. Refresh the selection before
    /// further use. If the reply is lost, re-read the current state without
    /// retrying this change.
    ///
    /// The action may also pause or resume only new work, if the review
    /// reports that state. This leaves the configuration revision unchanged.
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
        let expected = selected_request(selection, reviewed.work_paused.is_some())?;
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

fn selected_request(
    selection: &PersonalUiaSelection,
    include_work: bool,
) -> crate::Result<AssistantLifecycleRequest> {
    let selected = selection
        .presentation()
        .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
    Ok(AssistantLifecycleRequest {
        instance: selected.instance.clone(),
        definition: selected.definition.clone(),
        config_revision: selected.config_revision,
        change: None,
        include_work,
    })
}
