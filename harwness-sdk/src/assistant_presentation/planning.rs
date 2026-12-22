//! One visit to the selected owner's separately released Goal and Plan revisions.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{AssistantPlanningAction, AssistantPlanningRequest};
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantPlanningReply, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Start with Inspect and retain the returned sharing revision through
    /// Preview and explicit confirmation. An uncertain Apply requires fresh
    /// inspection. Never replay a change automatically.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn planning(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantPlanningAction,
    ) -> crate::Result<AssistantPlanningReply> {
        self.planning_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the planning request.
    /// The coordinator still enforces the current independent sharing grant.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal planning validation and transport errors apply.
    pub async fn planning_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantPlanningAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantPlanningReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantPlanningRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid planning request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_planning(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_planning(&self.profile.0, &cancellation))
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
                AssistantPlanningAction::Apply { review_until, .. } if jiff::Timestamp::now() >= *review_until
            )
        {
            return Err(SdkError::invalid("assistant", "planning review expired"));
        }
        channel
            .planning(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
