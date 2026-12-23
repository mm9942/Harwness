//! Files and images of a message. A file is checked and cleaned on this device
//! before it can be uploaded. Types that carry content or names have no
//! `Debug`.

use std::sync::Arc;

use harw_config::UiLanguage;
use harw_protocol::{
    ImageFormat,
    uia::{
        AssistantAttachmentInfo, AssistantAttachmentMedia, AssistantAttachmentMissing,
        AssistantAttachmentRefusal, AssistantAttachmentSupport, AssistantProviderError,
        MAX_ASSISTANT_ATTACHMENT_BYTES, MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES,
        MAX_ASSISTANT_ATTACHMENTS,
    },
};
use zeroize::Zeroizing;

use super::super::{FactPick, TurnChoice, clean};
use crate::i18n::{tr_args_for, tr_for};

/// Longest name of a file on the wire, in bytes.
const MAX_NAME_BYTES: usize = 255;
/// Characters of a text file in its one-line description.
const EXCERPT_CHARS: usize = 60;

/// One checked file of this device. Its bytes are exactly what is uploaded.
/// The path it came from is not kept.
#[derive(Clone)]
pub struct LocalFile {
    name: String,
    media: AssistantAttachmentMedia,
    bytes: Arc<Zeroizing<Vec<u8>>>,
    pixels: Option<(u32, u32)>,
}

impl LocalFile {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn media(&self) -> AssistantAttachmentMedia {
        self.media
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap_or(u64::MAX)
    }

    #[must_use]
    pub fn pixels(&self) -> Option<(u32, u32)> {
        self.pixels
    }

    #[must_use]
    pub fn is_image(&self) -> bool {
        image(self.media)
    }

    /// Whether both are the same once read file, not only equal ones.
    #[must_use]
    pub fn same_content(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.bytes, &other.bytes)
    }
}

/// Why this device does not take a file. It never names the path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalIssue {
    /// Not a regular file, reached through a link, or changed while reading.
    Unavailable,
    Empty,
    TooLarge,
    Unsupported,
    /// An image whose metadata cannot be removed with certainty.
    Damaged,
    TooMany,
    TotalTooLarge,
}

/// Reads one selected file of this device.
pub type FileReader = fn(&str) -> Result<LocalFile, LocalIssue>;

/// Where the files of the next message would go. The server confirmed it for
/// this device. `None` was not reported.
#[derive(Clone)]
pub struct FileOffer {
    pub reader: FileReader,
    pub host: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub images: AssistantAttachmentSupport,
    pub documents: AssistantAttachmentSupport,
}

impl FileOffer {
    /// What the selected model does with this file.
    #[must_use]
    pub fn support(&self, file: &LocalFile) -> AssistantAttachmentSupport {
        if file.is_image() {
            self.images
        } else {
            self.documents
        }
    }
}

/// One message with files, exactly as it was on display.
#[derive(Clone)]
pub struct Message {
    pub text: Zeroizing<String>,
    pub facts: Vec<FactPick>,
    pub choice: TurnChoice,
    pub files: Vec<LocalFile>,
    pub review: String,
    /// The text contains a document and needs its review again.
    pub document: bool,
}

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// One file of a recorded message.
    Show {
        item: String,
        index: u16,
    },
    Send(Box<Message>),
}

fn image(media: AssistantAttachmentMedia) -> bool {
    matches!(
        media,
        AssistantAttachmentMedia::Png
            | AssistantAttachmentMedia::Jpeg
            | AssistantAttachmentMedia::Webp
    )
}

