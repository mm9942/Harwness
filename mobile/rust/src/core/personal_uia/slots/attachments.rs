//! Files and images of a message. A file is uploaded on its own visit before
//! the message that names it. An upload never holds the chat lane, and it
//! never starts or continues by itself. Upload handles, digests, items and
//! instance keys do not reach the app, and types with names, text or bytes
//! have no `Debug`.

use super::super::unavailable;
use super::MobilePersonalUiaVisit;
use crate::MobileError;
use harw_protocol::uia::{
    AssistantAttachmentMedia, AssistantAttachmentMissing, AssistantAttachmentRefusal,
    AssistantAttachmentSupport, MAX_ASSISTANT_ATTACHMENT_BYTES,
    MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES, MAX_ASSISTANT_ATTACHMENTS,
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use zeroize::Zeroizing;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaCarrier, PersonalUiaReader},
    harw_protocol::{
        PortError,
        uia::{
            AssistantAttachmentRef, AssistantCapability, AssistantHistoryAttachment,
            AssistantInstanceKey, AssistantSubmitV2Outcome,
        },
    },
    harw_session_remote::{
        AssistantAttachmentConnection, AssistantRecordedFile, AssistantUpload, AssistantUploadFile,
        AssistantUploadStep, ConnectCancellation, ConnectFailure, ConnectFailureKind,
    },
    harw_types::ItemId,
    std::{
        future::Future,
        num::NonZeroU64,
        sync::{Mutex, MutexGuard, PoisonError},
        time::Duration,
    },
    tokio::time::Instant,
    tokio_util::task::AbortOnDropHandle,
};

/// Longest name on the wire.
const MAX_NAME_BYTES: usize = 255;

#[cfg(feature = "onion")]
const DIAL_BUDGET: Duration = Duration::from_secs(45);
#[cfg(feature = "onion")]
const SHORT_BUDGET: Duration = Duration::from_secs(60);
#[cfg(feature = "onion")]
const READ_BUDGET: Duration = Duration::from_secs(5 * 60);
#[cfg(feature = "onion")]
const UPLOAD_BUDGET: Duration = Duration::from_secs(30 * 60);

/// The conversation right admits files. An older host is noticed only when
/// the app asks.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFileKind {
    Png,
    Jpeg,
    Webp,
    Pdf,
    Text,
}

impl From<AssistantAttachmentMedia> for MobilePersonalUiaFileKind {
    fn from(media: AssistantAttachmentMedia) -> Self {
        match media {
            AssistantAttachmentMedia::Png => Self::Png,
            AssistantAttachmentMedia::Jpeg => Self::Jpeg,
            AssistantAttachmentMedia::Webp => Self::Webp,
            AssistantAttachmentMedia::Pdf => Self::Pdf,
            AssistantAttachmentMedia::Text => Self::Text,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFileStatus {
    /// The host answered.
    Ready,
    /// The host refused this file. Nothing of it was kept.
    Refused,
    /// This server takes no files. Text messages work as before.
    Unsupported,
    /// The connection was lost or too slow. The same call may be repeated.
    Lost,
    /// The access or the visit ended.
    Ended,
}

#[cfg(feature = "onion")]
impl From<MobileError> for MobilePersonalUiaFileStatus {
    fn from(error: MobileError) -> Self {
        match error {
            MobileError::Disconnected => Self::Ended,
            _ => Self::Lost,
        }
    }
}

/// A definite refusal. Nothing was sent to a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFileRefusal {
    UnsupportedMedia,
    /// The selected model cannot take this input.
    UnsupportedByModel,
    ContentMismatch,
    DigestMismatch,
    TooLarge,
    OffsetMismatch,
    Expired,
    Unavailable,
    StorageFull,
}

impl From<AssistantAttachmentRefusal> for MobilePersonalUiaFileRefusal {
    fn from(reason: AssistantAttachmentRefusal) -> Self {
        match reason {
            AssistantAttachmentRefusal::UnsupportedMedia => Self::UnsupportedMedia,
            AssistantAttachmentRefusal::UnsupportedByModel => Self::UnsupportedByModel,
            AssistantAttachmentRefusal::ContentMismatch => Self::ContentMismatch,
            AssistantAttachmentRefusal::DigestMismatch => Self::DigestMismatch,
            AssistantAttachmentRefusal::TooLarge => Self::TooLarge,
            AssistantAttachmentRefusal::OffsetMismatch => Self::OffsetMismatch,
            AssistantAttachmentRefusal::Expired => Self::Expired,
            AssistantAttachmentRefusal::Unavailable => Self::Unavailable,
            AssistantAttachmentRefusal::StorageFull => Self::StorageFull,
        }
    }
}

/// `Unknown` is not `Unsupported` and never prevents sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFileSupport {
    Supported,
    Unsupported,
    Unknown,
}

impl From<AssistantAttachmentSupport> for MobilePersonalUiaFileSupport {
    fn from(support: AssistantAttachmentSupport) -> Self {
        match support {
            AssistantAttachmentSupport::Supported => Self::Supported,
            AssistantAttachmentSupport::Unsupported => Self::Unsupported,
            AssistantAttachmentSupport::Unknown => Self::Unknown,
        }
    }
}

/// Why the content of a sent file is gone. Its metadata stays visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFileMissing {
    Removed,
    Unreadable,
}

