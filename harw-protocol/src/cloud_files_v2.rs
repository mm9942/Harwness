//! Cloud Files v2: sealed frames for browsing, editing, transfers and commands.
//!
//! v2 stands beside [`crate::cloud_files`], which stays unchanged for older
//! peers. A transport sees only a [`SealedFileFrame`]. [`HostRequest`] and
//! [`HostReply`] travel only inside the seal, which is built elsewhere: this
//! module defines bytes and bounds and holds no cryptography.
//!
//! Names, paths, text and command output are untrusted data on both ends. No
//! message states an identity, tenant, device or role: the host derives them
//! from the authenticated connection and checks every right itself.
//!
//! Encoded clear messages contain transfer keys and file content. Callers must
//! wipe them after sealing or decoding and never log them.

use std::{fmt, mem};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::cloud_files::EntryKind;
use crate::operator_command::{self, CommandStatus, Receipt};

pub const CLOUD_FILES_V2_FEATURE: &str = "cloud_files.v2";

/// Below the WebSocket limit of 1 MiB, with room for the frame header.
pub const MAX_SEALED_FILE_FRAME: usize = 1024 * 1024 - 4 * 1024;
pub const MAX_FILE_FRAMES_IN_FLIGHT: usize = 8;
pub const MAX_INLINE_TEXT: usize = 512 * 1024;
/// Leaves room for the record tag, the counter and the AEAD tag.
pub const MAX_CLEAR_MESSAGE: usize = MAX_SEALED_FILE_FRAME - 1024;

pub const MAX_FRAME_ID_BYTES: usize = 128;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_COMPONENT_BYTES: usize = 255;
pub const MAX_DISPLAY_NAME_BYTES: usize = 1024;
pub const MAX_CURSOR_BYTES: usize = 1024;

/// The export quota of the host policy.
pub const MAX_EXPORTS: usize = 128;
pub const MAX_LIST_ENTRIES: usize = 256;
pub const MAX_SEARCH_MATCHES: usize = 200;
pub const MAX_QUERY_BYTES: usize = 1024;
pub const MAX_EXCERPT_BYTES: usize = 512;
pub const MAX_TRASH_ENTRIES: usize = 64;
pub const MAX_MISSING_RANGES: usize = 1024;

/// The only part sizes of a transfer.
pub const PART_SIZES: [u32; 4] = [64 * 1024, 128 * 1024, 256 * 1024, MAX_PART_BYTES];
pub const MAX_PART_BYTES: u32 = 512 * 1024;
/// One part with its nonce and authentication tag.
pub const MAX_SEALED_PART_BYTES: usize = 512 * 1024 + 64;
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// A signed credential of at most 8 KiB plus the issuer key.
pub const MAX_KEY_CARD_BYTES: usize = 16 * 1024;
pub const MAX_VISIT_ENVELOPE_BYTES: usize = crate::e2ee::MAX_SEALED_CONTROL_FRAME_BYTES;

pub const MAX_RUN_FOLDERS: usize = 32;
pub const MAX_RUN_LINE_BYTES: usize = 8 * 1024;

const MAX_LABEL_BYTES: usize = 128;
/// Part count of the largest file in the smallest parts.
const MAX_PARTS: u32 = (MAX_FILE_BYTES / (64 * 1024)) as u32;

const MAGIC: &[u8; 4] = b"HCF2";
const TAG_HELLO: u8 = 1;
const TAG_CONTEXT: u8 = 2;
const TAG_OPEN: u8 = 3;
const TAG_RECORD: u8 = 4;
const TAG_REFUSED: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileWireError {
    TooBig,
    Invalid,
}

impl fmt::Display for FileWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooBig => "Cloud Files message is too large",
            Self::Invalid => "Cloud Files message is invalid",
        })
    }
}

impl std::error::Error for FileWireError {}

/// Refuses an empty value and one above its limit.
fn bounded(len: usize, max: usize) -> Result<(), FileWireError> {
    match len {
        0 => Err(FileWireError::Invalid),
        _ if len > max => Err(FileWireError::TooBig),
        _ => Ok(()),
    }
}

/// Debug output of types that carry names, content or commands.
macro_rules! hide_content {
    ($($name:ident),+ $(,)?) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    )+};
}

hide_content!(
    FrameBody,
    VisitHello,
    VisitContext,
    VisitOpen,
    FileOrigin,
    Expected,
    ChangeOp,
    Change,
    ChangeResult,
    HostExport,
    FileRow,
    SearchMatch,
    TrashEntry,
    TransferManifest,
    TransferKey,
    RunMode,
    RunProfile,
    RunCommand,
);

/// One opaque frame body, the only part of v2 that a transport handles.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedFileFrame(Vec<u8>);

impl SealedFileFrame {
    pub fn new(bytes: Vec<u8>) -> Result<Self, FileWireError> {
        bounded(bytes.len(), MAX_SEALED_FILE_FRAME)?;
        Ok(Self(bytes))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl fmt::Debug for SealedFileFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedFileFrame")
            .field("length", &self.0.len())
            .finish()
    }
}

/// Binary message `HCF2 | id_len | id | payload`, the same in both directions.
/// The ID binds the answer to one outstanding frame of the same connection.
pub fn encode_file_frame(id: &str, frame: &SealedFileFrame) -> Result<Vec<u8>, FileWireError> {
    if !graphic(id, MAX_FRAME_ID_BYTES) {
        return Err(FileWireError::Invalid);
    }
    let id_len = u8::try_from(id.len()).map_err(|_| FileWireError::Invalid)?;
    let mut data = Vec::with_capacity(MAGIC.len() + 1 + id.len() + frame.0.len());
    data.extend_from_slice(MAGIC);
    data.push(id_len);
    data.extend_from_slice(id.as_bytes());
    data.extend_from_slice(&frame.0);
    Ok(data)
}

/// Decodes exactly one frame. The caller must independently correlate the ID.
pub fn decode_file_frame(data: &[u8]) -> Result<(String, SealedFileFrame), FileWireError> {
    let header = data.strip_prefix(MAGIC).ok_or(FileWireError::Invalid)?;
    let (&id_len, rest) = header.split_first().ok_or(FileWireError::Invalid)?;
    let (id, payload) = rest
        .split_at_checked(usize::from(id_len))
        .ok_or(FileWireError::Invalid)?;
    let id = std::str::from_utf8(id).map_err(|_| FileWireError::Invalid)?;
    if !graphic(id, MAX_FRAME_ID_BYTES) {
        return Err(FileWireError::Invalid);
    }
    bounded(payload.len(), MAX_SEALED_FILE_FRAME)?;
    Ok((id.to_owned(), SealedFileFrame::new(payload.to_vec())?))
}

/// Signed public keys of one end, opaque here.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyCard(Vec<u8>);

impl KeyCard {
    pub fn new(bytes: Vec<u8>) -> Result<Self, FileWireError> {
        bounded(bytes.len(), MAX_KEY_CARD_BYTES)?;
        Ok(Self(bytes))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for KeyCard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyCard")
            .field("length", &self.0.len())
            .finish()
    }
}

/// The client starts a visit.
#[derive(Clone, PartialEq, Eq)]
pub struct VisitHello {
    pub card: KeyCard,
}

/// The host answers with a fresh random context and its own time.
#[derive(Clone, PartialEq, Eq)]
pub struct VisitContext {
    pub card: KeyCard,
    pub context: [u8; 32],
    pub host_time_ms: u64,
}

/// The signed envelope that opens the visit for exactly this context.
#[derive(Clone, PartialEq, Eq)]
pub struct VisitOpen {
    pub envelope: Vec<u8>,
}

/// Content of a [`SealedFileFrame`]. The host answers a valid `Open` with a
/// `Record` that seals [`HostReply::Opened`].
#[derive(Clone, PartialEq, Eq)]
pub enum FrameBody {
    Hello(VisitHello),
    Context(VisitContext),
    Open(VisitOpen),
    /// One sealed [`HostRequest`] or [`HostReply`].
    Record(Vec<u8>),
    /// The single uniform refusal of anything unauthenticated or replayed.
    Refused,
}

impl FrameBody {
    pub fn into_frame(self) -> Result<SealedFileFrame, FileWireError> {
        let data = match self {
            Self::Hello(VisitHello { card }) => tagged(TAG_HELLO, &[&card.0]),
            Self::Context(VisitContext {
                card,
                context,
                host_time_ms,
            }) => {
                check_context(&context, host_time_ms)?;
                tagged(
                    TAG_CONTEXT,
                    &[&host_time_ms.to_be_bytes(), &context, &card.0],
                )
            }
            Self::Open(VisitOpen { envelope }) => {
                bounded(envelope.len(), MAX_VISIT_ENVELOPE_BYTES)?;
                tagged(TAG_OPEN, &[&envelope])
            }
            Self::Record(record) => {
                bounded(record.len(), MAX_SEALED_FILE_FRAME - 1)?;
                tagged(TAG_RECORD, &[&record])
            }
            Self::Refused => tagged(TAG_REFUSED, &[]),
        };
        SealedFileFrame::new(data)
    }

