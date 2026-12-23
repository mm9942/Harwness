//! A read-only UIA history visit bound to the current SDK selection.

mod files;
mod visit;
pub use files::{
    AssistantFiles, AssistantRecordedFile, AssistantUpload, AssistantUploadFile,
    AssistantUploadStep,
};
pub use visit::AssistantHistoryVisit;

use std::num::NonZeroU16;

use harw_session_remote::{AssistantHistoryConnection, ConnectCancellation};

use crate::{AssistantPresentationSnapshot, RemoteCallErrorKind, SdkError};

pub use harw_protocol::uia::MAX_ASSISTANT_HISTORY_PAGE_MESSAGES;
pub use harw_session_remote::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryObservation,
    AssistantHistoryPage, AssistantHistoryPageWithParts, AssistantHistoryPart,
    AssistantHistoryPartCursor, AssistantHistoryRole,
};

/// One history connection and the presentation revision that selected it.
/// A selection change requires dropping the reader and opening a new visit.
pub struct AssistantHistoryReader<'selection> {
    channel: AssistantHistoryConnection,
    selection: &'selection AssistantPresentationSnapshot,
    cancellation: ConnectCancellation,
}

impl<'selection> AssistantHistoryReader<'selection> {
    pub(crate) fn new(
        channel: AssistantHistoryConnection,
        selection: &'selection AssistantPresentationSnapshot,
        cancellation: ConnectCancellation,
    ) -> Self {
        Self {
            channel,
            selection,
            cancellation,
        }
    }

    /// Fetch the newest page or an older page issued on this read visit.
    /// A disconnected visit's cursor cannot continue on a different carrier.
    pub async fn page(
        &self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryPage> {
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
        &self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryPageWithParts> {
        self.observed_page(before, limit).await.map(|row| row.page)
    }

    /// The same bounded read with exact stored record times when negotiated.
    /// Keep a message's original record time when appending text fragments.
    ///
    /// # Errors
    /// Rejects stale selections, foreign cursors and refused or revoked reads.
    pub async fn observed_page(
        &self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryObservation> {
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

    /// Fetch one more bounded text segment from this same history visit.
    /// Use the entry in `page.continuations` at the message's index,
    /// then `part.next` for each further read.
    /// Older coordinators may return a truncated message without a cursor.
    ///
    /// # Errors
    /// Returns [`SdkError::RemoteCall`] if the cursor belongs to another visit,
    /// authorization has changed or the read cannot be completed.
    ///
    /// A page cursor cannot be used to continue a message.
    /// ```compile_fail,E0308
    /// use harwness_sdk::{AssistantHistoryCursor, AssistantHistoryReader};
    /// async fn wrong(reader: &AssistantHistoryReader<'_>, page: &AssistantHistoryCursor) {
    ///     let _ = reader.history_part(page).await;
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

    /// Cancel this history visit and any in-flight read.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for AssistantHistoryReader<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}
