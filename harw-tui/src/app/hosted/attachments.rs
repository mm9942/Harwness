//! Files and images on a hosted attachment: the `@path` mentions of a draft,
//! their upload, and saving what the transcript refers to.
//!
//! [`Transfer`] is the part the fullscreen driver and the line client share. It
//! runs one request at a time and keeps all progress outside that request, so a
//! renewed connection continues at the position the host reports. It never
//! submits a message: its owner does that once, after every file is there.
//!
//! Only paths the local user names are opened, under the rules of
//! [`crate::mention`]. Names from the host never choose a file to read, and a
//! save never overwrites one.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use harw_config::UiLanguage;
use harw_protocol::items::UserMessageItem;
use harw_protocol::session_wire::{
    FileReadResult, MAX_MEDIA_GET_BYTES, MAX_SESSION_FILE_BYTES, MAX_SUBMIT_FILES, MediaGetParams,
    MediaGetResult, SessionFileRef, SubmitImage,
};
use harw_protocol::{MediaRef, PortError, SessionPort};
use harw_session_client::{
    AttachmentError, AttachmentGrants, AttachmentKind, FileDownload, FileUpload, LocalAttachment,
    UploadFailure, UploadReply, UploadStep, perform, submit_attachments, verify_media,
};

use crate::mention::{MentionError, OpenedMention, looks_like_path, mention_tokens, open_mention};

use super::*;

/// Deadline of one file request. Expiry counts as a transport failure.
const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Repeated requests without progress before a transfer fails.
const MAX_STALLED: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(250);

/// Names tried when a file with the wanted name exists.
const MAX_NAME_TRIES: u32 = 99;

// ---------------------------------------------------------------------------
// Mentions of a draft
// ---------------------------------------------------------------------------

/// The files a draft mentions, in order and without duplicates.
#[derive(Default)]
pub(crate) struct Mentions {
    pub(crate) files: Vec<OpenedMention>,
    /// Mentions that look like a path but name no file. They stay text.
    pub(crate) missing: Vec<String>,
}

/// A mention that must not be sent. The whole draft stays with the user.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MentionRefusal {
    Mention(String, MentionError),
    TooLarge(String),
}

/// Opens every file `text` mentions below `root`. The text itself keeps its
/// `@path`; no content is ever placed in it.
pub(crate) fn resolve_mentions(
    text: &str,
    root: Option<&Path>,
) -> Result<Mentions, MentionRefusal> {
    let mut found = Mentions::default();
    for token in mention_tokens(text) {
        let path = token.strip_prefix("full:").unwrap_or(token);
        let opened = match root {
            Some(root) => open_mention(path, root),
            None if looks_like_path(token) => Err(MentionError::Unreadable),
            None => Err(MentionError::NotFound),
        };
        match opened {
            Ok(file) if file.size > MAX_SESSION_FILE_BYTES => {
                return Err(MentionRefusal::TooLarge(file.relative));
            }
            Ok(file) => {
                if !found
                    .files
                    .iter()
                    .any(|known| known.canonical == file.canonical)
                {
                    found.files.push(file);
                }
            }
            Err(MentionError::NotFound) if looks_like_path(token) => {
                found.missing.push(token.to_owned());
            }
            Err(MentionError::NotFound) => {}
            // Without a readable folder even an ordinary `@name` cannot be
            // judged. It is no file attempt unless something has that name.
            Err(MentionError::Unreadable)
                if !looks_like_path(token)
                    && !root.is_some_and(|root| root.join(path).exists()) => {}
            Err(error) => return Err(MentionRefusal::Mention(token.to_owned(), error)),
        }
    }
    Ok(found)
}

impl MentionRefusal {
    pub(crate) fn text(&self, language: UiLanguage) -> String {
        let (key, english, name) = match self {
            Self::TooLarge(name) => return too_large(language, name),
            Self::Mention(name, MentionError::Denied) => (
                "dialogs.attach_denied",
                "{name} is blocked (secret, key or .git). Nothing was sent.",
                name,
            ),
            Self::Mention(name, MentionError::OutsideRoot) => (
                "dialogs.attach_outside",
                "{name} is outside the current directory. Nothing was sent.",
                name,
            ),
            Self::Mention(name, _) => return unreadable(language, name),
        };
        tr_args_for(language, key, english, &[("name", &sanitize_inline(name))])
    }
}

/// The note for a mention that is sent as ordinary text.
pub(crate) fn missing_text(language: UiLanguage, name: &str) -> String {
    tr_args_for(
        language,
        "dialogs.attach_missing",
        "{name} was not found and is sent as plain text.",
        &[("name", &sanitize_inline(name))],
    )
}

fn unreadable(language: UiLanguage, name: &str) -> String {
    tr_args_for(
        language,
        "dialogs.attach_unreadable",
        "{name} is not a regular file, changed, or cannot be read. Nothing was sent.",
        &[("name", &sanitize_inline(name))],
    )
}

fn too_large(language: UiLanguage, name: &str) -> String {
    tr_args_for(
        language,
        "dialogs.attach_too_large",
        "{name} is larger than {limit}. Nothing was sent.",
        &[
            ("name", &sanitize_inline(name)),
            ("limit", &size_label(MAX_SESSION_FILE_BYTES)),
        ],
    )
}

fn size_label(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    match bytes {
        0..KIB => format!("{bytes} B"),
        KIB..MIB => format!("{} KiB", bytes.div_ceil(KIB)),
        _ if bytes.is_multiple_of(MIB) => format!("{} MiB", bytes / MIB),
        _ => format!("{:.1} MiB", bytes as f64 / MIB as f64),
    }
}

// ---------------------------------------------------------------------------
// Attachments of the transcript
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Origin {
    File {
        item: ItemId,
        index: u32,
        file: SessionFileRef,
    },
    Image(MediaRef),
}

/// One attachment of a transcript message, under the number shown to the user.
#[derive(Clone)]
pub(crate) struct ShownAttachment {
    number: usize,
    origin: Origin,
}

impl ShownAttachment {
    /// The host's name of a file. An image has none on the wire.
    fn name(&self) -> String {
        match &self.origin {
            Origin::File { file, .. } => file.name.clone(),
            Origin::Image(media) => {
                format!("image-{}.{}", self.number, media.format().extension())
            }
        }
    }

    pub(crate) fn line(&self, language: UiLanguage) -> String {
        let (mime, size) = match &self.origin {
            Origin::File { file, .. } => (sanitize_inline(&file.mime), file.size_bytes),
            Origin::Image(media) => (media.mime().to_owned(), media.bytes()),
        };
        tr_args_for(
            language,
            "dialogs.attach_line",
            "Attachment {number}: {name} ({mime}, {size})",
            &[
                ("number", &self.number.to_string()),
                ("name", &sanitize_inline(&self.name())),
                ("mime", &mime),
                ("size", &size_label(size)),
            ],
        )
    }
}