/// Decides the type from the content alone and removes the metadata of an
/// image. An image that cannot be cleaned is refused, never passed through.
///
/// # Errors
/// Returns why this file cannot be sent.
pub fn prepare(name: &str, bytes: Zeroizing<Vec<u8>>) -> Result<LocalFile, LocalIssue> {
    let fits = |bytes: &[u8]| {
        u64::try_from(bytes.len()).is_ok_and(|size| size <= MAX_ASSISTANT_ATTACHMENT_BYTES)
    };
    if bytes.is_empty() {
        return Err(LocalIssue::Empty);
    }
    if !fits(&bytes) {
        return Err(LocalIssue::TooLarge);
    }
    let (media, bytes, pixels) = match harw_media::sniff(&bytes) {
        Ok(format) => {
            let media = match format {
                ImageFormat::Png => AssistantAttachmentMedia::Png,
                ImageFormat::Jpeg => AssistantAttachmentMedia::Jpeg,
                ImageFormat::Webp => AssistantAttachmentMedia::Webp,
                ImageFormat::Gif => return Err(LocalIssue::Unsupported),
            };
            let before = harw_media::inspect(&bytes).map_err(|_| LocalIssue::Damaged)?;
            let cleaned = harw_media::sanitize(&bytes, format)
                .map(Zeroizing::new)
                .map_err(|_| LocalIssue::Damaged)?;
            let after = harw_media::inspect(&cleaned).map_err(|_| LocalIssue::Damaged)?;
            if (before.format, before.width, before.height)
                != (after.format, after.width, after.height)
            {
                return Err(LocalIssue::Damaged);
            }
            if !fits(&cleaned) {
                return Err(LocalIssue::TooLarge);
            }
            (media, cleaned, Some((after.width, after.height)))
        }
        Err(_) if bytes.starts_with(b"%PDF-") => (AssistantAttachmentMedia::Pdf, bytes, None),
        Err(_) if !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok() => {
            (AssistantAttachmentMedia::Text, bytes, None)
        }
        Err(_) => return Err(LocalIssue::Unsupported),
    };
    Ok(LocalFile {
        name: clean_name(name),
        media,
        bytes: Arc::new(bytes),
        pixels,
    })
}

/// The last part of a name as the server accepts it. Long names lose
/// characters before their extension.
#[must_use]
pub fn clean_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let kept: String = base
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
        .collect();
    let kept = kept.trim();
    if kept.chars().all(|ch| ch == '.') {
        return "file".into();
    }
    if kept.len() <= MAX_NAME_BYTES {
        return kept.into();
    }
    let extension = kept
        .rfind('.')
        .and_then(|at| kept.get(at..))
        .filter(|extension| extension.len() <= 16)
        .unwrap_or_default();
    let mut end = MAX_NAME_BYTES - extension.len();
    while !kept.is_char_boundary(end) {
        end -= 1;
    }
    let stem = kept.get(..end).unwrap_or_default().trim_end();
    format!("{stem}{extension}")
}

/// Whether `next` fits beside `files`. These bounds protect transport and
/// memory. How many images a model takes is decided by its provider.
///
/// # Errors
/// Returns the bound that would be passed.
pub fn check_total(files: &[LocalFile], next: &LocalFile) -> Result<(), LocalIssue> {
    if files.len() >= MAX_ASSISTANT_ATTACHMENTS {
        return Err(LocalIssue::TooMany);
    }
    total(files)
        .and_then(|sum| sum.checked_add(next.size()))
        .filter(|sum| *sum <= MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES)
        .map(|_| ())
        .ok_or(LocalIssue::TotalTooLarge)
}

/// Size of all files together. `None` is no number a message can have.
#[must_use]
pub fn total(files: &[LocalFile]) -> Option<u64> {
    files
        .iter()
        .try_fold(0_u64, |sum, file| sum.checked_add(file.size()))
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_attachments.title", "Attachments")
}

