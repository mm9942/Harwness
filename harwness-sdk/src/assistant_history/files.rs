//! The files of one personal conversation on their own visit.

use harw_protocol::uia::{AssistantAttachmentCapabilityReply, AssistantAttachmentId};
use harw_session_remote::{AssistantAttachmentConnection, ConnectCancellation};
use harw_types::{ItemId, ThreadId};

use crate::{AssistantPresentationSnapshot, RemoteCallErrorKind, SdkError};

pub use harw_session_remote::{
    AssistantRecordedFile, AssistantUpload, AssistantUploadFile, AssistantUploadStep,
};

/// One separately negotiated file visit of the selected conversation.
///
/// Upload a file first and then name it in a message with
/// [`AssistantTurnOptions::attachments`]. An unused upload expires. To continue
/// an interrupted upload, open another visit and pass the same `held` value to
/// [`Self::upload`]. A refusal is an answer of the server and no error.
///
/// [`AssistantTurnOptions::attachments`]: crate::AssistantTurnOptions::attachments
pub struct AssistantFiles<'selection> {
    channel: AssistantAttachmentConnection,
    selection: &'selection AssistantPresentationSnapshot,
    cancellation: ConnectCancellation,
}

impl<'selection> AssistantFiles<'selection> {
    pub(crate) fn new(
        channel: AssistantAttachmentConnection,
        selection: &'selection AssistantPresentationSnapshot,
        cancellation: ConnectCancellation,
    ) -> Self {
        Self {
            channel,
            selection,
            cancellation,
        }
    }

    /// Whether this visit may upload files. A device without the send right
    /// can only read them.
    #[must_use]
    pub fn can_send(&self) -> bool {
        !self.cancellation.is_cancelled() && self.channel.can_send()
    }

    /// Whether this visit may read recorded files.
    #[must_use]
    pub fn can_read(&self) -> bool {
        !self.cancellation.is_cancelled() && self.channel.can_read()
    }

    /// Whether [`Self::capability`] can be asked.
    #[must_use]
    pub fn can_ask(&self) -> bool {
        !self.cancellation.is_cancelled() && self.channel.can_ask()
    }

    /// Announce one file without sending its content yet.
    ///
    /// # Errors
    /// Fails without the send right, for a changed selection or a lost answer.
    pub async fn begin(&self, file: AssistantUploadFile<'_>) -> crate::Result<AssistantUploadStep> {
        self.channel
            .begin(
                &self.selection.instance,
                self.selection.config_revision,
                file,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Send the next part of the complete local `file`.
    ///
    /// # Errors
    /// Fails like [`Self::begin`]. Ask for the status on a new visit then.
    pub async fn advance(
        &self,
        upload: &mut AssistantUpload,
        file: &[u8],
    ) -> crate::Result<AssistantUploadStep> {
        self.channel
            .advance(&self.selection.instance, upload, file, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Learn what the server has accepted, for example after a reconnect.
    ///
    /// # Errors
    /// Fails like [`Self::begin`].
    pub async fn status(&self, upload: &mut AssistantUpload) -> crate::Result<AssistantUploadStep> {
        self.channel
            .status(&self.selection.instance, upload, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Let the server check the complete file. Repeating this is harmless.
    ///
    /// # Errors
    /// Fails like [`Self::begin`].
    pub async fn finish(&self, upload: &mut AssistantUpload) -> crate::Result<AssistantUploadStep> {
        self.channel
            .finish(&self.selection.instance, upload, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Cancel an upload, or remove a finished file no message used.
    ///
    /// # Errors
    /// Fails like [`Self::begin`].
    pub async fn discard(
        &self,
        upload: AssistantAttachmentId,
    ) -> crate::Result<AssistantUploadStep> {
        self.channel
            .discard(
                &self.selection.instance,
                self.selection.config_revision,
                upload,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Upload one whole file. `held` keeps the begun upload across an error,
    /// `progress` receives the bytes that the server has confirmed.
    ///
    /// # Errors
    /// Fails like [`Self::begin`]. Continue with `held` on a new visit.
    pub async fn upload(
        &self,
        file: AssistantUploadFile<'_>,
        held: &mut Option<AssistantUpload>,
        progress: &mut (dyn FnMut(u64) + Send),
    ) -> crate::Result<AssistantUploadStep> {
        self.channel
            .upload(
                &self.selection.instance,
                self.selection.config_revision,
                file,
                held,
                progress,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Read one file of a recorded message completely. The index also reaches
    /// files that a history page only counts.
    ///
    /// # Errors
    /// Fails for an unknown message or index and for a changed file. A removed
    /// file is [`AssistantRecordedFile::Missing`].
    pub async fn read(
        &self,
        thread: Option<&ThreadId>,
        item_id: &ItemId,
        index: u16,
    ) -> crate::Result<AssistantRecordedFile> {
        self.channel
            .read(
                &self.selection.instance,
                self.selection.config_revision,
                thread,
                item_id,
                index,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// What the currently selected model accepts. Unknown is no refusal.
    ///
    /// # Errors
    /// Fails if the server does not answer this question.
    pub async fn capability(&self) -> crate::Result<AssistantAttachmentCapabilityReply> {
        self.channel
            .capability(
                &self.selection.instance,
                self.selection.config_revision,
                &self.cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Cancel this exact visit.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for AssistantFiles<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}
