//! Device-granted model settings. Browser and native callers may only
//! choose an exact previously approved row on an authenticated visit.

use std::time::Duration;

use harw_protocol::uia::AssistantSettingsRequest;
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantModelChoice, AssistantSettingsReply, PersonalUiaSelection, RemoteCallErrorKind,
    RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Read the effective setting and the owner's approved choices.
    ///
    /// # Errors
    /// Requires a current selection, a supporting coordinator and an exact
    /// device configuration grant. Discovery alone grants no settings access.
    pub async fn settings(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantSettingsReply> {
        self.settings_request(selected_request(selection)?).await
    }

    /// Apply one reviewed change at the same configuration and grant revisions.
    /// On success refresh the presentation before sending another message.
    /// After an ambiguous reply reconcile with a fresh read, never by resending.
    ///
    /// # Errors
    /// Rejects stale or substituted selections, no-ops, arbitrary destinations
    /// and unapproved choices before making a connection.
    pub async fn apply_settings(
        &self,
        selection: &PersonalUiaSelection,
        reviewed: &AssistantSettingsReply,
        choice: &AssistantModelChoice,
    ) -> crate::Result<AssistantSettingsReply> {
        let expected = selected_request(selection)?;
        reviewed
            .validate_for(&expected)
            .map_err(|_| SdkError::invalid("assistant", "stale settings review"))?;
        let request = reviewed
            .change_request(choice)
            .map_err(|_| SdkError::invalid("assistant", "unavailable settings choice"))?;
        let reply = self.settings_request(request).await?;
        if reply.choices != reviewed.choices {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        }
        Ok(reply)
    }

    async fn settings_request(
        &self,
        request: AssistantSettingsRequest,
    ) -> crate::Result<AssistantSettingsReply> {
        self.validate_target(&request.instance)?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_settings(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_settings(&self.profile.0, &cancellation))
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
            .settings(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}

fn selected_request(selection: &PersonalUiaSelection) -> crate::Result<AssistantSettingsRequest> {
    let selected = selection
        .presentation()
        .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
    Ok(AssistantSettingsRequest {
        instance: selected.instance.clone(),
        definition: selected.definition.clone(),
        config_revision: selected.config_revision,
        change: None,
    })
}
