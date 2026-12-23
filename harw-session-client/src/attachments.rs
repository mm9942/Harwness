//! File and image attachments: the staged upload before a `turn.submit` and
//! the verified read of what a transcript refers to.
//!
//! # The rule
//! The host decides how much of a file it already holds. [`FileUpload`] is a
//! small state machine around that: `file.begin` names the file by its digest
//! and answers with an offset, every chunk answers with the next one, and
//! `file.finish` answers with the reference a submit may name. All three are
//! idempotent, so after a lost answer or on a new connection the client calls
//! [`FileUpload::restart`] and continues at the offset the host reports. No
//! byte is lost and none is stored twice.
//!
//! [`perform`] makes one request at a time and owns everything it needs. All
//! progress lives in [`FileUpload`], so dropping the future loses nothing.
//!
//! What comes back is checked, never trusted: [`FileDownload`] and
//! [`verify_media`] compare length and digest with the transcript reference.
//!
//! # Limits
//! This module reads only from a source the client already opened and awaits
//! only the port it is given. It opens no path, spawns nothing and sets no
//! deadline. Neither `Debug` nor `Display` shows content or a digest.

use std::fmt;
use std::future::Future;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use harw_protocol::session_wire::{
    FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams, FileReadResult,
    FileUploadState, MAX_SESSION_FILE_BYTES, MediaGetResult, SESSION_FILE_CHUNK_BYTES,
    SessionFileRef, SubmitImage, features,
};
use harw_protocol::{ImageFormat, MediaRef, PortError, SessionPort};
use harw_types::{ContentDigest, ItemId, SessionId};
use sha2::{Digest, Sha256};

/// Longest file name the host accepts (bytes).
const MAX_NAME_BYTES: usize = 255;

/// Enough leading bytes to recognise every image format.
const HEAD_BYTES: usize = 12;

const READ_BUFFER_BYTES: usize = 64 * 1024;

const CHUNK_BYTES: u64 = SESSION_FILE_CHUNK_BYTES as u64;

/// Features a client asks for when it can attach files and images.
#[must_use]
pub fn attachment_features() -> [&'static str; 4] {
    [
        features::SESSION_FILES_V1,
        features::IMAGES,
        features::STAGED_IMAGES_V1,
        features::MEDIA,
    ]
}

/// What a host granted of [`attachment_features`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttachmentGrants {
    /// Files can be uploaded and read back.
    pub files: bool,
    /// Uploaded files can be submitted as images.
    pub images: bool,
    /// The bytes of a transcript image can be read back.
    pub media: bool,
}

impl AttachmentGrants {
    /// Reads the grants from the feature list of a hello answer.
    #[must_use]
    pub fn from_features(granted: &[String]) -> Self {
        let has = |name: &str| granted.iter().any(|feature| feature == name);
        let files = has(features::SESSION_FILES_V1);
        Self {
            files,
            images: files && has(features::IMAGES) && has(features::STAGED_IMAGES_V1),
            media: has(features::MEDIA),
        }
    }
}

/// Why an attachment was not read, sent or accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentError {
    /// The name is empty, too long or holds control characters.
    InvalidName,
    /// The file is larger than the wire allows.
    TooLarge,
    /// The file changed while it was read.
    SourceChanged,
    /// The file cannot be read.
    Unreadable,
    /// The host answered for another file or an impossible position.
    InvalidTransfer,
    /// The received bytes are not the ones the transcript refers to.
    DigestMismatch,
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidName => "the file name cannot be sent",
            Self::TooLarge => "the file is larger than 256 MiB",
            Self::SourceChanged => "the file changed while it was read",
            Self::Unreadable => "the file cannot be read",
            Self::InvalidTransfer => "the host answered with an unexpected file position",
            Self::DigestMismatch => "the received bytes do not match the transcript",
        })
    }
}

impl std::error::Error for AttachmentError {}

