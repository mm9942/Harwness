//! An explicitly opened conversation for the selected personal Assistant.

use std::num::NonZeroU16;

use harw_session_remote::{AssistantConversationConnection, ConnectCancellation};

use crate::{
    AssistantHistoryCursor, AssistantHistoryPart, AssistantHistoryPartCursor,
    AssistantPresentationSnapshot, AssistantSubmitIntent, RemoteCallErrorKind, SdkError,
    assistant_submit_receipt::AssistantReceiptSelection,
};

pub use harw_session_remote::{
    AssistantConversationObservation, AssistantConversationPage,
    AssistantConversationPageWithParts, AssistantSubmissionError, AssistantSubmitOutcome,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};

/// One separately negotiated, verified Assistant conversation visit.
/// A selection change requires dropping the visit and opening another.
pub struct AssistantConversation<'selection> {
    channel: AssistantConversationConnection,
    selection: &'selection AssistantPresentationSnapshot,
    receipts: &'selection AssistantReceiptSelection,
    cancellation: ConnectCancellation,
}

impl<'selection> AssistantConversation<'selection> {
    pub(crate) fn new(
        channel: AssistantConversationConnection,
        selection: &'selection AssistantPresentationSnapshot,
        receipts: &'selection AssistantReceiptSelection,
        cancellation: ConnectCancellation,
    ) -> Self {
        Self {
            channel,
            selection,
            receipts,
            cancellation,
        }
    }

    /// Fetch history. Only a newest-page fetch can establish permission for
    /// one explicit call to `submit` on this visit.
    pub async fn page(
        &mut self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantConversationPage> {
        self.channel
            .history(
                &self.selection.instance,
                self.selection.config_revision,
                before,
                limit,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Read a page with optional per-message continuation cursors.
    /// Use the cursors before loading another page on this visit.
    /// A peer without fragment support returns only empty cursor slots.
    pub async fn page_with_parts(
        &mut self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantConversationPageWithParts> {
        self.observed_page(before, limit).await.map(|row| row.page)
    }

    /// The same bounded read with exact stored record times when negotiated.
    /// Keep a message's original record time when appending text fragments.
    ///
    /// # Errors
    /// Rejects stale selections, foreign cursors and refused or revoked reads.
    pub async fn observed_page(
        &mut self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantConversationObservation> {
        self.channel
            .history_with_observations(
                &self.selection.instance,
                self.selection.config_revision,
                before,
                limit,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Read one more bounded text segment from a message on this conversation.
    /// Use `page.history.continuations` or `part.next` from this visit.
    /// A part read never issues or renews permission to submit.
    ///
    /// # Errors
    /// Returns [`SdkError::RemoteCall`] if the cursor belongs to another visit,
    /// authorization has changed or the read cannot be completed.
    ///
    /// # Example
    /// ```no_run
    /// use harwness_sdk::{AssistantConversation, AssistantConversationPageWithParts, AssistantHistoryPart};
    ///
    /// async fn read_more(
    ///     chat: &AssistantConversation<'_>,
    ///     page: &AssistantConversationPageWithParts,
    ///     index: usize,
    /// ) -> harwness_sdk::Result<Option<AssistantHistoryPart>> {
    ///     match page.history.continuations.get(index) {
    ///         Some(Some(cursor)) => chat.history_part(cursor).await.map(Some),
    ///         _ => Ok(None),
    ///     }
    /// }
    /// ```
    pub async fn history_part(
        &self,
        cursor: &AssistantHistoryPartCursor,
    ) -> crate::Result<AssistantHistoryPart> {
        self.channel
            .history_part(
                &self.selection.instance,
                self.selection.config_revision,
                cursor,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Whether this live visit currently has its one-use newest-page proof.
    #[must_use]
    pub fn can_submit(&self) -> bool {
        !self.cancellation.is_cancelled() && self.channel.can_submit()
    }

    /// Prepare one message. Keep its receipt handle before dispatch if the
    /// caller needs to recover the result after a disconnected reply.
    pub fn prepare_submit(
        &self,
        text: &str,
    ) -> crate::Result<AssistantSubmitIntent, AssistantSubmissionError> {
        let intent = self.channel.prepare_submit(
            &self.selection.instance,
            self.selection.config_revision,
            text,
        )?;
        AssistantSubmitIntent::new(intent, self.receipts)
    }

    /// Obtain the lookup-only identity before attempting the send. Encrypt
    /// these bytes in platform-local storage before dispatch. Never transmit
    /// them to another client, include them in logs or treat them as consent.
    ///
    /// # Errors
    /// Fails for a retired visit or an intent prepared on a different proof.
    pub fn encode_submit_checkpoint(
        &self,
        intent: &AssistantSubmitIntent,
    ) -> crate::Result<Vec<u8>> {
        self.channel
            .encode_submit_checkpoint(
                &self.selection.instance,
                self.selection.config_revision,
                &intent.inner,
            )
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Attempt this exact prepared request once.
    pub async fn submit_prepared(
        &mut self,
        intent: AssistantSubmitIntent,
    ) -> crate::Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        self.channel
            .submit_prepared(intent.inner, &self.cancellation)
            .await
    }

    /// Attempt exactly one explicit send. A RefreshRequired outcome leaves
    /// submission disabled until the newest authorized history is read.
    pub async fn submit(
        &mut self,
        text: &str,
    ) -> crate::Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        self.channel
            .submit(
                &self.selection.instance,
                self.selection.config_revision,
                text,
                &self.cancellation,
            )
            .await
    }

    /// Cancel this exact conversation visit.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for AssistantConversation<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}
