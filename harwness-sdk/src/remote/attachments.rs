//! File and image attachments of a remote session.
//!
//! The upload is staged: the host says how much of a file it holds, and after
//! a planned connection change it continues there. The prompt goes out once,
//! after the last file. What a transcript refers to can be read back and is
//! checked against that reference.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use harw_protocol::items::{ContentPart, UserMessageItem};
use harw_protocol::session_wire::{
    HelloAck, MAX_MEDIA_GET_BYTES, MAX_SUBMIT_FILES, MediaGetParams, SessionFileRef, SessionFrame,
    SubmitImage,
};
use harw_protocol::{MediaRef, PortError, TurnEvent, TurnItem};
use harw_session_client::{
    AttachmentError, AttachmentGrants, AttachmentKind, FileDownload, FileUpload, LocalAttachment,
    UploadFailure, UploadStep, perform, submit_attachments, verify_media,
};
use harw_types::ItemId;

use super::{RemoteSession, session_error};
use crate::event::SdkEvent;
use crate::remote_error::call_error;
use crate::session::TurnReport;
use crate::{RemoteCallErrorKind, RemoteSessionRef, Result, SdkError};

/// References kept for [`RemoteSession::attachments`]; the oldest go first.
const MAX_REFERENCES: usize = 256;

/// What the host allows this connection to do with attachments.
#[derive(Clone, Copy, Default)]
pub(super) struct AttachmentRights {
    /// Submitted with a prompt.
    pub(super) send: AttachmentGrants,
    /// Read back from the transcript.
    pub(super) read: AttachmentGrants,
}

impl AttachmentRights {
    pub(super) fn negotiated(requested: bool, ack: &HelloAck) -> Self {
        let when = |granted: bool| {
            if requested && ack.granted.observe && granted {
                AttachmentGrants::from_features(&ack.features)
            } else {
                AttachmentGrants::default()
            }
        };
        Self {
            send: when(ack.granted.steer),
            read: when(true),
        }
    }
}

enum Content {
    File(File),
    Bytes(Vec<u8>),
}

/// A file or image to send with a prompt. Its content decides which of the two
/// it is: PNG, JPEG, GIF and WebP go out as images, everything else as a file.
pub struct OutgoingAttachment {
    name: String,
    size_bytes: u64,
    content: Content,
}

impl std::fmt::Debug for OutgoingAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutgoingAttachment")
            .field("name", &self.name)
            .field("size_bytes", &self.size_bytes)
            .finish_non_exhaustive()
    }
}

impl OutgoingAttachment {
    /// Opens a regular file. Only its last path component is sent, as the name.
    /// The content is read when the prompt is sent.
    ///
    /// The caller chooses the file: apart from the refusal of a symbolic link
    /// as last component there is no path rule here.
    ///
    /// # Errors
    /// [`SdkError::InvalidInput`] for anything but a readable regular file with
    /// a UTF-8 name.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| refused("the path has no usable file name"))?;
        // Looked at before opening: opening a pipe would block.
        let named = std::fs::symlink_metadata(path).map_err(unreadable)?;
        if !named.is_file() {
            return Err(refused("not a regular file"));
        }
        let file = File::open(path).map_err(unreadable)?;
        let opened = file.metadata().map_err(unreadable)?;
        if !opened.is_file() || !same_file(&named, &opened) {
            return Err(refused("the file was replaced while it was opened"));
        }
        Ok(Self {
            name: name.to_owned(),
            size_bytes: opened.len(),
            content: Content::File(file),
        })
    }

    /// An attachment from memory.
    #[must_use]
    pub fn from_bytes(name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        Self {
            name: name.into(),
            size_bytes: bytes.len() as u64,
            content: Content::Bytes(bytes),
        }
    }

    /// Blocking: hashes the whole content.
    fn read(self) -> std::result::Result<LocalAttachment, AttachmentError> {
        let local = match self.content {
            Content::File(file) => LocalAttachment::read(file, &self.name),
            Content::Bytes(bytes) => LocalAttachment::read(io::Cursor::new(bytes), &self.name),
        }?;
        if local.size_bytes() == self.size_bytes {
            Ok(local)
        } else {
            Err(AttachmentError::SourceChanged)
        }
    }
}

