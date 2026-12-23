//! Files of one personal conversation.
//!
//! The transcript stays text-only. Files live in an encrypted side store of
//! the instance, keyed by the canonical ID of the user message that carries
//! them. They reach a model only as data of an outgoing foreground request.
//! A file name, digest, ID or content never enters a log or an error.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read as _},
    os::{
        fd::AsFd as _,
        unix::fs::{FileExt as _, MetadataExt as _},
    },
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, mkdir_at, open_beneath, open_dir_at, read_dir_names,
    same_file_at, unlink_at, write_atomic_at_with_outcome,
};
use harw_media::{MediaError, MediaSource};
use harw_protocol::{
    MediaRef, PortError,
    uia::{
        ASSISTANT_ATTACHMENT_TTL_SECS, AssistantAttachmentContent, AssistantAttachmentId,
        AssistantAttachmentInfo, AssistantAttachmentMedia, AssistantAttachmentMissing,
        AssistantAttachmentPutAction, AssistantAttachmentPutReply, AssistantAttachmentPutRequest,
        AssistantAttachmentPutState, AssistantAttachmentReadReply, AssistantAttachmentReadRequest,
        AssistantAttachmentRef, AssistantAttachmentRefusal, AssistantCapability,
        AssistantHistoryAttachment, AssistantInstanceRef, MAX_ASSISTANT_ATTACHMENT_BYTES,
        MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES, MAX_ASSISTANT_ATTACHMENTS,
        MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS,
    },
};
use harw_session_store::SessionStoreError;
use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::Semaphore;
use zeroize::{Zeroize as _, Zeroizing};

use super::super::{AssistantAdmission, HostConnection, unavailable};
use super::{
    AssistantConversationVisit, AssistantHistoryV2Details,
    history::{MAX_TRANSCRIPT_BYTES, reader_permit, scan_horizon},
};
use crate::{ClientIdentity, HostError};

const DIRECTORY: &str = "chat-attachments-v1";
const DOMAIN: &[u8] = b"harw.personal-uia.chat-attachment.v1\0";
const VERSION: u8 = 1;
const UPLOAD: &str = ".upload";
const MESSAGE: &str = ".message";
/// One transfer chunk needs at most one decryption.
const SEGMENT: u64 = MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES as u64;
const NONCE: usize = 24;
/// Nonce and authentication tag of one segment.
const SEAL: u64 = NONCE as u64 + 16;

// All bounds below protect the memory, storage and transport of this host.
// None is a model limit: images are never counted, and a provider's own limit
// is reported as that provider's error.
/// Announced bytes of all unfinished uploads of one instance.
const MAX_PENDING_BYTES: u64 = 128 * 1024 * 1024;
/// What even the smallest unfinished upload counts for.
const MIN_PENDING_BYTES: u64 = 4 * 1024;
/// Encrypted files of one instance.
const MAX_STORED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Text that one document adds to a request.
const MAX_DOCUMENT_TEXT_BYTES: u64 = 256 * 1024;
/// Document text of one request. Files of its new message are always complete.
const MAX_REQUEST_TEXT_BYTES: u64 = 1024 * 1024;
/// Images of earlier messages that are loaded again for one request.
const MAX_EARLIER_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// One record with the maximum number of files.
const MAX_RECORD_BYTES: usize = 512 * 1024;
/// The vault may write its ciphertext as a JSON list of numbers.
const MAX_SEALED_RECORD_BYTES: usize = MAX_RECORD_BYTES * 4 + 64 * 1024;

const COMMIT_ATTEMPTS: usize = 100;
const COMMIT_WAIT: Duration = Duration::from_millis(10);

const NOT_AGAIN: &str = "not sent again; attach it again if it is needed";

/// Reading a document can take much time and memory.
static DOCUMENTS: Semaphore = Semaphore::const_new(1);

/// Keys and document reading of the local composition. All calls may block.
pub trait AssistantAttachmentVault: Send + Sync {
    /// Seal one small record. The binding is not secret.
    fn seal(&self, binding: &[u8], clear: &[u8]) -> Result<Vec<u8>, HostError>;

    /// Refuses a record that was sealed under another binding.
    fn open(&self, binding: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, HostError>;

    /// The text of a PDF, cut at a character boundary after `max_bytes`.
    fn document_text(
        &self,
        pdf: &[u8],
        max_bytes: usize,
    ) -> Result<AssistantDocumentText, AssistantAttachmentRefusal>;
}

pub struct AssistantDocumentText {
    pub text: Zeroizing<String>,
    /// More text exists than `text` holds.
    pub cut: bool,
}

/// A definite refusal. Nothing was stored or sent.
#[derive(Clone, Copy)]
pub struct AssistantAttachmentRefused {
    pub attachment: Option<AssistantAttachmentId>,
    pub reason: AssistantAttachmentRefusal,
}

/// What one user message adds to a request. Never holds a path.
#[derive(Default)]
pub struct AssistantStoredFiles {
    pub images: Vec<MediaRef>,
    /// File data and notices for the model. Empty without files.
    pub context: String,
}

/// Uploads and recorded files of one mounted instance. The mount must open
/// exactly one store, because finished uploads are indexed in memory. Any other
/// store may only be asked for [`Self::named_file`] and [`Self::file_bytes`].
pub struct AssistantAttachmentStore {
    instance: AssistantInstanceRef,
    scope: ContentDigest,
    directory: File,
    vault: Arc<dyn AssistantAttachmentVault>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Unfinished uploads. They exist only in memory.
    uploads: HashMap<AssistantAttachmentId, Upload>,
    /// Finished files that no message used. Read from disk when absent.
    ready: Option<Ready>,
    /// Encrypted bytes on disk. Counted again when absent.
    stored: Option<u64>,
    tidied: bool,
    /// User messages of turns that did not end yet.
    running: HashMap<ItemId, usize>,
}

struct Upload {
    device: ContentDigest,
    name: String,
    media: AssistantAttachmentMedia,
    bytes: u64,
    digest: ContentDigest,
    expires_at: Timestamp,
    /// A second holder is checking the complete file.
    data: Arc<Zeroizing<Vec<u8>>>,
}

#[derive(Default)]
struct Ready {
    rows: HashMap<AssistantAttachmentId, FileRow>,
    /// Record names that could not be read. They are not absent.
    unread: HashSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct FileKey([u8; 32]);

impl Drop for FileKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TextRow {
    bytes: u64,
    cut: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRow {
    file: AssistantAttachmentInfo,
    /// Width and height of an image.
    pixels: Option<(u32, u32)>,
    /// Extracted text of a PDF.
    text: Option<TextRow>,
    key: FileKey,
    /// The uploading device and expiry stay, so that an unsent message can
    /// give its files back.
    device: ContentDigest,
    expires_at: Timestamp,
}

impl FileRow {
    fn is_image(&self) -> bool {
        self.file.media.image_format().is_some()
    }

    fn text_bytes(&self) -> u64 {
        self.text
            .map_or(self.file.bytes.min(MAX_DOCUMENT_TEXT_BYTES), |text| {
                text.bytes
            })
    }

