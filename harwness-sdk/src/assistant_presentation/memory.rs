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
    /// `Shared` actions manage memory that several assistants use. They need
    /// the `assistant.memory.spaces.v2` extension in addition. Start with
    /// `Spaces` to get the sharing revision, and send `Preview` before `Grant`,
    /// which must present its proof. Only the exact same request can reconcile
    /// a lost reply. It returns the receipt and never repeats the effect.
    ///
    /// `Profile` actions need the same extension. `Inspect` shows what the
    /// current conversation uses. `Select` pins it and takes the revision of
    /// the pin, not the one of the device's selection. It never adds a right.
    ///
    /// `Release` actions need `assistant.memory.release.v1` on top. They let one
    /// model of this device use one exact revision of one fact. Without the
    /// server's acknowledgement they are refused locally and never sent.
    ///
    /// Preview the selected destination using `PreviewRescan` before confirming
    /// it with `Rescan` and the returned proof. Use `RescanStatus` with that proof
    /// to check a confirmed scan. These actions require `assistant.memory.rescan.v1`
    /// and the current sharing revision. The scan stages candidates for review.
    ///
    /// `PreviewBroadRescan` requires the additional `assistant.memory.rescan.v2`
    /// acknowledgement and a separate owner decision. Explain the wider wording
    /// filter and show the destination before `BroadRescan`. At most four calls
    /// each use 24 original excerpts and 8 KiB of prompt text. A quick preview
    /// cannot authorize this mode. Check progress with `BroadRescanStatus` and
    /// use `CancelBroadRescan` to stop future pages. A completed publication
    /// wins a late cancellation. Already submitted text cannot be recalled.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    /// Without the server's acknowledgement of the extension, `Shared` and
    /// `Profile` are refused locally and never sent.
    pub async fn memory(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> crate::Result<AssistantMemoryReply> {
        self.memory_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
            .map(|(reply, _)| reply)
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the hosted memory request.
    /// The coordinator still enforces the current independent sharing grant.
    /// `Shared` and `Profile` actions follow the rules of [`Self::memory`].
    ///
    /// The returned flag says whether exactly this connection acknowledged
    /// `assistant.memory.spaces.v2`, which covers both of them. It is no right
    /// of this device and says nothing about a later visit.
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
    ) -> crate::Result<(AssistantMemoryReply, bool)> {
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
        // The single request consumes the connection and its acknowledgement.
        let shared = channel.shared_spaces();
        let reply = channel
            .memory(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        Ok((reply, shared))
    }
}