#[cfg(unix)]
fn same_file(named: &std::fs::Metadata, opened: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (named.dev(), named.ino()) == (opened.dev(), opened.ino())
}

#[cfg(not(unix))]
fn same_file(named: &std::fs::Metadata, opened: &std::fs::Metadata) -> bool {
    named.len() == opened.len() && named.modified().ok() == opened.modified().ok()
}

fn refused(reason: impl Into<String>) -> SdkError {
    SdkError::invalid("attachment", reason)
}

/// The kind only: the path belongs to the caller.
fn unreadable(error: io::Error) -> SdkError {
    refused(format!("cannot be read: {}", error.kind()))
}

fn denied() -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied)
}

fn attachment_error(error: AttachmentError) -> SdkError {
    match error {
        AttachmentError::InvalidTransfer | AttachmentError::DigestMismatch => {
            SdkError::RemoteCall(RemoteCallErrorKind::Protocol)
        }
        error => refused(error.to_string()),
    }
}

#[derive(Clone)]
enum Origin {
    File {
        item: ItemId,
        index: u32,
        file: SessionFileRef,
    },
    Image {
        item: ItemId,
        media: MediaRef,
    },
}

impl Origin {
    fn item(&self) -> &ItemId {
        match self {
            Self::File { item, .. } | Self::Image { item, .. } => item,
        }
    }
}

/// A file or image that a message of the transcript refers to. It names
/// content; [`RemoteSession::read_attachment`] fetches it.
#[derive(Clone)]
pub struct RemoteAttachment {
    session: RemoteSessionRef,
    origin: Origin,
}

impl std::fmt::Debug for RemoteAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteAttachment")
            .field("name", &self.name())
            .field("mime", &self.mime())
            .field("size_bytes", &self.size_bytes())
            .finish_non_exhaustive()
    }
}

impl RemoteAttachment {
    /// The file name as its sender wrote it; images carry none. Untrusted: it
    /// is no path and must be checked before it is shown or used as one.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match &self.origin {
            Origin::File { file, .. } => Some(&file.name),
            Origin::Image { .. } => None,
        }
    }

    /// The media type; for files as claimed by the sender.
    #[must_use]
    pub fn mime(&self) -> &str {
        match &self.origin {
            Origin::File { file, .. } => &file.mime,
            Origin::Image { media, .. } => media.mime(),
        }
    }

    /// The size in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        match &self.origin {
            Origin::File { file, .. } => file.size_bytes,
            Origin::Image { media, .. } => media.bytes(),
        }
    }

    /// SHA-256 of a file in lowercase hexadecimal; images carry none.
    #[must_use]
    pub fn sha256(&self) -> Option<&str> {
        match &self.origin {
            Origin::File { file, .. } => Some(&file.sha256),
            Origin::Image { .. } => None,
        }
    }

    /// `true` for a prompt image, `false` for a file.
    #[must_use]
    pub fn is_image(&self) -> bool {
        matches!(self.origin, Origin::Image { .. })
    }
}

/// The references of the messages seen so far, one set per message.
#[derive(Default)]
pub(super) struct SeenAttachments(VecDeque<Origin>);

impl SeenAttachments {
    /// Takes the references of a user message of the root session. Replay
    /// repeats messages; only the first copy counts.
    pub(super) fn observe(&mut self, frame: &SessionFrame) {
        let SessionFrame::Turn(TurnEvent::ItemAdded {
            item: TurnItem::UserMessage(message),
            ..
        }) = frame
        else {
            return;
        };
        if self.0.iter().any(|known| known.item() == &message.id) {
            return;
        }
        self.0.extend(origins(message));
        let surplus = self.0.len().saturating_sub(MAX_REFERENCES);
        self.0.drain(..surplus);
    }
}

