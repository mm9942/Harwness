//! Status-only recovery after the client process has exited.

use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantCapability, AssistantSubmitStatus, PersonalUiaSelection, RemoteCallErrorKind, SdkError,
};

impl AssistantPresentationClient {
    /// Read one previously prepared request after explicit reselection.
    /// Supply only an authenticated, decrypted platform-local checkpoint
    /// created by [`crate::AssistantConversation::encode_submit_checkpoint`].
    /// The original device, route, instance, coordinator and configuration
    /// must still match. An advanced epoch uses historical lookup exclusively.
    /// This operation cannot send, start work or export an owner reference.
    ///
    /// # Errors
    /// Refuses unselected, changed or revoked targets, unsupported peers and
    /// malformed or foreign checkpoints. Unknown remains inconclusive.
    pub async fn read_submit_checkpoint(
        &self,
        selection: &PersonalUiaSelection,
        checkpoint: &[u8],
    ) -> crate::Result<AssistantSubmitStatus> {
        let denied = || SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied);
        let remote = |error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error));
        let previous = selection.presentation().ok_or_else(denied)?;
        if checkpoint.is_empty()
            || checkpoint.len()
                > harw_session_remote::AssistantReceiptRecoveryScope::MAX_CHECKPOINT_BYTES
        {
            return Err(denied());
        }
        let receipt = {
            let cancellation = ConnectCancellation::new();
            let _stop = cancellation.clone().drop_guard();
            let channel = self.connect(&previous.instance, &cancellation).await?;
            if channel.coordinator_epoch() != previous.instance.coordinator.epoch.get() {
                return Err(denied());
            }
            let fresh = channel
                .presentation(&previous.instance, &cancellation)
                .await
                .map_err(remote)?;
            if fresh.instance != previous.instance
                || fresh.definition != previous.definition
                || fresh.config_revision != previous.config_revision
                || !fresh
                    .capabilities
                    .contains(&AssistantCapability::ReadConversation)
            {
                return Err(denied());
            }
            let scope = channel.receipt_recovery_scope().map_err(remote)?;
            let handle = scope
                .restore(&fresh.instance, fresh.config_revision, checkpoint)
                .or_else(|_| {
                    scope.restore_after_reselection(
                        &fresh.instance,
                        fresh.config_revision,
                        checkpoint,
                    )
                })
                .map_err(remote)?;
            selection
                .receipt_selection()
                .track(handle)
                .map_err(|_| denied())?
        };
        self.lookup_submit_receipt(selection, &receipt).await
    }
}