/// Why one upload request failed.
#[derive(Debug)]
pub enum UploadFailure {
    /// The host or the connection refused it.
    Port(PortError),
    /// The local file could not be read as announced.
    Local(AttachmentError),
}

impl fmt::Display for UploadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port(error) => error.fmt(f),
            Self::Local(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for UploadFailure {}

/// An opened file or a buffer an attachment is read from.
pub trait AttachmentSource: Read + Seek + Send {}

impl<T: Read + Seek + Send> AttachmentSource for T {}

/// How an attachment is submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    /// As a prompt image (`turn.submit` `images`).
    Image,
    /// As a file (`turn.submit` `files`).
    File,
}

/// A local attachment with everything `file.begin` announces.
pub struct LocalAttachment {
    name: String,
    mime: &'static str,
    kind: AttachmentKind,
    size_bytes: u64,
    sha256: String,
    source: Mutex<Box<dyn AttachmentSource>>,
}

impl fmt::Debug for LocalAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalAttachment")
            .field("name", &self.name)
            .field("mime", &self.mime)
            .field("size_bytes", &self.size_bytes)
            .finish_non_exhaustive()
    }
}

impl LocalAttachment {
    /// Reads `source` once to learn its size, digest and kind. Blocking: the
    /// whole file is hashed.
    ///
    /// Only the last component of `name` is used, and it is never changed: a
    /// name the host would refuse is an error here.
    ///
    /// # Errors
    /// [`AttachmentError`] for an unusable name, a file above the wire limit
    /// and a source that is unreadable or changes while it is read.
    pub fn read(
        source: impl AttachmentSource + 'static,
        name: &str,
    ) -> Result<Self, AttachmentError> {
        let name = file_name(name)?;
        let mut source: Box<dyn AttachmentSource> = Box::new(source);
        let size_bytes = source.seek(SeekFrom::End(0)).map_err(unreadable)?;
        if size_bytes > MAX_SESSION_FILE_BYTES {
            return Err(AttachmentError::TooLarge);
        }
        source.seek(SeekFrom::Start(0)).map_err(unreadable)?;
        let mut hash = Sha256::new();
        let mut head = Vec::with_capacity(HEAD_BYTES);
        let mut buffer = vec![0_u8; READ_BUFFER_BYTES];
        let mut remaining = size_bytes;
        while remaining > 0 {
            let wanted = usize::try_from(remaining)
                .unwrap_or(READ_BUFFER_BYTES)
                .min(READ_BUFFER_BYTES);
            let part = &mut buffer[..wanted];
            source.read_exact(part).map_err(unreadable)?;
            if head.len() < HEAD_BYTES {
                head.extend(part.iter().take(HEAD_BYTES - head.len()));
            }
            hash.update(&*part);
            remaining -= wanted as u64;
        }
        if source.read(&mut buffer[..1]).map_err(unreadable)? != 0 {
            return Err(AttachmentError::SourceChanged);
        }
        let format = image_format(&head);
        Ok(Self {
            mime: format.map_or_else(|| file_mime(&name), ImageFormat::mime),
            kind: if format.is_some() {
                AttachmentKind::Image
            } else {
                AttachmentKind::File
            },
            name,
            size_bytes,
            sha256: hex(&hash.finalize()),
            source: Mutex::new(source),
        })
    }

    /// The file name as sent.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The media type, for images from their content.
    #[must_use]
    pub fn mime(&self) -> &str {
        self.mime
    }

    /// How it is submitted.
    #[must_use]
    pub fn kind(&self) -> AttachmentKind {
        self.kind
    }

    /// The size in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    /// Lowercase hexadecimal SHA-256 of the content.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    fn chunk(&self, offset: u64, len: usize) -> Result<Vec<u8>, AttachmentError> {
        let mut source = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        source.seek(SeekFrom::Start(offset)).map_err(unreadable)?;
        let mut bytes = vec![0_u8; len];
        source.read_exact(&mut bytes).map_err(unreadable)?;
        Ok(bytes)
    }
}

