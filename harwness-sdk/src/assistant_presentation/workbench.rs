//! One visit to the selected owner's separately shared personal notebook.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantWorkbenchAction, AssistantWorkbenchRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantWorkbenchReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError,
    SdkError,
};

impl AssistantPresentationClient {
    /// Get the initial sharing revision on a read, then present the same
    /// value together with the reviewed note revision on an edit. Losing
    /// the reply does not authorize an automatic retry or a new note ID.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn workbench(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantWorkbenchAction,
    ) -> crate::Result<AssistantWorkbenchReply> {
        self.workbench_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the notebook request.
    /// The coordinator still enforces the current independent sharing grant.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal notebook validation and transport errors apply.
    pub async fn workbench_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantWorkbenchAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantWorkbenchReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantWorkbenchRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid notebook request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_workbench(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_workbench(&self.profile.0, &cancellation))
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
            return Err(SdkError::invalid("assistant", "notebook review expired"));
        }
        channel
            .workbench(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