/// Why this device does not take a file, in plain words.
#[must_use]
pub fn issue(language: UiLanguage, issue: LocalIssue) -> String {
    let text = |key: &str, english: &'static str| tr_for(language, key, english).to_owned();
    match issue {
        LocalIssue::Unavailable => text(
            "uia_attachments.issue_unavailable",
            "The file cannot be read safely. Choose a regular file. Links and files with a second name are not opened.",
        ),
        LocalIssue::Empty => text("uia_attachments.issue_empty", "The file is empty."),
        LocalIssue::TooLarge => tr_args_for(
            language,
            "uia_attachments.issue_too_large",
            "The file is larger than {size}.",
            &[("size", &size_text(language, MAX_ASSISTANT_ATTACHMENT_BYTES))],
        ),
        LocalIssue::Unsupported => text(
            "uia_attachments.issue_unsupported",
            "This file type cannot be sent. PNG, JPEG, WebP, PDF and text are possible.",
        ),
        LocalIssue::Damaged => text(
            "uia_attachments.issue_damaged",
            "This image is damaged. Its location data cannot be removed, so it is not sent.",
        ),
        LocalIssue::TooMany => tr_args_for(
            language,
            "uia_attachments.issue_too_many",
            "A message carries up to {count} files. This limit protects the transport.",
            &[("count", &MAX_ASSISTANT_ATTACHMENTS.to_string())],
        ),
        LocalIssue::TotalTooLarge => tr_args_for(
            language,
            "uia_attachments.issue_total",
            "The files of one message are together larger than {size}.",
            &[(
                "size",
                &size_text(language, MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES),
            )],
        ),
    }
}

/// Why the server refused a file.
#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantAttachmentRefusal) -> &'static str {
    let (key, english) = match reason {
        AssistantAttachmentRefusal::UnsupportedMedia => (
            "uia_attachments.refusal_unsupported_media",
            "The server does not accept this file type.",
        ),
        AssistantAttachmentRefusal::UnsupportedByModel => (
            "uia_attachments.refusal_unsupported_by_model",
            "The selected model does not accept this file. Choose another model or remove the file.",
        ),
        AssistantAttachmentRefusal::ContentMismatch => (
            "uia_attachments.refusal_content_mismatch",
            "The content does not match the file type.",
        ),
        AssistantAttachmentRefusal::DigestMismatch => (
            "uia_attachments.refusal_digest_mismatch",
            "The file arrived changed. Send it again.",
        ),
        AssistantAttachmentRefusal::TooLarge => (
            "uia_attachments.refusal_too_large",
            "The file is too large for the server.",
        ),
        AssistantAttachmentRefusal::OffsetMismatch => (
            "uia_attachments.refusal_offset_mismatch",
            "The upload lost its position. Send the file again.",
        ),
        AssistantAttachmentRefusal::Expired => (
            "uia_attachments.refusal_expired",
            "The upload has expired. Send the file again.",
        ),
        AssistantAttachmentRefusal::Unavailable => (
            "uia_attachments.refusal_unavailable",
            "The server no longer has this file. Send it again.",
        ),
        AssistantAttachmentRefusal::StorageFull => (
            "uia_attachments.refusal_storage_full",
            "The file storage of the server is full.",
        ),
    };
    tr_for(language, key, english)
}

/// Why a recorded file cannot be shown any more.
#[must_use]
pub fn missing(language: UiLanguage, reason: AssistantAttachmentMissing) -> &'static str {
    match reason {
        AssistantAttachmentMissing::Removed => {
            tr_for(language, "uia_attachments.missing_removed", "removed")
        }
        AssistantAttachmentMissing::Unreadable => tr_for(
            language,
            "uia_attachments.missing_unreadable",
            "not readable",
        ),
    }
}

