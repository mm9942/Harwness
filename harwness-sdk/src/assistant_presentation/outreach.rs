//! A foreground watch preference and safety controls for existing personal conversations.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantOutreachAction, AssistantOutreachRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantOutreachReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Start with Inspect and retain the returned sharing revision through
    /// Preview and explicit confirmation. An uncertain Apply requires fresh
    /// inspection. Never replay a change automatically.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn outreach(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantOutreachAction,
    ) -> crate::Result<AssistantOutreachReply> {
        self.outreach_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the outreach request.
    /// The coordinator also enforces a local, device-specific sharing grant.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal outreach validation and transport errors apply.
    pub async fn outreach_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantOutreachAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantOutreachReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantOutreachRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid outreach request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_outreach(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_outreach(&self.profile.0, &cancellation))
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
                AssistantOutreachAction::Apply { review_until, .. } if jiff::Timestamp::now() >= *review_until
            )
        {
            return Err(SdkError::invalid("assistant", "outreach review expired"));
        }
        let sent = std::time::Instant::now();
        let reply = channel
            .outreach(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        if jiff::Timestamp::now() >= reply.expires_at
            || !jiff::SignedDuration::try_from(sent.elapsed())
                .is_ok_and(|age| age < reply.expires_at.duration_since(reply.checked_at))
        {
            return Err(SdkError::invalid("assistant", "outreach reply expired"));
        }
        Ok(reply)
    }
}
