//! A read-only UIA history visit bound to the current SDK selection.

use std::num::NonZeroU16;

use harw_session_remote::{AssistantHistoryConnection, ConnectCancellation};

use crate::{AssistantPresentationSnapshot, RemoteCallErrorKind, SdkError};

pub use harw_protocol::uia::MAX_ASSISTANT_HISTORY_PAGE_MESSAGES;
pub use harw_session_remote::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRole,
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
        Self { channel, selection, cancellation }
    }

    /// Fetch the newest page or an older page issued on this read visit.
    /// A disconnected visit's cursor cannot continue on a different carrier.
    pub async fn page(
        &self,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryPage> {
        self.channel.history(
            &self.selection.instance,
            self.selection.config_revision,
            before,
            limit,
            &self.cancellation,
        ).await.map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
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