/// The next request of a [`FileUpload`].
#[derive(Clone, PartialEq, Eq)]
pub enum UploadStep {
    /// Announce the file; the host answers where to continue.
    Begin,
    /// Send `len` bytes from `offset`.
    Chunk {
        /// First byte.
        offset: u64,
        /// Number of bytes.
        len: usize,
    },
    /// Close the upload.
    Finish,
    /// Nothing left; the reference a submit may name.
    Done(SessionFileRef),
}

/// The host's answer to one step.
#[derive(Clone, PartialEq, Eq)]
pub enum UploadReply {
    /// Answer to begin and chunk.
    State(FileUploadState),
    /// Answer to finish.
    Finished(SessionFileRef),
}

/// Progress of one file towards the host. Holds no connection.
pub struct FileUpload {
    local: Arc<LocalAttachment>,
    session: SessionId,
    file_id: Option<String>,
    offset: u64,
    done: Option<SessionFileRef>,
}

impl fmt::Debug for FileUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileUpload")
            .field("local", &self.local)
            .field("offset", &self.offset)
            .field("done", &self.done.is_some())
            .finish_non_exhaustive()
    }
}

impl FileUpload {
    /// An upload of `local` into `session` that has not begun.
    #[must_use]
    pub fn new(local: Arc<LocalAttachment>, session: SessionId) -> Self {
        Self {
            local,
            session,
            file_id: None,
            offset: 0,
            done: None,
        }
    }

    /// The file being uploaded.
    #[must_use]
    pub fn local(&self) -> &LocalAttachment {
        &self.local
    }

    /// Bytes the host confirmed.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// What to request next.
    #[must_use]
    pub fn step(&self) -> UploadStep {
        if let Some(file) = &self.done {
            return UploadStep::Done(file.clone());
        }
        if self.file_id.is_none() {
            return UploadStep::Begin;
        }
        match self.local.size_bytes.saturating_sub(self.offset) {
            0 => UploadStep::Finish,
            remaining => UploadStep::Chunk {
                offset: self.offset,
                len: usize::try_from(remaining.min(CHUNK_BYTES))
                    .unwrap_or(SESSION_FILE_CHUNK_BYTES),
            },
        }
    }

    /// Takes the answer to the current [`Self::step`]. The host may already
    /// hold more than was sent; it never holds less.
    ///
    /// # Errors
    /// [`AttachmentError::InvalidTransfer`] for an answer that does not belong
    /// to this step. The state is unchanged then.
    pub fn apply(&mut self, reply: UploadReply) -> Result<(), AttachmentError> {
        let size = self.local.size_bytes;
        match (self.step(), reply) {
            (UploadStep::Begin, UploadReply::State(state))
                if !state.file_id.is_empty() && state.offset <= size =>
            {
                self.file_id = Some(state.file_id);
                self.offset = state.offset;
                Ok(())
            }
            (UploadStep::Chunk { offset, len }, UploadReply::State(state))
                if self.file_id.as_deref() == Some(state.file_id.as_str())
                    && state.offset >= offset.saturating_add(len as u64)
                    && state.offset <= size =>
            {
                self.offset = state.offset;
                Ok(())
            }
            (UploadStep::Finish, UploadReply::Finished(file)) if self.matches(&file) => {
                self.done = Some(file);
                Ok(())
            }
            _ => Err(AttachmentError::InvalidTransfer),
        }
    }

    /// Announce the file again and continue where the host stands. For a lost
    /// answer and for a new connection. A finished upload stays finished.
    pub fn restart(&mut self) {
        self.file_id = None;
        self.offset = 0;
    }

    fn matches(&self, file: &SessionFileRef) -> bool {
        self.file_id.as_deref() == Some(file.file_id.as_str())
            && file.name == self.local.name
            && file.mime == self.local.mime
            && file.size_bytes == self.local.size_bytes
            && file.sha256 == self.local.sha256
    }
}