    fn stored_bytes(&self) -> u64 {
        sealed_len(self.file.bytes) + self.text.map_or(0, |text| sealed_len(text.bytes))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadRecord {
    version: u8,
    row: FileRow,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageRecord {
    version: u8,
    item: ItemId,
    bound_at: Timestamp,
    /// The transcript is known to hold this message.
    settled: bool,
    /// The provider refused a request with these files for good.
    withheld: bool,
    files: Vec<FileRow>,
}

#[derive(Clone, Copy)]
enum Part {
    Content,
    Text,
}

impl Part {
    const fn suffix(self) -> &'static str {
        match self {
            Self::Content => ".blob",
            Self::Text => ".text",
        }
    }
}

enum Written {
    Done,
    /// The file is replaced, but may be lost by a crash.
    Uncertain,
}

enum Found {
    Receiving,
    Ready(Box<FileRow>),
    Refused(AssistantAttachmentRefusal),
}

enum Loaded {
    Image {
        media: MediaRef,
        bytes: Arc<Zeroizing<Vec<u8>>>,
    },
    Document {
        text: Zeroizing<String>,
        cut: bool,
    },
}

/// A checked file before it is stored.
struct Prepared {
    content: Arc<Zeroizing<Vec<u8>>>,
    pixels: Option<(u32, u32)>,
    text: Option<AssistantDocumentText>,
}

/// Runs a short change under the current authority of the call.
type Commit<'a> = dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + 'a;
/// User message IDs of the canonical transcript. `None` if it does not exist.
type Transcript<'a> = dyn Fn() -> Result<Option<HashSet<ItemId>>, HostError> + 'a;

impl AssistantAttachmentStore {
    /// Open the files below the pinned private directory of one instance.
    /// This creates nothing. A missing store holds no files.
    ///
    /// # Errors
    /// Refuses a directory of another user.
    pub fn open(
        instance: AssistantInstanceRef,
        directory: &File,
        vault: Arc<dyn AssistantAttachmentVault>,
    ) -> Result<Arc<Self>, HostError> {
        ensure_owned_directory(directory).map_err(disk)?;
        let scope =
            ContentDigest::of(&serde_json::to_vec(&instance.key).map_err(|_| files_unavailable())?);
        Ok(Arc::new(Self {
            instance,
            scope,
            directory: directory.try_clone().map_err(disk)?,
            vault,
            state: Mutex::default(),
        }))
    }

    /// Run one upload step. The change commits only inside
    /// [`AssistantConversationVisit::while_current`].
    ///
    /// # Errors
    /// Busy or lost authority, or unusable storage. The client asks for the
    /// status instead of repeating a step. Refusals are part of the reply.
    pub async fn put(
        self: &Arc<Self>,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentPutRequest,
    ) -> Result<AssistantAttachmentPutReply, PortError> {
        if visit.admission().instance() != &self.instance {
            return Err(PortError::NotFound);
        }
        let store = Arc::clone(self);
        blocking(move || {
            let connection = Arc::clone(visit.connection());
            let state = store.step(
                device_digest(connection.identity())?,
                request.action,
                Timestamp::now(),
                &|| store.user_messages(&connection),
                &|change| while_current(&visit, change),
            )?;
            Ok(AssistantAttachmentPutReply {
                instance_id: request.instance_id,
                config_revision: request.config_revision,
                state,
            })
        })
        .await
    }

    /// Read one part of a recorded file.
    ///
    /// # Errors
    /// Not found for a message without this file and for any selected thread.
    pub async fn read(
        self: &Arc<Self>,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentReadRequest,
    ) -> Result<AssistantAttachmentReadReply, PortError> {
        if visit.admission().instance() != &self.instance {
            return Err(PortError::NotFound);
        }
        let store = Arc::clone(self);
        blocking(move || {
            let content = store.content(&request, &|| store.user_messages(visit.connection()))?;
            Ok(AssistantAttachmentReadReply {
                instance_id: request.instance_id,
                config_revision: request.config_revision,
                thread_id: request.thread_id,
                item_id: request.item_id,
                index: request.index,
                content,
            })
        })
        .await
    }

    /// One entry per ID, in order. Meant for messages of one authorized page.
    ///
    /// # Errors
    /// An unreadable record is an error and never a message without files.
    pub async fn details(
        self: &Arc<Self>,
        messages: Vec<ItemId>,
    ) -> Result<Vec<AssistantHistoryV2Details>, PortError> {
        let store = Arc::clone(self);
        blocking(move || {
            messages
                .iter()
                .map(|item| store.detail(item).map_err(PortError::from))
                .collect()
        })
        .await
    }

    /// Early answer without any change, e.g. before a message waits in the
    /// queue. [`Self::open_turn`] decides again.
    ///
    /// # Errors
    /// Fails if the stored uploads cannot be read.
    pub async fn check(
        self: &Arc<Self>,
        connection: &Arc<HostConnection>,
        refs: &[AssistantAttachmentRef],
        images: Option<bool>,
    ) -> Result<Result<(), AssistantAttachmentRefused>, PortError> {
        if refs.is_empty() {
            return Ok(Ok(()));
        }
        let device = device_digest(connection.identity())?;
        let (store, refs) = (Arc::clone(self), refs.to_vec());
        blocking(move || {
            let rows = store.resolve(&mut store.lock(), device, &refs, images, Timestamp::now())?;
            Ok(rows.map(|_| ()))
        })
        .await
    }

    /// Check and decrypt the files of one new message. `item` is the canonical
    /// user message ID. Nothing is bound to the message yet.
    ///
    /// # Errors
    /// Fails if the stored uploads cannot be read.
    pub async fn open_turn(
        self: &Arc<Self>,
        connection: &Arc<HostConnection>,
        admission: &AssistantAdmission,
        item: ItemId,
        refs: &[AssistantAttachmentRef],
        images: Option<bool>,
    ) -> Result<Result<AssistantTurnFiles, AssistantAttachmentRefused>, PortError> {
        if admission.instance() != &self.instance {
            return Err(PortError::NotFound);
        }
        let device = if refs.is_empty() {
            None
        } else {
            Some(device_digest(connection.identity())?)
        };
        let (store, refs) = (Arc::clone(self), refs.to_vec());
        let connection = Arc::clone(connection);
        blocking(move || {
            let turn = store.open_files(device, item, &refs, images, Timestamp::now(), &|| {
                store.user_messages(&connection)
            })?;
            Ok(turn.map(|turn| AssistantTurnFiles {
                turn: Arc::new(turn),
                connection,
            }))
        })
        .await
    }

    fn user_messages(
        &self,
        connection: &HostConnection,
    ) -> Result<Option<HashSet<ItemId>>, HostError> {
        let _permit = reader_permit()?;
        let mount = connection
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(&self.instance)
            .ok_or_else(unavailable)?;
        mount.confirm_directory()?;
        let binding = mount
            .catalog
            .read_for_coordinator(&self.instance)?
            .ok_or(HostError::NotFound)?;
        let session = &binding.canonical_session;
        let snapshot = match mount
            .transcripts
            .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
        {
            Ok(snapshot) => snapshot,
            Err(SessionStoreError::NotFound { .. }) => return Ok(None),
            Err(_) => return Err(files_unavailable()),
        };
        let mut items = HashSet::new();
        scan_horizon(session, snapshot, None, |record| {
            let field = |name| record.payload.get(name).and_then(serde_json::Value::as_str);
            if field("type") == Some("user_message")
                && let Some(id) = field("id")
            {
                items.insert(ItemId::try_from_str(id).map_err(|_| files_unavailable())?);
            }
            Ok(())
        })?;
        Ok(Some(items))
    }

    // Taken before any gate of the caller, never inside one.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn step(
        &self,
        device: ContentDigest,
        action: AssistantAttachmentPutAction,
        now: Timestamp,
        transcript: &Transcript<'_>,
        commit: &Commit<'_>,
    ) -> Result<AssistantAttachmentPutState, PortError> {
        use AssistantAttachmentPutAction as Action;
        use AssistantAttachmentPutState as Reply;

        match action {
            Action::Begin {
                name,
                media,
                bytes,
                digest,
            } => {
                let expires_at = now
                    .checked_add(lifetime())
                    .map_err(|_| files_unavailable())?;
                let upload = Upload {
                    device,
                    name,
                    media,
                    bytes,
                    digest,
                    expires_at,
                    data: Arc::default(),
                };
                self.begin(upload, now, transcript, commit)
            }
            Action::Chunk {
                upload,
                offset,
                data_b64,
            } => {
                let data = Zeroizing::new(
                    STANDARD
                        .decode(data_b64.as_bytes())
                        .map_err(|_| PortError::Protocol("invalid Assistant file part".into()))?,
                );
                self.append(device, upload, offset, &data, now, commit)
            }
            Action::Finish { upload } => self.finish(device, upload, now, commit),
            Action::Status { upload } => {
                let mut state = self.lock();
                Ok(match self.find(&mut state, device, &upload, now)? {
                    Found::Refused(reason) => Reply::Refused { reason },
                    Found::Ready(row) => ready(&row),
                    Found::Receiving => receiving(&state, upload),
                })
            }
            Action::Discard { upload } => self.discard(device, upload, now, commit),
        }
    }

    fn begin(
        &self,
        upload: Upload,
        now: Timestamp,
        transcript: &Transcript<'_>,
        commit: &Commit<'_>,
    ) -> Result<AssistantAttachmentPutState, PortError> {
        let mut random = Zeroizing::new([0u8; 32]);
        getrandom::fill(random.as_mut_slice()).map_err(|_| files_unavailable())?;
        let id = AssistantAttachmentId::from_opaque_digest(ContentDigest::of(random.as_slice()));

        let mut state = self.lock();
        self.sweep(&mut state, now)?;
        self.tidy(&mut state, now, transcript);
        let pending = state
            .uploads
            .values()
            .map(|other| other.bytes.max(MIN_PENDING_BYTES))
            .sum::<u64>();
        if pending + upload.bytes.max(MIN_PENDING_BYTES) > MAX_PENDING_BYTES
            || self.stored(&mut state)? + sealed_len(upload.bytes) > MAX_STORED_BYTES
        {
            return Ok(refused(AssistantAttachmentRefusal::StorageFull));
        }
        let expires_at = upload.expires_at;
        let mut upload = Some(upload);
        commit(&mut || {
            self.create_folder()?;
            if let Some(upload) = upload.take() {
                state.uploads.insert(id, upload);
            }
            Ok(())
        })?;
        Ok(AssistantAttachmentPutState::Receiving {
            upload: id,
            offset: 0,
            expires_at,
        })
    }

    fn append(
        &self,
        device: ContentDigest,
        id: AssistantAttachmentId,
        offset: u64,
        data: &[u8],
        now: Timestamp,
        commit: &Commit<'_>,
    ) -> Result<AssistantAttachmentPutState, PortError> {
        let mut state = self.lock();
        match self.find(&mut state, device, &id, now)? {
            Found::Refused(reason) => return Ok(refused(reason)),
            Found::Ready(_) => return Ok(refused(AssistantAttachmentRefusal::OffsetMismatch)),
            Found::Receiving => {}
        }
        let Some(upload) = state.uploads.get_mut(&id) else {
            return Ok(refused(AssistantAttachmentRefusal::Unavailable));
        };
        let received = Arc::get_mut(&mut upload.data).ok_or_else(busy)?;
        if offset != received.len() as u64 {
            return Ok(refused(AssistantAttachmentRefusal::OffsetMismatch));
        }
        if offset + data.len() as u64 > upload.bytes {
            return Ok(refused(AssistantAttachmentRefusal::TooLarge));
        }
        let whole = usize::try_from(upload.bytes).map_err(|_| files_unavailable())?;
        commit(&mut || {
            // One allocation, so that no freed copy of the content remains.
            let missing = whole.saturating_sub(received.len());
            received.reserve_exact(missing);
            received.extend_from_slice(data);
            Ok(())
        })?;
        Ok(receiving(&state, id))
    }

    fn finish(
        &self,
        device: ContentDigest,
        id: AssistantAttachmentId,
        now: Timestamp,
        commit: &Commit<'_>,
    ) -> Result<AssistantAttachmentPutState, PortError> {
        let (mut file, digest, expires_at, data) = {
            let mut state = self.lock();
            match self.find(&mut state, device, &id, now)? {
                Found::Refused(reason) => return Ok(refused(reason)),
                Found::Ready(row) => return Ok(ready(&row)),
                Found::Receiving => {}
            }
            let Some(upload) = state.uploads.get(&id) else {
                return Ok(refused(AssistantAttachmentRefusal::Unavailable));
            };
            if Arc::strong_count(&upload.data) > 1 {
                return Err(busy());
            }
            if upload.data.len() as u64 != upload.bytes {
                return Ok(refused(AssistantAttachmentRefusal::OffsetMismatch));
            }
            let file = AssistantAttachmentInfo {
                id,
                name: upload.name.clone(),
                media: upload.media,
                bytes: upload.bytes,
                digest: upload.digest,
            };
            (
                file,
                upload.digest,
                upload.expires_at,
                Arc::clone(&upload.data),
            )
        };

        let prepared = if ContentDigest::of(&data) == digest {
            self.prepare(file.media, &data)?
        } else {
            Err(AssistantAttachmentRefusal::DigestMismatch)
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                // This content can never be accepted. Release its memory.
                let mut state = self.lock();
                commit(&mut || {
                    state.uploads.remove(&id);
                    Ok(())
                })?;
                return Ok(refused(reason));
            }
        };
        file.bytes = prepared.content.len() as u64;
        file.digest = ContentDigest::of(&prepared.content);
        let mut key = FileKey([0; 32]);
        getrandom::fill(&mut key.0).map_err(|_| files_unavailable())?;
        let row = FileRow {
            file,
            pixels: prepared.pixels,
            text: prepared.text.as_ref().map(|text| TextRow {
                bytes: text.text.len() as u64,
                cut: text.cut,
            }),
            key,
            device,
            expires_at,
        };
        let name = [id_name(&id)?.as_str(), UPLOAD].concat();
        let sealed = self.seal_record(
            &name,
            &UploadRecord {
                version: VERSION,
                row: row.clone(),
            },
        )?;

        let folder = self.create_folder()?;
        {
            let mut state = self.lock();
            let stored = self.stored(&mut state)? + row.stored_bytes();
            if stored > MAX_STORED_BYTES {
                return Ok(refused(AssistantAttachmentRefusal::StorageFull));
            }
            state.stored = Some(stored);
        }
        let written = self.write_parts(&folder, &row, &prepared);
        let mut state = self.lock();
        if let Err(error) = written {
            remove_parts(&folder, &mut state, &row);
            return Err(error.into());
        }
        if !state.uploads.contains_key(&id) {
            remove_parts(&folder, &mut state, &row);
            return Ok(refused(AssistantAttachmentRefusal::Expired));
        }
        let mut recorded = None;
        let committed = commit(&mut || {
            recorded = Some(write(&folder, &name, &sealed));
            Ok(())
        });
        match (committed, recorded) {
            (Ok(()), Some(Ok(Written::Done))) => {
                state.uploads.remove(&id);
                let reply = ready(&row);
                if let Some(index) = &mut state.ready {
                    index.rows.insert(id, row);
                }
                Ok(reply)
            }
            // The record can exist. The next step reads it again.
            (committed, Some(Ok(_))) => {
                self.reload(&mut state);
                committed.and(Err(files_unavailable().into()))
            }
            (committed, None | Some(Err(_))) => {
                remove_parts(&folder, &mut state, &row);
                committed.and(Err(files_unavailable().into()))
            }
        }
    }