    pub fn from_frame(frame: &SealedFileFrame) -> Result<Self, FileWireError> {
        let (&tag, body) = frame.0.split_first().ok_or(FileWireError::Invalid)?;
        match tag {
            TAG_HELLO => Ok(Self::Hello(VisitHello {
                card: KeyCard::new(body.to_vec())?,
            })),
            TAG_CONTEXT => {
                let (time, rest) = body
                    .split_first_chunk::<8>()
                    .ok_or(FileWireError::Invalid)?;
                let (context, card) = rest
                    .split_first_chunk::<32>()
                    .ok_or(FileWireError::Invalid)?;
                let host_time_ms = u64::from_be_bytes(*time);
                check_context(context, host_time_ms)?;
                Ok(Self::Context(VisitContext {
                    card: KeyCard::new(card.to_vec())?,
                    context: *context,
                    host_time_ms,
                }))
            }
            TAG_OPEN => {
                bounded(body.len(), MAX_VISIT_ENVELOPE_BYTES)?;
                Ok(Self::Open(VisitOpen {
                    envelope: body.to_vec(),
                }))
            }
            TAG_RECORD if !body.is_empty() => Ok(Self::Record(body.to_vec())),
            TAG_REFUSED if body.is_empty() => Ok(Self::Refused),
            _ => Err(FileWireError::Invalid),
        }
    }
}

fn tagged(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let length = parts.iter().map(|part| part.len()).sum::<usize>();
    let mut data = Vec::with_capacity(1 + length);
    data.push(tag);
    for part in parts {
        data.extend_from_slice(part);
    }
    data
}

fn check_context(context: &[u8; 32], host_time_ms: u64) -> Result<(), FileWireError> {
    if *context == [0; 32] || host_time_ms == 0 {
        return Err(FileWireError::Invalid);
    }
    Ok(())
}

/// Export, transfer, change and trash IDs, and revisions.
#[must_use]
pub fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// One name of a path.
#[must_use]
pub fn valid_component(value: &str) -> bool {
    plain(value, MAX_COMPONENT_BYTES) && !matches!(value, "." | "..") && !value.contains('/')
}

/// A path relative to its export. Empty, absolute, doubled and trailing
/// slashes are refused with the empty component they produce.
#[must_use]
pub fn valid_path(value: &str) -> bool {
    value.len() <= MAX_PATH_BYTES && value.split('/').all(valid_component)
}

/// Number of parts, or `None` for a size or part size outside v2.
#[must_use]
pub fn part_count(size: u64, part_size: u32) -> Option<u32> {
    if !PART_SIZES.contains(&part_size) || size > MAX_FILE_BYTES {
        return None;
    }
    u32::try_from(size.div_ceil(u64::from(part_size))).ok()
}

/// Exact clear length of one part. Only the last one may be shorter.
#[must_use]
pub fn part_len(size: u64, part_size: u32, index: u32) -> Option<u32> {
    if index >= part_count(size, part_size)? {
        return None;
    }
    let start = u64::from(index).checked_mul(u64::from(part_size))?;
    let left = size.checked_sub(start)?;
    u32::try_from(left.min(u64::from(part_size))).ok()
}

fn graphic(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| b.is_ascii_graphic())
}

fn plain(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn valid_cursor(value: &str) -> bool {
    graphic(value, MAX_CURSOR_BYTES)
}

/// An absent optional value is always acceptable here.
fn optional(value: Option<&str>, valid: impl FnOnce(&str) -> bool) -> bool {
    value.is_none_or(valid)
}

fn valid_index(index: u32) -> bool {
    index < MAX_PARTS
}

fn valid_part(index: u32, bytes: &[u8]) -> bool {
    valid_index(index) && !bytes.is_empty() && bytes.len() <= MAX_SEALED_PART_BYTES
}

fn valid_ranges(ranges: &[PartRange]) -> bool {
    let mut free_from = 0;
    ranges.len() <= MAX_MISSING_RANGES
        && ranges.iter().all(|range| {
            let Some(end) = range.first.checked_add(range.count) else {
                return false;
            };
            let valid = range.count > 0 && range.first >= free_from && end <= MAX_PARTS;
            free_from = end;
            valid
        })
}

/// One file or folder below an export.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileOrigin {
    pub export: String,
    pub path: String,
}

impl FileOrigin {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.export) && valid_path(&self.path)
    }
}

/// The state a change was made for. Any other state is refused by the host.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Expected {
    Revision {
        revision: String,
        /// BLAKE3 of the content that was read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<[u8; 32]>,
    },
    Absent,
}

impl Expected {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Revision { revision, .. } => valid_id(revision),
            Self::Absent => true,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TextChange {
    Exact {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        old: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        new: String,
        replace_all: bool,
    },
    /// A unified patch that must fit exactly.
    Patch {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
    Full {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
}

impl fmt::Debug for TextChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact {
                old,
                new,
                replace_all,
            } => f
                .debug_struct("Exact")
                .field("old_length", &old.len())
                .field("new_length", &new.len())
                .field("replace_all", replace_all)
                .finish(),
            Self::Patch { text } => f
                .debug_struct("Patch")
                .field("length", &text.len())
                .finish(),
            Self::Full { text } => f.debug_struct("Full").field("length", &text.len()).finish(),
        }
    }
}

impl TextChange {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Exact { old, new, .. } => {
                !old.is_empty()
                    && old
                        .len()
                        .checked_add(new.len())
                        .is_some_and(|len| len <= MAX_INLINE_TEXT)
            }
            Self::Patch { text } => !text.is_empty() && text.len() <= MAX_INLINE_TEXT,
            Self::Full { text } => text.len() <= MAX_INLINE_TEXT,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangeOp {
    /// Empty text creates an empty file.
    CreateFile {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
    CreateFolder,
    EditText(TextChange),
    Rename {
        name: String,
    },
    /// `to` is the complete new path in the same export.
    Move {
        to: String,
    },
    Delete {
        permanent: bool,
        /// The person has seen that the folder holds entries hidden from them.
        include_hidden: bool,
    },
    Restore {
        trash_id: String,
    },
    Purge {
        trash_id: String,
    },
    /// Everything in the trash of the export from `trash_id`, the newest entry
    /// that the person saw, to the oldest. `count` is how many entries that
    /// were. Newer entries stay.
    EmptyTrash {
        trash_id: String,
        count: u64,
    },
}

impl ChangeOp {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::CreateFile { text } => text.len() <= MAX_INLINE_TEXT,
            Self::CreateFolder | Self::Delete { .. } => true,
            Self::EditText(change) => change.is_valid(),
            Self::Rename { name } => valid_component(name),
            Self::Move { to } => valid_path(to),
            Self::Restore { trash_id } | Self::Purge { trash_id } => valid_id(trash_id),
            Self::EmptyTrash { trash_id, count } => valid_id(trash_id) && *count > 0,
        }
    }

    fn take_tail(&mut self) -> Result<Vec<u8>, FileWireError> {
        match self {
            Self::CreateFile { text }
            | Self::EditText(TextChange::Patch { text } | TextChange::Full { text }) => {
                Ok(mem::take(text).into_bytes())
            }
            Self::EditText(TextChange::Exact { old, new, .. }) => {
                let tail = join_tail(old.as_bytes(), new.as_bytes())?;
                old.clear();
                new.clear();
                Ok(tail)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn put_tail(&mut self, tail: &[u8]) -> Result<(), FileWireError> {
        match self {
            Self::CreateFile { text }
            | Self::EditText(TextChange::Patch { text } | TextChange::Full { text }) => {
                put_text(text, tail)
            }
            Self::EditText(TextChange::Exact { old, new, .. }) => {
                let (old_tail, new_tail) = split_tail(tail)?;
                put_text(old, old_tail)?;
                put_text(new, new_tail)
            }
            _ => no_tail(tail),
        }
    }
}

/// One change of one file or folder, or of the trash. The host stores the
/// result under `change_id`; the same ID with other content is a conflict.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub change_id: String,
    /// `Restore`: where the item returns. `Purge`: its recorded origin.
    /// `EmptyTrash`: the recorded origin of the entry `trash_id`.
    pub origin: FileOrigin,
    pub expected: Expected,
    pub op: ChangeOp,
}

impl Change {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.change_id)
            && self.origin.is_valid()
            && self.expected.is_valid()
            && self.op.is_valid()
            && match &self.op {
                ChangeOp::CreateFile { .. } | ChangeOp::CreateFolder | ChangeOp::Restore { .. } => {
                    self.expected == Expected::Absent
                }
                ChangeOp::EditText(_)
                | ChangeOp::Rename { .. }
                | ChangeOp::Delete { .. }
                | ChangeOp::Purge { .. }
                | ChangeOp::EmptyTrash { .. } => self.expected != Expected::Absent,
                ChangeOp::Move { to } => {
                    self.expected != Expected::Absent && *to != self.origin.path
                }
            }
    }
}