fn origins(message: &UserMessageItem) -> impl Iterator<Item = Origin> + '_ {
    let files = (0_u32..)
        .zip(&message.files)
        .map(move |(index, file)| Origin::File {
            item: message.id.clone(),
            index,
            file: file.clone(),
        });
    let images = message.content.iter().filter_map(move |part| match part {
        ContentPart::Media { media, .. } => Some(Origin::Image {
            item: message.id.clone(),
            media: media.clone(),
        }),
        ContentPart::Text { .. } | ContentPart::ImageUrl { .. } => None,
    });
    files.chain(images)
}

impl RemoteSession {
    /// Like [`Self::send`], with files and images. They are uploaded first;
    /// the prompt is sent once, after the last of them. Without attachments
    /// this is [`Self::send`].
    ///
    /// The time limit of the client covers the uploads too. When it passes or
    /// an upload fails, no prompt was sent.
    ///
    /// # Errors
    /// As [`Self::send`]. In addition authority denied without
    /// [`crate::RemoteBuilder::with_attachments`] and the host's grant, and
    /// [`SdkError::InvalidInput`] for an unusable name, an unreadable or
    /// changed file, one above 256 MiB or more than 16 files besides images;
    /// these are checked before any request.
    pub async fn send_with_attachments(
        &mut self,
        text: impl Into<String>,
        attachments: Vec<OutgoingAttachment>,
    ) -> Result<TurnReport> {
        self.send_with_attachments_and(text, attachments, |_| {})
            .await
    }

    /// Like [`Self::send_with_attachments`], and reports every event of the
    /// turn to `on_event`.
    ///
    /// # Errors
    /// As [`Self::send_with_attachments`].
    pub async fn send_with_attachments_and<F>(
        &mut self,
        text: impl Into<String>,
        attachments: Vec<OutgoingAttachment>,
        mut on_event: F,
    ) -> Result<TurnReport>
    where
        F: FnMut(&SdkEvent),
    {
        let text = text.into();
        super::within(self.turn_timeout, async {
            let (images, files) = self.stage(attachments).await?;
            self.run_turn(text, images, files, &mut on_event).await
        })
        .await
    }