/// What the selected model does with images, or with PDF and text files.
/// Unknown is no refusal.
#[must_use]
pub fn support(
    language: UiLanguage,
    images: bool,
    support: AssistantAttachmentSupport,
) -> &'static str {
    let (key, english) = match (images, support) {
        (true, AssistantAttachmentSupport::Supported) => (
            "uia_attachments.images_supported",
            "The model accepts images.",
        ),
        (true, AssistantAttachmentSupport::Unsupported) => (
            "uia_attachments.images_unsupported",
            "The model does not accept images.",
        ),
        (true, AssistantAttachmentSupport::Unknown) => (
            "uia_attachments.images_unknown",
            "It is unknown whether the model accepts images. You can still send them.",
        ),
        (false, AssistantAttachmentSupport::Supported) => (
            "uia_attachments.documents_supported",
            "PDF and text files are accepted.",
        ),
        (false, AssistantAttachmentSupport::Unsupported) => (
            "uia_attachments.documents_unsupported",
            "PDF and text files are not accepted.",
        ),
        (false, AssistantAttachmentSupport::Unknown) => (
            "uia_attachments.documents_unknown",
            "It is unknown whether PDF and text files are accepted. You can still send them.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn media_name(language: UiLanguage, media: AssistantAttachmentMedia) -> &'static str {
    let (key, english) = match media {
        AssistantAttachmentMedia::Png => ("uia_attachments.media_png", "PNG image"),
        AssistantAttachmentMedia::Jpeg => ("uia_attachments.media_jpeg", "JPEG image"),
        AssistantAttachmentMedia::Webp => ("uia_attachments.media_webp", "WebP image"),
        AssistantAttachmentMedia::Pdf => ("uia_attachments.media_pdf", "PDF"),
        AssistantAttachmentMedia::Text => ("uia_attachments.media_text", "Text"),
    };
    tr_for(language, key, english)
}

/// Bytes, KiB or MiB. A rounded size is never shown as zero.
#[must_use]
pub fn size_text(language: UiLanguage, bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * KIB;
    if bytes < KIB {
        return tr_args_for(
            language,
            "uia_attachments.bytes",
            "{count} bytes",
            &[("count", &bytes.to_string())],
        );
    }
    if bytes < MIB {
        return format!("{} KiB", bytes.div_ceil(KIB));
    }
    let whole = bytes / MIB;
    match bytes % MIB * 10 / MIB {
        0 => format!("{whole} MiB"),
        tenth => {
            let point = match language {
                UiLanguage::German
                | UiLanguage::Spanish
                | UiLanguage::French
                | UiLanguage::Portuguese
                | UiLanguage::Vietnamese => ',',
                _ => '.',
            };
            format!("{whole}{point}{tenth} MiB")
        }
    }
}

/// Text from elsewhere on one line.
fn line(value: &str) -> String {
    clean(value).replace('\n', " ")
}

/// Name, type and size with the pixels or the beginning of the text.
#[must_use]
pub fn describe(language: UiLanguage, file: &LocalFile) -> String {
    let mut text = format!(
        "{} · {} · {}",
        line(&file.name),
        media_name(language, file.media),
        size_text(language, file.size())
    );
    if let Some((width, height)) = file.pixels {
        text.push_str(&format!(" · {width} × {height}"));
    } else if file.media == AssistantAttachmentMedia::Text
        && let Ok(content) = std::str::from_utf8(file.bytes())
    {
        let excerpt: String = content.trim_start().chars().take(EXCERPT_CHARS).collect();
        text.push_str(" · ");
        text.push_str(line(&excerpt).trim_end());
    }
    text
}

/// Name, type and size of a file the server recorded.
#[must_use]
pub fn describe_info(language: UiLanguage, info: &AssistantAttachmentInfo) -> String {
    format!(
        "{} · {} · {}",
        line(&info.name),
        media_name(language, info.media),
        size_text(language, info.bytes)
    )
}

/// Server, provider and model that receive the content.
#[must_use]
pub fn recipient(language: UiLanguage, offer: &FileOffer) -> String {
    let reported = |value: &Option<String>| {
        value.as_deref().map_or_else(
            || tr_for(language, "uia_attachments.not_reported", "not reported").to_owned(),
            line,
        )
    };
    tr_args_for(
        language,
        "uia_attachments.recipient",
        "Goes to {server} · Provider: {provider} · Model: {model}",
        &[
            ("server", &line(&offer.host)),
            ("provider", &reported(&offer.provider)),
            ("model", &reported(&offer.model)),
        ],
    )
}

/// The refusal of the provider in its own words. A missing part stays absent.
#[must_use]
pub fn provider_error(language: UiLanguage, error: &AssistantProviderError) -> String {
    let provider = line(&error.provider);
    let status = error.status.map(|status| status.to_string());
    let message = error.message.as_deref().map(line);
    match (&status, &message) {
        (Some(status), Some(message)) => tr_args_for(
            language,
            "uia_attachments.provider_status_message",
            "{provider} refused the request (HTTP {status}): {message}",
            &[
                ("provider", &provider),
                ("status", status),
                ("message", message),
            ],
        ),
        (Some(status), None) => tr_args_for(
            language,
            "uia_attachments.provider_status",
            "{provider} refused the request (HTTP {status}).",
            &[("provider", &provider), ("status", status)],
        ),
        (None, Some(message)) => tr_args_for(
            language,
            "uia_attachments.provider_message",
            "{provider} refused the request: {message}",
            &[("provider", &provider), ("message", message)],
        ),
        (None, None) => tr_args_for(
            language,
            "uia_attachments.provider_refused",
            "{provider} refused the request.",
            &[("provider", &provider)],
        ),
    }
}

/// The bounds of this program. They are no limit of a model.
#[must_use]
pub fn limits(language: UiLanguage) -> String {
    tr_args_for(
        language,
        "uia_attachments.limits",
        "Protection of transport and memory: up to {count} files per message, {file} each, {total} together.",
        &[
            ("count", &MAX_ASSISTANT_ATTACHMENTS.to_string()),
            ("file", &size_text(language, MAX_ASSISTANT_ATTACHMENT_BYTES)),
            (
                "total",
                &size_text(language, MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES),
            ),
        ],
    )
}

/// Bytes the server confirmed for one file. `index` starts at one.
#[must_use]
pub fn progress(language: UiLanguage, index: usize, count: usize, sent: u64, total: u64) -> String {
    tr_args_for(
        language,
        "uia_attachments.progress",
        "Uploading file {index} of {count} · {sent} of {total}",
        &[
            ("index", &index.to_string()),
            ("count", &count.to_string()),
            ("sent", &size_text(language, sent)),
            ("total", &size_text(language, total)),
        ],
    )
}

/// Shown below the progress in the terminal.
#[must_use]
pub fn cancel_keys(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.cancel_keys",
        "Nothing is sent yet. Ctrl+X cancels the upload.",
    )
}