    fn discard(
        &self,
        device: ContentDigest,
        id: AssistantAttachmentId,
        now: Timestamp,
        commit: &Commit<'_>,
    ) -> Result<AssistantAttachmentPutState, PortError> {
        let mut state = self.lock();
        match self.find(&mut state, device, &id, now)? {
            Found::Refused(reason) => return Ok(refused(reason)),
            Found::Receiving => commit(&mut || {
                state.uploads.remove(&id);
                Ok(())
            })?,
            Found::Ready(row) => {
                let folder = self.folder()?.ok_or_else(files_unavailable)?;
                commit(&mut || Ok(self.remove_upload(&folder, &mut state, &row)?))?;
            }
        }
        Ok(AssistantAttachmentPutState::Discarded { upload: id })
    }

    /// The type follows from the content, never from the name.
    fn prepare(
        &self,
        media: AssistantAttachmentMedia,
        data: &Arc<Zeroizing<Vec<u8>>>,
    ) -> Result<Result<Prepared, AssistantAttachmentRefusal>, PortError> {
        use AssistantAttachmentRefusal as Refusal;

        if let Some(format) = media.image_format() {
            let clean = || {
                if harw_media::sniff(data).ok()? != format {
                    return None;
                }
                let before = harw_media::inspect(data).ok()?;
                let clean = Zeroizing::new(harw_media::sanitize(data, format).ok()?);
                let after = harw_media::inspect(&clean).ok()?;
                (before == after).then_some((clean, after))
            };
            let Some((clean, size)) = clean() else {
                return Ok(Err(Refusal::ContentMismatch));
            };
            let bytes = clean.len() as u64;
            if bytes > MAX_ASSISTANT_ATTACHMENT_BYTES {
                return Ok(Err(Refusal::TooLarge));
            }
            let digest = ContentDigest::of(&clean);
            if MediaRef::new(digest, format, bytes, size.width, size.height).is_err() {
                return Ok(Err(Refusal::UnsupportedMedia));
            }
            return Ok(Ok(Prepared {
                content: Arc::new(clean),
                pixels: Some((size.width, size.height)),
                text: None,
            }));
        }
        let text = if media == AssistantAttachmentMedia::Pdf {
            if !data.starts_with(b"%PDF-") {
                return Ok(Err(Refusal::ContentMismatch));
            }
            let _permit = DOCUMENTS.try_acquire().map_err(|_| busy())?;
            let limit =
                usize::try_from(MAX_DOCUMENT_TEXT_BYTES).map_err(|_| files_unavailable())?;
            let document = match self.vault.document_text(data, limit) {
                Ok(document) => document,
                Err(reason) => return Ok(Err(reason)),
            };
            if document.text.trim().is_empty() || document.text.len() > limit {
                return Ok(Err(Refusal::UnsupportedMedia));
            }
            Some(document)
        } else {
            if data.contains(&0) || std::str::from_utf8(data).is_err() {
                return Ok(Err(Refusal::ContentMismatch));
            }
            None
        };
        Ok(Ok(Prepared {
            content: Arc::clone(data),
            pixels: None,
            text,
        }))
    }

    /// A file of another device and an unknown one get the same answer.
    fn find(
        &self,
        state: &mut State,
        device: ContentDigest,
        id: &AssistantAttachmentId,
        now: Timestamp,
    ) -> Result<Found, HostError> {
        use AssistantAttachmentRefusal as Refusal;

        let decide = |owner: ContentDigest, expires_at: Timestamp, found: Found| {
            if owner != device {
                Found::Refused(Refusal::Unavailable)
            } else if expires_at <= now {
                Found::Refused(Refusal::Expired)
            } else {
                found
            }
        };
        let index = self.index(state)?;
        if let Some(row) = index.rows.get(id) {
            let found = Found::Ready(Box::new(row.clone()));
            return Ok(decide(row.device, row.expires_at, found));
        }
        if !index.unread.is_empty() && index.unread.contains(&id_name(id)?) {
            // Try again at the next step instead of calling the file unknown.
            self.reload(state);
            return Err(files_unavailable());
        }
        Ok(match state.uploads.get(id) {
            Some(upload) => decide(upload.device, upload.expires_at, Found::Receiving),
            None => Found::Refused(Refusal::Unavailable),
        })
    }

    /// Never drops or reroutes a file: every reference is usable or the whole
    /// message is refused.
    fn resolve(
        &self,
        state: &mut State,
        device: ContentDigest,
        refs: &[AssistantAttachmentRef],
        images: Option<bool>,
        now: Timestamp,
    ) -> Result<Result<Vec<FileRow>, AssistantAttachmentRefused>, HostError> {
        use AssistantAttachmentRefusal as Refusal;

        let mut rows = Vec::with_capacity(refs.len());
        for file in refs {
            let reason = match self.find(state, device, &file.id, now)? {
                Found::Refused(reason) => reason,
                Found::Receiving => Refusal::Unavailable,
                Found::Ready(row) if row.file.reference() != *file => Refusal::DigestMismatch,
                // An unknown ability is no refusal. The provider decides.
                Found::Ready(row) if row.is_image() && images == Some(false) => {
                    Refusal::UnsupportedByModel
                }
                Found::Ready(row) => {
                    rows.push(*row);
                    continue;
                }
            };
            return Ok(Err(AssistantAttachmentRefused {
                attachment: Some(file.id),
                reason,
            }));
        }
        Ok(Ok(rows))
    }

    fn open_files(
        self: &Arc<Self>,
        device: Option<ContentDigest>,
        item: ItemId,
        refs: &[AssistantAttachmentRef],
        images: Option<bool>,
        now: Timestamp,
        transcript: &Transcript<'_>,
    ) -> Result<Result<Turn, AssistantAttachmentRefused>, HostError> {
        let rows = {
            let mut state = self.lock();
            let rows = match device {
                Some(device) => match self.resolve(&mut state, device, refs, images, now)? {
                    Ok(rows) => rows,
                    Err(refused) => return Ok(Err(refused)),
                },
                None => Vec::new(),
            };
            // Housekeeping must not stop a message.
            if self.sweep(&mut state, now).is_err() {
                self.reload(&mut state);
            }
            self.tidy(&mut state, now, transcript);
            *state.running.entry(item.clone()).or_default() += 1;
            rows
        };
        let mut turn = Turn {
            store: Arc::clone(self),
            item,
            rows,
            fresh: Vec::new(),
            images,
            bound: AtomicBool::new(false),
            included: Mutex::default(),
            loans: Mutex::default(),
        };
        for row in &turn.rows {
            match self.load(row, true) {
                Ok(loaded) => turn.fresh.push(loaded),
                Err(_) => {
                    return Ok(Err(AssistantAttachmentRefused {
                        attachment: Some(row.file.id),
                        reason: AssistantAttachmentRefusal::Unavailable,
                    }));
                }
            }
        }
        Ok(Ok(turn))
    }

    /// The message record comes first. Until the uploads are removed, both
    /// name the same files and nothing is lost.
    fn bind(
        &self,
        item: &ItemId,
        rows: &[FileRow],
        now: Timestamp,
        transcript: &Transcript<'_>,
    ) -> Result<(), PortError> {
        // A repeated request ID must not add files to a stored message.
        if transcript()?.is_some_and(|items| items.contains(item)) {
            return Err(busy());
        }
        let name = message_name(item);
        let sealed = self.seal_record(
            &name,
            &MessageRecord {
                version: VERSION,
                item: item.clone(),
                bound_at: now,
                settled: false,
                withheld: false,
                files: rows.to_vec(),
            },
        )?;
        let mut state = self.lock();
        let folder = self.folder()?.ok_or_else(files_unavailable)?;
        if entry_type_at(folder.as_fd(), Path::new(&name))
            .map_err(disk)?
            .is_some()
        {
            return Err(busy());
        }
        let index = self.index(&mut state)?;
        if rows
            .iter()
            .any(|row| !index.rows.contains_key(&row.file.id))
        {
            return Err(busy());
        }
        let bound = match write(&folder, &name, &sealed) {
            Ok(Written::Done) => rows
                .iter()
                .try_for_each(|row| {
                    unlink(&folder, &[id_name(&row.file.id)?.as_str(), UPLOAD].concat())
                })
                .and_then(|()| folder.sync_all().map_err(disk)),
            Ok(Written::Uncertain) => Err(files_unavailable()),
            Err(error) => Err(error),
        };
        if let Err(error) = bound {
            // The turn did not start, so the files stay unsent.
            if self.give_back(&folder, &mut state, item, rows).is_err() {
                warn_unsettled();
            }
            return Err(error.into());
        }
        if let Some(index) = &mut state.ready {
            for row in rows {
                index.rows.remove(&row.file.id);
            }
        }
        Ok(())
    }

    /// Turn the files of a certainly unsent message back into uploads with
    /// their old expiry.
    fn give_back(
        &self,
        folder: &File,
        state: &mut State,
        item: &ItemId,
        rows: &[FileRow],
    ) -> Result<(), HostError> {
        self.reload(state);
        for row in rows {
            let name = [id_name(&row.file.id)?.as_str(), UPLOAD].concat();
            let record = UploadRecord {
                version: VERSION,
                row: row.clone(),
            };
            let sealed = self.seal_record(&name, &record)?;
            if matches!(write(folder, &name, &sealed)?, Written::Uncertain) {
                return Err(files_unavailable());
            }
        }
        unlink(folder, &message_name(item))?;
        folder.sync_all().map_err(disk)
    }

    fn release(&self, item: &ItemId, rows: &[FileRow]) -> Result<(), HostError> {
        let mut state = self.lock();
        let folder = self.folder()?.ok_or_else(files_unavailable)?;
        self.give_back(&folder, &mut state, item, rows)
    }

    fn update(
        &self,
        item: &ItemId,
        change: impl FnOnce(&mut MessageRecord),
    ) -> Result<(), HostError> {
        let _state = self.lock();
        let folder = self.folder()?.ok_or_else(files_unavailable)?;
        let mut record = self
            .message_in(&folder, item)?
            .ok_or_else(files_unavailable)?;
        change(&mut record);
        let name = message_name(item);
        match write(&folder, &name, &self.seal_record(&name, &record)?)? {
            Written::Done => Ok(()),
            Written::Uncertain => Err(files_unavailable()),
        }
    }

    fn content(
        &self,
        request: &AssistantAttachmentReadRequest,
        transcript: &Transcript<'_>,
    ) -> Result<AssistantAttachmentContent, PortError> {
        // There is no thread store. A thread never reads the canonical files.
        if request.thread_id.is_some() {
            return Err(PortError::NotFound);
        }
        let record = self.message(&request.item_id)?.ok_or(PortError::NotFound)?;
        if !record.settled && !transcript()?.is_some_and(|items| items.contains(&record.item)) {
            return Err(PortError::NotFound);
        }
        let row = record
            .files
            .get(usize::from(request.index))
            .filter(|row| {
                request.offset < row.file.bytes
                    && request
                        .expected
                        .is_none_or(|digest| digest == row.file.digest)
            })
            .ok_or(PortError::NotFound)?;
        let part = self
            .open_part(row, Part::Content, row.file.bytes)
            .and_then(|file| {
                self.segment(
                    &file,
                    row,
                    Part::Content,
                    request.offset / SEGMENT,
                    row.file.bytes,
                )
            });
        Ok(match part {
            Ok(clear) => {
                let start =
                    usize::try_from(request.offset % SEGMENT).map_err(|_| files_unavailable())?;
                AssistantAttachmentContent::Chunk {
                    attachment: row.file.clone(),
                    offset: request.offset,
                    data_b64: STANDARD.encode(clear.get(start..).ok_or(PortError::NotFound)?),
                }
            }
            Err(reason) => AssistantAttachmentContent::Unavailable { reason },
        })
    }