/// Makes the request of the current step. Owns everything it needs and changes
/// nothing: the caller hands the answer to [`FileUpload::apply`].
pub fn perform(
    port: Arc<dyn SessionPort>,
    upload: &FileUpload,
) -> impl Future<Output = Result<UploadReply, UploadFailure>> + Send + 'static + use<> {
    let step = upload.step();
    let local = Arc::clone(&upload.local);
    let session_id = upload.session.clone();
    let file_id = upload.file_id.clone().unwrap_or_default();
    async move {
        let reply = match step {
            UploadStep::Begin => port
                .file_begin(FileBeginParams {
                    session_id,
                    name: local.name.clone(),
                    mime: local.mime.to_owned(),
                    size_bytes: local.size_bytes,
                    sha256: local.sha256.clone(),
                })
                .await
                .map(UploadReply::State),
            UploadStep::Chunk { offset, len } => {
                // Read before the await: the lock is released by then.
                let bytes = local.chunk(offset, len).map_err(UploadFailure::Local)?;
                port.file_chunk(FileChunkParams {
                    session_id,
                    file_id,
                    offset,
                    data_b64: STANDARD.encode(bytes),
                })
                .await
                .map(UploadReply::State)
            }
            UploadStep::Finish => port
                .file_finish(FileFinishParams {
                    session_id,
                    file_id,
                })
                .await
                .map(UploadReply::Finished),
            UploadStep::Done(file) => Ok(UploadReply::Finished(file)),
        };
        reply.map_err(UploadFailure::Port)
    }
}

/// Splits finished uploads into the `images` and `files` of a submit, each in
/// the given order.
#[must_use]
pub fn submit_attachments(
    uploads: impl IntoIterator<Item = (AttachmentKind, SessionFileRef)>,
) -> (Vec<SubmitImage>, Vec<String>) {
    let (mut images, mut files) = (Vec::new(), Vec::new());
    for (kind, file) in uploads {
        match kind {
            AttachmentKind::Image => images.push(SubmitImage::staged(file.mime, file.file_id)),
            AttachmentKind::File => files.push(file.file_id),
        }
    }
    (images, files)
}

/// Progress of reading one transcript file back.
pub struct FileDownload {
    session: SessionId,
    item: ItemId,
    index: u32,
    expected: SessionFileRef,
    offset: u64,
    digest: Sha256,
}

impl fmt::Debug for FileDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileDownload")
            .field("name", &self.expected.name)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

impl FileDownload {
    /// A read of file `index` of transcript item `item`, which refers to it as
    /// `expected`.
    #[must_use]
    pub fn new(session: SessionId, item: ItemId, index: u32, expected: SessionFileRef) -> Self {
        Self {
            session,
            item,
            index,
            expected,
            offset: 0,
            digest: Sha256::new(),
        }
    }

    /// The next request.
    #[must_use]
    pub fn request(&self) -> FileReadParams {
        FileReadParams {
            session_id: self.session.clone(),
            item_id: self.item.clone(),
            attachment_index: self.index,
            offset: self.offset,
        }
    }

    /// Bytes received so far.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Checks one part and returns its bytes.
    ///
    /// # Errors
    /// [`AttachmentError::InvalidTransfer`] for another file, position or
    /// length than requested, or for invalid base64.
    pub fn accept(&mut self, result: FileReadResult) -> Result<Vec<u8>, AttachmentError> {
        if result.file != self.expected || result.offset != self.offset {
            return Err(AttachmentError::InvalidTransfer);
        }
        let bytes = STANDARD
            .decode(result.data_b64)
            .map_err(|_| AttachmentError::InvalidTransfer)?;
        let wanted = self
            .expected
            .size_bytes
            .saturating_sub(self.offset)
            .min(CHUNK_BYTES);
        if bytes.len() as u64 != wanted {
            return Err(AttachmentError::InvalidTransfer);
        }
        self.digest.update(&bytes);
        self.offset += wanted;
        Ok(bytes)
    }