#[must_use]
pub fn metadata_note(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.metadata",
        "Location and other hidden photo data are removed before the upload.",
    )
}

#[must_use]
pub fn older_server(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.older_server",
        "Nothing was sent. This server does not accept files from this device. Text messages still work.",
    )
}

#[must_use]
pub fn cancelled(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.cancelled",
        "Upload cancelled. Nothing was sent.",
    )
}

/// The end of the send is known, but its result was not shown any more.
#[must_use]
pub fn send_ended(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.send_ended",
        "The send has ended. Load the history to see the result.",
    )
}

#[must_use]
pub fn upload_lost(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.upload_lost",
        "The connection ended during the upload. Nothing was sent.",
    )
}

#[must_use]
pub fn page_changed(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_attachments.page_changed",
        "Nothing was sent. The conversation has changed. Check it and send again.",
    )
}

/// A certain refusal before the message was sent.
#[must_use]
pub fn not_sent(language: UiLanguage, reason: &str) -> String {
    tr_args_for(
        language,
        "uia_attachments.not_sent",
        "Nothing was sent. {reason}",
        &[("reason", reason)],
    )
}

/// Names a file by its position, because its name or path may be private.
/// `number` starts at one.
#[must_use]
pub fn numbered(language: UiLanguage, number: usize, text: &str) -> String {
    tr_args_for(
        language,
        "uia_attachments.numbered",
        "File {number}: {text}",
        &[("number", &number.to_string()), ("text", text)],
    )
}

