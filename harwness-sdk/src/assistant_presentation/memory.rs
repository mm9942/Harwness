//! A single device-authorized visit to selected hosted memory spaces.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantMemoryAction, AssistantMemoryRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantMemoryReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Get the initial sharing revision on a read, then present the same
    /// value together with the reviewed record revision on an edit. Losing
    /// the reply does not authorize an automatic retry or a different fact name.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn memory(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> crate::Result<AssistantMemoryReply> {
        self.memory_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the hosted memory request.
    /// The coordinator still enforces the current independent sharing grant.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal hosted memory validation and transport errors apply.
    pub async fn memory_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantMemoryReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantMemoryRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid hosted memory request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_memory(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_memory(&self.profile.0, &cancellation))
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
            return Err(SdkError::invalid(
                "assistant",
                "hosted memory review expired",
            ));
        }
        channel
            .memory(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