impl From<AssistantAttachmentMissing> for MobilePersonalUiaFileMissing {
    fn from(missing: AssistantAttachmentMissing) -> Self {
        match missing {
            AssistantAttachmentMissing::Removed => Self::Removed,
            AssistantAttachmentMissing::Unreadable => Self::Unreadable,
        }
    }
}

#[derive(Clone, Copy, uniffi::Record)]
pub struct MobilePersonalUiaFileLimits {
    /// One file.
    pub file_bytes: u64,
    /// All files of one message together.
    pub message_bytes: u64,
    /// Files of one message.
    pub files: u32,
}

/// These limits protect the transfer and the memory of the host. They are no
/// product limit: how many images a model takes is decided by its provider.
#[uniffi::export]
pub fn personal_uia_file_limits() -> MobilePersonalUiaFileLimits {
    MobilePersonalUiaFileLimits {
        file_bytes: MAX_ASSISTANT_ATTACHMENT_BYTES,
        message_bytes: MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES,
        files: u32::try_from(MAX_ASSISTANT_ATTACHMENTS).unwrap_or(u32::MAX),
    }
}

/// Whether the server takes files, and who would receive them.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaFileOffer {
    pub status: MobilePersonalUiaFileStatus,
    /// `None` means the server did not name the route.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub images: MobilePersonalUiaFileSupport,
    pub documents: MobilePersonalUiaFileSupport,
}

impl MobilePersonalUiaFileOffer {
    fn unknown(status: MobilePersonalUiaFileStatus) -> Self {
        Self {
            status,
            provider: None,
            model: None,
            images: MobilePersonalUiaFileSupport::Unknown,
            documents: MobilePersonalUiaFileSupport::Unknown,
        }
    }
}

#[derive(Clone, Copy, uniffi::Record)]
pub struct MobilePersonalUiaFileUpload {
    pub status: MobilePersonalUiaFileStatus,
    /// Set only for `Refused`.
    pub refusal: Option<MobilePersonalUiaFileRefusal>,
}

/// One file of a sent message.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaMessageFile {
    pub name: String,
    pub kind: MobilePersonalUiaFileKind,
    pub bytes: u64,
    pub missing: Option<MobilePersonalUiaFileMissing>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaFileContent {
    pub status: MobilePersonalUiaFileStatus,
    /// Empty unless the status is `Ready` and nothing is missing.
    pub bytes: Vec<u8>,
    pub missing: Option<MobilePersonalUiaFileMissing>,
}

impl MobilePersonalUiaFileContent {
    fn empty(status: MobilePersonalUiaFileStatus) -> Self {
        Self {
            status,
            bytes: Vec::new(),
            missing: None,
        }
    }

    #[cfg(feature = "onion")]
    fn gone(missing: MobilePersonalUiaFileMissing) -> Self {
        Self {
            missing: Some(missing),
            ..Self::empty(MobilePersonalUiaFileStatus::Ready)
        }
    }
}

/// Why a message with files got no answer. It is certain that none was saved.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaSendProblem {
    FileRefused {
        /// Position among the sent files. `None` concerns all of them.
        index: Option<u32>,
        reason: MobilePersonalUiaFileRefusal,
    },
    /// The provider's own answer. `None` means it gave no such detail.
    ProviderRefused {
        provider: String,
        status: Option<u16>,
        message: Option<String>,
    },
}

/// One local file for a message, independent of a visit. The host resolves
/// its upload again for the exact owner, instance and device.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaFile {
    name: String,
    media: AssistantAttachmentMedia,
    bytes: Zeroizing<Vec<u8>>,
    confirmed: AtomicU64,
    /// Begun upload. The lock is held by the running one.
    #[cfg(feature = "onion")]
    held: tokio::sync::Mutex<Option<AssistantUpload>>,
    #[cfg(feature = "onion")]
    uploaded: Mutex<Option<Uploaded>>,
}

/// A finished upload that no message has used yet, as far as known.
#[cfg(feature = "onion")]
struct Uploaded {
    key: AssistantInstanceKey,
    reference: AssistantAttachmentRef,
}

#[uniffi::export]
impl MobilePersonalUiaFile {
    /// `kind` is set only for an image the app has encoded again without its
    /// metadata. Without it, the content must be a PDF or UTF-8 text.
    #[uniffi::constructor]
    pub fn new(
        name: String,
        kind: Option<MobilePersonalUiaFileKind>,
        bytes: Vec<u8>,
    ) -> Result<Arc<Self>, MobileError> {
        let bytes = Zeroizing::new(bytes);
        if bytes.is_empty() || bytes.len() as u64 > MAX_ASSISTANT_ATTACHMENT_BYTES {
            return Err(unavailable());
        }
        let media = match kind {
            Some(MobilePersonalUiaFileKind::Png) => AssistantAttachmentMedia::Png,
            Some(MobilePersonalUiaFileKind::Jpeg) => AssistantAttachmentMedia::Jpeg,
            Some(MobilePersonalUiaFileKind::Webp) => AssistantAttachmentMedia::Webp,
            Some(MobilePersonalUiaFileKind::Pdf | MobilePersonalUiaFileKind::Text) => {
                return Err(unavailable());
            }
            None => document_media(&bytes).ok_or_else(unavailable)?,
        };
        Ok(Arc::new(Self {
            name: clean_name(&name, media),
            media,
            bytes,
            confirmed: AtomicU64::new(0),
            #[cfg(feature = "onion")]
            held: tokio::sync::Mutex::default(),
            #[cfg(feature = "onion")]
            uploaded: Mutex::default(),
        }))
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn kind(&self) -> MobilePersonalUiaFileKind {
        self.media.into()
    }

    pub fn size(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Bytes the host has confirmed.
    pub fn confirmed_bytes(&self) -> u64 {
        self.confirmed.load(Ordering::Relaxed)
    }

    /// Whether an upload is finished. A message uses it only for the same
    /// assistant.
    pub fn uploaded(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.finished().is_some()
        }
        #[cfg(not(feature = "onion"))]
        false
    }
}

/// The type of a document from its content. An image is never detected here:
/// an original image can contain a location.
fn document_media(bytes: &[u8]) -> Option<AssistantAttachmentMedia> {
    if bytes.starts_with(b"%PDF-") {
        return Some(AssistantAttachmentMedia::Pdf);
    }
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.contains('\0')).then_some(AssistantAttachmentMedia::Text)
}

