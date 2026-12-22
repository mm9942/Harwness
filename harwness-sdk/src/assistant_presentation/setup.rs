//! Read-only historical setup evidence for the selected, enrolled owner.

use std::time::Duration;

use harw_protocol::uia::AssistantSetupRequest;
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantSetupReply, AssistantSetupStepId, PersonalUiaSelection, RemoteCallErrorKind,
    RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Fetch only the approved setup handoff and any opt-in local observation.
    /// No credentials, receipt IDs, notebook text or remote service checks
    /// are part of this read. Discard the result when the selection changes.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn setup(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantSetupReply> {
        self.read_setup(selection, false, false, None).await
    }

    /// Include the operator-reviewed next step if negotiated and this
    /// enrollment holds it. A v1-only host receives the historical query.
    /// Its comparison key cannot approve or execute any local change.
    ///
    /// # Errors
    /// Refuses an unsupported setup carrier, stale epochs, changed grants
    /// and foreign selections.
    pub async fn setup_with_proposal(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantSetupReply> {
        self.read_setup(selection, true, false, None).await
    }

    /// Include the shared setup plan as well, if negotiated and approved for
    /// this enrollment. An older host answers without it. No row can approve
    /// or execute a step.
    ///
    /// # Errors
    /// Refuses an unsupported setup carrier, stale epochs, changed grants
    /// and foreign selections.
    pub async fn setup_with_steps(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantSetupReply> {
        self.read_setup(selection, true, true, None).await
    }

    /// Ask the host for a fresh local observation because of one step. It
    /// returns the whole reply and changes nothing. Use it once per tap.
    ///
    /// # Errors
    /// Refuses a step whose check needs the network or a credential, and a
    /// host without setup steps. It never falls back to an ordinary read.
    pub async fn recheck_setup_step(
        &self,
        selection: &PersonalUiaSelection,
        step: AssistantSetupStepId,
    ) -> crate::Result<AssistantSetupReply> {
        if !step.rechecks_locally() {
            return Err(SdkError::invalid("step", "not a local setup check"));
        }
        self.read_setup(selection, true, true, Some(step)).await
    }

    async fn read_setup(
        &self,
        selection: &PersonalUiaSelection,
        include_proposal: bool,
        include_steps: bool,
        recheck: Option<AssistantSetupStepId>,
    ) -> crate::Result<AssistantSetupReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantSetupRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            include_proposal,
            include_steps,
            recheck,
        };
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_setup(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_setup(&self.profile.0, &cancellation))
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
            .setup(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}