/// The attachments shown so far. Replay repeats items, so each counts once.
#[derive(Default)]
pub(crate) struct ShownAttachments {
    items: HashSet<ItemId>,
    entries: Vec<ShownAttachment>,
}

impl ShownAttachments {
    /// Adds the attachments of `message` and returns the new ones.
    pub(crate) fn add(&mut self, message: &UserMessageItem) -> &[ShownAttachment] {
        let known = self.entries.len();
        let media = message.content.iter().filter_map(|part| match part {
            ContentPart::Media { media, .. } => Some(Origin::Image(media.clone())),
            _ => None,
        });
        let files = message.files.iter().zip(0_u32..).map(|(file, index)| {
            let item = message.id.clone();
            let file = file.clone();
            Origin::File { item, index, file }
        });
        let mut origins = files.chain(media).peekable();
        if origins.peek().is_some() && self.items.insert(message.id.clone()) {
            for origin in origins {
                let number = self.entries.len() + 1;
                self.entries.push(ShownAttachment { number, origin });
            }
        }
        &self.entries[known..]
    }

    fn get(&self, number: usize) -> Option<&ShownAttachment> {
        self.entries.get(number.checked_sub(1)?)
    }
}

// ---------------------------------------------------------------------------
// `/attachments`
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AttachmentCommand {
    List,
    Cancel,
    Save(usize),
    Usage,
}

impl AttachmentCommand {
    pub(crate) fn parse(argument: &str) -> Self {
        let mut words = argument.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (None, ..) => Self::List,
            (Some("cancel"), None, _) => Self::Cancel,
            (Some("save"), Some(number), None) => number.parse().map_or(Self::Usage, Self::Save),
            _ => Self::Usage,
        }
    }
}

pub(crate) fn usage_text(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "dialogs.attach_usage",
        "Usage: /attachments, /attachments cancel, /attachments save <number>",
    )
}

fn none_text(language: UiLanguage) -> &'static str {
    tr_for(language, "dialogs.attach_none", "No attachments.")
}

/// What `/attachments` lists for the transcript.
pub(crate) fn list_lines(language: UiLanguage, shown: &ShownAttachments) -> Vec<String> {
    if shown.entries.is_empty() {
        return vec![none_text(language).to_owned()];
    }
    shown.entries.iter().map(|one| one.line(language)).collect()
}

/// Finds attachment `number` and the place to save it, or the text that says
/// why not.
pub(crate) fn save_target(
    language: UiLanguage,
    shown: &ShownAttachments,
    number: usize,
    root: Option<&Path>,
) -> Result<(ShownAttachment, SaveTarget), String> {
    let Some(attachment) = shown.get(number) else {
        return Err(if shown.entries.is_empty() {
            none_text(language).to_owned()
        } else {
            usage_text(language).to_owned()
        });
    };
    match SaveTarget::new(root, &attachment.name()) {
        Ok(target) => Ok((attachment.clone(), target)),
        Err(reason) => Err(TransferNote::SaveFailed { number, reason }.text(language)),
    }
}

// ---------------------------------------------------------------------------
// Notes
// ---------------------------------------------------------------------------

/// Why a transfer stopped. The text of the host or system stays as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    Text(String),
    /// `media.get` returns no image of this size.
    ImageTooLarge,
    NotOffered,
    Name,
    /// The host's answer does not fit the file.
    Answer,
    NamesTaken,
    /// The current directory was unavailable at start.
    NoFolder,
}

impl Reason {
    fn text(&self, language: UiLanguage) -> String {
        let (key, english) = match self {
            Self::Text(text) => return sanitize_inline(text),
            Self::ImageTooLarge => {
                return tr_args_for(
                    language,
                    "dialogs.attach_reason_image_size",
                    "the host only returns images up to {limit}",
                    &[("limit", &size_label(MAX_MEDIA_GET_BYTES))],
                );
            }
            Self::NotOffered => (
                "dialogs.attach_reason_not_offered",
                "this host does not offer reading it on this connection",
            ),
            Self::Name => ("dialogs.attach_reason_name", "the file name cannot be used"),
            Self::Answer => (
                "dialogs.attach_reason_answer",
                "the host's answer does not match the file",
            ),
            Self::NamesTaken => (
                "dialogs.attach_reason_taken",
                "every free file name is already taken",
            ),
            Self::NoFolder => (
                "dialogs.attach_reason_folder",
                "the current directory is unavailable",
            ),
        };
        tr_for(language, key, english).to_owned()
    }
}

/// What a transfer reports. Untranslated, because the driver has no language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TransferNote {
    Progress {
        name: String,
        percent: u8,
    },
    Failed {
        name: String,
        reason: Reason,
    },
    Unreadable {
        name: String,
    },
    TooLarge {
        name: String,
    },
    Cancelled,
    Interrupted,
    Busy,
    FilesUnsupported,
    ImagesUnsupported,
    TooMany {
        limit: usize,
    },
    Saved {
        path: String,
    },
    SaveFailed {
        number: usize,
        reason: Reason,
    },
    /// Every file is uploaded; the message is on its way.
    Ended,
}

impl TransferNote {
    pub(crate) fn text(&self, language: UiLanguage) -> String {
        let (key, english) = match self {
            Self::Progress { name, percent } => {
                return tr_args_for(
                    language,
                    "dialogs.attach_progress",
                    "uploading {name} {percent}%",
                    &[
                        ("name", &sanitize_inline(name)),
                        ("percent", &percent.to_string()),
                    ],
                );
            }
            Self::Failed { name, reason } => {
                return tr_args_for(
                    language,
                    "dialogs.attach_failed",
                    "Upload of {name} failed: {reason}. Nothing was sent.",
                    &[
                        ("name", &sanitize_inline(name)),
                        ("reason", &reason.text(language)),
                    ],
                );
            }
            Self::Unreadable { name } => return unreadable(language, name),
            Self::TooLarge { name } => return too_large(language, name),
            Self::TooMany { limit } => {
                return tr_args_for(
                    language,
                    "dialogs.attach_too_many",
                    "A message can carry at most {limit} files. Nothing was sent.",
                    &[("limit", &limit.to_string())],
                );
            }
            Self::Saved { path } => {
                return tr_args_for(
                    language,
                    "dialogs.attach_saved",
                    "Saved as {path}.",
                    &[("path", &sanitize_inline(path))],
                );
            }
            Self::SaveFailed { number, reason } => {
                return tr_args_for(
                    language,
                    "dialogs.attach_save_failed",
                    "Attachment {number} was not saved: {reason}",
                    &[
                        ("number", &number.to_string()),
                        ("reason", &reason.text(language)),
                    ],
                );
            }
            Self::Cancelled => (
                "dialogs.attach_cancelled",
                "Transfer cancelled. Nothing was sent.",
            ),
            Self::Interrupted => (
                "dialogs.attach_interrupted",
                "The connection ended during the upload. Nothing was sent; send again to continue it.",
            ),
            Self::Busy => (
                "dialogs.attach_busy",
                "A transfer is still running. Use /attachments cancel to stop it.",
            ),
            Self::FilesUnsupported => (
                "dialogs.attach_unsupported",
                "This host did not offer file attachments on this connection. Nothing was sent.",
            ),
            Self::ImagesUnsupported => (
                "dialogs.attach_images_unsupported",
                "This host did not offer image uploads on this connection. Nothing was sent.",
            ),
            Self::Ended => return String::new(),
        };
        tr_for(language, key, english).to_owned()
    }