/// A name the wire accepts. It is presentation and never a path.
fn clean_name(name: &str, media: AssistantAttachmentMedia) -> String {
    let clean: String = name
        .chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
        .map(|ch| if matches!(ch, '/' | '\\') { '_' } else { ch })
        .collect();
    let clean = clean.trim();
    let extension = match media {
        AssistantAttachmentMedia::Png => "png",
        AssistantAttachmentMedia::Jpeg => "jpg",
        AssistantAttachmentMedia::Webp => "webp",
        AssistantAttachmentMedia::Pdf => {
            return usable(cut(clean, MAX_NAME_BYTES))
                .unwrap_or("document.pdf")
                .to_owned();
        }
        AssistantAttachmentMedia::Text => {
            return usable(cut(clean, MAX_NAME_BYTES))
                .unwrap_or("text.txt")
                .to_owned();
        }
    };
    // The app has encoded the image again, so the old extension can be wrong.
    let stem = match clean.rsplit_once('.') {
        Some((stem, old))
            if old.len() <= 5
                && old.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && old.bytes().any(|byte| byte.is_ascii_alphabetic()) =>
        {
            stem
        }
        _ => clean,
    };
    let stem = usable(cut(stem, MAX_NAME_BYTES - extension.len() - 1)).unwrap_or("photo");
    format!("{stem}.{extension}")
}

/// At most `max` bytes without splitting a character, and trimmed.
fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or_default().trim()
}

/// Dots alone are no name.
fn usable(name: &str) -> Option<&str> {
    (!name.trim_matches('.').trim().is_empty()).then_some(name)
}

/// The files of one shown message. Its item stays here.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaMessageFiles {
    count: u32,
    listed: Vec<MobilePersonalUiaMessageFile>,
    #[cfg(feature = "onion")]
    item: ItemId,
}

