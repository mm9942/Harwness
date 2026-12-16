//! A separately authorized read of one exact installed persona revision.

use std::sync::Arc;

use harw_protocol::uia::{
    AssistantCapability::ReadPersonaRevision, AssistantPersonaRevisionReply,
    AssistantPersonaRevisionRequest,
};

use super::super::{HostConnection, SessionHost, unavailable};
use super::{AssistantDeliveryGuard, AssistantDeliveryScope};
use crate::HostError;

impl SessionHost {
    /// A mounted presentation can opt in independently of conversation grants.
    #[must_use]
    pub fn persistent_uia_persona_revision_available(&self) -> bool {
        self.persistent_uia_history_available()
            && self
                .inner
                .persistent_uia
                .get()
                .and_then(|authority| authority.presentation.get())
                .is_some_and(|provider| provider.persona_revision_available())
    }
}

impl HostConnection {
    /// Read the selected definition under this device's own persona grant.
    /// Every poll of the private response must re-enter the returned guard.
    pub async fn read_persistent_uia_persona_revision(
        self: &Arc<Self>,
        request: AssistantPersonaRevisionRequest,
    ) -> Result<(AssistantPersonaRevisionReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let admission = self
            .admit_persistent_uia(
                request.instance.key.instance_id.clone(),
                ReadPersonaRevision,
            )
            .await?;
        if admission.instance != request.instance {
            return Err(HostError::NotFound);
        }
        let provider = self
            .persistent_uia_authority(ReadPersonaRevision)?
            .presentation
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant persona read busy".into()))?;
        self.read_status_with_authority(
            admission,
            request.config_revision,
            AssistantDeliveryScope::PersonaRevision,
            permit,
            move |bound, record| {
                if record.definition != request.definition {
                    return Err(HostError::NotFound);
                }
                let reply = provider
                    .read_persona_revision(&request, record, &bound.member)?
                    .ok_or(HostError::NotFound)?;
                reply
                    .validate_for(&request)
                    .map_err(|_| HostError::NotFound)?;
                Ok(reply)
            },
        )
        .await
    }
}