    fn detail(&self, item: &ItemId) -> Result<AssistantHistoryV2Details, HostError> {
        let Some(folder) = self.folder()? else {
            return Ok(AssistantHistoryV2Details::default());
        };
        let Some(record) = self.message_in(&folder, item)? else {
            return Ok(AssistantHistoryV2Details::default());
        };
        let attachments = record
            .files
            .iter()
            .take(MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS)
            .map(|row| {
                let name = [id_name(&row.file.id)?.as_str(), Part::Content.suffix()].concat();
                let entry = entry_type_at(folder.as_fd(), Path::new(&name)).map_err(disk)?;
                Ok(AssistantHistoryAttachment {
                    attachment: row.file.clone(),
                    missing: match entry {
                        Some(EntryType::File) => None,
                        Some(_) => Some(AssistantAttachmentMissing::Unreadable),
                        None => Some(AssistantAttachmentMissing::Removed),
                    },
                })
            })
            .collect::<Result<_, HostError>>()?;
        Ok(AssistantHistoryV2Details {
            turn: None,
            tools: None,
            attachment_count: u16::try_from(record.files.len()).map_err(|_| files_unavailable())?,
            attachments,
        })
    }

    fn folder(&self) -> Result<Option<File>, HostError> {
        let folder = match open_dir_at(self.directory.as_fd(), Path::new(DIRECTORY)) {
            Ok(folder) => folder,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(disk(error)),
        };
        ensure_owned_directory(&folder).map_err(disk)?;
        if folder.metadata().map_err(disk)?.mode() & 0o077 != 0 {
            return Err(files_unavailable());
        }
        Ok(Some(folder))
    }

    fn create_folder(&self) -> Result<File, HostError> {
        if mkdir_at(self.directory.as_fd(), Path::new(DIRECTORY), 0o700).map_err(disk)? {
            self.directory.sync_all().map_err(disk)?;
        }
        self.folder()?.ok_or_else(files_unavailable)
    }

    fn index<'a>(&self, state: &'a mut State) -> Result<&'a mut Ready, HostError> {
        if state.ready.is_none() {
            state.ready = Some(self.read_index()?);
        }
        state.ready.as_mut().ok_or_else(files_unavailable)
    }

    /// Trust the disk again after an uncertain change.
    fn reload(&self, state: &mut State) {
        state.ready = None;
        state.stored = None;
    }

    fn read_index(&self) -> Result<Ready, HostError> {
        let mut index = Ready::default();
        let Some(folder) = self.folder()? else {
            return Ok(index);
        };
        // An earlier uncertain record counts only once it is durable.
        folder.sync_all().map_err(disk)?;
        for name in names(&folder)? {
            let Some(stem) = name.strip_suffix(UPLOAD) else {
                continue;
            };
            match self.read_record::<UploadRecord>(&folder, &name) {
                Ok(Some(UploadRecord { version, row }))
                    if version == VERSION && id_name(&row.file.id)? == stem =>
                {
                    index.rows.insert(row.file.id, row);
                }
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    index.unread.insert(stem.to_owned());
                }
            }
        }
        Ok(index)
    }

    fn stored(&self, state: &mut State) -> Result<u64, HostError> {
        if let Some(stored) = state.stored {
            return Ok(stored);
        }
        let mut stored = 0u64;
        if let Some(folder) = self.folder()? {
            for name in names(&folder)? {
                if !is_part(&name) {
                    continue;
                }
                match open_beneath(folder.as_fd(), Path::new(&name), OpenMode::read_only()) {
                    Ok(file) => {
                        stored = stored.saturating_add(file.metadata().map_err(disk)?.len());
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(disk(error)),
                }
            }
        }
        state.stored = Some(stored);
        Ok(stored)
    }

    /// Remove uploads that no message used in time.
    fn sweep(&self, state: &mut State, now: Timestamp) -> Result<(), HostError> {
        state.uploads.retain(|_, upload| upload.expires_at > now);
        let expired: Vec<FileRow> = self
            .index(state)?
            .rows
            .values()
            .filter(|row| row.expires_at <= now)
            .cloned()
            .collect();
        if expired.is_empty() {
            return Ok(());
        }
        let folder = self.folder()?.ok_or_else(files_unavailable)?;
        expired
            .iter()
            .try_for_each(|row| self.remove_upload(&folder, state, row))
    }

    fn remove_upload(
        &self,
        folder: &File,
        state: &mut State,
        row: &FileRow,
    ) -> Result<(), HostError> {
        let name = [id_name(&row.file.id)?.as_str(), UPLOAD].concat();
        let removed = unlink(folder, &name).and_then(|()| folder.sync_all().map_err(disk));
        if removed.is_err() {
            self.reload(state);
            return removed;
        }
        if let Some(index) = &mut state.ready {
            index.rows.remove(&row.file.id);
        }
        remove_parts(folder, state, row);
        Ok(())
    }

    /// One complete pass per process. Only a missing transcript or a busy
    /// reader allows another attempt.
    fn tidy(&self, state: &mut State, now: Timestamp, transcript: &Transcript<'_>) {
        if !state.tidied {
            state.tidied = match self.remove_orphans(state, now, transcript) {
                Ok(complete) => complete,
                Err(HostError::Busy(_)) => false,
                Err(_) => {
                    tracing::warn!("personal file cleanup skipped");
                    true
                }
            };
        }
    }

    /// Deletes nothing unless every record and the transcript are readable.
    fn remove_orphans(
        &self,
        state: &mut State,
        now: Timestamp,
        transcript: &Transcript<'_>,
    ) -> Result<bool, HostError> {
        let Some(folder) = self.folder()? else {
            return Ok(true);
        };
        let index = self.index(state)?;
        if !index.unread.is_empty() {
            return Err(files_unavailable());
        }
        let mut named = index
            .rows
            .keys()
            .map(id_name)
            .collect::<Result<HashSet<_>, _>>()?;
        for id in state.uploads.keys() {
            named.insert(id_name(id)?);
        }
        let Some(items) = transcript()? else {
            return Ok(false);
        };
        let names = names(&folder)?;
        let mut unsent = Vec::new();
        for name in names.iter().filter(|name| name.ends_with(MESSAGE)) {
            let record = self
                .read_record::<MessageRecord>(&folder, name)?
                .filter(|record| valid_message(record) && message_name(&record.item) == *name)
                .ok_or_else(files_unavailable)?;
            let old = record
                .bound_at
                .checked_add(lifetime())
                .is_ok_and(|end| end <= now);
            if old && !items.contains(&record.item) && !state.running.contains_key(&record.item) {
                unsent.push(name);
                continue;
            }
            for row in &record.files {
                named.insert(id_name(&row.file.id)?);
            }
        }
        for name in unsent {
            unlink(&folder, name)?;
        }
        folder.sync_all().map_err(disk)?;
        state.stored = None;
        for name in &names {
            let stem = [Part::Content, Part::Text]
                .into_iter()
                .find_map(|part| name.strip_suffix(part.suffix()));
            // An interrupted write leaves a hidden temporary file.
            let interrupted = name.starts_with('.') && name.ends_with(".tmp") && {
                match open_beneath(folder.as_fd(), Path::new(name), OpenMode::read_only()) {
                    Ok(file) => {
                        let written = file.metadata().map_err(disk)?.mtime();
                        written.saturating_add(lifetime().as_secs()) <= now.as_second()
                    }
                    Err(_) => false,
                }
            };
            if interrupted || stem.is_some_and(|stem| !named.contains(stem)) {
                unlink(&folder, name)?;
            }
        }
        Ok(true)
    }

    /// The newest file with exactly this name that a message of the main
    /// conversation carries, also one of a turn that still runs. It only reads
    /// message records. Blocks.
    ///
    /// # Errors
    /// An unreadable or foreign record.
    pub fn named_file(
        &self,
        name: &str,
    ) -> Result<Option<(ItemId, AssistantAttachmentInfo)>, HostError> {
        let Some(folder) = self.folder()? else {
            return Ok(None);
        };
        let mut newest: Option<(Timestamp, ItemId, AssistantAttachmentInfo)> = None;
        for entry in names(&folder)? {
            if !entry.ends_with(MESSAGE) {
                continue;
            }
            let Some(record) = self.read_record::<MessageRecord>(&folder, &entry)? else {
                continue;
            };
            if !valid_message(&record) || message_name(&record.item) != entry {
                return Err(files_unavailable());
            }
            if newest
                .as_ref()
                .is_some_and(|(at, ..)| *at >= record.bound_at)
            {
                continue;
            }
            if let Some(row) = record.files.iter().rev().find(|row| row.file.name == name) {
                newest = Some((record.bound_at, record.item.clone(), row.file.clone()));
            }
        }
        Ok(newest.map(|(_, item, file)| (item, file)))
    }

    /// The complete and verified content of one recorded file. None if it is
    /// gone. Blocks.
    ///
    /// # Errors
    /// An unreadable record, or content that does not match its digest.
    pub fn file_bytes(
        &self,
        item: &ItemId,
        digest: ContentDigest,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, HostError> {
        let files = self
            .message(item)?
            .map_or_else(Vec::new, |record| record.files);
        let Some(row) = files.into_iter().find(|row| row.file.digest == digest) else {
            return Ok(None);
        };
        let bytes = match self.clear(&row, Part::Content, row.file.bytes, row.file.bytes) {
            Ok(bytes) => bytes,
            Err(AssistantAttachmentMissing::Removed) => return Ok(None),
            Err(AssistantAttachmentMissing::Unreadable) => return Err(files_unavailable()),
        };
        if ContentDigest::of(&bytes) != digest {
            return Err(files_unavailable());
        }
        Ok(Some(bytes))
    }

    fn message(&self, item: &ItemId) -> Result<Option<MessageRecord>, HostError> {
        match self.folder()? {
            Some(folder) => self.message_in(&folder, item),
            None => Ok(None),
        }
    }

    fn message_in(&self, folder: &File, item: &ItemId) -> Result<Option<MessageRecord>, HostError> {
        match self.read_record::<MessageRecord>(folder, &message_name(item))? {
            Some(record) if !valid_message(&record) || record.item != *item => {
                Err(files_unavailable())
            }
            record => Ok(record),
        }
    }

    /// The record name also carries its kind.
    fn binding(&self, name: &str) -> Vec<u8> {
        [DOMAIN, self.scope.as_bytes().as_slice(), name.as_bytes()].concat()
    }

    fn seal_record(&self, name: &str, record: &impl Serialize) -> Result<Vec<u8>, HostError> {
        let clear = Zeroizing::new(serde_json::to_vec(record).map_err(|_| files_unavailable())?);
        if clear.len() > MAX_RECORD_BYTES {
            return Err(files_unavailable());
        }
        self.vault
            .seal(&self.binding(name), &clear)
            .ok()
            .filter(|sealed| sealed.len() <= MAX_SEALED_RECORD_BYTES)
            .ok_or_else(files_unavailable)
    }

    fn read_record<T: DeserializeOwned>(
        &self,
        folder: &File,
        name: &str,
    ) -> Result<Option<T>, HostError> {
        let Some(sealed) = read_private(folder, name)? else {
            return Ok(None);
        };
        let clear = self
            .vault
            .open(&self.binding(name), &sealed)
            .map_err(|_| files_unavailable())?;
        serde_json::from_slice(&clear)
            .map(Some)
            .map_err(|_| files_unavailable())
    }

    fn write_parts(
        &self,
        folder: &File,
        row: &FileRow,
        prepared: &Prepared,
    ) -> Result<(), HostError> {
        let id = id_name(&row.file.id)?;
        let mut parts = vec![(Part::Content, prepared.content.as_slice())];
        if let Some(document) = &prepared.text {
            parts.push((Part::Text, document.text.as_bytes()));
        }
        for (part, clear) in parts {
            let sealed = self.encrypt(row, part, clear)?;
            let name = [id.as_str(), part.suffix()].concat();
            if matches!(write(folder, &name, &sealed)?, Written::Uncertain) {
                return Err(files_unavailable());
            }
        }
        Ok(())
    }

    /// Moves, cuts and swaps of segments, parts and files are refused.
    fn aad(
        &self,
        row: &FileRow,
        part: Part,
        segment: u64,
        total: u64,
    ) -> Result<Vec<u8>, HostError> {
        Ok([
            DOMAIN,
            self.scope.as_bytes().as_slice(),
            id_name(&row.file.id)?.as_bytes(),
            part.suffix().as_bytes(),
            &segment.to_be_bytes(),
            &total.to_be_bytes(),
        ]
        .concat())
    }

    fn encrypt(&self, row: &FileRow, part: Part, clear: &[u8]) -> Result<Vec<u8>, HostError> {
        let cipher =
            XChaCha20Poly1305::new_from_slice(&row.key.0).map_err(|_| files_unavailable())?;
        let total = clear.len() as u64;
        let mut sealed = Vec::new();
        for (segment, msg) in (0u64..).zip(clear.chunks(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES)) {
            let mut nonce = [0; NONCE];
            getrandom::fill(&mut nonce).map_err(|_| files_unavailable())?;
            let aad = self.aad(row, part, segment, total)?;
            let wire = cipher
                .encrypt(&XNonce::from(nonce), Payload { msg, aad: &aad })
                .map_err(|_| files_unavailable())?;
            sealed.extend_from_slice(&nonce);
            sealed.extend_from_slice(&wire);
        }
        Ok(sealed)
    }

    fn open_part(
        &self,
        row: &FileRow,
        part: Part,
        total: u64,
    ) -> Result<File, AssistantAttachmentMissing> {
        use AssistantAttachmentMissing::{Removed, Unreadable};

        let folder = self.folder().map_err(|_| Unreadable)?.ok_or(Removed)?;
        let id = id_name(&row.file.id).map_err(|_| Unreadable)?;
        let name = [id.as_str(), part.suffix()].concat();
        let path = Path::new(&name);
        let file = match open_beneath(folder.as_fd(), path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Removed),
            Err(_) => return Err(Unreadable),
        };
        let intact = ensure_private_regular(&file).is_ok()
            && file
                .metadata()
                .is_ok_and(|meta| meta.nlink() == 1 && meta.len() == sealed_len(total))
            && same_file_at(folder.as_fd(), path, &file).unwrap_or(false);
        intact.then_some(file).ok_or(Unreadable)
    }

    fn segment(
        &self,
        file: &File,
        row: &FileRow,
        part: Part,
        segment: u64,
        total: u64,
    ) -> Result<Zeroizing<Vec<u8>>, AssistantAttachmentMissing> {
        let clear = || {
            let left = total.checked_sub(segment.checked_mul(SEGMENT)?)?;
            let mut wire = vec![0; usize::try_from(left.min(SEGMENT) + SEAL).ok()?];
            file.read_exact_at(&mut wire, segment.checked_mul(SEGMENT + SEAL)?)
                .ok()?;
            let (nonce, msg) = wire.split_at_checked(NONCE)?;
            let nonce: [u8; NONCE] = nonce.try_into().ok()?;
            let aad = self.aad(row, part, segment, total).ok()?;
            XChaCha20Poly1305::new_from_slice(&row.key.0)
                .ok()?
                .decrypt(&XNonce::from(nonce), Payload { msg, aad: &aad })
                .ok()
                .map(Zeroizing::new)
        };
        clear().ok_or(AssistantAttachmentMissing::Unreadable)
    }

    /// The first `wanted` bytes of one part, all of them authenticated.
    fn clear(
        &self,
        row: &FileRow,
        part: Part,
        total: u64,
        wanted: u64,
    ) -> Result<Zeroizing<Vec<u8>>, AssistantAttachmentMissing> {
        let missing = |_| AssistantAttachmentMissing::Unreadable;
        let wanted = wanted.min(total);
        let file = self.open_part(row, part, total)?;
        let segments = wanted.div_ceil(SEGMENT);
        let capacity = usize::try_from((segments * SEGMENT).min(total)).map_err(missing)?;
        let mut clear = Zeroizing::new(Vec::with_capacity(capacity));
        for segment in 0..segments {
            clear.extend_from_slice(&self.segment(&file, row, part, segment, total)?);
        }
        clear.truncate(usize::try_from(wanted).map_err(missing)?);
        Ok(clear)
    }

    /// `whole` also verifies the content of a document whose text is enough.
    fn load(&self, row: &FileRow, whole: bool) -> Result<Loaded, AssistantAttachmentMissing> {
        use AssistantAttachmentMissing::Unreadable;

        let total = row.file.bytes;
        let content = || -> Result<_, AssistantAttachmentMissing> {
            let bytes = self.clear(row, Part::Content, total, total)?;
            if ContentDigest::of(&bytes) != row.file.digest {
                return Err(Unreadable);
            }
            Ok(bytes)
        };
        if let Some(format) = row.file.media.image_format() {
            let bytes = content()?;
            let (width, height) = row.pixels.ok_or(Unreadable)?;
            let media = MediaRef::new(row.file.digest, format, total, width, height)
                .map_err(|_| Unreadable)?;
            return Ok(Loaded::Image {
                media,
                bytes: Arc::new(bytes),
            });
        }
        if whole {
            content()?;
        }
        let (bytes, cut) = match row.text {
            Some(text) => (
                self.clear(row, Part::Text, text.bytes, text.bytes)?,
                text.cut,
            ),
            None => (
                self.clear(row, Part::Content, total, MAX_DOCUMENT_TEXT_BYTES)?,
                total > MAX_DOCUMENT_TEXT_BYTES,
            ),
        };
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            // The cut can fall into a character.
            Err(error) if cut && error.error_len().is_none() => bytes
                .get(..error.valid_up_to())
                .and_then(|valid| std::str::from_utf8(valid).ok())
                .ok_or(Unreadable)?,
            Err(_) => return Err(Unreadable),
        };
        Ok(Loaded::Document {
            text: Zeroizing::new(text.to_owned()),
            cut,
        })
    }
}