    /// Start over at the first byte: a new connection does not continue a
    /// read of the old one.
    pub fn restart(&mut self) {
        self.offset = 0;
        self.digest = Sha256::new();
    }

    /// Whether every byte was received. The digest is still unchecked.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.offset == self.expected.size_bytes
    }

    /// Confirms that the received bytes are the referenced file.
    ///
    /// # Errors
    /// [`AttachmentError::DigestMismatch`] when they are not, or when some are
    /// missing.
    pub fn finish(self) -> Result<(), AttachmentError> {
        if self.is_complete() && hex(&self.digest.finalize()) == self.expected.sha256 {
            Ok(())
        } else {
            Err(AttachmentError::DigestMismatch)
        }
    }
}

/// Checks a `media.get` answer against the transcript reference and returns the
/// image bytes.
///
/// # Errors
/// [`AttachmentError::InvalidTransfer`] for another type or length or invalid
/// base64, [`AttachmentError::DigestMismatch`] for other bytes.
pub fn verify_media(media: &MediaRef, result: MediaGetResult) -> Result<Vec<u8>, AttachmentError> {
    if result.mime != media.mime() {
        return Err(AttachmentError::InvalidTransfer);
    }
    let bytes = STANDARD
        .decode(result.data_b64)
        .map_err(|_| AttachmentError::InvalidTransfer)?;
    if bytes.len() as u64 != media.bytes() {
        return Err(AttachmentError::InvalidTransfer);
    }
    if ContentDigest::of(&bytes) != *media.digest() {
        return Err(AttachmentError::DigestMismatch);
    }
    Ok(bytes)
}

fn unreadable(error: std::io::Error) -> AttachmentError {
    if error.kind() == ErrorKind::UnexpectedEof {
        AttachmentError::SourceChanged
    } else {
        AttachmentError::Unreadable
    }
}

fn file_name(path: &str) -> Result<String, AttachmentError> {
    let name = path
        .rsplit(std::path::is_separator)
        .next()
        .unwrap_or_default()
        .trim();
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(AttachmentError::InvalidName);
    }
    Ok(name.to_owned())
}

/// The image format by content. A name proves nothing.
fn image_format(head: &[u8]) -> Option<ImageFormat> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some(ImageFormat::Jpeg)
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