#[must_use]
pub fn more(language: UiLanguage, count: usize) -> String {
    tr_args_for(
        language,
        "uia_attachments.more",
        "+{count} more",
        &[("count", &count.to_string())],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"GPS-SECRET";

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(body.len())
            .unwrap_or_default()
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn png() -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = Vec::new();
        header.extend_from_slice(&3_u32.to_be_bytes());
        header.extend_from_slice(&2_u32.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend(chunk(b"IHDR", &header));
        out.extend(chunk(b"eXIf", SECRET));
        out.extend(chunk(b"IDAT", b"pixels"));
        out.extend(chunk(b"IEND", b""));
        out
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let length = u16::try_from(body.len() + 2).unwrap_or_default();
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn jpeg() -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend(segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        out.extend(segment(0xE1, &[b"Exif\0\0".as_slice(), SECRET].concat()));
        out.extend(segment(0xDB, &[0; 65]));
        out.extend(segment(0xC2, &[8, 0, 2, 0, 3, 1, 1, 0x11, 0]));
        out.extend(segment(0xC4, &[0; 17]));
        out.extend(segment(0xDA, &[1, 1, 0, 0, 0x3F, 0]));
        out.extend_from_slice(&[1, 2, 3, 0xFF, 0xD9]);
        out
    }

    fn webp() -> Vec<u8> {
        let part = |kind: &[u8; 4], body: &[u8]| {
            let mut out = kind.to_vec();
            out.extend_from_slice(&u32::try_from(body.len()).unwrap_or_default().to_le_bytes());
            out.extend_from_slice(body);
            if body.len() % 2 == 1 {
                out.push(0);
            }
            out
        };
        let mut body = b"WEBP".to_vec();
        body.extend(part(b"VP8X", &[0x0C, 0, 0, 0, 2, 0, 0, 1, 0, 0]));
        // Signature, then fourteen bits each for width and height minus one.
        body.extend(part(b"VP8L", &[0x2F, 0x02, 0x40, 0, 0, 0]));
        body.extend(part(b"EXIF", SECRET));
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&u32::try_from(body.len()).unwrap_or_default().to_le_bytes());
        out.extend(body);
        out
    }

    fn ready(name: &str, bytes: Vec<u8>) -> Option<LocalFile> {
        prepare(name, Zeroizing::new(bytes)).ok()
    }

    fn refused(bytes: Vec<u8>) -> Option<LocalIssue> {
        prepare("x", Zeroizing::new(bytes)).err()
    }

    #[test]
    fn images_keep_their_size_and_lose_hidden_data() -> Result<(), LocalIssue> {
        for (bytes, media) in [
            (png(), AssistantAttachmentMedia::Png),
            (jpeg(), AssistantAttachmentMedia::Jpeg),
            (webp(), AssistantAttachmentMedia::Webp),
        ] {
            assert!(bytes.windows(SECRET.len()).any(|part| part == SECRET));
            // The name claims another type and decides nothing.
            let file = prepare("photo.txt", Zeroizing::new(bytes))?;
            assert_eq!(file.media(), media);
            assert_eq!(file.pixels(), Some((3, 2)), "{media:?}");
            assert!(
                !file
                    .bytes()
                    .windows(SECRET.len())
                    .any(|part| part == SECRET)
            );
        }
        Ok(())
    }

    #[test]
    fn only_complete_known_content_is_taken() {
        assert_eq!(refused(Vec::new()), Some(LocalIssue::Empty));
        assert_eq!(
            refused(b"GIF89a\x01\0\x01\0\0\0\0;".to_vec()),
            Some(LocalIssue::Unsupported)
        );
        let mut damaged = jpeg();
        damaged.truncate(40);
        assert_eq!(refused(damaged), Some(LocalIssue::Damaged));
        assert_eq!(
            refused(b"\0\0\0\x18ftypheic\0\0\0\0".to_vec()),
            Some(LocalIssue::Unsupported)
        );
        assert_eq!(
            refused(vec![0xFF, 0xFE, b'a']),
            Some(LocalIssue::Unsupported)
        );
        let limit = usize::try_from(MAX_ASSISTANT_ATTACHMENT_BYTES).unwrap_or_default();
        assert_eq!(refused(vec![b'a'; limit + 1]), Some(LocalIssue::TooLarge));
        assert!(ready("x", vec![b'a'; limit]).is_some());

        let media = |name: &str, bytes: &[u8]| ready(name, bytes.to_vec()).map(|f| f.media());
        assert_eq!(
            media("photo.png", b"%PDF-1.7\0binary"),
            Some(AssistantAttachmentMedia::Pdf)
        );
        assert_eq!(
            media("photo.png", "grüße".as_bytes()),
            Some(AssistantAttachmentMedia::Text)
        );
    }

    #[test]
    fn a_name_holds_no_path_and_nothing_invisible() {
        for (name, expected) in [
            ("/home/private/photo.png", "photo.png"),
            ("C:\\private\\photo.png", "photo.png"),
            (" a\u{202e}b\n.txt ", "ab.txt"),
            ("..", "file"),
            ("...", "file"),
            ("folder/", "file"),
            ("", "file"),
        ] {
            assert_eq!(clean_name(name), expected);
        }
        let long = clean_name(&format!("{}.jpeg", "ü".repeat(300)));
        assert!(long.len() <= MAX_NAME_BYTES && long.ends_with("ü.jpeg"));
        let plain = clean_name(&"ü".repeat(300));
        assert!(plain.len() <= MAX_NAME_BYTES && plain.len() > MAX_NAME_BYTES - 2);
    }

    #[test]
    fn only_the_transport_bounds_the_files_of_a_message() -> Result<(), LocalIssue> {
        let small = prepare("a", Zeroizing::new(b"a".to_vec()))?;
        let limit = usize::try_from(MAX_ASSISTANT_ATTACHMENT_BYTES).unwrap_or_default();
        let large = prepare("b", Zeroizing::new(vec![b'b'; limit]))?;
        let mut files = vec![small.clone(); MAX_ASSISTANT_ATTACHMENTS - 1];
        assert_eq!(check_total(&files, &small), Ok(()));
        files.push(small.clone());
        assert_eq!(check_total(&files, &small), Err(LocalIssue::TooMany));
        let full = vec![large; 8];
        assert_eq!(total(&full), Some(MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES));
        assert_eq!(check_total(&full, &small), Err(LocalIssue::TotalTooLarge));
        Ok(())
    }

    #[test]
    fn every_refusal_has_its_own_words_in_every_language() {
        let refusals = [
            AssistantAttachmentRefusal::UnsupportedMedia,
            AssistantAttachmentRefusal::UnsupportedByModel,
            AssistantAttachmentRefusal::ContentMismatch,
            AssistantAttachmentRefusal::DigestMismatch,
            AssistantAttachmentRefusal::TooLarge,
            AssistantAttachmentRefusal::OffsetMismatch,
            AssistantAttachmentRefusal::Expired,
            AssistantAttachmentRefusal::Unavailable,
            AssistantAttachmentRefusal::StorageFull,
        ];
        let issues = [
            LocalIssue::Unavailable,
            LocalIssue::Empty,
            LocalIssue::TooLarge,
            LocalIssue::Unsupported,
            LocalIssue::Damaged,
            LocalIssue::TooMany,
            LocalIssue::TotalTooLarge,
        ];
        for language in UiLanguage::ALL {
            let texts: std::collections::HashSet<String> = refusals
                .iter()
                .map(|reason| refusal(language, *reason).to_owned())
                .chain(issues.iter().map(|reason| issue(language, *reason)))
                .collect();
            assert_eq!(texts.len(), refusals.len() + issues.len(), "{language:?}");
            if language != UiLanguage::English {
                for reason in refusals {
                    assert_ne!(
                        refusal(language, reason),
                        refusal(UiLanguage::English, reason)
                    );
                }
            }
        }
    }

    #[test]
    fn a_missing_part_of_a_provider_error_stays_absent() {
        let error = |status, message: Option<&str>| AssistantProviderError {
            provider: "Example".into(),
            status,
            retry_after_secs: None,
            message: message.map(str::to_owned),
        };
        let text = |status, message| provider_error(UiLanguage::English, &error(status, message));
        assert_eq!(
            text(Some(400), Some("too many\nimages")),
            "Example refused the request (HTTP 400): too many images"
        );
        assert_eq!(
            text(Some(400), None),
            "Example refused the request (HTTP 400)."
        );
        assert_eq!(text(None, Some("no")), "Example refused the request: no");
        assert_eq!(text(None, None), "Example refused the request.");
    }

    #[test]
    fn sizes_are_short_and_never_zero() {
        for (bytes, expected) in [
            (1, "1 bytes"),
            (1025, "2 KiB"),
            (8 * 1024 * 1024, "8 MiB"),
            (1024 * 1024 * 3 / 2, "1.5 MiB"),
        ] {
            assert_eq!(size_text(UiLanguage::English, bytes), expected);
        }
        assert_eq!(
            size_text(UiLanguage::German, 1024 * 1024 * 3 / 2),
            "1,5 MiB"
        );
    }
}