    /// Uploads `attachments` and returns what a submit names.
    async fn stage(
        &mut self,
        attachments: Vec<OutgoingAttachment>,
    ) -> Result<(Vec<SubmitImage>, Vec<String>)> {
        if attachments.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let granted = self.attachment_rights.send;
        if !granted.files {
            return Err(denied());
        }
        let locals = tokio::task::spawn_blocking(move || {
            attachments
                .into_iter()
                .map(OutgoingAttachment::read)
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .await
        .map_err(|_| refused(AttachmentError::Unreadable.to_string()))?
        .map_err(attachment_error)?;
        let images = locals
            .iter()
            .filter(|local| local.kind() == AttachmentKind::Image)
            .count();
        if images > 0 && !granted.images {
            return Err(denied());
        }
        // Uploaded images have no count limit, only the host's total size.
        if locals.len() - images > MAX_SUBMIT_FILES {
            return Err(SdkError::invalid(
                "attachments",
                format!("at most {MAX_SUBMIT_FILES} files besides images"),
            ));
        }
        self.drain().await?;
        let mut staged = Vec::with_capacity(locals.len());
        for local in locals {
            let kind = local.kind();
            let upload = FileUpload::new(Arc::new(local), self.wire_id.clone());
            staged.push((kind, self.upload(upload).await?));
        }
        Ok(submit_attachments(staged))
    }

    /// Every step is idempotent, so a new connection starts over with `begin`
    /// and continues at the offset the host reports.
    async fn upload(&mut self, mut upload: FileUpload) -> Result<SessionFileRef> {
        loop {
            if self.follow().await {
                upload.restart();
            }
            if let UploadStep::Done(file) = upload.step() {
                return Ok(file);
            }
            let reply = perform(Arc::clone(&self.port), &upload).await;
            match reply {
                Ok(reply) => upload.apply(reply).map_err(attachment_error)?,
                Err(UploadFailure::Local(error)) => return Err(attachment_error(error)),
                Err(UploadFailure::Port(error)) => {
                    if self.lost_to_successor(&error).await {
                        upload.restart();
                        continue;
                    }
                    return Err(call_error(&self.origin, error, |error| SdkError::Turn {
                        detail: error.to_string(),
                    }));
                }
            }
        }
    }

    /// Whether the connection broke and the session moved to its successor.
    async fn lost_to_successor(&mut self, error: &PortError) -> bool {
        matches!(error, PortError::Transport(_)) && self.follow().await
    }

    /// The files and images of the messages this attachment has seen, oldest
    /// first: the tail replayed when attaching and everything since. At most
    /// 256 are kept.
    ///
    /// # Errors
    /// The recorded reason once the stream of an authenticated connection has
    /// ended.
    pub async fn attachments(&mut self) -> Result<Vec<RemoteAttachment>> {
        self.drain().await?;
        let session = self.session_ref();
        Ok(self
            .seen_attachments
            .0
            .iter()
            .map(|origin| RemoteAttachment {
                session: session.clone(),
                origin: origin.clone(),
            })
            .collect())
    }

    /// Reads one attachment into memory. The bytes are returned only when they
    /// match the length and digest of the reference.
    ///
    /// # Errors
    /// Before any request: [`SdkError::InvalidInput`] for an attachment of
    /// another session, one above `max_bytes` and an image above the 512 KiB
    /// that a host returns in one answer; authority denied without
    /// [`crate::RemoteBuilder::with_attachments`] and the host's grant; the
    /// recorded reason once the stream has ended. Afterwards host and
    /// connection failures as for the other calls, and a protocol error for
    /// content that does not match.
    pub async fn read_attachment(
        &mut self,
        attachment: &RemoteAttachment,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        if let Some(kind) = self.stream_end {
            return Err(SdkError::RemoteCall(kind));
        }
        if attachment.session != self.session_ref() {
            return Err(refused("belongs to another session"));
        }
        if attachment.size_bytes() > max_bytes {
            return Err(refused("larger than the given limit"));
        }
        match &attachment.origin {
            Origin::File { item, index, file } => {
                if !self.attachment_rights.read.files {
                    return Err(denied());
                }
                let download =
                    FileDownload::new(self.wire_id.clone(), item.clone(), *index, file.clone());
                self.download(download).await
            }
            Origin::Image { media, .. } => {
                if !self.attachment_rights.read.media {
                    return Err(denied());
                }
                if media.bytes() > MAX_MEDIA_GET_BYTES {
                    return Err(refused("larger than an image the host returns"));
                }
                self.fetch_image(media).await
            }
        }
    }

    async fn download(&mut self, mut download: FileDownload) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while !download.is_complete() {
            if self.follow().await {
                download.restart();
                bytes.clear();
            }
            let answer = self.port.file_read(download.request()).await;
            match answer {
                Ok(part) => bytes.extend(download.accept(part).map_err(attachment_error)?),
                Err(error) => {
                    if self.lost_to_successor(&error).await {
                        download.restart();
                        bytes.clear();
                        continue;
                    }
                    return Err(call_error(&self.origin, error, session_error));
                }
            }
        }
        download.finish().map_err(attachment_error)?;
        Ok(bytes)
    }

    async fn fetch_image(&mut self, media: &MediaRef) -> Result<Vec<u8>> {
        self.follow().await;
        loop {
            let params = MediaGetParams {
                session_id: self.wire_id.clone(),
                media: media.clone(),
            };
            let answer = self.port.media_get(params).await;
            match answer {
                Ok(image) => return verify_media(media, image).map_err(attachment_error),
                Err(error) => {
                    if !self.lost_to_successor(&error).await {
                        return Err(call_error(&self.origin, error, session_error));
                    }
                }
            }
        }
    }
}
