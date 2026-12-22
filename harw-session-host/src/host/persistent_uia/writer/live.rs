//! Late binding of an explicitly queued message to the head its turn starts on.

use harw_protocol::uia::AssistantCapability;
use harw_session_store::SessionStoreError;

use super::super::{HostConnection, unavailable};
use super::{
    AssistantSubmitHorizon, WriterMount,
    history::{self, HistoryHorizon, MAX_TRANSCRIPT_BYTES},
};
use crate::HostError;

impl HostConnection {
    /// Move the proof of an explicitly queued message to the head its turn
    /// starts on. The original history stays a verified prefix, and the
    /// original grant revision, binding and restriction stay in force. Never
    /// call this for a message that was sent for the current head.
    ///
    /// # Errors
    /// Refuses a changed grant, configuration or transcript prefix.
    pub async fn advance_persistent_uia_submit_horizon(
        &self,
        horizon: &AssistantSubmitHorizon,
    ) -> Result<AssistantSubmitHorizon, HostError> {
        if horizon.history_only {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(&horizon.admission).await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(horizon.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let proof = horizon.clone();
        let permit = history::reader_permit()?;
        let current = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            proof.current_head(&mount)
        })
        .await
        .map_err(|_| HostError::Storage("personal UIA horizon lookup stopped".into()))??;
        self.revalidate_persistent_uia(&horizon.admission).await?;
        Ok(AssistantSubmitHorizon {
            horizon: current,
            ..horizon.clone()
        })
    }
}

impl AssistantSubmitHorizon {
    fn current_head(&self, mount: &WriterMount) -> Result<HistoryHorizon, HostError> {
        if self.restriction.as_ref().is_some_and(|check| !check()) {
            return Err(HostError::Revoked);
        }
        mount.confirm_directory()?;
        let binding = mount.catalog.read_for_coordinator(self.instance())?;
        if binding.as_ref() != Some(&self.binding) {
            return Err(HostError::Revoked);
        }
        let session = &self.binding.canonical_session;
        let snapshot = match mount
            .transcripts
            .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
        {
            Ok(snapshot) => Some(snapshot),
            Err(SessionStoreError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let current =
            history::scan_horizon(session, snapshot.into_iter().flatten(), None, |_| Ok(()))?;
        // The proof has to be a prefix of exactly this head.
        let mut snapshot = mount.horizon(session, current.head, MAX_TRANSCRIPT_BYTES)?;
        history::verify_horizon(session, &mut snapshot, self.horizon)?;
        Ok(current)
    }
}