struct Turn {
    store: Arc<AssistantAttachmentStore>,
    item: ItemId,
    rows: Vec<FileRow>,
    /// One verified entry per row.
    fresh: Vec<Loaded>,
    images: Option<bool>,
    bound: AtomicBool,
    /// Messages whose files are part of the request.
    included: Mutex<HashSet<ItemId>>,
    loans: Mutex<Vec<Loan>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.store.lock();
        if let Some(turns) = state.running.get_mut(&self.item) {
            *turns = turns.saturating_sub(1);
            if *turns == 0 {
                state.running.remove(&self.item);
            }
        }
    }
}

/// Files of one turn: those of its new message and those of the conversation.
/// Dropping it keeps a binding and takes the loaded images out of memory.
pub struct AssistantTurnFiles {
    turn: Arc<Turn>,
    connection: Arc<HostConnection>,
}

impl AssistantTurnFiles {
    /// Bind the new files to their message before it is stored. Without new
    /// files this does nothing.
    ///
    /// # Errors
    /// The turn must not start. The files stay unsent.
    pub async fn bind(&self) -> Result<(), PortError> {
        if self.turn.rows.is_empty() {
            return Ok(());
        }
        let (turn, connection) = (Arc::clone(&self.turn), Arc::clone(&self.connection));
        blocking(move || turn.bind(Timestamp::now(), &|| turn.store.user_messages(&connection)))
            .await
    }

    /// Give the new files back. Only when certainly nothing was stored.
    pub async fn release(&self) {
        let turn = Arc::clone(&self.turn);
        let released = blocking(move || turn.release().map_err(PortError::from)).await;
        if released.is_err() {
            warn_unsettled();
        }
    }

    /// Settle the binding after the turn. Without `stored`, only a transcript
    /// that certainly lacks the message gives the files back. `refused`: the
    /// provider rejected the request for good, so its files are not sent again.
    pub async fn settle(&self, stored: bool, refused: bool) {
        let (turn, connection) = (Arc::clone(&self.turn), Arc::clone(&self.connection));
        let settled = blocking(move || {
            turn.settle(stored, refused, &|| turn.store.user_messages(&connection))
                .map_err(PortError::from)
        })
        .await;
        if settled.is_err() {
            warn_unsettled();
        }
    }

    /// Files of these user messages, in their order. Blocking and infallible:
    /// a file that is not sent is named in the context.
    pub fn files(&self, messages: &[ItemId]) -> Vec<AssistantStoredFiles> {
        self.turn.files(messages)
    }
}

impl Turn {
    fn bind(&self, now: Timestamp, transcript: &Transcript<'_>) -> Result<(), PortError> {
        self.store.bind(&self.item, &self.rows, now, transcript)?;
        self.bound.store(true, Ordering::Release);
        Ok(())
    }

    fn release(&self) -> Result<(), HostError> {
        if self.bound.swap(false, Ordering::AcqRel) {
            self.store.release(&self.item, &self.rows)?;
        }
        Ok(())
    }

    fn settle(
        &self,
        stored: bool,
        refused: bool,
        transcript: &Transcript<'_>,
    ) -> Result<(), HostError> {
        let mut result = Ok(());
        let mut included = if refused {
            std::mem::take(&mut *locked(&self.included))
        } else {
            HashSet::new()
        };
        if self.bound.load(Ordering::Acquire) {
            let present = if stored {
                Ok(true)
            } else {
                transcript().map(|items| items.is_some_and(|items| items.contains(&self.item)))
            };
            match present {
                Ok(true) => {
                    let withheld = included.remove(&self.item);
                    result = self.store.update(&self.item, |record| {
                        record.settled = true;
                        record.withheld |= withheld;
                    });
                }
                Ok(false) => {
                    included.remove(&self.item);
                    result = self.release();
                }
                // The binding stays. A later read checks the transcript.
                Err(error) => result = Err(error),
            }
        }
        for item in &included {
            let withheld = self.store.update(item, |record| record.withheld = true);
            result = result.and(withheld);
        }
        result
    }

    fn files(&self, messages: &[ItemId]) -> Vec<AssistantStoredFiles> {
        let mut found: Vec<_> = messages
            .iter()
            .map(|_| AssistantStoredFiles::default())
            .collect();
        let mut budget = Budget {
            images: MAX_EARLIER_IMAGE_BYTES,
            text: MAX_REQUEST_TEXT_BYTES.saturating_sub(
                self.rows
                    .iter()
                    .filter(|row| !row.is_image())
                    .map(FileRow::text_bytes)
                    .sum(),
            ),
        };
        for (files, item) in found.iter_mut().zip(messages).rev() {
            if *item == self.item {
                for (number, (row, loaded)) in (1..).zip(self.rows.iter().zip(&self.fresh)) {
                    self.add(files, number, row, loaded);
                }
                if !self.rows.is_empty() {
                    locked(&self.included).insert(item.clone());
                }
                continue;
            }
            match self.store.message(item) {
                Ok(None) => {}
                Ok(Some(record)) => self.earlier(files, &record, &mut budget),
                Err(_) => {
                    files.context = "File 1: the files of this message cannot be read and are \
                                     not sent; attach them again if they are needed\n"
                        .into();
                }
            }
        }
        found
    }

