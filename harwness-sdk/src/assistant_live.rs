//! The live view of one personal conversation while its reply is written.

use harw_session_remote::{AssistantLiveConnection, ConnectCancellation};
use harw_types::ThreadId;

use crate::{AssistantPresentationSnapshot, RemoteCallErrorKind, SdkError};

pub use harw_protocol::uia::{
    AssistantLiveEnd, AssistantLiveEvent, AssistantLiveFrame, AssistantQueuedMessage,
    AssistantStopOutcome, AssistantWithdrawOutcome,
};
pub use harw_session_remote::{AssistantLiveCursor, AssistantLiveProgress, AssistantLiveQueue};

/// One separately negotiated live view of the selected conversation.
///
/// Its text is provisional. The committed messages replace it, and only the
/// committed history has authority. After a refused or revoked call drop all
/// provisional text.
///
/// To reconnect, open another view and pass the last cursor. When the answer is
/// [`AssistantLiveProgress::UseHistory`], read the committed history and then
/// call [`Self::next`] with `None`.
///
/// # Example
/// ```no_run
/// use harwness_sdk::{AssistantLiveCursor, AssistantLiveEvent, AssistantLiveProgress, LiveTurn};
///
/// // `position` outlives the view, so the next one continues there.
/// async fn follow(
///     live: &LiveTurn<'_>,
///     position: &mut Option<AssistantLiveCursor>,
///     mut show: impl FnMut(&[AssistantLiveEvent]),
/// ) -> harwness_sdk::Result<()> {
///     while let AssistantLiveProgress::Frames { events, cursor } =
///         live.next(position.as_ref()).await?
///     {
///         show(&events);
///         *position = Some(cursor);
///     }
///     // Read the committed history before following again.
///     *position = None;
///     Ok(())
/// }
/// ```
pub struct LiveTurn<'selection> {
    channel: AssistantLiveConnection,
    selection: &'selection AssistantPresentationSnapshot,
    thread: Option<ThreadId>,
    cancellation: ConnectCancellation,
}

impl<'selection> LiveTurn<'selection> {
    pub(crate) fn new(
        channel: AssistantLiveConnection,
        selection: &'selection AssistantPresentationSnapshot,
        thread: Option<ThreadId>,
        cancellation: ConnectCancellation,
    ) -> Self {
        Self {
            channel,
            selection,
            thread,
            cancellation,
        }
    }

    /// Wait for frames after the cursor, or read the start without one. An
    /// answer without events means nothing new.
    ///
    /// Keep this call running and use [`Self::stop`] beside it. Dropping it ends
    /// this view, and only another one can continue with the last cursor.
    ///
    /// # Errors
    /// Rejects a cursor of another conversation, a second call at the same time
    /// and refused or revoked reads.
    pub async fn next(
        &self,
        after: Option<&AssistantLiveCursor>,
    ) -> crate::Result<AssistantLiveProgress> {
        self.channel
            .next(
                &self.selection.instance,
                self.selection.config_revision,
                self.thread.as_ref(),
                after,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Whether a reply is running and which own messages still wait.
    ///
    /// # Errors
    /// Fails without the send right and whenever the queue is not known.
    pub async fn queue(&self) -> crate::Result<AssistantLiveQueue> {
        self.channel
            .queue(
                &self.selection.instance,
                self.selection.config_revision,
                self.thread.as_ref(),
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Stop the running reply to one own message, named by
    /// [`AssistantSubmitV2Intent::request_id`]. This never ends a detached job.
    /// After [`AssistantStopOutcome::Unknown`] read the committed history.
    ///
    /// # Errors
    /// Fails without the send right, for a changed selection or when the server
    /// refuses the stop.
    ///
    /// [`AssistantSubmitV2Intent::request_id`]: crate::AssistantSubmitV2Intent::request_id
    pub async fn stop(&self, request_id: &str) -> crate::Result<AssistantStopOutcome> {
        self.channel
            .stop(
                &self.selection.instance,
                self.selection.config_revision,
                self.thread.as_ref(),
                request_id,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Remove one own message that still waits. After
    /// [`AssistantWithdrawOutcome::Unknown`] read the committed history.
    ///
    /// # Errors
    /// Fails like [`Self::stop`].
    pub async fn withdraw(&self, request_id: &str) -> crate::Result<AssistantWithdrawOutcome> {
        self.channel
            .withdraw(
                &self.selection.instance,
                self.selection.config_revision,
                self.thread.as_ref(),
                request_id,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Whether this view may stop, withdraw and read the queue. A device
    /// without the send right can only watch.
    #[must_use]
    pub fn can_control(&self) -> bool {
        !self.cancellation.is_cancelled() && self.channel.can_control()
    }

    /// Cancel this exact view.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for LiveTurn<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}
