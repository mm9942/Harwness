//! A single owner-reviewed occurrence on one authenticated Assistant carrier.

use std::{
    num::NonZeroU64,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_protocol::{
    ClientCaps, PortError,
    channel::{ASSISTANT_CYCLE_START_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES},
    methods::{METHOD_ASSISTANT_CYCLE_PREVIEW, METHOD_ASSISTANT_CYCLE_START},
    uia::{AssistantCyclePreview, AssistantCycleStartReply, AssistantInstanceRef},
};

use crate::{
    AssistantPresentationConnection, AssistantSubmitReceiptHandle, ConnectCancellation,
    ConnectOptions, assistant_presentation,
};

pub(crate) const START_CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant cycle start",
        ASSISTANT_CYCLE_START_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options.requested_caps = Some(START_CAPS);
    options
}

/// One dedicated Assistant connection. Only one preview can be requested,
/// and only an explicit confirmation of that exact preview can start work.
/// Dropping the connection discards its challenge without sending a start.
pub struct AssistantCycleStartConnection {
    channel: AssistantPresentationConnection,
    attempted: AtomicBool,
    pending: OnceLock<(AssistantCyclePreview, AssistantSubmitReceiptHandle)>,
}

impl AssistantCycleStartConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            channel,
            attempted: AtomicBool::new(false),
            pending: OnceLock::new(),
        }
    }

    /// The epoch of this pinned coordinator at negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.channel.coordinator_epoch()
    }

    /// Request a preview for a completed submission on the same enrollment.
    /// No text, local paths or grants travel with the source reference.
    ///
    /// # Errors
    /// Refuses a second request, a mismatched or lookup-only receipt, a
    /// changed carrier and an offer for a different source or activity scope.
    pub async fn preview(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        receipt: &AssistantSubmitReceiptHandle,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantCyclePreview, PortError> {
        if self.attempted.swap(true, Ordering::AcqRel) {
            return Err(unavailable());
        }
        self.channel.require_target(expected)?;
        let source = receipt.owner_work_reference_for(Some(self.channel.receipt_source()))?;
        if source.instance != *expected || source.config_revision != config_revision {
            return Err(unavailable());
        }
        let preview: AssistantCyclePreview = tokio::select! {
            biased;
            () = receipt.retired() => return Err(PortError::Revoked),
            result = self.channel.call_assistant(
                expected, METHOD_ASSISTANT_CYCLE_PREVIEW, &source, cancellation,
            ) => result?,
        };
        preview
            .offer
            .validate_for(&source)
            .map_err(|_| invalid_reply())?;
        self.channel.require_live()?;
        if !receipt.has_owner_work_reference() {
            return Err(PortError::Revoked);
        }
        self.pending
            .set((preview.clone(), receipt.clone()))
            .map_err(|_| unavailable())?;
        Ok(preview)
    }

    /// Confirm only after the owner has reviewed the exact offer. Retain
    /// `preview.offer.activity` before calling to support a separate status
    /// lookup. This consumes the visit even if the operation is cancelled.
    ///
    /// # Errors
    /// Rejects substituted previews and retired receipts. A missing or
    /// invalid reply leaves admission uncertain. Never repeat the mutation
    /// to recover its result.
    pub async fn confirm(
        self,
        preview: &AssistantCyclePreview,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantCycleStartReply, PortError> {
        let (original, receipt) = self.pending.get().ok_or_else(unavailable)?;
        if preview != original {
            return Err(unavailable());
        }
        let source = receipt.owner_work_reference_for(Some(self.channel.receipt_source()))?;
        if source != original.offer.source {
            return Err(unavailable());
        }
        let reply: AssistantCycleStartReply = tokio::select! {
            biased;
            () = receipt.retired() => return Err(PortError::Revoked),
            result = self.channel.call_assistant(
                &source.instance, METHOD_ASSISTANT_CYCLE_START, original, cancellation,
            ) => result?,
        };
        reply.validate_for(original).map_err(|_| invalid_reply())?;
        self.channel.require_live()?;
        if !receipt.has_owner_work_reference() {
            return Err(PortError::Revoked);
        }
        Ok(reply)
    }
}

fn unavailable() -> PortError {
    PortError::Denied("Assistant cycle preview unavailable".into())
}

fn invalid_reply() -> PortError {
    PortError::Protocol("invalid Assistant cycle reply".into())
}

#[cfg(test)]
mod tests;