/// The media type of a file that is no supported image, by extension.
fn file_mime(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    text
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::test_support::{TestResult, ctx, ensure};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest of the image";

    fn local(bytes: Vec<u8>, name: &str) -> TestResult<LocalAttachment> {
        LocalAttachment::read(Cursor::new(bytes), name).map_err(ctx("local attachment"))
    }

    fn upload(bytes: Vec<u8>) -> TestResult<FileUpload> {
        Ok(FileUpload::new(
            Arc::new(local(bytes, "notes.txt")?),
            SessionId::from_str("s-1"),
        ))
    }

    fn state(file_id: &str, offset: u64) -> UploadReply {
        UploadReply::State(FileUploadState {
            file_id: file_id.into(),
            offset,
        })
    }

    fn reference(upload: &FileUpload, file_id: &str) -> SessionFileRef {
        SessionFileRef {
            file_id: file_id.into(),
            name: upload.local().name().to_owned(),
            mime: upload.local().mime().to_owned(),
            size_bytes: upload.local().size_bytes(),
            sha256: upload.local().sha256().to_owned(),
        }
    }

    /// Two and a half chunks whose bytes differ by position.
    fn long() -> Vec<u8> {
        (0..SESSION_FILE_CHUNK_BYTES * 5 / 2)
            .map(|index| u8::try_from(index % 251).unwrap_or_default())
            .collect()
    }

    #[test]
    fn known_digests_and_a_name_without_its_folder() -> TestResult {
        let empty = local(Vec::new(), "a/b/empty.txt")?;
        ensure(empty.name() == "empty.txt", "last component")?;
        ensure(empty.size_bytes() == 0, "empty size")?;
        ensure(
            empty.sha256() == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "digest of nothing",
        )?;
        ensure(
            local(b"abc".to_vec(), "abc")?.sha256()
                == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "digest of abc",
        )
    }

    #[test]
    fn a_name_the_host_would_refuse_is_an_error() -> TestResult {
        let long = "n".repeat(MAX_NAME_BYTES + 1);
        for name in ["", "  ", "folder/", "a\nb.txt", "a\u{7}", long.as_str()] {
            ensure(
                LocalAttachment::read(Cursor::new(Vec::new()), name).err()
                    == Some(AttachmentError::InvalidName),
                name,
            )?;
        }
        ensure(
            local(Vec::new(), " plan b.txt ")?.name() == "plan b.txt",
            "trimmed name",
        )
    }

    #[test]
    fn content_and_not_the_name_makes_an_image() -> TestResult {
        for (bytes, mime) in [
            (PNG, "image/png"),
            (b"\xff\xd8\xff\xe0".as_slice(), "image/jpeg"),
            (b"GIF87a".as_slice(), "image/gif"),
            (b"GIF89a".as_slice(), "image/gif"),
            (b"RIFF\x01\x02\x03\x04WEBPVP8 ".as_slice(), "image/webp"),
        ] {
            let image = local(bytes.to_vec(), "picture.txt")?;
            ensure(image.kind() == AttachmentKind::Image, mime)?;
            ensure(image.mime() == mime, mime)?;
        }
        for (name, mime) in [
            ("fake.png", "application/octet-stream"),
            ("notes.MD", "text/markdown"),
            ("report.pdf", "application/pdf"),
            ("Makefile", "application/octet-stream"),
        ] {
            let file = local(b"RIFF is only text here".to_vec(), name)?;
            ensure(file.kind() == AttachmentKind::File, name)?;
            ensure(file.mime() == mime, name)?;
        }
        Ok(())
    }

    #[test]
    fn debug_output_names_the_file_but_not_its_content_or_digest() -> TestResult {
        let upload = upload(b"private words".to_vec())?;
        let shown = format!("{upload:?}");
        ensure(shown.contains("notes.txt"), "name is shown")?;
        ensure(!shown.contains("private"), "content is hidden")?;
        ensure(!shown.contains(upload.local().sha256()), "digest is hidden")
    }

    #[test]
    fn the_host_decides_where_an_upload_continues() -> TestResult {
        let bytes = long();
        let mut upload = upload(bytes.clone())?;
        ensure(upload.step() == UploadStep::Begin, "begins")?;
        upload.apply(state("f", 7)).map_err(ctx("resumed begin"))?;
        ensure(
            upload.step()
                == UploadStep::Chunk {
                    offset: 7,
                    len: SESSION_FILE_CHUNK_BYTES,
                },
            "continues at the reported offset",
        )?;
        let ahead = CHUNK_BYTES * 2;
        upload.apply(state("f", ahead)).map_err(ctx("host ahead"))?;
        ensure(upload.offset() == ahead, "jumps forward")?;
        let size = bytes.len() as u64;
        upload.apply(state("f", size)).map_err(ctx("last chunk"))?;
        ensure(upload.step() == UploadStep::Finish, "finishes")?;
        let file = reference(&upload, "f");
        upload
            .apply(UploadReply::Finished(file.clone()))
            .map_err(ctx("finish"))?;
        upload.restart();
        ensure(
            upload.step() == UploadStep::Done(file),
            "stays finished after a restart",
        )
    }

    #[test]
    fn answers_for_another_file_or_position_are_refused() -> TestResult {
        let size = long().len() as u64;
        for reply in [state("", 0), state("f", size + 1)] {
            let mut upload = upload(long())?;
            ensure(
                upload.apply(reply) == Err(AttachmentError::InvalidTransfer),
                "begin",
            )?;
            ensure(upload.step() == UploadStep::Begin, "begin unchanged")?;
        }
        for reply in [
            state("other", CHUNK_BYTES),
            state("f", CHUNK_BYTES - 1),
            state("f", size + 1),
        ] {
            let mut upload = upload(long())?;
            upload.apply(state("f", 0)).map_err(ctx("begin"))?;
            ensure(
                upload.apply(reply) == Err(AttachmentError::InvalidTransfer),
                "chunk",
            )?;
            ensure(upload.offset() == 0, "chunk unchanged")?;
        }
        Ok(())
    }

    #[test]
    fn a_wrong_final_reference_never_completes() -> TestResult {
        let mut upload = upload(b"abc".to_vec())?;
        upload.apply(state("f", 3)).map_err(ctx("begin"))?;
        let right = reference(&upload, "f");
        for wrong in [
            SessionFileRef {
                file_id: "g".into(),
                ..right.clone()
            },
            SessionFileRef {
                name: "other.txt".into(),
                ..right.clone()
            },
            SessionFileRef {
                mime: "text/html".into(),
                ..right.clone()
            },
            SessionFileRef {
                size_bytes: 4,
                ..right.clone()
            },
            SessionFileRef {
                sha256: "00".repeat(32),
                ..right.clone()
            },
        ] {
            ensure(
                upload.apply(UploadReply::Finished(wrong)) == Err(AttachmentError::InvalidTransfer),
                "wrong reference",
            )?;
            ensure(upload.step() == UploadStep::Finish, "still unfinished")?;
        }
        Ok(())
    }

    #[test]
    fn an_empty_file_is_begun_and_finished() -> TestResult {
        let mut upload = upload(Vec::new())?;
        upload.apply(state("f", 0)).map_err(ctx("begin"))?;
        ensure(upload.step() == UploadStep::Finish, "no chunk")
    }

    #[test]
    fn a_restart_in_the_middle_loses_and_doubles_no_byte() -> TestResult {
        let bytes = long();
        let mut upload = upload(bytes.clone())?;
        let mut stored = Vec::new();
        let mut restarted = false;
        upload.apply(state("f", 0)).map_err(ctx("begin"))?;
        while let UploadStep::Chunk { offset, len } = upload.step() {
            ensure(offset == stored.len() as u64, "next missing byte")?;
            stored.extend(upload.local().chunk(offset, len).map_err(ctx("chunk"))?);
            if restarted {
                upload
                    .apply(state("g", stored.len() as u64))
                    .map_err(ctx("chunk reply"))?;
            } else {
                // The answer to the first chunk is lost with its connection,
                // and the host names the upload differently afterwards.
                restarted = true;
                upload.restart();
                ensure(upload.step() == UploadStep::Begin, "announces again")?;
                upload
                    .apply(state("g", stored.len() as u64))
                    .map_err(ctx("second begin"))?;
            }
        }
        ensure(stored == bytes, "every byte once")?;
        ensure(upload.step() == UploadStep::Finish, "complete")
    }

    #[test]
    fn a_shorter_source_is_a_change_and_not_an_end() -> TestResult {
        let file = local(b"abc".to_vec(), "a.txt")?;
        ensure(
            file.chunk(2, 2) == Err(AttachmentError::SourceChanged),
            "short read",
        )
    }

    #[test]
    fn images_and_files_keep_their_order() -> TestResult {
        let upload = upload(b"abc".to_vec())?;
        let (images, files) = submit_attachments(
            [
                (AttachmentKind::File, "a"),
                (AttachmentKind::Image, "b"),
                (AttachmentKind::File, "c"),
                (AttachmentKind::Image, "d"),
            ]
            .map(|(kind, id)| (kind, reference(&upload, id))),
        );
        ensure(files == ["a", "c"], "files")?;
        let ids: Vec<_> = images
            .iter()
            .filter_map(|image| image.file_id.as_deref())
            .collect();
        ensure(ids == ["b", "d"], "images")
    }

    fn download(bytes: &[u8]) -> TestResult<(FileDownload, SessionFileRef)> {
        let upload = upload(bytes.to_vec())?;
        let file = reference(&upload, "f");
        Ok((
            FileDownload::new(
                SessionId::from_str("s-1"),
                ItemId::from_str("i-1"),
                0,
                file.clone(),
            ),
            file,
        ))
    }

    fn part(file: &SessionFileRef, offset: u64, bytes: &[u8]) -> FileReadResult {
        FileReadResult {
            file: file.clone(),
            offset,
            data_b64: STANDARD.encode(bytes),
        }
    }

    #[test]
    fn a_download_returns_exactly_the_referenced_bytes() -> TestResult {
        let bytes = long();
        let (mut download, file) = download(&bytes)?;
        let mut received = Vec::new();
        while !download.is_complete() {
            let offset = download.request().offset;
            let start = usize::try_from(offset).map_err(ctx("offset"))?;
            let end = bytes.len().min(start + SESSION_FILE_CHUNK_BYTES);
            received.extend(
                download
                    .accept(part(&file, offset, &bytes[start..end]))
                    .map_err(ctx("part"))?,
            );
        }
        ensure(received == bytes, "content")?;
        download.finish().map_err(ctx("digest"))
    }

    #[test]
    fn a_download_with_other_length_position_or_digest_is_refused() -> TestResult {
        let (mut download, file) = download(b"abc")?;
        for wrong in [
            part(&file, 0, b"ab"),
            part(&file, 0, b"abcd"),
            part(&file, 1, b"bc"),
            part(
                &SessionFileRef {
                    file_id: "g".into(),
                    ..file.clone()
                },
                0,
                b"abc",
            ),
            FileReadResult {
                file: file.clone(),
                offset: 0,
                data_b64: "YWJj\n".into(),
            },
        ] {
            ensure(
                download.accept(wrong) == Err(AttachmentError::InvalidTransfer),
                "wrong part",
            )?;
        }
        download
            .accept(part(&file, 0, b"abd"))
            .map_err(ctx("right length"))?;
        ensure(
            download.finish() == Err(AttachmentError::DigestMismatch),
            "wrong bytes",
        )
    }

    #[test]
    fn media_is_checked_by_type_length_and_digest() -> TestResult {
        let media = MediaRef::new(
            ContentDigest::of(PNG),
            ImageFormat::Png,
            PNG.len() as u64,
            1,
            1,
        )
        .map_err(ctx("media reference"))?;
        let answer = |mime: &str, bytes: &[u8]| MediaGetResult {
            mime: mime.into(),
            data_b64: STANDARD.encode(bytes),
        };
        ensure(
            verify_media(&media, answer("image/png", PNG)).as_deref() == Ok(PNG),
            "right image",
        )?;
        let mut other = PNG.to_vec();
        other.reverse();
        for (mime, bytes) in [
            ("image/gif", PNG),
            ("image/png", &PNG[1..]),
            ("image/png", other.as_slice()),
        ] {
            ensure(
                verify_media(&media, answer(mime, bytes)).is_err(),
                "wrong image",
            )?;
        }
        Ok(())
    }

    #[test]
    fn images_need_all_three_upload_features() -> TestResult {
        let grants = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
            AttachmentGrants::from_features(&names)
        };
        ensure(
            grants(&attachment_features())
                == AttachmentGrants {
                    files: true,
                    images: true,
                    media: true,
                },
            "everything",
        )?;
        ensure(
            !grants(&[features::IMAGES, features::STAGED_IMAGES_V1]).images,
            "no file upload",
        )?;
        ensure(
            !grants(&[features::IMAGES, features::SESSION_FILES_V1]).images,
            "inline images only",
        )?;
        ensure(grants(&[]) == AttachmentGrants::default(), "nothing")
    }
}
