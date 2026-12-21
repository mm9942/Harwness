//! Inbox state is shared by the same authorized owner across devices.
//! Ordinary delivery, history, reconnect and selection never acknowledge it.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantCapability, AssistantInboxRequest, presentation_initials};
use harw_session_remote::ConnectCancellation;
use harw_types::ItemId;

use super::AssistantPresentationClient;
use crate::{
    AssistantInboxReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Read scoped unread state, approved initials and an optional sanitized avatar.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs and missing conversation read grants.
    pub async fn inbox(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantInboxReply> {
        self.inbox_operation(selection, None, None).await
    }

    /// Explicitly acknowledge the exact latest visible item after user review.
    /// No implicit retry, automatic advance or update on history delivery.
    ///
    /// # Errors
    /// Refuses a replaced selection, grant, message or authenticated coordinator.
    pub async fn mark_conversation_read(
        &self,
        selection: &PersonalUiaSelection,
        prior: &AssistantInboxReply,
        latest: &ItemId,
    ) -> crate::Result<AssistantInboxReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        if prior.instance != view.instance
            || prior.definition != view.definition
            || prior.config_revision != view.config_revision
            || prior.initials != presentation_initials(&view.display_name)
        {
            return Err(SdkError::invalid("inbox", "stale inbox review"));
        }
        self.inbox_operation(selection, Some(prior.grant_revision), Some(latest.clone()))
            .await
    }

    async fn inbox_operation(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: Option<NonZeroU64>,
        through: Option<ItemId>,
    ) -> crate::Result<AssistantInboxReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        if !view
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
        {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        let request = AssistantInboxRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            through,
        };
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_inbox(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_inbox(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        let result = channel
            .inbox(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        if result.initials != presentation_initials(&view.display_name) {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantNameChanged,
            ));
        }
        Ok(result)
    }
}