/// Origin and revision are absent after deletion. An origin without a revision
/// means that the change was made, but the current content was not verified:
/// read the file again. An absent digest means that it was not computed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeResult {
    pub change_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<FileOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_id: Option<String>,
}

impl ChangeResult {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.change_id)
            && self.origin.as_ref().is_none_or(FileOrigin::is_valid)
            && optional(self.revision.as_deref(), valid_id)
            && optional(self.trash_id.as_deref(), valid_id)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostExport {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absolute_path: Option<String>,
    pub writable: bool,
    /// Whether `AllowWriting` may be offered. The host decides again.
    pub may_allow_writing: bool,
}

impl HostExport {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.id)
            && plain(&self.label, MAX_LABEL_BYTES)
            && optional(self.absolute_path.as_deref(), |path| {
                path.starts_with('/') && plain(path, MAX_PATH_BYTES)
            })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRow {
    pub name: String,
    /// `true`: `name` is the exact path component. `false`: only a display form
    /// of a name that cannot be a path component; never use it in a path.
    pub addressable: bool,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub revision: String,
}

impl FileRow {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.revision)
            && if self.addressable {
                valid_component(&self.name)
            } else {
                plain(&self.name, MAX_DISPLAY_NAME_BYTES)
            }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchMatch {
    pub path: String,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Display text of the line, without control characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
}

impl SearchMatch {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_path(&self.path)
            && valid_id(&self.revision)
            && optional(self.excerpt.as_deref(), |text| {
                text.is_empty() || plain(text, MAX_EXCERPT_BYTES)
            })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrashEntry {
    pub trash_id: String,
    pub origin: FileOrigin,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub revision: String,
    pub deleted_at_ms: u64,
}

impl TrashEntry {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.trash_id) && self.origin.is_valid() && valid_id(&self.revision)
    }
}

/// Fixed facts of one transfer. For an upload the revision is a random snapshot
/// ID and the manifest never leaves the sending device, only its binding hash
/// does.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferManifest {
    pub transfer_id: String,
    pub origin: FileOrigin,
    pub revision: String,
    pub size: u64,
    pub part_size: u32,
    pub parts: u32,
}

impl TransferManifest {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_id(&self.transfer_id)
            && self.origin.is_valid()
            && valid_id(&self.revision)
            && part_count(self.size, self.part_size) == Some(self.parts)
    }
}

/// Content key of one transfer. A secret: it travels only inside a sealed
/// record and is never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TransferKey([u8; 32]);