    fn earlier(
        &self,
        files: &mut AssistantStoredFiles,
        record: &MessageRecord,
        budget: &mut Budget,
    ) {
        for (number, row) in (1..).zip(&record.files) {
            let (left, wanted) = if row.is_image() {
                (&mut budget.images, row.file.bytes)
            } else {
                (&mut budget.text, row.text_bytes())
            };
            // A model without images gets a notice for earlier ones.
            let fits = wanted <= *left && !(row.is_image() && self.images == Some(false));
            let usable = fits && !record.withheld;
            match usable.then(|| self.store.load(row, false)) {
                Some(Ok(loaded)) => {
                    *left -= wanted;
                    self.add(files, number, row, &loaded);
                    locked(&self.included).insert(record.item.clone());
                }
                None | Some(Err(_)) => {
                    let line = format!("{}, {NOT_AGAIN}\n", header(number, row));
                    files.context.push_str(&line);
                }
            }
        }
    }

    fn add(&self, files: &mut AssistantStoredFiles, number: usize, row: &FileRow, loaded: &Loaded) {
        files.context.push_str(&header(number, row));
        match loaded {
            Loaded::Image { media, bytes } => {
                locked(&self.loans).push(lend(media, bytes));
                files.images.push(media.clone());
                files.context.push_str(", sent as an image\n");
            }
            Loaded::Document { text, cut } => {
                files.context.push_str(if *cut {
                    ", only the first part of its text follows, the rest was cut:\n"
                } else {
                    ", its text follows:\n"
                });
                files.context.push_str(text);
                if !text.ends_with('\n') {
                    files.context.push('\n');
                }
            }
        }
    }
}

/// What earlier messages may still add to one request.
struct Budget {
    images: u64,
    text: u64,
}

/// Images on loan to running turns, by the digest of their bytes. The process
/// keeps only a few media sources, so all stores share this one.
#[derive(Default)]
struct Loans(Mutex<HashMap<ContentDigest, LoanedImage>>);

struct LoanedImage {
    turns: usize,
    bytes: Arc<Zeroizing<Vec<u8>>>,
}

static LOANS: LazyLock<Arc<Loans>> = LazyLock::new(Arc::default);

impl MediaSource for Loans {
    fn load(&self, media: &MediaRef) -> Result<Vec<u8>, MediaError> {
        locked(&self.0)
            .get(media.digest())
            .filter(|image| image.bytes.len() as u64 == media.bytes())
            .map(|image| image.bytes.to_vec())
            .ok_or(MediaError::NotFound)
    }
}

struct Loan(ContentDigest);

impl Drop for Loan {
    fn drop(&mut self) {
        let mut images = locked(&LOANS.0);
        if let Some(image) = images.get_mut(&self.0) {
            image.turns = image.turns.saturating_sub(1);
            if image.turns == 0 {
                images.remove(&self.0);
            }
        }
    }
}

/// The bytes were verified against this digest when they were loaded.
fn lend(media: &MediaRef, bytes: &Arc<Zeroizing<Vec<u8>>>) -> Loan {
    locked(&LOANS.0)
        .entry(*media.digest())
        .or_insert_with(|| LoanedImage {
            turns: 0,
            bytes: Arc::clone(bytes),
        })
        .turns += 1;
    // Registered again each time, because other sources can push it out.
    harw_media::install_media_source(Arc::<Loans>::clone(&LOANS));
    Loan(*media.digest())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| PortError::from(files_unavailable()))?
}

/// `Pending` means that a gate was contended and the change did not run.
fn while_current(
    visit: &AssistantConversationVisit,
    change: &mut dyn FnMut() -> Result<(), PortError>,
) -> Result<(), PortError> {
    for _ in 0..COMMIT_ATTEMPTS {
        if visit.while_current(&mut *change)? == Poll::Ready(()) {
            return Ok(());
        }
        std::thread::sleep(COMMIT_WAIT);
    }
    Err(busy())
}

/// An upload belongs to exactly this authenticated device.
fn device_digest(identity: &ClientIdentity) -> Result<ContentDigest, HostError> {
    let (Some(tenant), Some(device), Some(node), Some(key)) = (
        &identity.tenant,
        &identity.device,
        &identity.authenticated_node,
        &identity.authenticated_key_fingerprint,
    ) else {
        return Err(HostError::Denied("no authenticated device".into()));
    };
    let mut scoped = DOMAIN.to_vec();
    for field in [
        tenant.as_str().as_bytes(),
        device.as_str().as_bytes(),
        node.as_str().as_bytes(),
        key.as_slice(),
    ] {
        scoped.extend_from_slice(&(field.len() as u64).to_be_bytes());
        scoped.extend_from_slice(field);
    }
    Ok(ContentDigest::of(&scoped))
}

const fn lifetime() -> SignedDuration {
    SignedDuration::from_secs(ASSISTANT_ATTACHMENT_TTL_SECS as i64)
}

const fn sealed_len(clear: u64) -> u64 {
    clear + clear.div_ceil(SEGMENT) * SEAL
}

/// 64 lower-case hexadecimal characters.
fn id_name(id: &AssistantAttachmentId) -> Result<String, HostError> {
    match serde_json::to_value(id) {
        Ok(serde_json::Value::String(name)) => Ok(name),
        _ => Err(files_unavailable()),
    }
}

fn message_name(item: &ItemId) -> String {
    format!("{}{MESSAGE}", ContentDigest::of(item.as_str().as_bytes()))
}

fn valid_message(record: &MessageRecord) -> bool {
    record.version == VERSION && (1..=MAX_ASSISTANT_ATTACHMENTS).contains(&record.files.len())
}

fn is_part(name: &str) -> bool {
    [Part::Content, Part::Text]
        .into_iter()
        .any(|part| name.ends_with(part.suffix()))
}

fn header(number: usize, row: &FileRow) -> String {
    let AssistantAttachmentInfo {
        name, media, bytes, ..
    } = &row.file;
    format!(
        "File {number}: \"{name}\" ({}, {bytes} bytes)",
        media.mime()
    )
}

fn ready(row: &FileRow) -> AssistantAttachmentPutState {
    AssistantAttachmentPutState::Ready {
        attachment: row.file.clone(),
        expires_at: row.expires_at,
    }
}

const fn refused(reason: AssistantAttachmentRefusal) -> AssistantAttachmentPutState {
    AssistantAttachmentPutState::Refused { reason }
}

fn receiving(state: &State, id: AssistantAttachmentId) -> AssistantAttachmentPutState {
    match state.uploads.get(&id) {
        Some(upload) => AssistantAttachmentPutState::Receiving {
            upload: id,
            offset: upload.data.len() as u64,
            expires_at: upload.expires_at,
        },
        None => refused(AssistantAttachmentRefusal::Unavailable),
    }
}

fn names(folder: &File) -> Result<Vec<String>, HostError> {
    // Every own name is ASCII. Anything else is left alone.
    Ok(read_dir_names(folder.as_fd())
        .map_err(disk)?
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .collect())
}

fn read_private(folder: &File, name: &str) -> Result<Option<Vec<u8>>, HostError> {
    let path = Path::new(name);
    let file = match open_beneath(folder.as_fd(), path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(disk(error)),
    };
    ensure_private_regular(&file).map_err(disk)?;
    let meta = file.metadata().map_err(disk)?;
    let limit = MAX_SEALED_RECORD_BYTES as u64;
    let mut bytes = Vec::new();
    if meta.nlink() == 1 && meta.len() <= limit {
        (&file)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(disk)?;
        if bytes.len() as u64 == meta.len()
            && same_file_at(folder.as_fd(), path, &file).map_err(disk)?
        {
            return Ok(Some(bytes));
        }
    }
    Err(files_unavailable())
}

fn write(folder: &File, name: &str, bytes: &[u8]) -> Result<Written, HostError> {
    match write_atomic_at_with_outcome(
        folder.as_fd(),
        name.as_ref(),
        bytes,
        AtomicWriteOptions::private(),
    )
    .map_err(disk)?
    {
        AtomicWriteOutcome::Committed => Ok(Written::Done),
        AtomicWriteOutcome::DurabilityUncertain(_) => Ok(Written::Uncertain),
    }
}

fn unlink(folder: &File, name: &str) -> Result<(), HostError> {
    match unlink_at(folder.as_fd(), Path::new(name)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(disk(error)),
        _ => Ok(()),
    }
}

/// Only after no record names them. A leftover is removed by the next pass.
fn remove_parts(folder: &File, state: &mut State, row: &FileRow) {
    let removed = id_name(&row.file.id).and_then(|id| {
        [Part::Content, Part::Text]
            .into_iter()
            .try_for_each(|part| unlink(folder, &[id.as_str(), part.suffix()].concat()))
    });
    state.stored = match removed {
        Ok(()) => state
            .stored
            .map(|stored| stored.saturating_sub(row.stored_bytes())),
        Err(_) => None,
    };
}

fn locked<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn warn_unsettled() {
    tracing::warn!("personal file binding was not settled");
}

fn busy() -> PortError {
    PortError::Busy("personal files are busy".into())
}

fn files_unavailable() -> HostError {
    HostError::Storage("personal files unavailable".into())
}