#[uniffi::export]
impl MobilePersonalUiaMessageFiles {
    /// All files of the message, including those that are not listed.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The first files, in the order of the message.
    pub fn listed(&self) -> Vec<MobilePersonalUiaMessageFile> {
        self.listed.clone()
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Ask whether this server takes files and which model would receive
    /// them. This sends no file.
    pub async fn file_offer(&self) -> MobilePersonalUiaFileOffer {
        #[cfg(feature = "onion")]
        {
            run(self, SHORT_BUDGET, |visit| async move { offer(&visit).await })
                .await
                .unwrap_or_else(MobilePersonalUiaFileOffer::unknown)
        }
        #[cfg(not(feature = "onion"))]
        MobilePersonalUiaFileOffer::unknown(MobilePersonalUiaFileStatus::Unsupported)
    }

    /// Upload one file, or continue its lost upload. The host keeps it only
    /// for a short time until a message uses it.
    pub async fn upload_file(
        &self,
        file: Arc<MobilePersonalUiaFile>,
    ) -> MobilePersonalUiaFileUpload {
        #[cfg(feature = "onion")]
        {
            let result = run(self, UPLOAD_BUDGET, move |visit| async move {
                file.upload(&visit).await
            })
            .await;
            match result {
                Ok(None) => MobilePersonalUiaFileUpload {
                    status: MobilePersonalUiaFileStatus::Ready,
                    refusal: None,
                },
                Ok(refusal) => MobilePersonalUiaFileUpload {
                    status: MobilePersonalUiaFileStatus::Refused,
                    refusal,
                },
                Err(status) => MobilePersonalUiaFileUpload {
                    status,
                    refusal: None,
                },
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = file;
            MobilePersonalUiaFileUpload {
                status: MobilePersonalUiaFileStatus::Unsupported,
                refusal: None,
            }
        }
    }

    /// Remove a finished upload no message used, with a single request.
    /// `false` claims nothing: the host deletes an unused file by itself.
    pub async fn discard_file(&self, file: Arc<MobilePersonalUiaFile>) -> bool {
        #[cfg(feature = "onion")]
        {
            let Some(reference) = file.take_finished(&self.reader.expected.key) else {
                return false;
            };
            run(self, SHORT_BUDGET, move |visit| async move {
                let connection = visit.open().await?;
                let step = connection
                    .discard(
                        &visit.reader.expected,
                        visit.config_revision,
                        reference.id,
                        &visit.cancellation,
                    )
                    .await
                    .map_err(|error| call_failure(&error))?;
                Ok(matches!(step, AssistantUploadStep::Discarded))
            })
            .await
            .unwrap_or(false)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = file;
            false
        }
    }

    /// Read one listed file of a sent message completely.
    pub async fn read_message_file(
        &self,
        files: Arc<MobilePersonalUiaMessageFiles>,
        index: u32,
    ) -> MobilePersonalUiaFileContent {
        #[cfg(feature = "onion")]
        {
            let Some((position, listed)) = files.at(index) else {
                return MobilePersonalUiaFileContent::empty(MobilePersonalUiaFileStatus::Ended);
            };
            if let Some(missing) = listed.missing {
                return MobilePersonalUiaFileContent::gone(missing);
            }
            // The host refuses a message of another assistant.
            run(self, READ_BUDGET, move |visit| async move {
                let connection = visit.open().await?;
                connection
                    .read(
                        &visit.reader.expected,
                        visit.config_revision,
                        None,
                        &files.item,
                        position,
                        &visit.cancellation,
                    )
                    .await
                    .map(content)
                    .map_err(|error| call_failure(&error))
            })
            .await
            .unwrap_or_else(MobilePersonalUiaFileContent::empty)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (files, index);
            MobilePersonalUiaFileContent::empty(MobilePersonalUiaFileStatus::Unsupported)
        }
    }
}

/// One file call on the current visit. A connection is opened only when the
/// call needs one.
#[cfg(feature = "onion")]
struct FileVisit {
    reader: Arc<PersonalUiaReader>,
    config_revision: NonZeroU64,
    cancellation: ConnectCancellation,
}

#[cfg(feature = "onion")]
impl FileVisit {
    /// Waits for one of the two channels of this device. The live view gives
    /// way, the chat lane is not taken.
    async fn open(
        &self,
    ) -> Result<PersonalUiaCarrier<AssistantAttachmentConnection>, MobilePersonalUiaFileStatus>
    {
        let reader = &self.reader;
        let dial = async {
            // The wait for a channel is over here.
            let deadline = Instant::now() + DIAL_BUDGET;
            // Only the managed dial keeps the deadline by itself.
            let opened = tokio::time::timeout_at(
                deadline,
                Box::pin(reader.shared.dialer.connect_assistant_attachments(
                    &reader.route,
                    &reader.profile,
                    &reader.local,
                    reader.link.backend.managed_rollover(),
                    deadline,
                    &self.cancellation,
                )),
            )
            .await;
            match opened {
                Ok(connection) => connection.map_err(|failure| dial_failure(&failure)),
                Err(_) => Err(MobilePersonalUiaFileStatus::Lost),
            }
        };
        let connection = PersonalUiaCarrier::open_classified(
            &reader.shared,
            || reader.current(),
            dial,
            std::convert::identity::<MobilePersonalUiaFileStatus>,
        )
        .await?;
        let epoch = reader.expected.coordinator.epoch.get();
        if !reader.current()
            || reader.link.backend.host_epoch() != epoch
            || connection.coordinator_epoch() != epoch
        {
            return Err(MobilePersonalUiaFileStatus::Ended);
        }
        Ok(connection)
    }
}

/// Run one file call on the visit, at most for `budget`. Dropping the caller
/// or retiring the visit ends it.
#[cfg(feature = "onion")]
async fn run<T, F, Work>(
    visit: &MobilePersonalUiaVisit,
    budget: Duration,
    work: F,
) -> Result<T, MobilePersonalUiaFileStatus>
where
    T: Send + 'static,
    F: FnOnce(FileVisit) -> Work + Send + 'static,
    Work: Future<Output = Result<T, MobilePersonalUiaFileStatus>> + Send + 'static,
{
    let reader = Arc::clone(&visit.reader);
    if !reader.current() {
        return Err(MobilePersonalUiaFileStatus::Ended);
    }
    // A server without the second conversation version takes no files.
    if visit.first_version.load(Ordering::Acquire) {
        return Err(MobilePersonalUiaFileStatus::Unsupported);
    }
    let config_revision = visit.config_revision;
    let runtime = reader.runtime.clone();
    let task = runtime.spawn(async move {
        let cancellation = reader.stop.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let work = work(FileVisit {
            reader: Arc::clone(&reader),
            config_revision,
            cancellation: cancellation.clone(),
        });
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(MobilePersonalUiaFileStatus::Ended),
            () = reader.route.lifetime.retired() => Err(MobilePersonalUiaFileStatus::Ended),
            result = tokio::time::timeout(budget, work) => {
                result.unwrap_or(Err(MobilePersonalUiaFileStatus::Lost))
            }
        };
        if reader.current() {
            result
        } else {
            Err(MobilePersonalUiaFileStatus::Ended)
        }
    });
    AbortOnDropHandle::new(task)
        .await
        .unwrap_or(Err(MobilePersonalUiaFileStatus::Lost))
}

#[cfg(feature = "onion")]
async fn offer(
    visit: &FileVisit,
) -> Result<MobilePersonalUiaFileOffer, MobilePersonalUiaFileStatus> {
    let connection = visit.open().await?;
    if !connection.can_send() {
        return Err(MobilePersonalUiaFileStatus::Unsupported);
    }
    let mut offer = MobilePersonalUiaFileOffer::unknown(MobilePersonalUiaFileStatus::Ready);
    if connection.can_ask() {
        let reply = connection
            .capability(
                &visit.reader.expected,
                visit.config_revision,
                &visit.cancellation,
            )
            .await
            .map_err(|error| call_failure(&error))?;
        offer.images = reply.images.into();
        offer.documents = reply.documents.into();
        if let Some(route) = reply.route {
            offer.provider = Some(route.provider);
            offer.model = Some(route.model);
        }
    }
    Ok(offer)
}

#[cfg(feature = "onion")]
fn content(file: AssistantRecordedFile) -> MobilePersonalUiaFileContent {
    match file {
        AssistantRecordedFile::File { bytes, .. } => MobilePersonalUiaFileContent {
            bytes,
            ..MobilePersonalUiaFileContent::empty(MobilePersonalUiaFileStatus::Ready)
        },
        AssistantRecordedFile::Missing(missing) => {
            MobilePersonalUiaFileContent::gone(missing.into())
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaFile {
    fn finished(&self) -> MutexGuard<'_, Option<Uploaded>> {
        self.uploaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reference(&self, key: &AssistantInstanceKey) -> Option<AssistantAttachmentRef> {
        self.finished()
            .as_ref()
            .filter(|uploaded| uploaded.key == *key)
            .map(|uploaded| uploaded.reference)
    }

    fn take_finished(&self, key: &AssistantInstanceKey) -> Option<AssistantAttachmentRef> {
        self.finished()
            .take_if(|uploaded| uploaded.key == *key)
            .map(|uploaded| uploaded.reference)
    }

    /// The host no longer has this file for a new message.
    fn forget(&self) {
        *self.finished() = None;
        self.confirmed.store(0, Ordering::Relaxed);
    }

    /// `None` means finished. A second call waits for the first one.
    async fn upload(
        &self,
        visit: &FileVisit,
    ) -> Result<Option<MobilePersonalUiaFileRefusal>, MobilePersonalUiaFileStatus> {
        let mut held = self.held.lock().await;
        let expected = &visit.reader.expected;
        if self.reference(&expected.key).is_some() {
            return Ok(None);
        }
        let connection = visit.open().await?;
        if !connection.can_send() {
            return Err(MobilePersonalUiaFileStatus::Unsupported);
        }
        let step = connection
            .upload(
                expected,
                visit.config_revision,
                AssistantUploadFile {
                    name: &self.name,
                    media: self.media,
                    bytes: self.bytes.as_slice(),
                },
                &mut held,
                &mut |confirmed| self.confirmed.store(confirmed, Ordering::Relaxed),
                &visit.cancellation,
            )
            .await
            .map_err(|error| call_failure(&error))?;
        match step {
            AssistantUploadStep::Ready { attachment, .. } => {
                // The host may have cleaned an image again. Only its own
                // reference names the stored file.
                *self.finished() = Some(Uploaded {
                    key: expected.key.clone(),
                    reference: attachment.reference(),
                });
                self.confirmed.store(self.size(), Ordering::Relaxed);
                Ok(None)
            }
            AssistantUploadStep::Refused(reason) => {
                self.confirmed.store(0, Ordering::Relaxed);
                Ok(Some(reason.into()))
            }
            AssistantUploadStep::Receiving(_) | AssistantUploadStep::Discarded => {
                Err(MobilePersonalUiaFileStatus::Lost)
            }
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaMessageFiles {
    fn at(&self, index: u32) -> Option<(u16, &MobilePersonalUiaMessageFile)> {
        let listed = self.listed.get(usize::try_from(index).ok()?)?;
        Some((u16::try_from(index).ok()?, listed))
    }
}

/// The references for one message, in order. One file without a finished
/// upload for this assistant refuses the message, it is never left out.
#[cfg(feature = "onion")]
pub(in crate::core::personal_uia) fn attachment_refs(
    files: &[Arc<MobilePersonalUiaFile>],
    key: &AssistantInstanceKey,
) -> Result<Vec<AssistantAttachmentRef>, MobileError> {
    files
        .iter()
        .map(|file| file.reference(key).ok_or_else(unavailable))
        .collect()
}

/// Adopt what a definite outcome says about the files. An uncertain outcome
/// changes nothing and names no problem.
#[cfg(feature = "onion")]
pub(in crate::core::personal_uia) fn settle_files(
    files: &[Arc<MobilePersonalUiaFile>],
    outcome: &AssistantSubmitV2Outcome,
) -> Option<MobilePersonalUiaSendProblem> {
    let forget_all = || files.iter().for_each(|file| file.forget());
    match outcome {
        AssistantSubmitV2Outcome::AttachmentRefused { attachment, reason } => {
            let index = attachment.and_then(|id| {
                files.iter().position(|file| {
                    file.finished()
                        .as_ref()
                        .is_some_and(|uploaded| uploaded.reference.id == id)
                })
            });
            // The host no longer has these bytes. Only the next explicit send
            // uploads them again.
            if matches!(
                reason,
                AssistantAttachmentRefusal::Unavailable
                    | AssistantAttachmentRefusal::Expired
                    | AssistantAttachmentRefusal::DigestMismatch
            ) {
                match index.and_then(|index| files.get(index)) {
                    Some(file) => file.forget(),
                    None => forget_all(),
                }
            }
            Some(MobilePersonalUiaSendProblem::FileRefused {
                index: index.and_then(|index| u32::try_from(index).ok()),
                reason: (*reason).into(),
            })
        }
        AssistantSubmitV2Outcome::Failed {
            user_message,
            error,
        } => {
            // The host bound the files to the stored message.
            if user_message.is_some() {
                forget_all();
            }
            Some(MobilePersonalUiaSendProblem::ProviderRefused {
                provider: error.provider.clone(),
                status: error.status,
                message: error.message.clone(),
            })
        }
        AssistantSubmitV2Outcome::Stopped {
            user_message: Some(_),
        } => {
            forget_all();
            None
        }
        _ => None,
    }
}

/// The files of one history row. `None` for a message without files.
#[cfg(feature = "onion")]
pub(in crate::core::personal_uia) fn message_files(
    item: &ItemId,
    count: u16,
    listed: Vec<AssistantHistoryAttachment>,
) -> Option<Arc<MobilePersonalUiaMessageFiles>> {
    (count != 0).then(|| {
        Arc::new(MobilePersonalUiaMessageFiles {
            count: count.into(),
            listed: listed
                .into_iter()
                .map(|file| MobilePersonalUiaMessageFile {
                    name: file.attachment.name,
                    kind: file.attachment.media.into(),
                    bytes: file.attachment.bytes,
                    missing: file.missing.map(Into::into),
                })
                .collect(),
            item: item.clone(),
        })
    })
}

#[cfg(feature = "onion")]
fn dial_failure(failure: &ConnectFailure) -> MobilePersonalUiaFileStatus {
    if AssistantAttachmentConnection::is_unavailable(failure) {
        return MobilePersonalUiaFileStatus::Unsupported;
    }
    match failure.kind() {
        ConnectFailureKind::AuthorityDenied
        | ConnectFailureKind::AuthorityRevoked
        | ConnectFailureKind::PinMismatch
        | ConnectFailureKind::Configuration
        | ConnectFailureKind::InsufficientTransport
        | ConnectFailureKind::Cancelled => MobilePersonalUiaFileStatus::Ended,
        _ => MobilePersonalUiaFileStatus::Lost,
    }
}

#[cfg(feature = "onion")]
fn call_failure(error: &PortError) -> MobilePersonalUiaFileStatus {
    match error {
        PortError::Revoked | PortError::Denied(_) | PortError::NotFound => {
            MobilePersonalUiaFileStatus::Ended
        }
        _ => MobilePersonalUiaFileStatus::Lost,
    }
}

#[cfg(test)]
mod tests {
    use super::{MobilePersonalUiaFileKind as Kind, *};

    fn kind_of(bytes: &[u8]) -> Option<Kind> {
        MobilePersonalUiaFile::new("name".into(), None, bytes.to_vec())
            .ok()
            .map(|file| file.kind())
    }

    #[test]
    fn a_name_is_never_a_path_or_a_direction_change() {
        let text = AssistantAttachmentMedia::Text;
        assert_eq!(clean_name("../etc\\passwd", text), ".._etc_passwd");
        assert_eq!(
            clean_name(" a\u{202e}b\u{2066}c\n\u{061c}.md ", text),
            "abc.md"
        );
        for name in ["", " ", ".", "..", "\u{200f}\u{0}"] {
            assert_eq!(clean_name(name, text), "text.txt");
        }
        assert_eq!(
            clean_name("", AssistantAttachmentMedia::Pdf),
            "document.pdf"
        );
    }

    #[test]
    fn a_long_name_ends_at_a_character_and_keeps_an_image_extension() {
        let long = "é".repeat(200);
        let text = clean_name(&long, AssistantAttachmentMedia::Text);
        assert_eq!(text, "é".repeat(127));
        let image = clean_name(&format!("{long}.HEIC"), AssistantAttachmentMedia::Jpeg);
        assert!(image.len() <= MAX_NAME_BYTES && image.ends_with("é.jpg"));
    }

    #[test]
    fn an_image_name_names_the_encoded_type() {
        for (name, media, expected) in [
            ("IMG 1.HEIC", AssistantAttachmentMedia::Jpeg, "IMG 1.jpg"),
            ("logo.webp", AssistantAttachmentMedia::Png, "logo.png"),
            ("logo", AssistantAttachmentMedia::Webp, "logo.webp"),
            (
                "Lunch 12.30",
                AssistantAttachmentMedia::Jpeg,
                "Lunch 12.30.jpg",
            ),
            (".png", AssistantAttachmentMedia::Png, "photo.png"),
            ("..", AssistantAttachmentMedia::Jpeg, "photo.jpg"),
            ("", AssistantAttachmentMedia::Jpeg, "photo.jpg"),
        ] {
            assert_eq!(clean_name(name, media), expected);
        }
    }

    #[test]
    fn a_document_is_detected_from_its_content_alone() {
        assert_eq!(kind_of(b"%PDF-1.7\n\xff\xfe"), Some(Kind::Pdf));
        assert_eq!(kind_of("Grüße".as_bytes()), Some(Kind::Text));
        for refused in [&b"a\0b"[..], b"\xff\xfe", b""] {
            assert!(kind_of(refused).is_none());
        }
    }

    #[test]
    fn an_original_image_is_never_accepted_without_its_kind() {
        for image in [&b"\x89PNG\r\n\x1a\n"[..], b"\xff\xd8\xff\xe1", b"RIFF\xf0"] {
            assert!(kind_of(image).is_none());
        }
        for (kind, accepted) in [
            (Kind::Png, true),
            (Kind::Jpeg, true),
            (Kind::Webp, true),
            (Kind::Pdf, false),
            (Kind::Text, false),
        ] {
            let file = MobilePersonalUiaFile::new(String::new(), Some(kind), b"%PDF-".to_vec());
            assert_eq!(file.is_ok(), accepted);
        }
    }

    #[test]
    fn one_byte_over_the_transfer_limit_is_refused() -> Result<(), Box<dyn std::error::Error>> {
        let limit = usize::try_from(personal_uia_file_limits().file_bytes)?;
        assert!(kind_of(&vec![b'a'; limit]).is_some());
        assert!(kind_of(&vec![b'a'; limit + 1]).is_none());
        Ok(())
    }

    #[test]
    fn a_new_file_is_neither_confirmed_nor_uploaded() -> Result<(), MobileError> {
        let file = MobilePersonalUiaFile::new("a.txt".into(), None, b"text".to_vec())?;
        assert_eq!((file.size(), file.confirmed_bytes()), (4, 0));
        assert!(!file.uploaded());
        Ok(())
    }

    #[test]
    fn every_refusal_keeps_its_own_reason() {
        use {AssistantAttachmentRefusal as Wire, MobilePersonalUiaFileRefusal as Shown};
        for (wire, shown) in [
            (Wire::UnsupportedMedia, Shown::UnsupportedMedia),
            (Wire::UnsupportedByModel, Shown::UnsupportedByModel),
            (Wire::ContentMismatch, Shown::ContentMismatch),
            (Wire::DigestMismatch, Shown::DigestMismatch),
            (Wire::TooLarge, Shown::TooLarge),
            (Wire::OffsetMismatch, Shown::OffsetMismatch),
            (Wire::Expired, Shown::Expired),
            (Wire::Unavailable, Shown::Unavailable),
            (Wire::StorageFull, Shown::StorageFull),
        ] {
            assert_eq!(Shown::from(wire), shown);
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod onion_tests {
    use super::{
        MobilePersonalUiaFileStatus as Status, MobilePersonalUiaSendProblem as Problem, *,
    };
    use harw_protocol::uia::{
        AssistantAttachmentId, AssistantAttachmentInfo, AssistantInstanceRef,
        AssistantProviderError,
    };
    use harw_session_remote::ConnectStage;
    use harw_types::ContentDigest;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn key(instance: &str) -> Result<AssistantInstanceKey, serde_json::Error> {
        let instance: AssistantInstanceRef = serde_json::from_value(serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": instance },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
        }))?;
        Ok(instance.key)
    }

    fn id(name: &str) -> AssistantAttachmentId {
        AssistantAttachmentId::from_opaque_digest(ContentDigest::of(name.as_bytes()))
    }

    fn local(name: &str) -> Result<Arc<MobilePersonalUiaFile>, MobileError> {
        MobilePersonalUiaFile::new(name.into(), None, name.as_bytes().to_vec())
    }

    /// Two files with a finished upload for `key`, named "a" and "b".
    fn finished(
        key: &AssistantInstanceKey,
    ) -> Result<Vec<Arc<MobilePersonalUiaFile>>, MobileError> {
        ["a", "b"]
            .into_iter()
            .map(|name| {
                let file = local(name)?;
                *file.finished() = Some(Uploaded {
                    key: key.clone(),
                    reference: AssistantAttachmentRef {
                        id: id(name),
                        digest: ContentDigest::of(b"stored"),
                        bytes: 9,
                    },
                });
                Ok(file)
            })
            .collect()
    }

    fn uploaded(files: &[Arc<MobilePersonalUiaFile>]) -> Vec<bool> {
        files.iter().map(|file| file.uploaded()).collect()
    }

    #[test]
    fn a_message_names_every_file_or_is_refused() -> TestResult {
        let owner = key("assistant")?;
        let mut files = finished(&owner)?;
        let refs = attachment_refs(&files, &owner).map_err(|_| "references")?;
        // The size and digest of the host, not of the local file.
        assert!(refs.iter().map(|file| file.id).eq([id("a"), id("b")]));
        assert!(refs.iter().all(|file| file.bytes == 9));
        assert!(attachment_refs(&files, &key("another")?).is_err());
        files.push(local("c")?);
        assert!(attachment_refs(&files, &owner).is_err());
        assert!(attachment_refs(&[], &owner).is_ok_and(|refs| refs.is_empty()));
        Ok(())
    }

    #[test]
    fn a_removed_upload_is_taken_once_and_only_for_its_assistant() -> TestResult {
        let owner = key("assistant")?;
        let files = finished(&owner)?;
        let file = files.first().ok_or("file")?;
        assert!(file.take_finished(&key("another")?).is_none() && file.uploaded());
        assert!(file.take_finished(&owner).is_some());
        assert!(file.take_finished(&owner).is_none());
        Ok(())
    }

    #[test]
    fn a_refused_file_is_named_and_uploaded_again_only_when_the_host_lost_it() -> TestResult {
        let owner = key("assistant")?;
        for (attachment, reason, index, left) in [
            (
                Some("b"),
                AssistantAttachmentRefusal::UnsupportedByModel,
                Some(1),
                [true, true],
            ),
            (
                Some("b"),
                AssistantAttachmentRefusal::Expired,
                Some(1),
                [true, false],
            ),
            (
                Some("a"),
                AssistantAttachmentRefusal::DigestMismatch,
                Some(0),
                [false, true],
            ),
            (
                None,
                AssistantAttachmentRefusal::Unavailable,
                None,
                [false, false],
            ),
            (
                None,
                AssistantAttachmentRefusal::TooLarge,
                None,
                [true, true],
            ),
        ] {
            let files = finished(&owner)?;
            let problem = settle_files(
                &files,
                &AssistantSubmitV2Outcome::AttachmentRefused {
                    attachment: attachment.map(id),
                    reason,
                },
            );
            let expected = Problem::FileRefused {
                index,
                reason: reason.into(),
            };
            assert!(problem == Some(expected));
            assert_eq!(uploaded(&files), left);
        }
        Ok(())
    }

    #[test]
    fn a_provider_refusal_keeps_its_words_and_releases_bound_files() -> TestResult {
        let owner = key("assistant")?;
        for (message, stored) in [(Some("Too many images"), true), (None, false)] {
            let files = finished(&owner)?;
            let error = AssistantProviderError::new("provider".into(), Some(400), None, message)
                .map_err(|_| "provider error")?;
            let problem = settle_files(
                &files,
                &AssistantSubmitV2Outcome::Failed {
                    user_message: stored.then(|| ItemId::from_str("question")),
                    error,
                },
            );
            let expected = Problem::ProviderRefused {
                provider: "provider".into(),
                status: Some(400),
                message: message.map(str::to_owned),
            };
            assert!(problem == Some(expected));
            assert_eq!(uploaded(&files), [!stored; 2]);
        }
        Ok(())
    }

    #[test]
    fn a_stop_releases_only_stored_files_and_an_unclear_end_nothing() -> TestResult {
        let owner = key("assistant")?;
        for (outcome, left) in [
            (
                AssistantSubmitV2Outcome::Stopped {
                    user_message: Some(ItemId::from_str("question")),
                },
                false,
            ),
            (
                AssistantSubmitV2Outcome::Stopped { user_message: None },
                true,
            ),
            (AssistantSubmitV2Outcome::RefreshRequired, true),
            (AssistantSubmitV2Outcome::Withdrawn, true),
            (AssistantSubmitV2Outcome::QueueFull, true),
        ] {
            let files = finished(&owner)?;
            assert!(settle_files(&files, &outcome).is_none());
            assert_eq!(uploaded(&files), [left; 2]);
        }
        Ok(())
    }

    #[test]
    fn a_message_keeps_the_count_beyond_the_listed_files() -> TestResult {
        let item = ItemId::from_str("question");
        assert!(message_files(&item, 0, Vec::new()).is_none());
        let listed = (0..16)
            .map(|index| AssistantHistoryAttachment {
                attachment: AssistantAttachmentInfo {
                    id: id(&index.to_string()),
                    name: format!("{index}.pdf"),
                    media: AssistantAttachmentMedia::Pdf,
                    bytes: index + 1,
                    digest: ContentDigest::of(b"stored"),
                },
                missing: match index {
                    1 => Some(AssistantAttachmentMissing::Removed),
                    2 => Some(AssistantAttachmentMissing::Unreadable),
                    _ => None,
                },
            })
            .collect();
        let files = message_files(&item, 20, listed).ok_or("files")?;
        let rows = files.listed();
        assert_eq!((files.count(), rows.len()), (20, 16));
        assert!(rows.iter().map(|row| row.missing).take(4).eq([
            None,
            Some(MobilePersonalUiaFileMissing::Removed),
            Some(MobilePersonalUiaFileMissing::Unreadable),
            None,
        ]));
        assert!(files.at(15).is_some_and(|(index, _)| index == 15));
        assert!(files.at(16).is_none());
        Ok(())
    }

    #[test]
    fn only_a_refused_hello_means_unsupported() {
        let status = |stage, kind| dial_failure(&ConnectFailure::new(stage, kind));
        for kind in [
            ConnectFailureKind::AuthorityDenied,
            ConnectFailureKind::UnsupportedRoute,
        ] {
            assert_eq!(status(ConnectStage::SessionHello, kind), Status::Unsupported);
            assert_ne!(status(ConnectStage::Dial, kind), Status::Unsupported);
        }
        for (kind, expected) in [
            (ConnectFailureKind::AuthorityRevoked, Status::Ended),
            (ConnectFailureKind::PinMismatch, Status::Ended),
            (ConnectFailureKind::Cancelled, Status::Ended),
            (ConnectFailureKind::Timeout, Status::Lost),
            (ConnectFailureKind::Unavailable, Status::Lost),
        ] {
            assert_eq!(status(ConnectStage::SessionHello, kind), expected);
        }
    }

    #[test]
    fn a_failed_call_ends_the_access_only_on_a_definite_answer() {
        for (error, expected) in [
            (PortError::Revoked, Status::Ended),
            (PortError::Denied("denied".into()), Status::Ended),
            (PortError::NotFound, Status::Ended),
            (PortError::Busy("busy".into()), Status::Lost),
            (PortError::Transport("lost".into()), Status::Lost),
            (PortError::Protocol("invalid".into()), Status::Lost),
        ] {
            assert_eq!(call_failure(&error), expected);
        }
        assert_eq!(Status::from(MobileError::Disconnected), Status::Ended);
        assert_eq!(Status::from(unavailable()), Status::Lost);
    }

    #[test]
    fn a_gone_file_has_no_bytes_but_an_answer() {
        let gone = content(AssistantRecordedFile::Missing(
            AssistantAttachmentMissing::Removed,
        ));
        assert_eq!(gone.status, Status::Ready);
        assert!(gone.bytes.is_empty());
        assert_eq!(gone.missing, Some(MobilePersonalUiaFileMissing::Removed));
    }
}