impl TransferKey {
    #[must_use]
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartRange {
    pub first: u32,
    pub count: u32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RunMode {
    /// Exactly this command.
    Argv { argv: Vec<String> },
    /// A free shell line written or confirmed by a person.
    Shell,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunProfile {
    pub id: String,
    pub account: String,
    pub folders: Vec<String>,
    pub mode: RunMode,
    /// Fixed interpreter of a shell profile. With it the client rebuilds the
    /// profile whose fingerprint is part of the receipt digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<Vec<String>>,
}

impl RunProfile {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        operator_command::valid_selector(&self.id)
            && operator_command::valid_selector(&self.account)
            && !self.folders.is_empty()
            && self.folders.len() <= MAX_RUN_FOLDERS
            && self
                .folders
                .iter()
                .all(|folder| plain(folder, MAX_PATH_BYTES))
            && match (&self.mode, &self.interpreter) {
                (RunMode::Argv { argv }, None) => operator_command::valid_argv(argv),
                (RunMode::Argv { .. }, Some(_)) => false,
                (RunMode::Shell, None) => true,
                (RunMode::Shell, Some(interpreter)) => {
                    operator_command::valid_argv(interpreter)
                        && interpreter.len() >= 2
                        && interpreter.last().is_some_and(|last| last == "-c")
                }
            }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RunCommand {
    Argv { argv: Vec<String> },
    Shell { line: String },
}

impl RunCommand {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Argv { argv } => operator_command::valid_argv(argv),
            Self::Shell { line } => {
                !line.trim().is_empty()
                    && line.len() <= MAX_RUN_LINE_BYTES
                    && !line
                        .chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            }
        }
    }
}

/// Why the host did not do what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HostRefusal {
    NotShared,
    Revoked,
    NotWritable,
    Changed,
    Exists,
    NotEmpty,
    Reload,
    Busy,
    TooLarge,
    NoSpace,
    /// First line of the patch that does not fit.
    PatchMismatch {
        line: u64,
    },
    CannotKeepAttributes,
    HoldsPrivatePath,
    /// Number of entries in the folder that this device cannot see.
    HiddenContent {
        count: u64,
    },
    NoTrash,
    /// Final for the client: it may only read the current state.
    OutcomeUnknown,
    Conflict,
    Unsupported,
    Unavailable,
}

/// A clear request. It exists only inside the seal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HostRequest {
    Exports,
    /// No path means the root of the export. The host lists every name its
    /// exclusion rules admit; the client hides dot names itself.
    List {
        export: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    Stat {
        origin: FileOrigin,
    },
    ReadText {
        origin: FileOrigin,
        offset: u64,
    },
    /// Searches names, text or both.
    Search {
        export: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Change(Change),
    ListTrash {
        export: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// Carries no proof of a role: the host checks the Owner role itself.
    AllowWriting {
        export: String,
    },
    BeginDownload {
        transfer_id: String,
        origin: FileOrigin,
        revision: String,
        part_size: u32,
        key: TransferKey,
    },
    Part {
        transfer_id: String,
        index: u32,
    },
    FinishDownload {
        transfer_id: String,
    },
    /// Carries only the binding hash of the manifest, so a target never learns
    /// the path on the source.
    BeginUpload {
        transfer_id: String,
        binding: [u8; 32],
        size: u64,
        part_size: u32,
        parts: u32,
        target: FileOrigin,
        expected: Expected,
        change_id: String,
        key: TransferKey,
    },
    PutPart {
        transfer_id: String,
        index: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bytes: Vec<u8>,
    },
    UploadStatus {
        transfer_id: String,
        from: u32,
    },
    /// `digest` is the BLAKE3 of the whole clear file.
    FinishUpload {
        transfer_id: String,
        digest: [u8; 32],
    },
    CancelTransfer {
        transfer_id: String,
    },
    RunProfiles,
    /// The host recomputes the receipt digest and refuses a mismatch. After an
    /// uncertain result only `RunStatus` with the same receipt may follow.
    RunStart {
        receipt: Receipt,
        profile: String,
        folder: String,
        command: RunCommand,
    },
    RunStatus {
        receipt: Receipt,
        stdout_from: u64,
        stderr_from: u64,
    },
    RunCancel {
        receipt: Receipt,
    },
}

impl HostRequest {
    /// The result contains keys and content: wipe it after sealing, never log it.
    pub fn encode(self) -> Result<Vec<u8>, FileWireError> {
        encode_clear(self)
    }

    /// `data` contains keys and content: wipe it after decoding, never log it.
    pub fn decode(data: &[u8]) -> Result<Self, FileWireError> {
        decode_clear(data)
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Exports | Self::RunProfiles => true,
            Self::List {
                export,
                path,
                after,
            } => {
                valid_id(export)
                    && optional(path.as_deref(), valid_path)
                    && optional(after.as_deref(), valid_cursor)
            }
            Self::Stat { origin } | Self::ReadText { origin, .. } => origin.is_valid(),
            Self::Search {
                export,
                path,
                name,
                text,
            } => {
                let query = |value: &str| plain(value, MAX_QUERY_BYTES);
                valid_id(export)
                    && optional(path.as_deref(), valid_path)
                    && (name.is_some() || text.is_some())
                    && optional(name.as_deref(), query)
                    && optional(text.as_deref(), query)
            }
            Self::Change(change) => change.is_valid(),
            Self::ListTrash { export, after } => {
                valid_id(export) && optional(after.as_deref(), valid_cursor)
            }
            Self::AllowWriting { export } => valid_id(export),
            Self::BeginDownload {
                transfer_id,
                origin,
                revision,
                part_size,
                key: _,
            } => {
                valid_id(transfer_id)
                    && origin.is_valid()
                    && valid_id(revision)
                    && PART_SIZES.contains(part_size)
            }
            Self::Part { transfer_id, index } => valid_id(transfer_id) && valid_index(*index),
            Self::BeginUpload {
                transfer_id,
                binding: _,
                size,
                part_size,
                parts,
                target,
                expected,
                change_id,
                key: _,
            } => {
                valid_id(transfer_id)
                    && part_count(*size, *part_size) == Some(*parts)
                    && target.is_valid()
                    && expected.is_valid()
                    && valid_id(change_id)
            }
            Self::PutPart {
                transfer_id,
                index,
                bytes,
            } => valid_id(transfer_id) && valid_part(*index, bytes),
            Self::UploadStatus { transfer_id, from } => valid_id(transfer_id) && valid_index(*from),
            Self::FinishDownload { transfer_id }
            | Self::FinishUpload { transfer_id, .. }
            | Self::CancelTransfer { transfer_id } => valid_id(transfer_id),
            Self::RunStart {
                receipt,
                profile,
                folder,
                command,
            } => {
                receipt.is_valid()
                    && operator_command::valid_selector(profile)
                    && plain(folder, MAX_PATH_BYTES)
                    && command.is_valid()
            }
            Self::RunStatus {
                receipt,
                stdout_from,
                stderr_from,
            } => {
                let max = operator_command::MAX_OUTPUT_BYTES as u64;
                receipt.is_valid() && *stdout_from <= max && *stderr_from <= max
            }
            Self::RunCancel { receipt } => receipt.is_valid(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Exports => "exports",
            Self::List { .. } => "list",
            Self::Stat { .. } => "stat",
            Self::ReadText { .. } => "read_text",
            Self::Search { .. } => "search",
            Self::Change(_) => "change",
            Self::ListTrash { .. } => "list_trash",
            Self::AllowWriting { .. } => "allow_writing",
            Self::BeginDownload { .. } => "begin_download",
            Self::Part { .. } => "part",
            Self::FinishDownload { .. } => "finish_download",
            Self::BeginUpload { .. } => "begin_upload",
            Self::PutPart { .. } => "put_part",
            Self::UploadStatus { .. } => "upload_status",
            Self::FinishUpload { .. } => "finish_upload",
            Self::CancelTransfer { .. } => "cancel_transfer",
            Self::RunProfiles => "run_profiles",
            Self::RunStart { .. } => "run_start",
            Self::RunStatus { .. } => "run_status",
            Self::RunCancel { .. } => "run_cancel",
        }
    }
}

impl fmt::Debug for HostRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostRequest({})", self.name())
    }
}

/// A clear answer. It exists only inside the seal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HostReply {
    /// The visit is open.
    Opened,
    Refused {
        refusal: HostRefusal,
    },
    /// A digest or the final decryption still runs.
    Pending {
        done: u64,
        total: u64,
    },
    Exports {
        exports: Vec<HostExport>,
    },
    /// `left_out`: names were withheld, without saying which.
    List {
        entries: Vec<FileRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        left_out: bool,
    },
    Stat {
        entry: FileRow,
    },
    /// `digest` is the BLAKE3 of the whole text, `text` the piece at `offset`.
    Text {
        revision: String,
        digest: [u8; 32],
        size: u64,
        offset: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
    Search {
        matches: Vec<SearchMatch>,
        complete: bool,
        left_out: bool,
    },
    /// Also the answer to a finished upload.
    Changed {
        result: ChangeResult,
    },
    Trash {
        entries: Vec<TrashEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    WritingAllowed,
    DownloadReady {
        manifest: TransferManifest,
    },
    Part {
        index: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bytes: Vec<u8>,
    },
    /// `digest` is the BLAKE3 of the whole clear file.
    DownloadDone {
        revision: String,
        digest: [u8; 32],
    },
    /// Answers `BeginUpload` and `UploadStatus`. `next` is the following `from`.
    Upload {
        missing: Vec<PartRange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<u32>,
    },
    PartStored {
        index: u32,
    },
    Cancelled,
    RunProfiles {
        profiles: Vec<RunProfile>,
    },
    /// Output from the requested offsets on.
    Run {
        status: CommandStatus,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stdout: Vec<u8>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stderr: Vec<u8>,
    },
}

impl HostReply {
    /// The result contains content: wipe it after sealing, never log it. A page
    /// with many long names can be `TooBig`; the host then sends a shorter one.
    pub fn encode(self) -> Result<Vec<u8>, FileWireError> {
        encode_clear(self)
    }

    /// `data` contains content: wipe it after decoding, never log it.
    pub fn decode(data: &[u8]) -> Result<Self, FileWireError> {
        decode_clear(data)
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Opened | Self::Refused { .. } | Self::WritingAllowed | Self::Cancelled => true,
            Self::Pending { done, total } => done <= total,
            Self::Exports { exports } => {
                exports.len() <= MAX_EXPORTS && exports.iter().all(HostExport::is_valid)
            }
            Self::List { entries, next, .. } => {
                entries.len() <= MAX_LIST_ENTRIES
                    && entries.iter().all(FileRow::is_valid)
                    && optional(next.as_deref(), valid_cursor)
            }
            Self::Stat { entry } => entry.is_valid(),
            Self::Text {
                revision,
                digest: _,
                size,
                offset,
                text,
            } => {
                valid_id(revision)
                    && text.len() <= MAX_INLINE_TEXT
                    && offset
                        .checked_add(text.len() as u64)
                        .is_some_and(|end| end <= *size)
                    && (!text.is_empty() || offset == size)
            }
            Self::Search { matches, .. } => {
                matches.len() <= MAX_SEARCH_MATCHES && matches.iter().all(SearchMatch::is_valid)
            }
            Self::Changed { result } => result.is_valid(),
            Self::Trash { entries, next } => {
                entries.len() <= MAX_TRASH_ENTRIES
                    && entries.iter().all(TrashEntry::is_valid)
                    && optional(next.as_deref(), valid_cursor)
            }
            Self::DownloadReady { manifest } => manifest.is_valid(),
            Self::Part { index, bytes } => valid_part(*index, bytes),
            Self::DownloadDone { revision, .. } => valid_id(revision),
            Self::Upload { missing, next } => valid_ranges(missing) && next.is_none_or(valid_index),
            Self::PartStored { index } => valid_index(*index),
            Self::RunProfiles { profiles } => {
                profiles.len() <= operator_command::MAX_PROFILES
                    && profiles.iter().all(RunProfile::is_valid)
            }
            Self::Run {
                status,
                stdout,
                stderr,
            } => {
                status.is_valid()
                    && stdout.len() as u64 <= status.stdout_bytes
                    && stderr.len() as u64 <= status.stderr_bytes
            }
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Refused { .. } => "refused",
            Self::Pending { .. } => "pending",
            Self::Exports { .. } => "exports",
            Self::List { .. } => "list",
            Self::Stat { .. } => "stat",
            Self::Text { .. } => "text",
            Self::Search { .. } => "search",
            Self::Changed { .. } => "changed",
            Self::Trash { .. } => "trash",
            Self::WritingAllowed => "writing_allowed",
            Self::DownloadReady { .. } => "download_ready",
            Self::Part { .. } => "part",
            Self::DownloadDone { .. } => "download_done",
            Self::Upload { .. } => "upload",
            Self::PartStored { .. } => "part_stored",
            Self::Cancelled => "cancelled",
            Self::RunProfiles { .. } => "run_profiles",
            Self::Run { .. } => "run",
        }
    }
}

impl fmt::Debug for HostReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostReply({})", self.name())
    }
}

impl From<HostRefusal> for HostReply {
    fn from(refusal: HostRefusal) -> Self {
        Self::Refused { refusal }
    }
}

/// A message encoded as `json_len: u32 BE | json | raw tail`. Large content
/// travels in the tail, because JSON escaping could double a text beyond the
/// frame limit and would turn bytes into a list of numbers.
trait ClearMessage: Serialize + DeserializeOwned {
    fn accepted(&self) -> bool;
    /// Moves the content out, so that the JSON header does not repeat it.
    fn take_tail(&mut self) -> Result<Vec<u8>, FileWireError>;
    /// Puts the content back. A header that already has it is refused.
    fn put_tail(&mut self, tail: &[u8]) -> Result<(), FileWireError>;
}

impl ClearMessage for HostRequest {
    fn accepted(&self) -> bool {
        self.is_valid()
    }

    fn take_tail(&mut self) -> Result<Vec<u8>, FileWireError> {
        match self {
            Self::Change(change) => change.op.take_tail(),
            Self::PutPart { bytes, .. } => Ok(mem::take(bytes)),
            _ => Ok(Vec::new()),
        }
    }

    fn put_tail(&mut self, tail: &[u8]) -> Result<(), FileWireError> {
        match self {
            Self::Change(change) => change.op.put_tail(tail),
            Self::PutPart { bytes, .. } => put_bytes(bytes, tail),
            _ => no_tail(tail),
        }
    }
}

impl ClearMessage for HostReply {
    fn accepted(&self) -> bool {
        self.is_valid()
    }