/// Error texts of the file system can name a file.
fn disk(_: io::Error) -> HostError {
    files_unavailable()
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
    };
    use harw_types::{NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const NAME: &str = "holiday-plan.txt";
    const PHONE: &[u8] = b"phone";

    /// Seals with a fixed key, so the disk still holds no plaintext.
    struct Vault;

    impl Vault {
        fn cipher() -> Result<XChaCha20Poly1305, HostError> {
            XChaCha20Poly1305::new_from_slice(&[7; 32]).map_err(|_| files_unavailable())
        }
    }

    impl AssistantAttachmentVault for Vault {
        fn seal(&self, aad: &[u8], msg: &[u8]) -> Result<Vec<u8>, HostError> {
            Self::cipher()?
                .encrypt(&XNonce::from([9; NONCE]), Payload { msg, aad })
                .map_err(|_| files_unavailable())
        }

        fn open(&self, aad: &[u8], msg: &[u8]) -> Result<Zeroizing<Vec<u8>>, HostError> {
            Self::cipher()?
                .decrypt(&XNonce::from([9; NONCE]), Payload { msg, aad })
                .map(Zeroizing::new)
                .map_err(|_| files_unavailable())
        }

        fn document_text(
            &self,
            pdf: &[u8],
            _: usize,
        ) -> Result<AssistantDocumentText, AssistantAttachmentRefusal> {
            Ok(AssistantDocumentText {
                text: Zeroizing::new(if pdf.ends_with(b"scan") {
                    " \n".into()
                } else {
                    "Extracted words".into()
                }),
                cut: true,
            })
        }
    }

    struct Fixture {
        root: tempfile::TempDir,
        store: Arc<AssistantAttachmentStore>,
        now: Timestamp,
    }

    fn instance(name: &str) -> TestResult<AssistantInstanceRef> {
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse(name)?,
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("coordinator")?,
                key_fingerprint: [2; 32],
                epoch: std::num::NonZeroU64::MIN,
            },
        })
    }

    fn open(root: &Path, name: &str) -> TestResult<Arc<AssistantAttachmentStore>> {
        Ok(AssistantAttachmentStore::open(
            instance(name)?,
            &File::open(root)?,
            Arc::new(Vault),
        )?)
    }

    fn empty() -> Result<Option<HashSet<ItemId>>, HostError> {
        Ok(Some(HashSet::new()))
    }

    fn item(name: &str) -> TestResult<ItemId> {
        Ok(ItemId::try_from_str(name)?)
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            Ok(Self {
                store: open(root.path(), "assistant-1")?,
                root,
                now: Timestamp::from_second(1_800_000_000)?,
            })
        }

        fn folder(&self) -> std::path::PathBuf {
            self.root.path().join(DIRECTORY)
        }

        fn restart(&mut self) -> TestResult {
            self.store = open(self.root.path(), "assistant-1")?;
            Ok(())
        }

        fn step_as(
            &self,
            device: &[u8],
            action: AssistantAttachmentPutAction,
        ) -> Result<AssistantAttachmentPutState, PortError> {
            self.store.step(
                ContentDigest::of(device),
                action,
                self.now,
                &empty,
                &|change| change(),
            )
        }

        fn step(
            &self,
            action: AssistantAttachmentPutAction,
        ) -> Result<AssistantAttachmentPutState, PortError> {
            self.step_as(PHONE, action)
        }

        fn begin(
            &self,
            media: AssistantAttachmentMedia,
            data: &[u8],
        ) -> TestResult<AssistantAttachmentId> {
            match self.step(AssistantAttachmentPutAction::Begin {
                name: NAME.into(),
                media,
                bytes: data.len() as u64,
                digest: ContentDigest::of(data),
            })? {
                AssistantAttachmentPutState::Receiving {
                    upload, offset: 0, ..
                } => Ok(upload),
                _ => Err("not begun".into()),
            }
        }

        fn upload(
            &self,
            media: AssistantAttachmentMedia,
            data: &[u8],
        ) -> TestResult<AssistantAttachmentPutState> {
            let upload = self.begin(media, data)?;
            for (index, part) in data
                .chunks(MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES)
                .enumerate()
            {
                let offset = index as u64 * SEGMENT;
                let next = self.step(chunk(upload, offset, part))?;
                assert!(matches!(
                    next,
                    AssistantAttachmentPutState::Receiving { offset: next, .. }
                        if next == offset + part.len() as u64
                ));
            }
            // Tests run side by side and share the one place for documents.
            for _ in 0..COMMIT_ATTEMPTS {
                match self.step(AssistantAttachmentPutAction::Finish { upload }) {
                    Err(PortError::Busy(_)) => std::thread::sleep(COMMIT_WAIT),
                    state => return Ok(state?),
                }
            }
            Err("still busy".into())
        }

        fn file(
            &self,
            media: AssistantAttachmentMedia,
            data: &[u8],
        ) -> TestResult<AssistantAttachmentInfo> {
            match self.upload(media, data)? {
                AssistantAttachmentPutState::Ready { attachment, .. } => Ok(attachment),
                _ => Err("not ready".into()),
            }
        }

        fn turn(
            &self,
            item: &ItemId,
            files: &[AssistantAttachmentInfo],
        ) -> TestResult<Result<Turn, AssistantAttachmentRefused>> {
            let refs: Vec<_> = files
                .iter()
                .map(AssistantAttachmentInfo::reference)
                .collect();
            Ok(self.store.open_files(
                Some(ContentDigest::of(PHONE)),
                item.clone(),
                &refs,
                None,
                self.now,
                &empty,
            )?)
        }

        fn sent(&self, item: &ItemId, files: &[AssistantAttachmentInfo]) -> TestResult {
            let turn = self.turn(item, files)?.map_err(|_| "refused")?;
            turn.bind(self.now, &empty)?;
            turn.settle(true, false, &empty)?;
            Ok(())
        }

        fn read(
            &self,
            item: &ItemId,
            index: u16,
            offset: u64,
            expected: Option<ContentDigest>,
        ) -> TestResult<Result<AssistantAttachmentContent, PortError>> {
            Ok(self.store.content(
                &AssistantAttachmentReadRequest {
                    instance_id: AssistantInstanceId::parse("assistant-1")?,
                    config_revision: std::num::NonZeroU64::MIN,
                    thread_id: None,
                    item_id: item.clone(),
                    index,
                    offset,
                    expected,
                },
                &empty,
            ))
        }
    }

    fn chunk(
        upload: AssistantAttachmentId,
        offset: u64,
        data: &[u8],
    ) -> AssistantAttachmentPutAction {
        AssistantAttachmentPutAction::Chunk {
            upload,
            offset,
            data_b64: STANDARD.encode(data),
        }
    }

    fn refusal(state: &AssistantAttachmentPutState) -> Option<AssistantAttachmentRefusal> {
        match state {
            AssistantAttachmentPutState::Refused { reason } => Some(*reason),
            _ => None,
        }
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let len = u32::try_from(data.len()).unwrap_or(0).to_be_bytes();
        [len.as_slice(), kind, data, &[0; 4]].concat()
    }

    fn png(width: u32, tail: &[u8]) -> Vec<u8> {
        let head = [
            width.to_be_bytes().as_slice(),
            &2u32.to_be_bytes(),
            &[8, 2, 0, 0, 0],
        ]
        .concat();
        [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            &png_chunk(b"IHDR", &head),
            &png_chunk(b"tEXt", b"secret place"),
            &png_chunk(b"IDAT", b"pixel-data"),
            &png_chunk(b"IEND", b""),
            tail,
        ]
        .concat()
    }

    fn jpeg() -> Vec<u8> {
        let segment = |code: u8, data: &[u8]| {
            let len = u16::try_from(data.len() + 2).unwrap_or(2).to_be_bytes();
            [[0xFF, code].as_slice(), &len, data].concat()
        };
        [
            vec![0xFF, 0xD8],
            segment(0xE1, b"Exif\0\0secret place"),
            segment(0xC2, &[8, 0, 2, 0, 3, 1, 1, 0x11, 0]),
            segment(0xDA, &[1, 1, 0, 0, 0x3F, 0]),
            vec![0x12, 0x34, 0xFF, 0xD9],
        ]
        .concat()
    }

    fn webp() -> Vec<u8> {
        let data = [
            [0x10, 2, 0, 0x9D, 1, 0x2A, 3, 0, 2, 0].as_slice(),
            b"pixel-data",
        ]
        .concat();
        let size = |len: usize| u32::try_from(len).unwrap_or(0).to_le_bytes();
        [
            b"RIFF".as_slice(),
            &size(data.len() + 12),
            b"WEBPVP8 ",
            &size(data.len()),
            &data,
        ]
        .concat()
    }

    #[test]
    fn images_and_text_round_trip_and_images_are_cleaned() -> TestResult {
        let fixture = Fixture::new()?;
        let long = "Zürich ".repeat(20_000);
        for (name, media, data) in [
            ("a", AssistantAttachmentMedia::Png, png(3, b"trailing")),
            ("b", AssistantAttachmentMedia::Jpeg, jpeg()),
            ("c", AssistantAttachmentMedia::Webp, webp()),
            ("d", AssistantAttachmentMedia::Text, long.into_bytes()),
        ] {
            let info = fixture.file(media, &data)?;
            let item = item(name)?;
            fixture.sent(&item, std::slice::from_ref(&info))?;
            let (mut read, mut expected) = (Vec::new(), None);
            while (read.len() as u64) < info.bytes {
                match fixture.read(&item, 0, read.len() as u64, expected)?? {
                    AssistantAttachmentContent::Chunk { data_b64, .. } => {
                        read.extend(STANDARD.decode(data_b64)?);
                    }
                    AssistantAttachmentContent::Unavailable { .. } => return Err("gone".into()),
                }
                expected = Some(info.digest);
            }
            assert!(ContentDigest::of(&read) == info.digest);
            if media == AssistantAttachmentMedia::Text {
                assert!(read == data);
            } else {
                assert!(!read.windows(12).any(|part| part == b"secret place"));
                assert!(!read.ends_with(b"trailing"));
            }
        }
        Ok(())
    }

    #[test]
    fn wrong_steps_and_content_are_refused() -> TestResult {
        use AssistantAttachmentMedia as Media;
        use AssistantAttachmentRefusal as Refusal;

        let fixture = Fixture::new()?;
        let upload = fixture.begin(Media::Text, b"four")?;
        let step = |action| fixture.step(action).map(|state| refusal(&state));
        assert_eq!(
            step(chunk(upload, 1, b"our"))?,
            Some(Refusal::OffsetMismatch)
        );
        assert_eq!(step(chunk(upload, 0, b"fourth"))?, Some(Refusal::TooLarge));
        assert_eq!(step(chunk(upload, 0, b"fo"))?, None);
        let finish = || AssistantAttachmentPutAction::Finish { upload };
        assert_eq!(step(finish())?, Some(Refusal::OffsetMismatch));
        // The reply was lost: the status names the accepted offset.
        assert!(matches!(
            fixture.step(AssistantAttachmentPutAction::Status { upload })?,
            AssistantAttachmentPutState::Receiving { offset: 2, .. }
        ));
        assert_eq!(step(chunk(upload, 2, b"xx"))?, None);
        assert_eq!(step(finish())?, Some(Refusal::DigestMismatch));

        let gif = b"GIF89a\x01\0\x01\0\0\0\0;".as_slice();
        for (media, data, reason) in [
            (Media::Png, jpeg(), Refusal::ContentMismatch),
            (Media::Png, gif.to_vec(), Refusal::ContentMismatch),
            (Media::Webp, b"RIFF".to_vec(), Refusal::ContentMismatch),
            (
                Media::Pdf,
                b"no document".to_vec(),
                Refusal::ContentMismatch,
            ),
            (
                Media::Pdf,
                b"%PDF-1.7 scan".to_vec(),
                Refusal::UnsupportedMedia,
            ),
            (Media::Text, b"a\0b".to_vec(), Refusal::ContentMismatch),
            (Media::Text, vec![0xFF, 0xFE], Refusal::ContentMismatch),
        ] {
            assert_eq!(refusal(&fixture.upload(media, &data)?), Some(reason));
        }
        Ok(())
    }

    #[test]
    fn a_finished_upload_answers_again_and_survives_a_restart() -> TestResult {
        let mut fixture = Fixture::new()?;
        let info = fixture.file(AssistantAttachmentMedia::Pdf, b"%PDF-1.7 words")?;
        let open = fixture.begin(AssistantAttachmentMedia::Text, b"open")?;
        for restart in [false, true] {
            if restart {
                fixture.restart()?;
            }
            for action in [
                AssistantAttachmentPutAction::Finish { upload: info.id },
                AssistantAttachmentPutAction::Status { upload: info.id },
            ] {
                assert!(matches!(
                    fixture.step(action)?,
                    AssistantAttachmentPutState::Ready { attachment, .. } if attachment == info
                ));
            }
        }
        let state = fixture.step(AssistantAttachmentPutAction::Status { upload: open })?;
        assert_eq!(
            refusal(&state),
            Some(AssistantAttachmentRefusal::Unavailable)
        );
        let discard = || AssistantAttachmentPutAction::Discard { upload: info.id };
        assert!(refusal(&fixture.step(discard())?).is_none());
        assert_eq!(
            refusal(&fixture.step(discard())?),
            Some(AssistantAttachmentRefusal::Unavailable)
        );
        assert_eq!(std::fs::read_dir(fixture.folder())?.count(), 0);
        Ok(())
    }

    #[test]
    fn foreign_uploads_are_unavailable_and_old_ones_expire() -> TestResult {
        let mut fixture = Fixture::new()?;
        let info = fixture.file(AssistantAttachmentMedia::Text, b"text")?;
        let status = || AssistantAttachmentPutAction::Status { upload: info.id };
        let foreign = fixture.step_as(b"tablet", status())?;
        let root = tempfile::tempdir()?;
        let other = open(root.path(), "assistant-2")?.step(
            ContentDigest::of(PHONE),
            status(),
            fixture.now,
            &empty,
            &|change| change(),
        )?;
        for state in [&foreign, &other] {
            assert_eq!(
                refusal(state),
                Some(AssistantAttachmentRefusal::Unavailable)
            );
        }
        // Another key cannot open the records of this folder.
        let copied = open(fixture.root.path(), "assistant-2")?;
        assert!(
            copied
                .find(
                    &mut copied.lock(),
                    ContentDigest::of(PHONE),
                    &info.id,
                    fixture.now,
                )
                .is_err()
        );
        fixture.now = fixture.now.checked_add(lifetime())?;
        assert_eq!(
            refusal(&fixture.step(status())?),
            Some(AssistantAttachmentRefusal::Expired)
        );
        fixture.begin(AssistantAttachmentMedia::Text, b"next")?;
        assert_eq!(std::fs::read_dir(fixture.folder())?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_disk_holds_no_name_content_or_digest() -> TestResult {
        let fixture = Fixture::new()?;
        let data = b"a quite private sentence".repeat(9);
        let info = fixture.file(AssistantAttachmentMedia::Text, &data)?;
        fixture.sent(&item("message")?, std::slice::from_ref(&info))?;
        fixture.file(AssistantAttachmentMedia::Text, &data)?;
        let digest = info.digest.to_string();
        let mut seen = 0;
        for entry in std::fs::read_dir(fixture.folder())? {
            let entry = entry?;
            assert!(!entry.file_name().to_string_lossy().contains(&digest));
            let bytes = std::fs::read(entry.path())?;
            for secret in [
                b"private sentence".as_slice(),
                NAME.as_bytes(),
                digest.as_bytes(),
                info.digest.as_bytes(),
            ] {
                assert!(!bytes.windows(secret.len()).any(|part| part == secret));
            }
            seen += 1;
        }
        assert_eq!(seen, 4);
        Ok(())
    }

    #[test]
    fn a_binding_settles_returns_or_stays_as_the_transcript_says() -> TestResult {
        let fixture = Fixture::new()?;
        let info = fixture.file(AssistantAttachmentMedia::Text, b"text")?;
        let files = std::slice::from_ref(&info);
        let id = item("message")?;

        // Certainly unsent: the same upload can be used again.
        for released in [true, false] {
            let turn = fixture.turn(&id, files)?.map_err(|_| "refused")?;
            turn.bind(fixture.now, &empty)?;
            assert!(matches!(
                turn.bind(fixture.now, &empty),
                Err(PortError::Busy(_))
            ));
            assert!(fixture.turn(&item("other")?, files)?.is_err());
            if released {
                turn.release()?;
            } else {
                turn.settle(false, false, &empty)?;
            }
            assert_eq!(fixture.store.detail(&id)?.attachment_count, 0);
        }

        // Uncertain: the binding stays, but is not readable without proof.
        let turn = fixture.turn(&id, files)?.map_err(|_| "refused")?;
        turn.bind(fixture.now, &empty)?;
        assert!(
            turn.settle(false, false, &|| Err(files_unavailable()))
                .is_err()
        );
        drop(turn);
        assert_eq!(fixture.store.detail(&id)?.attachment_count, 1);
        assert!(matches!(
            fixture.read(&id, 0, 0, None)?,
            Err(PortError::NotFound)
        ));

        // A repeated request ID never adds files to a stored message.
        let again = fixture.file(AssistantAttachmentMedia::Text, b"more")?;
        let stored = item("stored")?;
        let turn = fixture.turn(&stored, &[again])?.map_err(|_| "refused")?;
        let known = stored.clone();
        assert!(
            turn.bind(fixture.now, &move || Ok(Some(HashSet::from([
                known.clone()
            ]))))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_refused_request_does_not_repeat_its_files() -> TestResult {
        let fixture = Fixture::new()?;
        let first = fixture.file(AssistantAttachmentMedia::Png, &png(3, b""))?;
        let (one, two, three) = (item("one")?, item("two")?, item("three")?);
        fixture.sent(&one, &[first])?;

        let second = fixture.file(AssistantAttachmentMedia::Text, b"second text")?;
        let turn = fixture.turn(&two, &[second])?.map_err(|_| "refused")?;
        turn.bind(fixture.now, &empty)?;
        let files = turn.files(&[one.clone(), two.clone()]);
        let [earlier, new] = files.as_slice() else {
            return Err("two entries".into());
        };
        let image = earlier.images.first().ok_or("image")?;
        assert!(
            earlier
                .context
                .starts_with("File 1: \"holiday-plan.txt\" (image/png, ")
        );
        assert!(earlier.context.ends_with("sent as an image\n"));
        assert!(new.images.is_empty() && new.context.ends_with("second text\n"));
        assert_eq!(
            harw_media::load_installed_media(image)?.len() as u64,
            image.bytes()
        );
        turn.settle(true, true, &empty)?;
        let image = image.clone();
        drop(turn);
        assert!(harw_media::load_installed_media(&image).is_err());

        let turn = fixture.turn(&three, &[])?.map_err(|_| "refused")?;
        for files in turn.files(&[one, two]) {
            assert!(files.images.is_empty());
            assert!(files.context.starts_with("File 1: ") && files.context.contains(NOT_AGAIN));
        }
        Ok(())
    }

    #[test]
    fn only_a_model_known_without_images_refuses_them() -> TestResult {
        let fixture = Fixture::new()?;
        let info = fixture.file(AssistantAttachmentMedia::Png, &png(3, b""))?;
        let resolve = |images| {
            fixture.store.resolve(
                &mut fixture.store.lock(),
                ContentDigest::of(PHONE),
                &[info.reference()],
                images,
                fixture.now,
            )
        };
        assert!(resolve(None)?.is_ok() && resolve(Some(true))?.is_ok());
        let refused = resolve(Some(false))?.err().ok_or("accepted")?;
        assert!(refused.attachment == Some(info.id));
        assert_eq!(
            refused.reason,
            AssistantAttachmentRefusal::UnsupportedByModel
        );
        Ok(())
    }

    #[test]
    fn a_recorded_file_is_read_by_index_and_expected_digest() -> TestResult {
        let fixture = Fixture::new()?;
        let first = fixture.file(AssistantAttachmentMedia::Text, b"first")?;
        let second = fixture.file(AssistantAttachmentMedia::Text, b"second")?;
        let id = item("message")?;
        fixture.sent(&id, &[first.clone(), second.clone()])?;
        assert!(matches!(
            fixture.read(&id, 1, 2, Some(second.digest))??,
            AssistantAttachmentContent::Chunk { attachment, offset: 2, data_b64 }
                if attachment == second && data_b64 == STANDARD.encode(b"cond")
        ));
        for (index, offset, expected) in [
            (1, 0, Some(first.digest)),
            (1, 6, Some(second.digest)),
            (2, 0, None),
        ] {
            assert!(matches!(
                fixture.read(&id, index, offset, expected)?,
                Err(PortError::NotFound)
            ));
        }

        let blob = |file: &AssistantAttachmentInfo| -> TestResult<std::path::PathBuf> {
            Ok(fixture
                .folder()
                .join(format!("{}.blob", id_name(&file.id)?)))
        };
        std::fs::remove_file(blob(&first)?)?;
        let mut changed = std::fs::read(blob(&second)?)?;
        if let Some(last) = changed.last_mut() {
            *last ^= 1;
        }
        std::fs::write(blob(&second)?, changed)?;
        for (index, missing) in [
            (0, AssistantAttachmentMissing::Removed),
            (1, AssistantAttachmentMissing::Unreadable),
        ] {
            assert!(matches!(
                fixture.read(&id, index, 0, None)??,
                AssistantAttachmentContent::Unavailable { reason } if reason == missing
            ));
        }
        let details = fixture.store.detail(&id)?;
        assert!(
            details.attachments.first().and_then(|file| file.missing)
                == Some(AssistantAttachmentMissing::Removed)
        );
        Ok(())
    }

    #[test]
    fn details_keep_the_full_count_and_report_unreadable_records() -> TestResult {
        let fixture = Fixture::new()?;
        let id = item("message")?;
        assert_eq!(fixture.store.detail(&id)?.attachment_count, 0);
        let files = (0..17u8)
            .map(|number| fixture.file(AssistantAttachmentMedia::Text, &[b'a' + number]))
            .collect::<TestResult<Vec<_>>>()?;
        fixture.sent(&id, &files)?;
        let details = fixture.store.detail(&id)?;
        assert_eq!(details.attachment_count, 17);
        assert_eq!(
            details.attachments.len(),
            MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS
        );

        let record = fixture.folder().join(message_name(&id));
        std::fs::write(&record, b"damaged")?;
        assert!(fixture.store.detail(&id).is_err());
        assert!(fixture.read(&id, 0, 0, None)?.is_err());
        // The turn still names the gap instead of staying silent.
        let turn = fixture.turn(&item("next")?, &[])?.map_err(|_| "refused")?;
        assert!(
            turn.files(std::slice::from_ref(&id))
                .iter()
                .all(|files| files.context.starts_with("File 1: "))
        );

        std::fs::remove_file(&record)?;
        let target = fixture.root.path().join("target");
        std::fs::write(&target, b"other")?;
        std::os::unix::fs::symlink(&target, &record)?;
        assert!(fixture.store.detail(&id).is_err());
        Ok(())
    }

    #[test]
    fn a_shared_or_linked_folder_is_refused() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = Fixture::new()?;
        fixture.file(AssistantAttachmentMedia::Text, b"text")?;
        std::fs::set_permissions(fixture.folder(), std::fs::Permissions::from_mode(0o755))?;
        assert!(fixture.store.folder().is_err());
        std::fs::remove_dir_all(fixture.folder())?;
        let target = tempfile::tempdir()?;
        std::os::unix::fs::symlink(target.path(), fixture.folder())?;
        assert!(fixture.store.folder().is_err());
        Ok(())
    }

    #[test]
    fn cleanup_removes_only_what_is_certainly_unsent() -> TestResult {
        let mut fixture = Fixture::new()?;
        let info = fixture.file(AssistantAttachmentMedia::Text, b"text")?;
        let id = item("message")?;
        let turn = fixture.turn(&id, &[info])?.map_err(|_| "refused")?;
        turn.bind(fixture.now, &empty)?;
        drop(turn);
        fixture.now = fixture.now.checked_add(lifetime())?;

        for (transcript, left) in [
            (None, 1),
            (Some(HashSet::from([id.clone()])), 1),
            (Some(HashSet::new()), 0),
        ] {
            fixture.restart()?;
            fixture
                .store
                .tidy(&mut fixture.store.lock(), fixture.now, &|| {
                    Ok(transcript.clone())
                });
            assert_eq!(fixture.store.detail(&id)?.attachment_count, left);
        }
        assert_eq!(std::fs::read_dir(fixture.folder())?.count(), 0);
        Ok(())
    }
}
