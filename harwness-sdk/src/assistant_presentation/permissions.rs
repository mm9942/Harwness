//! Explicitly negotiated read of one device's permissions, independently
//! from the intentionally reduced discovery and presentation projections.

use std::time::Duration;

use harw_protocol::uia::AssistantPermissionsRequest;
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantPermissionsReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError,
    SdkError,
};

impl AssistantPresentationClient {
    /// Read the effective grants for the selected instance and current device.
    /// A returned capability is only for presentation. Each operation still
    /// negotiates its own feature and requires fresh, independent authorization.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn permissions(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantPermissionsReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantPermissionsRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
        };
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_permissions(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_permissions(&self.profile.0, &cancellation))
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
            .permissions(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