    /// Whether the transfer goes on after this note.
    fn keeps_running(&self) -> bool {
        matches!(self, Self::Progress { .. } | Self::Busy)
    }
}

// ---------------------------------------------------------------------------
// Saving
// ---------------------------------------------------------------------------

/// Where an attachment is saved: a new file in a fixed directory.
#[derive(Clone)]
pub(crate) struct SaveTarget {
    folder: PathBuf,
    name: String,
}

impl SaveTarget {
    /// The host's `name` is untrusted: only its last component counts, and it
    /// never hides the file or replaces one.
    fn new(root: Option<&Path>, name: &str) -> Result<Self, Reason> {
        let folder = root.ok_or(Reason::NoFolder)?.to_owned();
        let name: String = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .trim()
            .chars()
            .map(|c| if c.is_control() { '_' } else { c })
            .collect();
        if matches!(name.as_str(), "" | "." | "..") {
            return Err(Reason::Name);
        }
        let name = if name.starts_with('.') {
            format!("_{name}")
        } else {
            name
        };
        Ok(Self { folder, name })
    }

    fn create(&self) -> std::io::Result<Partial> {
        let path = self.folder.join(format!(
            ".harw-attachment-{}.part",
            SessionId::new().as_str()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        Ok(Partial { path, file })
    }

    /// Gives the complete temporary file its first free name.
    fn publish(&self, partial: &Partial) -> Result<String, Reason> {
        for number in 0..=MAX_NAME_TRIES {
            let name = numbered(&self.name, number);
            match fs::hard_link(&partial.path, self.folder.join(&name)) {
                Ok(()) => return Ok(name),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(Reason::Text(error.to_string())),
            }
        }
        Err(Reason::NamesTaken)
    }
}

fn numbered(name: &str, number: u32) -> String {
    match name.rsplit_once('.') {
        _ if number == 0 => name.to_owned(),
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({number}).{extension}"),
        _ => format!("{name} ({number})"),
    }
}

/// The temporary file of a save. It disappears with this value.
struct Partial {
    path: PathBuf,
    file: fs::File,
}

impl Partial {
    /// Offset 0 starts over, so nothing of an earlier attempt remains.
    fn write(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        if offset == 0 {
            self.file.set_len(0)?;
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// The transfer
// ---------------------------------------------------------------------------

type Step = std::pin::Pin<Box<dyn Future<Output = StepResult> + Send>>;

/// The answer to one step of a [`Transfer`].
pub(crate) struct StepResult(Answer);

enum Answer {
    Read(Result<LocalAttachment, AttachmentError>),
    Uploaded(Result<UploadReply, UploadFailure>),
    Created(std::io::Result<Partial>),
    Part(Result<FileReadResult, PortError>),
    Image(Result<MediaGetResult, PortError>),
    Written(std::io::Result<()>),
    Published(Result<String, Reason>),
}

/// What to do after a step.
pub(crate) enum Outcome {
    /// The next step runs. Holds the progress when it changed.
    Running(Option<TransferNote>),
    /// Every file is on the host, in message order.
    Uploaded {
        images: Vec<SubmitImage>,
        files: Vec<String>,
    },
    /// Finished without a message to send.
    Ended(TransferNote),
    /// The host revoked access.
    Revoked,
}

struct Upload {
    opened: Vec<OpenedMention>,
    prepared: Vec<Arc<LocalAttachment>>,
    finished: Vec<(AttachmentKind, SessionFileRef)>,
    current: Option<FileUpload>,
}

struct Save {
    shown: ShownAttachment,
    target: SaveTarget,
    partial: Option<Arc<Mutex<Partial>>>,
    /// Files only; an image arrives in one answer.
    download: Option<FileDownload>,
    complete: bool,
    /// The connection changed while a part was written.
    rewind: bool,
}

enum Job {
    Upload(Upload),
    Save(Save),
}

/// One running upload or save. It belongs to a session, not to a connection.
pub(crate) struct Transfer {
    port: Arc<dyn SessionPort>,
    session: SessionId,
    grants: AttachmentGrants,
    job: Job,
    step: Option<Step>,
    /// The running step only touches local files and outlives a connection.
    local: bool,
    stalled: u32,
    /// Furthest confirmed position of the current file.
    furthest: u64,
    shown: Option<(usize, u8)>,
}

impl Transfer {
    /// Prepares the upload of `files`. [`Self::start`] begins it.
    pub(crate) fn upload(
        port: Arc<dyn SessionPort>,
        session: SessionId,
        grants: AttachmentGrants,
        files: Vec<OpenedMention>,
    ) -> Result<Self, TransferNote> {
        if !grants.files {
            return Err(TransferNote::FilesUnsupported);
        }
        Ok(Self::new(
            port,
            session,
            grants,
            Job::Upload(Upload {
                opened: files,
                prepared: Vec::new(),
                finished: Vec::new(),
                current: None,
            }),
        ))
    }

    /// Prepares saving `shown` to `target`.
    pub(crate) fn save(
        port: Arc<dyn SessionPort>,
        session: SessionId,
        grants: AttachmentGrants,
        shown: ShownAttachment,
        target: SaveTarget,
    ) -> Result<Self, TransferNote> {
        let refused = match &shown.origin {
            Origin::File { .. } if !grants.files => Some(Reason::NotOffered),
            Origin::Image(_) if !grants.media => Some(Reason::NotOffered),
            Origin::Image(media) if media.bytes() > MAX_MEDIA_GET_BYTES => {
                Some(Reason::ImageTooLarge)
            }
            _ => None,
        };
        if let Some(reason) = refused {
            let number = shown.number;
            return Err(TransferNote::SaveFailed { number, reason });
        }
        let download = match &shown.origin {
            Origin::File { item, index, file } => Some(FileDownload::new(
                session.clone(),
                item.clone(),
                *index,
                file.clone(),
            )),
            Origin::Image(_) => None,
        };
        Ok(Self::new(
            port,
            session,
            grants,
            Job::Save(Save {
                shown,
                target,
                partial: None,
                download,
                complete: false,
                rewind: false,
            }),
        ))
    }

    fn new(
        port: Arc<dyn SessionPort>,
        session: SessionId,
        grants: AttachmentGrants,
        job: Job,
    ) -> Self {
        Self {
            port,
            session,
            grants,
            job,
            step: None,
            local: false,
            stalled: 0,
            furthest: 0,
            shown: None,
        }
    }

    pub(crate) fn runs_on(&self, port: &Arc<dyn SessionPort>) -> bool {
        Arc::ptr_eq(&self.port, port)
    }

    pub(crate) fn start(&mut self) -> Outcome {
        self.schedule(Duration::ZERO)
    }

    /// Waits for the running step. Cancel-safe: the step stays stored until it
    /// has answered, because dropping a request ends its side connection.
    pub(crate) async fn next(&mut self) -> StepResult {
        match self.step.as_mut() {
            Some(step) => {
                let result = step.await;
                self.step = None;
                result
            }
            None => std::future::pending().await,
        }
    }

    /// Continues on another connection of the same session. Only staging and
    /// reads are repeated there, from the position the host reports.
    pub(crate) fn rebind(&mut self, port: Arc<dyn SessionPort>) -> Outcome {
        self.port = port;
        self.stalled = 0;
        if self.local && self.step.is_some() {
            if let Job::Save(save) = &mut self.job {
                save.rewind = true;
            }
            return Outcome::Running(None);
        }
        self.step = None;
        self.restart();
        self.schedule(Duration::ZERO)
    }

    /// Takes the answer of the last step and starts the next one.
    pub(crate) fn advance(&mut self, result: StepResult) -> Outcome {
        let applied = match (&mut self.job, result.0) {
            (Job::Upload(upload), Answer::Read(read)) => upload.prepared(read, self.grants),
            (Job::Upload(upload), Answer::Uploaded(Ok(reply))) => upload.applied(reply),
            (Job::Upload(upload), Answer::Uploaded(Err(UploadFailure::Local(error)))) => {
                Err(upload.failed(error))
            }
            (Job::Upload(_), Answer::Uploaded(Err(UploadFailure::Port(error))))
            | (Job::Save(_), Answer::Part(Err(error)) | Answer::Image(Err(error))) => {
                return self.retry(error);
            }
            (Job::Save(save), Answer::Created(Ok(partial))) => {
                save.partial = Some(Arc::new(Mutex::new(partial)));
                Ok(0)
            }
            (Job::Save(save), Answer::Part(Ok(part))) => {
                let accepted = save.download.as_mut().and_then(|download| {
                    let offset = download.offset();
                    Some((offset, download.accept(part).ok()?))
                });
                let Some((offset, bytes)) = accepted else {
                    return Outcome::Ended(save.failed(Reason::Answer));
                };
                return self.write(offset, bytes);
            }
            (Job::Save(save), Answer::Image(Ok(image))) => {
                let bytes = match &save.shown.origin {
                    Origin::Image(media) => verify_media(media, image).ok(),
                    Origin::File { .. } => None,
                };
                let Some(bytes) = bytes else {
                    return Outcome::Ended(save.failed(Reason::Answer));
                };
                save.complete = true;
                return self.write(0, bytes);
            }
            (Job::Save(save), Answer::Written(Ok(()))) => {
                let offset = save.download.as_ref().map_or(0, FileDownload::offset);
                if std::mem::take(&mut save.rewind) {
                    save.restart();
                }
                Ok(offset)
            }
            (Job::Save(save), Answer::Created(Err(error)) | Answer::Written(Err(error))) => {
                Err(save.failed(Reason::Text(error.to_string())))
            }
            (Job::Save(_), Answer::Published(Ok(path))) => Err(TransferNote::Saved { path }),
            (Job::Save(save), Answer::Published(Err(reason))) => Err(save.failed(reason)),
            // A job only ever starts its own steps.
            (Job::Upload(_), _) => Err(TransferNote::Cancelled),
            (Job::Save(save), _) => Err(save.failed(Reason::Answer)),
        };
        match applied {
            Ok(offset) => {
                if offset > self.furthest {
                    self.furthest = offset;
                    self.stalled = 0;
                }
                self.schedule(Duration::ZERO)
            }
            Err(note) => Outcome::Ended(note),
        }
    }

    /// Staging is idempotent and reads change nothing, so a lost answer or a
    /// forgotten upload is asked for again. Any other refusal is final.
    fn retry(&mut self, error: PortError) -> Outcome {
        match error {
            PortError::Revoked => Outcome::Revoked,
            PortError::Transport(_) | PortError::NotFound if self.stalled < MAX_STALLED => {
                let delay = RETRY_DELAY * (1 << self.stalled);
                self.stalled += 1;
                self.restart();
                self.schedule(delay)
            }
            error => {
                let reason = Reason::Text(match error {
                    // The host's own words, without the category around them.
                    PortError::Transport(text)
                    | PortError::Denied(text)
                    | PortError::Protocol(text)
                    | PortError::Busy(text) => text,
                    other => other.to_string(),
                });
                Outcome::Ended(match &self.job {
                    Job::Upload(upload) => TransferNote::Failed {
                        name: upload.name(),
                        reason,
                    },
                    Job::Save(save) => save.failed(reason),
                })
            }
        }
    }

    fn restart(&mut self) {
        match &mut self.job {
            Job::Upload(upload) => {
                if let Some(current) = upload.current.as_mut() {
                    current.restart();
                }
            }
            Job::Save(save) => save.restart(),
        }
    }

    fn schedule(&mut self, delay: Duration) -> Outcome {
        match &mut self.job {
            Job::Upload(_) => self.schedule_upload(delay),
            Job::Save(_) => self.schedule_save(delay),
        }
    }

    fn schedule_upload(&mut self, delay: Duration) -> Outcome {
        let Job::Upload(upload) = &mut self.job else {
            return Outcome::Running(None);
        };
        if let Some(mention) = upload.opened.get(upload.prepared.len()) {
            let name = mention.relative.clone();
            // The original handle stays here to notice a later change.
            let Ok(file) = mention.file.try_clone() else {
                return Outcome::Ended(TransferNote::Unreadable { name });
            };
            self.step = Some(Box::pin(async move {
                let read = tokio::task::spawn_blocking(move || LocalAttachment::read(file, &name));
                StepResult(Answer::Read(
                    read.await.unwrap_or(Err(AttachmentError::Unreadable)),
                ))
            }));
            self.local = true;
            return Outcome::Running(None);
        }
        let current = loop {
            let index = upload.finished.len();
            let (Some(local), Some(mention)) =
                (upload.prepared.get(index), upload.opened.get(index))
            else {
                let (images, files) = submit_attachments(std::mem::take(&mut upload.finished));
                return Outcome::Uploaded { images, files };
            };
            let current = upload
                .current
                .get_or_insert_with(|| FileUpload::new(Arc::clone(local), self.session.clone()));
            if let UploadStep::Done(file) = current.step() {
                upload.finished.push((local.kind(), file));
                upload.current = None;
                self.furthest = 0;
                self.stalled = 0;
                continue;
            }
            if !mention.unchanged() {
                let name = mention.relative.clone();
                return Outcome::Ended(TransferNote::Unreadable { name });
            }
            break current;
        };
        let size = current.local().size_bytes();
        let percent = (self.furthest.min(size) * 100)
            .checked_div(size)
            .and_then(|percent| u8::try_from(percent).ok())
            .unwrap_or(0);
        let name = current.local().name().to_owned();
        let request = perform(Arc::clone(&self.port), current);
        self.step = Some(Box::pin(async move {
            StepResult(Answer::Uploaded(
                requested(delay, request)
                    .await
                    .unwrap_or_else(|expired| Err(UploadFailure::Port(expired))),
            ))
        }));
        self.local = false;
        let shown = (upload.finished.len(), percent);
        Outcome::Running(
            (self.shown.replace(shown) != Some(shown))
                .then_some(TransferNote::Progress { name, percent }),
        )
    }

    fn schedule_save(&mut self, delay: Duration) -> Outcome {
        let Job::Save(save) = &mut self.job else {
            return Outcome::Running(None);
        };
        let Some(partial) = save.partial.clone() else {
            let target = save.target.clone();
            self.step = Some(Box::pin(async move {
                let created = tokio::task::spawn_blocking(move || target.create()).await;
                StepResult(Answer::Created(
                    created.unwrap_or_else(|_| Err(std::io::Error::other("file task ended"))),
                ))
            }));
            self.local = true;
            return Outcome::Running(None);
        };
        if save
            .download
            .as_ref()
            .map_or(save.complete, FileDownload::is_complete)
        {
            // An image was verified when it arrived.
            let verified = save
                .download
                .take()
                .is_none_or(|file| file.finish().is_ok());
            if !verified {
                return Outcome::Ended(save.failed(Reason::Answer));
            }
            save.partial = None;
            let target = save.target.clone();
            self.step = Some(Box::pin(async move {
                let published = tokio::task::spawn_blocking(move || {
                    let partial = partial.lock().unwrap_or_else(PoisonError::into_inner);
                    target.publish(&partial)
                })
                .await;
                StepResult(Answer::Published(published.unwrap_or_else(|_| {
                    Err(Reason::Text("file task ended".to_owned()))
                })))
            }));
            self.local = true;
            return Outcome::Running(None);
        }
        let port = Arc::clone(&self.port);
        let step: Step = match (&save.download, &save.shown.origin) {
            (Some(download), _) => {
                let params = download.request();
                Box::pin(async move {
                    let part = requested(delay, port.file_read(params)).await;
                    StepResult(Answer::Part(part.unwrap_or_else(Err)))
                })
            }
            (None, Origin::Image(media)) => {
                let params = MediaGetParams {
                    session_id: self.session.clone(),
                    media: media.clone(),
                };
                Box::pin(async move {
                    let image = requested(delay, port.media_get(params)).await;
                    StepResult(Answer::Image(image.unwrap_or_else(Err)))
                })
            }
            (None, Origin::File { .. }) => {
                return Outcome::Ended(save.failed(Reason::Answer));
            }
        };
        self.step = Some(step);
        self.local = false;
        Outcome::Running(None)
    }

    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> Outcome {
        let Job::Save(save) = &mut self.job else {
            return Outcome::Running(None);
        };
        let Some(partial) = save.partial.clone() else {
            return Outcome::Ended(save.failed(Reason::Answer));
        };
        self.step = Some(Box::pin(async move {
            let written = tokio::task::spawn_blocking(move || {
                partial
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .write(offset, &bytes)
            })
            .await;
            StepResult(Answer::Written(
                written.unwrap_or_else(|_| Err(std::io::Error::other("file task ended"))),
            ))
        }));
        self.local = true;
        Outcome::Running(None)
    }
}

/// One file request after `delay`, with its own deadline.
async fn requested<T>(delay: Duration, request: impl Future<Output = T>) -> Result<T, PortError> {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    tokio::time::timeout(FILE_REQUEST_TIMEOUT, request)
        .await
        .map_err(|_| PortError::Transport("file request deadline elapsed".into()))
}

impl Upload {
    fn name(&self) -> String {
        self.opened
            .get(self.finished.len())
            .map(|mention| mention.relative.clone())
            .unwrap_or_default()
    }

    /// Takes one hashed file. The last one decides whether anything is sent.
    fn prepared(
        &mut self,
        read: Result<LocalAttachment, AttachmentError>,
        grants: AttachmentGrants,
    ) -> Result<u64, TransferNote> {
        let Some(mention) = self.opened.get(self.prepared.len()) else {
            return Err(TransferNote::Cancelled);
        };
        let name = mention.relative.clone();
        match read {
            Ok(local) if mention.unchanged() => self.prepared.push(Arc::new(local)),
            Ok(_) => return Err(TransferNote::Unreadable { name }),
            Err(error) => return Err(local_failure(name, error)),
        }
        if self.prepared.len() == self.opened.len() {
            let of = |kind| {
                self.prepared
                    .iter()
                    .filter(|local| local.kind() == kind)
                    .count()
            };
            if of(AttachmentKind::File) > MAX_SUBMIT_FILES {
                return Err(TransferNote::TooMany {
                    limit: MAX_SUBMIT_FILES,
                });
            }
            if of(AttachmentKind::Image) > 0 && !grants.images {
                return Err(TransferNote::ImagesUnsupported);
            }
        }
        Ok(0)
    }

    fn applied(&mut self, reply: UploadReply) -> Result<u64, TransferNote> {
        let applied = match self.current.as_mut() {
            Some(current) => current.apply(reply).map(|()| current.offset()),
            None => Err(AttachmentError::InvalidTransfer),
        };
        applied.map_err(|error| self.failed(error))
    }

    fn failed(&self, error: AttachmentError) -> TransferNote {
        local_failure(self.name(), error)
    }
}

fn local_failure(name: String, error: AttachmentError) -> TransferNote {
    match error {
        AttachmentError::TooLarge => TransferNote::TooLarge { name },
        AttachmentError::SourceChanged | AttachmentError::Unreadable => {
            TransferNote::Unreadable { name }
        }
        AttachmentError::InvalidName => TransferNote::Failed {
            name,
            reason: Reason::Name,
        },
        AttachmentError::InvalidTransfer | AttachmentError::DigestMismatch => {
            TransferNote::Failed {
                name,
                reason: Reason::Answer,
            }
        }
    }
}

impl Save {
    /// A new connection serves a read only from its first byte. Bytes that
    /// already arrived completely are kept.
    fn restart(&mut self) {
        if let Some(download) = self.download.as_mut()
            && !download.is_complete()
        {
            download.restart();
        }
    }

    fn failed(&self, reason: Reason) -> TransferNote {
        TransferNote::SaveFailed {
            number: self.shown.number,
            reason,
        }
    }
}

// ---------------------------------------------------------------------------
// The fullscreen view
// ---------------------------------------------------------------------------

/// Attachment state of the fullscreen view. The draft is the only list of
/// pending files: deleting a mention removes its attachment.
pub(super) struct Attachments {
    /// The directory of the client, fixed at start.
    root: Option<PathBuf>,
    candidates: Option<Vec<String>>,
    open: bool,
    text: String,
    cursor: usize,
    pending: Vec<(String, u64)>,
    label: Option<String>,
    shown: ShownAttachments,
}

impl Attachments {
    pub(super) fn new() -> Self {
        Self::at(std::env::current_dir().ok())
    }

    pub(super) fn at(root: Option<PathBuf>) -> Self {
        Self {
            root,
            candidates: None,
            open: false,
            text: String::new(),
            cursor: 0,
            pending: Vec::new(),
            label: None,
            shown: ShownAttachments::default(),
        }
    }

    pub(super) fn root(&self) -> Option<PathBuf> {
        self.root.clone()
    }

    /// Another transcript: nothing shown or running so far belongs to it.
    pub(super) fn reset(&mut self) {
        self.label = None;
        self.shown = ShownAttachments::default();
    }

    /// Follows the composer. Without a local sandbox the shared composer opens
    /// no mention popup, so it is rebuilt here, but only after a change: a
    /// moved selection and a dismissed popup stay as they are.
    pub(super) fn sync(&mut self, app: &mut ChatApp, key: Option<KeyEvent>) {
        let text = app.interaction.input.text();
        let cursor = editor_cursor_byte(&app.interaction.input);
        let edited = self.text != text;
        if edited || self.cursor != cursor {
            let accepted = self.open
                && key.is_some_and(|key| {
                    key.modifiers.is_empty() && matches!(key.code, KeyCode::Enter | KeyCode::Tab)
                });
            self.cursor = cursor;
            if edited {
                self.text = text.to_owned();
                self.pending = self.mentioned(&app.interaction.input.submission_text());
            }
            if !accepted {
                self.rebuild(app);
            }
        }
        self.open = app.interaction.mention_popup.is_some();
        if !self.open {
            self.candidates = None;
        }
    }

    fn rebuild(&mut self, app: &mut ChatApp) {
        let query = if app.interaction.command_popup.is_some()
            || app.interaction.input.is_browsing_history()
        {
            None
        } else {
            current_mention_query(&self.text, self.cursor).map(|(_, query)| query.to_owned())
        };
        app.interaction.mention_popup = match (query, self.root.as_deref()) {
            (Some(query), Some(root)) => {
                let candidates = self
                    .candidates
                    .get_or_insert_with(|| scan_mention_candidates(root, MENTION_CANDIDATE_CAP));
                let mut popup = MentionPopup::new(
                    candidates
                        .iter()
                        .cloned()
                        .map(MentionCandidate::file)
                        .collect(),
                );
                popup.filter(&query);
                Some(popup)
            }
            _ => None,
        };
    }

    /// Name and size of what the draft would attach.
    fn mentioned(&self, text: &str) -> Vec<(String, u64)> {
        let Some(root) = self.root.as_deref() else {
            return Vec::new();
        };
        if text.trim_start().starts_with(['/', '!']) {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        mention_tokens(text)
            .into_iter()
            .filter_map(|token| {
                open_mention(token.strip_prefix("full:").unwrap_or(token), root).ok()
            })
            .filter(|file| seen.insert(file.canonical.clone()))
            .map(|file| (file.relative, file.size))
            .collect()
    }

    fn pending_text(&self, language: UiLanguage) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let files = self
            .pending
            .iter()
            .map(|(name, size)| format!("{} ({})", sanitize_inline(name), size_label(*size)))
            .collect::<Vec<_>>()
            .join(", ");
        Some(tr_args_for(
            language,
            "dialogs.attach_pending",
            "attached: {files}",
            &[("files", &files)],
        ))
    }

    /// What the title shows about attachments.
    pub(super) fn title(&self, language: UiLanguage) -> String {
        [self.label.clone(), self.pending_text(language)]
            .into_iter()
            .flatten()
            .map(|part| format!(" · {part}"))
            .collect()
    }
}

impl View {
    /// After every change of the composer.
    pub(super) fn composed(&mut self, app: &mut ChatApp, key: Option<KeyEvent>) {
        self.attachments.sync(app, key);
        self.refresh_title(app);
    }

    /// The action for a draft. A mention that must not be sent stops the whole
    /// draft, which returns to the composer.
    pub(super) fn outgoing(
        &mut self,
        app: &mut ChatApp,
        reference: AttachmentRef,
        head: Cursor,
        text: String,
    ) -> Option<Action> {
        match resolve_mentions(&text, self.attachments.root.as_deref()) {
            Ok(found) => {
                for name in &found.missing {
                    Self::notice(app, &missing_text(app.language, name));
                }
                Some(if found.files.is_empty() {
                    Action::Submit(reference, head, text)
                } else {
                    Action::SubmitFiles(reference, head, text, found.files)
                })
            }
            Err(refusal) => {
                Self::notice(app, &refusal.text(app.language));
                self.restore_draft(app, &text);
                None
            }
        }
    }

    /// `/attachments`, handled here and never sent to the host.
    pub(super) fn attachments_command(
        &mut self,
        app: &mut ChatApp,
        driver: &Driver,
        argument: &str,
    ) {
        match AttachmentCommand::parse(argument) {
            AttachmentCommand::List => {
                let pending = self.attachments.pending_text(app.language);
                let current: Vec<_> = pending
                    .into_iter()
                    .chain(self.attachments.label.clone())
                    .collect();
                for line in &current {
                    Self::notice(app, line);
                }
                if current.is_empty() || !self.attachments.shown.entries.is_empty() {
                    for line in list_lines(app.language, &self.attachments.shown) {
                        Self::notice(app, &line);
                    }
                }
            }
            AttachmentCommand::Cancel => {
                self.send(app, driver, Action::CancelTransfer);
            }
            AttachmentCommand::Save(number) => {
                let found = save_target(
                    app.language,
                    &self.attachments.shown,
                    number,
                    self.attachments.root.as_deref(),
                );
                match (found, self.target.clone()) {
                    (Ok((shown, target)), Some(reference)) => {
                        self.send(
                            app,
                            driver,
                            Action::SaveAttachment(reference, shown, target),
                        );
                    }
                    (Ok(_), None) => {
                        let reason = Reason::NotOffered;
                        let note = TransferNote::SaveFailed { number, reason };
                        Self::notice(app, &note.text(app.language));
                    }
                    (Err(text), _) => Self::notice(app, &text),
                }
            }
            AttachmentCommand::Usage => Self::notice(app, usage_text(app.language)),
        }
    }

    /// One line per attachment below the message that carries it.
    pub(super) fn show_attachments(&mut self, app: &mut ChatApp, message: &UserMessageItem) {
        for shown in self.attachments.shown.add(message) {
            Self::notice(app, &shown.line(app.language));
        }
    }

    pub(super) fn transfer_note(&mut self, app: &mut ChatApp, note: &TransferNote) {
        let text = note.text(app.language);
        if matches!(note, TransferNote::Progress { .. }) {
            self.attachments.label = Some(text);
            return;
        }
        if !note.keeps_running() {
            self.attachments.label = None;
        }
        Self::notice(app, &text);
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::ImageFormat;
    use harw_types::ContentDigest;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn folder(files: &[(&str, &str)]) -> TestResult<tempfile::TempDir> {
        let folder = tempfile::tempdir().map_err(ctx("temporary folder"))?;
        for (name, content) in files {
            fs::write(folder.path().join(name), content).map_err(ctx("fixture file"))?;
        }
        Ok(folder)
    }

    /// An attached view whose client was started in `root`.
    fn view(root: &Path) -> (View, ChatApp, AttachmentRef) {
        let visit = Visit::new();
        let mut view = View::new("worker".into(), visit.clone());
        view.attachments = Attachments::at(Some(root.to_owned()));
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let target = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        app.session_ui.export_entries.clear();
        (view, app, target)
    }

    fn press(view: &mut View, app: &mut ChatApp, code: KeyCode) {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        let (bus, _events) = crate::events::harw_event_channel();
        let _ = key_routing::scroll_and_composer_key(app, key, &bus);
        view.composed(app, Some(key));
    }

    fn system(app: &ChatApp) -> Vec<&str> {
        app.session_ui
            .export_entries
            .iter()
            .filter_map(|entry| match entry {
                ExportEntry::System(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn title(app: &ChatApp) -> &str {
        app.session_ui.title_override.as_deref().unwrap_or_default()
    }

    #[test]
    fn the_popup_filters_files_and_stays_closed_after_accept_and_escape() -> TestResult {
        let folder = folder(&[("notes.md", "hello"), ("plan.txt", "x"), (".env", "secret")])?;
        let (mut view, mut app, _) = view(folder.path());
        for c in "see @no".chars() {
            press(&mut view, &mut app, KeyCode::Char(c));
        }
        let selected = |app: &ChatApp| {
            app.interaction
                .mention_popup
                .as_ref()
                .and_then(|popup| popup.selected().map(|entry| entry.insert.clone()))
        };
        assert_eq!(selected(&app).as_deref(), Some("notes.md"));

        press(&mut view, &mut app, KeyCode::Esc);
        assert!(app.interaction.mention_popup.is_none());
        press(&mut view, &mut app, KeyCode::Char('t'));
        assert_eq!(selected(&app).as_deref(), Some("notes.md"));

        press(&mut view, &mut app, KeyCode::Enter);
        assert_eq!(app.interaction.input.text(), "see @notes.md ");
        assert!(app.interaction.mention_popup.is_none());
        assert!(title(&app).ends_with("attached: notes.md (5 B)"));
        Ok(())
    }

    #[test]
    fn moving_the_selection_does_not_filter_again() -> TestResult {
        let folder = folder(&[("a.txt", ""), ("b.txt", "")])?;
        let (mut view, mut app, _) = view(folder.path());
        press(&mut view, &mut app, KeyCode::Char('@'));
        press(&mut view, &mut app, KeyCode::Down);
        let popup = app
            .interaction
            .mention_popup
            .as_ref()
            .ok_or(TestError::Missing("mention popup"))?;
        assert_eq!(
            popup.selected().map(|entry| entry.insert.as_str()),
            Some("b.txt")
        );
        Ok(())
    }

    #[test]
    fn deleting_a_mention_removes_its_attachment() -> TestResult {
        let folder = folder(&[("a.txt", "abc")])?;
        let (mut view, mut app, _) = view(folder.path());
        app.interaction.input.insert_str("@a.txt and @./a.txt");
        view.composed(&mut app, None);
        assert_eq!(view.attachments.pending, [("a.txt".to_owned(), 3)]);
        app.interaction.input.clear();
        app.interaction.input.insert_str("a.txt");
        view.composed(&mut app, None);
        assert!(view.attachments.pending.is_empty());
        assert!(!title(&app).contains("attached"));
        Ok(())
    }

    #[test]
    fn a_blocked_file_keeps_the_draft_and_sends_nothing() -> TestResult {
        let folder = folder(&[(".env", "secret"), ("a.txt", "abc")])?;
        let (mut view, mut app, target) = view(folder.path());
        let draft = "compare @a.txt with @.env";
        let action = view.outgoing(&mut app, target, Cursor::start(0), draft.to_owned());
        assert!(action.is_none());
        assert_eq!(app.interaction.input.text(), draft);
        assert_eq!(
            system(&app),
            [".env is blocked (secret, key or .git). Nothing was sent."]
        );
        Ok(())
    }

    #[test]
    fn a_missing_path_is_named_and_sent_as_text() -> TestResult {
        let folder = folder(&[])?;
        let (mut view, mut app, target) = view(folder.path());
        let action = view.outgoing(
            &mut app,
            target,
            Cursor::start(0),
            "ask @uia about @gone.txt".into(),
        );
        assert!(matches!(
            action,
            Some(Action::Submit(_, _, text)) if text == "ask @uia about @gone.txt"
        ));
        assert_eq!(
            system(&app),
            ["gone.txt was not found and is sent as plain text."]
        );
        Ok(())
    }

    #[test]
    fn a_file_is_opened_once_and_the_text_keeps_its_mention() -> TestResult {
        let folder = folder(&[("a.txt", "abc")])?;
        let (mut view, mut app, target) = view(folder.path());
        let draft = "@a.txt @full:a.txt @a.txt.";
        let action = view.outgoing(&mut app, target, Cursor::start(0), draft.to_owned());
        let Some(Action::SubmitFiles(_, _, text, files)) = action else {
            return Err(TestError::Missing("message with a file"));
        };
        assert_eq!(text, draft);
        assert_eq!(files.len(), 1);
        Ok(())
    }

    #[test]
    fn without_a_directory_a_path_is_refused_and_a_name_is_text() {
        assert!(matches!(
            resolve_mentions("see @a.txt", None),
            Err(MentionRefusal::Mention(name, MentionError::Unreadable)) if name == "a.txt"
        ));
        assert!(
            resolve_mentions("ask @uia", None)
                .is_ok_and(|found| { found.files.is_empty() && found.missing.is_empty() })
        );
    }

    fn file_ref(name: &str) -> SessionFileRef {
        SessionFileRef {
            file_id: "f-1".into(),
            name: name.into(),
            mime: "text/plain".into(),
            size_bytes: 3,
            sha256: "00".repeat(32),
        }
    }

    fn message() -> TestResult<UserMessageItem> {
        let media = MediaRef::new(ContentDigest::of(b"png"), ImageFormat::Png, 2048, 4, 4)
            .map_err(ctx("media reference"))?;
        Ok(UserMessageItem {
            files: vec![file_ref("a\u{1b}[31m.txt")],
            file_context: String::new(),
            id: ItemId::new(),
            content: vec![
                ContentPart::Text {
                    text: "look".into(),
                },
                ContentPart::Media {
                    media,
                    detail: None,
                },
            ],
        })
    }

    #[test]
    fn a_message_from_replay_and_live_lists_its_attachments_once() -> TestResult {
        let folder = folder(&[])?;
        let (mut view, mut app, _) = view(folder.path());
        let message = message()?;
        for _ in 0..2 {
            view.item(
                &mut app,
                TurnId::new(),
                TurnItem::UserMessage(message.clone()),
            );
        }
        let lines = system(&app);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("Attachment 1: a"));
        assert!(!lines[0].contains('\u{1b}'));
        assert_eq!(lines[1], "Attachment 2: image-2.png (image/png, 2 KiB)");
        Ok(())
    }

    #[test]
    fn the_command_has_three_forms() {
        for (argument, expected) in [
            ("", AttachmentCommand::List),
            ("cancel", AttachmentCommand::Cancel),
            ("save 2", AttachmentCommand::Save(2)),
            ("save", AttachmentCommand::Usage),
            ("save x", AttachmentCommand::Usage),
            ("save 1 2", AttachmentCommand::Usage),
            ("cancel now", AttachmentCommand::Usage),
        ] {
            assert_eq!(AttachmentCommand::parse(argument), expected, "{argument}");
        }
    }

    #[test]
    fn only_a_transfer_of_the_selected_session_is_shown() -> TestResult {
        let folder = folder(&[])?;
        let (mut view, mut app, target) = view(folder.path());
        let progress = |percent| TransferNote::Progress {
            name: "a.txt".into(),
            percent,
        };
        let other = AttachmentRef::for_test(Visit::new(), SessionId::new());
        view.apply(&mut app, DriverEvent::Transfer(other.session, progress(10)));
        assert!(!title(&app).contains("uploading"));
        view.apply(
            &mut app,
            DriverEvent::Transfer(target.session.clone(), progress(50)),
        );
        assert!(title(&app).ends_with("uploading a.txt 50%"));
        view.apply(
            &mut app,
            DriverEvent::Transfer(target.session.clone(), TransferNote::Busy),
        );
        assert!(title(&app).ends_with("uploading a.txt 50%"));
        view.apply(
            &mut app,
            DriverEvent::Transfer(target.session, TransferNote::Ended),
        );
        assert!(!title(&app).contains("uploading"));
        Ok(())
    }

    fn save(folder: &Path, name: &str, content: &[u8]) -> TestResult<String> {
        let target = SaveTarget::new(Some(folder), name)
            .map_err(|_| TestError::Missing("usable file name"))?;
        let mut partial = target.create().map_err(ctx("temporary file"))?;
        partial
            .write(0, b"an earlier attempt")
            .and_then(|()| partial.write(0, content))
            .map_err(ctx("write"))?;
        target
            .publish(&partial)
            .map_err(|_| TestError::Missing("published file"))
    }

    fn names(folder: &Path) -> TestResult<Vec<String>> {
        let mut names = fs::read_dir(folder)
            .map_err(ctx("folder"))?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(ctx("folder entry"))?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn saving_never_overwrites_and_leaves_no_temporary_file() -> TestResult {
        let folder = folder(&[("a.txt", "mine")])?;
        assert_eq!(save(folder.path(), "../x/a.txt", b"new")?, "a (1).txt");
        assert_eq!(save(folder.path(), "a.txt", b"newer")?, "a (2).txt");
        assert_eq!(names(folder.path())?, ["a (1).txt", "a (2).txt", "a.txt"]);
        for (name, content) in [("a.txt", "mine"), ("a (1).txt", "new")] {
            let found = fs::read_to_string(folder.path().join(name)).map_err(ctx("read back"))?;
            assert_eq!(found, content);
        }
        let target = SaveTarget::new(Some(folder.path()), "b.txt")
            .map_err(|_| TestError::Missing("usable file name"))?;
        drop(target.create().map_err(ctx("temporary file"))?);
        assert_eq!(names(folder.path())?.len(), 3);
        Ok(())
    }

    #[test]
    fn a_name_from_the_host_stays_visible_and_inside_the_folder() -> TestResult {
        let folder = folder(&[])?;
        for (name, expected) in [
            ("/etc/passwd", "passwd"),
            ("..\\..\\boot.ini", "boot.ini"),
            (".bashrc", "_.bashrc"),
            ("a\nb.txt", "a_b.txt"),
        ] {
            let target = SaveTarget::new(Some(folder.path()), name)
                .map_err(|_| TestError::Missing("usable file name"))?;
            assert_eq!(target.name, expected);
        }
        for name in ["", ".", "..", "a/..", "folder/"] {
            assert!(
                SaveTarget::new(Some(folder.path()), name).is_err(),
                "{name}"
            );
        }
        assert!(SaveTarget::new(None, "a.txt").is_err());
        assert_eq!(numbered("archive", 3), "archive (3)");
        Ok(())
    }
}