    fn take_tail(&mut self) -> Result<Vec<u8>, FileWireError> {
        match self {
            Self::Text { text, .. } => Ok(mem::take(text).into_bytes()),
            Self::Part { bytes, .. } => Ok(mem::take(bytes)),
            Self::Run { stdout, stderr, .. } => {
                let tail = join_tail(stdout, stderr)?;
                stdout.clear();
                stderr.clear();
                Ok(tail)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn put_tail(&mut self, tail: &[u8]) -> Result<(), FileWireError> {
        match self {
            Self::Text { text, .. } => put_text(text, tail),
            Self::Part { bytes, .. } => put_bytes(bytes, tail),
            Self::Run { stdout, stderr, .. } => {
                let (stdout_tail, stderr_tail) = split_tail(tail)?;
                put_bytes(stdout, stdout_tail)?;
                put_bytes(stderr, stderr_tail)
            }
            _ => no_tail(tail),
        }
    }
}

fn encode_clear<M: ClearMessage>(mut message: M) -> Result<Vec<u8>, FileWireError> {
    if !message.accepted() {
        return Err(FileWireError::Invalid);
    }
    let tail = message.take_tail()?;
    let header = serde_json::to_vec(&message).map_err(|_| FileWireError::Invalid)?;
    let header_len = u32::try_from(header.len())
        .map_err(|_| FileWireError::TooBig)?
        .to_be_bytes();
    let total = header_len
        .len()
        .checked_add(header.len())
        .and_then(|len| len.checked_add(tail.len()))
        .filter(|len| *len <= MAX_CLEAR_MESSAGE)
        .ok_or(FileWireError::TooBig)?;
    let mut data = Vec::with_capacity(total);
    data.extend_from_slice(&header_len);
    data.extend_from_slice(&header);
    data.extend_from_slice(&tail);
    Ok(data)
}

fn decode_clear<M: ClearMessage>(data: &[u8]) -> Result<M, FileWireError> {
    if data.len() > MAX_CLEAR_MESSAGE {
        return Err(FileWireError::TooBig);
    }
    let (header, tail) = split_tail(data)?;
    let mut message: M = serde_json::from_slice(header).map_err(|_| FileWireError::Invalid)?;
    message.put_tail(tail)?;
    if !message.accepted() {
        return Err(FileWireError::Invalid);
    }
    Ok(message)
}

/// `first_len: u32 BE | first | second`.
fn join_tail(first: &[u8], second: &[u8]) -> Result<Vec<u8>, FileWireError> {
    let first_len = u32::try_from(first.len()).map_err(|_| FileWireError::TooBig)?;
    Ok([&first_len.to_be_bytes()[..], first, second].concat())
}

fn split_tail(data: &[u8]) -> Result<(&[u8], &[u8]), FileWireError> {
    let (first_len, rest) = data
        .split_first_chunk::<4>()
        .ok_or(FileWireError::Invalid)?;
    let first_len =
        usize::try_from(u32::from_be_bytes(*first_len)).map_err(|_| FileWireError::Invalid)?;
    rest.split_at_checked(first_len)
        .ok_or(FileWireError::Invalid)
}

fn put_bytes(field: &mut Vec<u8>, tail: &[u8]) -> Result<(), FileWireError> {
    if !field.is_empty() {
        return Err(FileWireError::Invalid);
    }
    field.extend_from_slice(tail);
    Ok(())
}

fn put_text(field: &mut String, tail: &[u8]) -> Result<(), FileWireError> {
    if !field.is_empty() {
        return Err(FileWireError::Invalid);
    }
    field.push_str(std::str::from_utf8(tail).map_err(|_| FileWireError::Invalid)?);
    Ok(())
}

fn no_tail(tail: &[u8]) -> Result<(), FileWireError> {
    if tail.is_empty() {
        Ok(())
    } else {
        Err(FileWireError::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::cloud_files::FilesCommand;
    use crate::operator_command::CommandState;
    use crate::session_wire::{SESSION_WIRE_MINOR, features};
    use crate::test_support::{TestResult, ctx};

    const PART: u32 = 64 * 1024;

    fn origin(path: &str) -> FileOrigin {
        FileOrigin {
            export: "export-1".into(),
            path: path.into(),
        }
    }

    fn known() -> Expected {
        Expected::Revision {
            revision: "rev-1".into(),
            digest: Some([4; 32]),
        }
    }

    fn change(op: ChangeOp, expected: Expected) -> HostRequest {
        HostRequest::Change(Change {
            change_id: "change-1".into(),
            origin: origin("notes/a.txt"),
            expected,
            op,
        })
    }

    fn edit(text: TextChange) -> HostRequest {
        change(ChangeOp::EditText(text), known())
    }

    fn exact(old: &str, new: &str) -> TextChange {
        TextChange::Exact {
            old: old.into(),
            new: new.into(),
            replace_all: false,
        }
    }

    fn receipt() -> Receipt {
        Receipt {
            request_id: "a".repeat(32),
            digest: [3; 32],
        }
    }

    fn manifest(size: u64, part_size: u32, parts: u32) -> TransferManifest {
        TransferManifest {
            transfer_id: "transfer-1".into(),
            origin: origin("notes/a.txt"),
            revision: "rev-1".into(),
            size,
            part_size,
            parts,
        }
    }

    fn upload(size: u64, part_size: u32, parts: u32) -> HostRequest {
        HostRequest::BeginUpload {
            transfer_id: "transfer-1".into(),
            binding: [5; 32],
            size,
            part_size,
            parts,
            target: origin("notes/b.txt"),
            expected: Expected::Absent,
            change_id: "change-1".into(),
            key: TransferKey::new([6; 32]),
        }
    }

    fn row(name: &str, addressable: bool) -> FileRow {
        FileRow {
            name: name.into(),
            addressable,
            kind: EntryKind::File,
            size: None,
            revision: "rev-1".into(),
        }
    }

    fn text_reply(size: u64, offset: u64, text: &str) -> HostReply {
        HostReply::Text {
            revision: "rev-1".into(),
            digest: [7; 32],
            size,
            offset,
            text: text.into(),
        }
    }

    fn run_reply(stdout: &[u8], stderr: &[u8]) -> HostReply {
        HostReply::Run {
            status: CommandStatus {
                receipt: receipt(),
                profile: "tools".into(),
                cwd: "work".into(),
                state: CommandState::Exited,
                exit_code: Some(0),
                signal: None,
                stdout_bytes: 3,
                stderr_bytes: 2,
                stdout_truncated: false,
                stderr_truncated: false,
            },
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    fn requests() -> Vec<HostRequest> {
        let id = || String::from("transfer-1");
        vec![
            HostRequest::Exports,
            HostRequest::List {
                export: "export-1".into(),
                path: None,
                after: None,
            },
            HostRequest::List {
                export: "export-1".into(),
                path: Some("notes".into()),
                after: Some("cursor:1".into()),
            },
            HostRequest::Stat {
                origin: origin("notes"),
            },
            HostRequest::ReadText {
                origin: origin("notes/a.txt"),
                offset: 9,
            },
            HostRequest::Search {
                export: "export-1".into(),
                path: None,
                name: Some("a b".into()),
                text: Some("\"needle\"".into()),
            },
            change(
                ChangeOp::CreateFile {
                    text: String::new(),
                },
                Expected::Absent,
            ),
            change(
                ChangeOp::CreateFile {
                    text: "line\n".into(),
                },
                Expected::Absent,
            ),
            change(ChangeOp::CreateFolder, Expected::Absent),
            edit(exact("old\0", "neu\u{fc}")),
            edit(exact("old", "")),
            edit(TextChange::Patch {
                text: "@@ -1 +1 @@".into(),
            }),
            edit(TextChange::Full {
                text: String::new(),
            }),
            change(
                ChangeOp::Rename {
                    name: "b.txt".into(),
                },
                known(),
            ),
            change(
                ChangeOp::Move {
                    to: "other/a.txt".into(),
                },
                known(),
            ),
            change(
                ChangeOp::Delete {
                    permanent: false,
                    include_hidden: true,
                },
                known(),
            ),
            change(
                ChangeOp::Restore {
                    trash_id: "trash-1".into(),
                },
                Expected::Absent,
            ),
            change(
                ChangeOp::Purge {
                    trash_id: "trash-1".into(),
                },
                known(),
            ),
            change(
                ChangeOp::EmptyTrash {
                    trash_id: "trash-1".into(),
                    count: 70,
                },
                known(),
            ),
            HostRequest::ListTrash {
                export: "export-1".into(),
                after: None,
            },
            HostRequest::AllowWriting {
                export: "export-1".into(),
            },
            HostRequest::BeginDownload {
                transfer_id: id(),
                origin: origin("notes/a.txt"),
                revision: "rev-1".into(),
                part_size: PART,
                key: TransferKey::new([6; 32]),
            },
            HostRequest::Part {
                transfer_id: id(),
                index: 0,
            },
            HostRequest::FinishDownload { transfer_id: id() },
            upload(u64::from(PART) + 1, PART, 2),
            HostRequest::PutPart {
                transfer_id: id(),
                index: MAX_PARTS - 1,
                bytes: vec![0xff; MAX_SEALED_PART_BYTES],
            },
            HostRequest::UploadStatus {
                transfer_id: id(),
                from: 0,
            },
            HostRequest::FinishUpload {
                transfer_id: id(),
                digest: [8; 32],
            },
            HostRequest::CancelTransfer { transfer_id: id() },
            HostRequest::RunProfiles,
            HostRequest::RunStart {
                receipt: receipt(),
                profile: "tools".into(),
                folder: "/srv/work".into(),
                command: RunCommand::Argv {
                    argv: vec!["/usr/bin/git".into(), "status".into()],
                },
            },
            HostRequest::RunStart {
                receipt: receipt(),
                profile: "tools".into(),
                folder: "work".into(),
                command: RunCommand::Shell {
                    line: "ls |\n\twc -l".into(),
                },
            },
            HostRequest::RunStatus {
                receipt: receipt(),
                stdout_from: operator_command::MAX_OUTPUT_BYTES as u64,
                stderr_from: 0,
            },
            HostRequest::RunCancel { receipt: receipt() },
        ]
    }

    fn replies() -> Vec<HostReply> {
        vec![
            HostReply::Opened,
            HostRefusal::Changed.into(),
            HostRefusal::PatchMismatch { line: 12 }.into(),
            HostRefusal::HiddenContent { count: 2 }.into(),
            HostReply::Pending { done: 1, total: 2 },
            HostReply::Exports {
                exports: vec![HostExport {
                    id: "export-1".into(),
                    label: "Home".into(),
                    absolute_path: Some("/srv/home".into()),
                    writable: false,
                    may_allow_writing: true,
                }],
            },
            HostReply::List {
                entries: vec![row(".profile", true), row("bad/\u{fffd}", false)],
                next: Some("cursor:2".into()),
                left_out: true,
            },
            HostReply::Stat {
                entry: row("a.txt", true),
            },
            text_reply(9, 3, "\"text\""),
            text_reply(0, 0, ""),
            HostReply::Search {
                matches: vec![SearchMatch {
                    path: "notes/a.txt".into(),
                    kind: EntryKind::File,
                    size: Some(0),
                    revision: "rev-1".into(),
                    line: Some(3),
                    excerpt: Some("needle".into()),
                }],
                complete: false,
                left_out: false,
            },
            HostReply::Changed {
                result: ChangeResult {
                    change_id: "change-1".into(),
                    origin: Some(origin("notes/a.txt")),
                    revision: Some("rev-2".into()),
                    digest: Some([9; 32]),
                    trash_id: None,
                },
            },
            HostReply::Changed {
                result: ChangeResult {
                    change_id: "change-1".into(),
                    origin: None,
                    revision: None,
                    digest: None,
                    trash_id: Some("trash-1".into()),
                },
            },
            HostReply::Trash {
                entries: vec![TrashEntry {
                    trash_id: "trash-1".into(),
                    origin: origin("notes"),
                    kind: EntryKind::Directory,
                    size: None,
                    revision: "rev-1".into(),
                    deleted_at_ms: 1,
                }],
                next: None,
            },
            HostReply::WritingAllowed,
            HostReply::DownloadReady {
                manifest: manifest(1, PART, 1),
            },
            HostReply::Part {
                index: 0,
                bytes: vec![0xff; MAX_SEALED_PART_BYTES],
            },
            HostReply::DownloadDone {
                revision: "rev-1".into(),
                digest: [1; 32],
            },
            HostReply::Upload {
                missing: vec![
                    PartRange { first: 0, count: 2 },
                    PartRange { first: 5, count: 1 },
                ],
                next: Some(6),
            },
            HostReply::PartStored { index: 3 },
            HostReply::Cancelled,
            HostReply::RunProfiles {
                profiles: vec![
                    RunProfile {
                        id: "tools".into(),
                        account: "worker".into(),
                        folders: vec!["work".into()],
                        mode: RunMode::Shell,
                        interpreter: Some(vec!["/usr/bin/bash".into(), "-c".into()]),
                    },
                    RunProfile {
                        id: "date".into(),
                        account: "worker".into(),
                        folders: vec!["work".into()],
                        mode: RunMode::Argv {
                            argv: vec!["/usr/bin/date".into()],
                        },
                        interpreter: None,
                    },
                ],
            },
            run_reply(&[0, 0xff, b'"'], b"no"),
            run_reply(b"", b""),
        ]
    }

    /// A clear message as a foreign peer could send it.
    fn raw(json: &str, tail: &[u8]) -> TestResult<Vec<u8>> {
        let mut data = join_tail(json.as_bytes(), &[]).map_err(ctx("header"))?;
        data.extend_from_slice(tail);
        Ok(data)
    }

    #[test]
    fn every_request_and_reply_round_trips() -> TestResult {
        let mut names = BTreeSet::new();
        for request in requests() {
            names.insert(request.name());
            let data = request.clone().encode().map_err(ctx("encode request"))?;
            assert!(data.len() <= MAX_CLEAR_MESSAGE);
            assert_eq!(HostRequest::decode(&data), Ok(request));
        }
        assert_eq!(names.len(), 20);

        let mut names = BTreeSet::new();
        for reply in replies() {
            names.insert(reply.name());
            let data = reply.clone().encode().map_err(ctx("encode reply"))?;
            assert!(data.len() <= MAX_CLEAR_MESSAGE);
            assert_eq!(HostReply::decode(&data), Ok(reply));
        }
        assert_eq!(names.len(), 19);
        Ok(())
    }

    #[test]
    fn largest_text_with_escapes_fits_into_one_message() -> TestResult {
        let text = "\"\n".repeat(MAX_INLINE_TEXT / 2);
        assert_eq!(text.len(), MAX_INLINE_TEXT);
        let reply = text_reply(MAX_INLINE_TEXT as u64, 0, &text);
        let data = reply.clone().encode().map_err(ctx("encode reply"))?;
        assert_eq!(HostReply::decode(&data), Ok(reply));

        let request = edit(TextChange::Full { text: text.clone() });
        let data = request.clone().encode().map_err(ctx("encode request"))?;
        assert_eq!(HostRequest::decode(&data), Ok(request));
        FrameBody::Record(data)
            .into_frame()
            .map_err(ctx("record frame"))?;

        assert!(!edit(TextChange::Full { text: text + "x" }).is_valid());
        Ok(())
    }

    #[test]
    fn content_stays_part_of_the_plain_json() -> TestResult {
        let json = |text: &str| {
            serde_json::to_string(&edit(exact(text, "new"))).map_err(ctx("serialize change"))
        };
        let first = json("one")?;
        assert_ne!(first, json("two")?);
        let back: HostRequest = serde_json::from_str(&first).map_err(ctx("deserialize change"))?;
        assert_eq!(back, edit(exact("one", "new")));
        Ok(())
    }

    #[test]
    fn frame_bodies_round_trip_and_stay_strict() -> TestResult {
        let card = KeyCard::new(vec![2; MAX_KEY_CARD_BYTES]).map_err(ctx("card"))?;
        for body in [
            FrameBody::Hello(VisitHello { card: card.clone() }),
            FrameBody::Context(VisitContext {
                card: card.clone(),
                context: [1; 32],
                host_time_ms: 1,
            }),
            FrameBody::Open(VisitOpen {
                envelope: vec![3; MAX_VISIT_ENVELOPE_BYTES],
            }),
            FrameBody::Record(vec![4; MAX_SEALED_FILE_FRAME - 1]),
            FrameBody::Refused,
        ] {
            let frame = body.clone().into_frame().map_err(ctx("into frame"))?;
            assert_eq!(FrameBody::from_frame(&frame), Ok(body));
        }
        for body in [
            FrameBody::Context(VisitContext {
                card: card.clone(),
                context: [0; 32],
                host_time_ms: 1,
            }),
            FrameBody::Context(VisitContext {
                card,
                context: [1; 32],
                host_time_ms: 0,
            }),
            FrameBody::Open(VisitOpen { envelope: vec![] }),
            FrameBody::Open(VisitOpen {
                envelope: vec![3; MAX_VISIT_ENVELOPE_BYTES + 1],
            }),
            FrameBody::Record(vec![]),
            FrameBody::Record(vec![4; MAX_SEALED_FILE_FRAME]),
        ] {
            assert!(body.into_frame().is_err());
        }

        let mut no_context = tagged(TAG_CONTEXT, &[&1_u64.to_be_bytes(), &[0; 32], &[2]]);
        assert_eq!(no_context.len(), 42);
        for data in [
            vec![0, 1],
            vec![6, 1],
            vec![TAG_HELLO],
            vec![TAG_OPEN],
            vec![TAG_RECORD],
            vec![TAG_REFUSED, 0],
            no_context.clone(),
            tagged(TAG_HELLO, &[&[2; MAX_KEY_CARD_BYTES + 1]]),
            tagged(TAG_OPEN, &[&[3; MAX_VISIT_ENVELOPE_BYTES + 1]]),
        ] {
            let frame = SealedFileFrame::new(data).map_err(ctx("frame"))?;
            assert!(FrameBody::from_frame(&frame).is_err());
        }
        // The same bytes with a real context are fine, but never cut short.
        no_context[9] = 1;
        for len in 1..=no_context.len() {
            let frame = SealedFileFrame::new(no_context[..len].to_vec()).map_err(ctx("frame"))?;
            assert_eq!(
                FrameBody::from_frame(&frame).is_ok(),
                len == no_context.len()
            );
        }
        assert_eq!(KeyCard::new(vec![]), Err(FileWireError::Invalid));
        assert_eq!(
            KeyCard::new(vec![0; MAX_KEY_CARD_BYTES + 1]),
            Err(FileWireError::TooBig)
        );
        Ok(())
    }

    #[test]
    fn binary_frames_have_strict_sizes_and_headers() -> TestResult {
        let largest =
            SealedFileFrame::new(vec![7; MAX_SEALED_FILE_FRAME]).map_err(ctx("largest frame"))?;
        let id = "i".repeat(MAX_FRAME_ID_BYTES);
        let data = encode_file_frame(&id, &largest).map_err(ctx("encode frame"))?;
        assert!(data.len() <= 1024 * 1024);
        assert_eq!(decode_file_frame(&data), Ok((id, largest)));

        assert_eq!(SealedFileFrame::new(vec![]), Err(FileWireError::Invalid));
        assert_eq!(
            SealedFileFrame::new(vec![7; MAX_SEALED_FILE_FRAME + 1]),
            Err(FileWireError::TooBig)
        );
        let mut oversize = b"HCF2\x01c".to_vec();
        oversize.resize(oversize.len() + MAX_SEALED_FILE_FRAME + 1, 7);
        assert_eq!(decode_file_frame(&oversize), Err(FileWireError::TooBig));

        let small = SealedFileFrame::new(vec![7]).map_err(ctx("small frame"))?;
        let long_id = "i".repeat(MAX_FRAME_ID_BYTES + 1);
        for id in ["", "a b", "a\n", "\u{fc}", long_id.as_str()] {
            assert_eq!(encode_file_frame(id, &small), Err(FileWireError::Invalid));
        }
        let mut long = b"HCF2\x81".to_vec();
        long.extend_from_slice(long_id.as_bytes());
        long.push(7);
        assert_eq!(decode_file_frame(&long), Err(FileWireError::Invalid));

        // Every cut, up to and including an empty payload.
        let data = encode_file_frame("c12", &small).map_err(ctx("encode frame"))?;
        for len in 0..data.len() {
            assert_eq!(decode_file_frame(&data[..len]), Err(FileWireError::Invalid));
        }
        for bad in [
            &b"HCF1\x01c\0\0\0\0\0\0\0\0\0data"[..],
            b"HCF2\0data",
            b"HCF2\x01 data",
            b"HCF2\x01\xffdata",
        ] {
            assert_eq!(decode_file_frame(bad), Err(FileWireError::Invalid));
        }
        Ok(())
    }

    #[test]
    fn malformed_clear_messages_are_refused() -> TestResult {
        let put = r#"{"put_part":{"transfer_id":"t1","index":0}}"#;
        assert!(HostRequest::decode(&raw(put, b"x")?).is_ok());
        let create = r#"{"change":{"change_id":"c1","origin":{"export":"e1","path":"a"},"expected":"absent","op":{"create_file":{}}}}"#;
        assert!(HostRequest::decode(&raw(create, b"x")?).is_ok());
        let exact = r#"{"change":{"change_id":"c1","origin":{"export":"e1","path":"a"},"expected":{"revision":{"revision":"r1"}},"op":{"edit_text":{"exact":{"replace_all":false}}}}}"#;
        assert!(HostRequest::decode(&raw(exact, b"\0\0\0\x01ab")?).is_ok());

        for data in [
            vec![],
            vec![0, 0, 0],
            b"\0\0\0\x0a\"exports\"".to_vec(),
            b"\xff\xff\xff\xff\"exports\"".to_vec(),
            raw(r#""exports""#, b"x")?,
            raw(r#""unknown""#, b"")?,
            // Content missing, or in the header as well as in the tail.
            raw(put, b"")?,
            raw(
                r#"{"put_part":{"transfer_id":"t1","index":0,"bytes":[1]}}"#,
                b"",
            )?,
            raw(
                r#"{"put_part":{"transfer_id":"t1","index":0,"bytes":[1]}}"#,
                b"x",
            )?,
            raw(
                &create.replace(r#""create_file":{}"#, r#""create_file":{"text":"a"}"#),
                b"x",
            )?,
            raw(create, b"\xff")?,
            // Inner length missing or beyond the tail.
            raw(exact, b"")?,
            raw(exact, b"\0\0\0")?,
            raw(exact, b"\0\0\0\x03ab")?,
            raw(exact, b"\xff\xff\xff\xffab")?,
            raw(exact, b"\0\0\0\x01\xffb")?,
            // Unknown fields.
            raw(r#"{"exports":{"role":"owner"}}"#, b"")?,
            raw(r#"{"list":{"export":"e1","role":"owner"}}"#, b"")?,
            raw(
                r#"{"stat":{"origin":{"export":"e1","path":"a","device":"d"}}}"#,
                b"",
            )?,
        ] {
            assert_eq!(HostRequest::decode(&data), Err(FileWireError::Invalid));
        }
        assert_eq!(
            HostRequest::decode(&vec![0; MAX_CLEAR_MESSAGE + 1]),
            Err(FileWireError::TooBig)
        );

        let run = run_reply(b"out", b"no")
            .encode()
            .map_err(ctx("encode run"))?;
        // Without the last byte of stderr this is a shorter, still valid piece;
        // without the end of stdout its inner length is wrong.
        assert!(HostReply::decode(&run[..run.len() - 1]).is_ok());
        assert!(HostReply::decode(&run[..run.len() - 3]).is_err());
        assert!(!run_reply(b"long", b"no").is_valid());
        assert!(!run_reply(b"out", b"long").is_valid());
        Ok(())
    }

    #[test]
    fn paths_names_and_ids_are_bounded() {
        let component = "c".repeat(MAX_COMPONENT_BYTES);
        let deep = "a/".repeat(MAX_PATH_BYTES / 2 - 1);
        for path in ["a", ".profile", "a b/\u{fc}/...", component.as_str()] {
            assert!(valid_path(path), "{path}");
        }
        assert!(valid_path(&format!("{deep}ab")));
        let long_component = format!("{component}c");
        let long_path = format!("{deep}abc");
        for path in [
            "",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "a/../b",
            "a/./b",
            "a\nb",
            "a\0b",
            long_component.as_str(),
            long_path.as_str(),
        ] {
            assert!(!valid_path(path), "{path:?}");
        }
        assert!(!valid_component("a/b"));

        let id = "i".repeat(MAX_ID_BYTES);
        assert!(valid_id(&id));
        assert!(valid_id("0b9c7e1a-5d1f_4c"));
        let long_id = format!("{id}i");
        for id in ["", "a b", "a/b", "a.b", "\u{fc}", long_id.as_str()] {
            assert!(!valid_id(id), "{id:?}");
        }

        assert!(row("a", true).is_valid());
        assert!(!row("a/b", true).is_valid());
        assert!(row("a/b", false).is_valid());
        assert!(!row("a\nb", false).is_valid());
        assert!(!row("", false).is_valid());
    }

    #[test]
    fn lists_and_queries_are_bounded() {
        let list = |count| HostReply::List {
            entries: vec![row("a", true); count],
            next: None,
            left_out: false,
        };
        assert!(list(MAX_LIST_ENTRIES).is_valid());
        assert!(!list(MAX_LIST_ENTRIES + 1).is_valid());

        let search = |name: Option<&str>, text: Option<&str>| HostRequest::Search {
            export: "export-1".into(),
            path: None,
            name: name.map(Into::into),
            text: text.map(Into::into),
        };
        assert!(search(Some("a"), None).is_valid());
        assert!(!search(None, None).is_valid());
        assert!(!search(Some(""), Some("a")).is_valid());
        assert!(!search(None, Some("a\nb")).is_valid());
        let long_query = "a".repeat(MAX_QUERY_BYTES + 1);
        assert!(!search(None, Some(long_query.as_str())).is_valid());

        let shell = |line: &str| RunCommand::Shell { line: line.into() };
        assert!(!shell(" \n").is_valid());
        assert!(!shell("ls\x1b").is_valid());
        assert!(!shell(&"a".repeat(MAX_RUN_LINE_BYTES + 1)).is_valid());
        assert!(
            !RunCommand::Argv {
                argv: vec!["git".into()]
            }
            .is_valid()
        );
    }

    #[test]
    fn part_arithmetic_is_exact_and_never_overflows() {
        let part = u64::from(PART);
        for (size, parts, last) in [
            (1, 1, 1),
            (part, 1, PART),
            (part + 1, 2, 1),
            (3 * part - 1, 3, PART - 1),
            (MAX_FILE_BYTES, MAX_PARTS, PART),
        ] {
            assert_eq!(part_count(size, PART), Some(parts));
            assert_eq!(part_len(size, PART, parts - 1), Some(last));
            assert_eq!(part_len(size, PART, parts), None);
            if parts > 1 {
                assert_eq!(part_len(size, PART, 0), Some(PART));
            }
        }
        assert_eq!(part_count(0, PART), Some(0));
        assert_eq!(part_len(0, PART, 0), None);
        assert_eq!(part_len(MAX_FILE_BYTES, PART, u32::MAX), None);
        for size in [MAX_FILE_BYTES + 1, u64::MAX] {
            assert_eq!(part_count(size, PART), None);
            assert_eq!(part_len(size, PART, 0), None);
        }
        for part_size in [0, 1, PART - 1, PART + 1, 2 * MAX_PART_BYTES, u32::MAX] {
            assert_eq!(part_count(1, part_size), None);
        }
        for part_size in PART_SIZES {
            assert_eq!(part_count(1, part_size), Some(1));
        }
    }

    #[test]
    fn transfer_numbers_must_agree() {
        assert!(manifest(0, PART, 0).is_valid());
        assert!(upload(0, PART, 0).is_valid());
        for (size, part_size, parts) in [
            (0, PART, 1),
            (1, PART, 2),
            (1, PART, 0),
            (1, 1000, 1),
            (MAX_FILE_BYTES + 1, PART, MAX_PARTS + 1),
        ] {
            assert!(!manifest(size, part_size, parts).is_valid());
            assert!(!upload(size, part_size, parts).is_valid());
        }

        let put = |index, length| HostRequest::PutPart {
            transfer_id: "transfer-1".into(),
            index,
            bytes: vec![1; length],
        };
        assert!(put(0, 1).is_valid());
        assert!(!put(0, 0).is_valid());
        assert!(!put(0, MAX_SEALED_PART_BYTES + 1).is_valid());
        assert!(!put(MAX_PARTS, 1).is_valid());

        assert!(!HostReply::Pending { done: 2, total: 1 }.is_valid());
        assert!(!text_reply(u64::MAX, u64::MAX, "a").is_valid());
        assert!(!text_reply(3, 1, "abc").is_valid());
        // An empty piece says "end of text" and nothing else.
        assert!(!text_reply(3, 1, "").is_valid());
        assert!(text_reply(3, 3, "").is_valid());

        let missing = |ranges: &[(u32, u32)]| HostReply::Upload {
            missing: ranges
                .iter()
                .map(|&(first, count)| PartRange { first, count })
                .collect(),
            next: None,
        };
        assert!(missing(&[]).is_valid());
        assert!(missing(&[(0, 1), (1, 1), (MAX_PARTS - 1, 1)]).is_valid());
        for ranges in [
            &[(0, 0)][..],
            &[(u32::MAX, 1)],
            &[(1, u32::MAX)],
            &[(MAX_PARTS, 1)],
            &[(0, 2), (1, 1)],
            &[(5, 1), (0, 1)],
        ] {
            assert!(!missing(ranges).is_valid());
        }
    }

    #[test]
    fn a_change_states_the_only_fitting_expectation() {
        let trash_id = || String::from("trash-1");
        for (op, absent) in [
            (ChangeOp::CreateFile { text: "a".into() }, true),
            (ChangeOp::CreateFolder, true),
            (
                ChangeOp::Restore {
                    trash_id: trash_id(),
                },
                true,
            ),
            (ChangeOp::EditText(exact("a", "b")), false),
            (ChangeOp::Rename { name: "b".into() }, false),
            (ChangeOp::Move { to: "b".into() }, false),
            (
                ChangeOp::Delete {
                    permanent: true,
                    include_hidden: false,
                },
                false,
            ),
            (
                ChangeOp::Purge {
                    trash_id: trash_id(),
                },
                false,
            ),
            (
                ChangeOp::EmptyTrash {
                    trash_id: trash_id(),
                    count: 1,
                },
                false,
            ),
        ] {
            let without = change(op.clone(), Expected::Absent);
            let with = change(op, known());
            assert_eq!(without.is_valid(), absent);
            assert_eq!(with.is_valid(), !absent);
            let wrong = if absent { with } else { without };
            assert_eq!(wrong.encode(), Err(FileWireError::Invalid));
        }
        let same = ChangeOp::Move {
            to: "notes/a.txt".into(),
        };
        assert!(!change(same, known()).is_valid());
        let nested = ChangeOp::Rename { name: "a/b".into() };
        assert!(!change(nested, known()).is_valid());
        let nothing = ChangeOp::EmptyTrash {
            trash_id: trash_id(),
            count: 0,
        };
        assert!(!change(nothing, known()).is_valid());
        assert!(!edit(exact("", "new")).is_valid());
        assert!(
            !edit(TextChange::Patch {
                text: String::new()
            })
            .is_valid()
        );
        let half = "a".repeat(MAX_INLINE_TEXT / 2);
        assert!(edit(exact(&half, &half)).is_valid());
        assert!(!edit(exact(&half, &format!("{half}a"))).is_valid());
    }

    #[test]
    fn the_first_version_stays_separate_and_unchanged() -> TestResult {
        let json = r#"{"op":"list_directory","export_id":"e1","directory":null,"hidden":false,"cursor":null}"#;
        let command = FilesCommand::ListDirectory {
            export_id: "e1".into(),
            directory: None,
            hidden: false,
            cursor: None,
        };
        assert_eq!(
            serde_json::to_string(&command).map_err(ctx("serialize v1"))?,
            json
        );
        assert!(HostRequest::decode(&raw(json, b"")?).is_err());
        for request in requests() {
            let v2 = serde_json::to_vec(&request).map_err(ctx("serialize v2"))?;
            assert!(serde_json::from_slice::<FilesCommand>(&v2).is_err());
        }
        assert_eq!(CLOUD_FILES_V2_FEATURE, "cloud_files.v2");
        assert_ne!(CLOUD_FILES_V2_FEATURE, features::CLOUD_FILES_V1);
        assert_eq!(SESSION_WIRE_MINOR, 5);
        Ok(())
    }

    #[test]
    fn debug_output_shows_no_content() -> TestResult {
        const MARKER: &str = "MARKER";
        let secret = [217_u8; 32];
        let frame = SealedFileFrame::new(secret.to_vec()).map_err(ctx("frame"))?;
        let card = KeyCard::new(secret.to_vec()).map_err(ctx("card"))?;
        let marked = origin(MARKER);
        let begin = HostRequest::BeginDownload {
            transfer_id: MARKER.into(),
            origin: marked.clone(),
            revision: MARKER.into(),
            part_size: PART,
            key: TransferKey::new(secret),
        };
        let run = HostRequest::RunStart {
            receipt: Receipt {
                request_id: MARKER.into(),
                digest: secret,
            },
            profile: MARKER.into(),
            folder: MARKER.into(),
            command: RunCommand::Shell {
                line: MARKER.into(),
            },
        };
        let stored = Change {
            change_id: MARKER.into(),
            origin: marked.clone(),
            expected: Expected::Revision {
                revision: MARKER.into(),
                digest: Some(secret),
            },
            op: ChangeOp::EditText(exact(MARKER, MARKER)),
        };
        for shown in [
            format!("{frame:?}"),
            format!("{card:?}"),
            format!("{:?}", TransferKey::new(secret)),
            format!("{:?}", FrameBody::Record(secret.to_vec())),
            format!("{:?}", FrameBody::Hello(VisitHello { card })),
            format!("{marked:?}"),
            format!("{:?}", exact(MARKER, MARKER)),
            format!("{:?}", stored.op),
            format!("{:?}", stored.expected),
            format!("{stored:?}"),
            format!("{:?}", HostRequest::Change(stored)),
            format!("{begin:?}"),
            format!("{run:?}"),
            format!("{:?}", row(MARKER, true)),
            format!("{:?}", text_reply(6, 0, MARKER)),
            format!("{:?}", run_reply(MARKER.as_bytes(), MARKER.as_bytes())),
            format!(
                "{:?}",
                HostReply::Stat {
                    entry: row(MARKER, true)
                }
            ),
        ] {
            assert!(!shown.contains(MARKER), "{shown}");
            assert!(!shown.contains("217"), "{shown}");
        }
        assert_eq!(format!("{frame:?}"), "SealedFileFrame { length: 32 }");
        Ok(())
    }
}
