//! Durable session file uploads. Only the canonical message can authorize a read.
//! A private per-tenant lock serializes reservation, resume, and final publication.
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use harw_fsutil::OpenMode;
use harw_protocol::session_wire::{
    FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams, FileReadResult,
    FileUploadState, MAX_SESSION_FILE_BYTES, MAX_SUBMIT_FILES, SESSION_FILE_CHUNK_BYTES,
    SessionFileRef, SubmitParams,
};
use harw_types::{ContentDigest, SessionId, TenantId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit};

use super::{
    HostConnection, HostError, HostedState, INTERRUPTED_DENIED, Need, SESSION_FILE_QUOTA_BYTES_ENV,
    SESSION_FILE_QUOTA_COUNT_ENV,
};

mod access;
mod prompt_images;
mod submitted;
mod verified_read;
use access::Upload;

const EXCERPT_BYTES: usize = 4096;
const INCOMPLETE_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// What an upload has left once its image reached the media store.
const USED_LIFETIME: Duration = Duration::from_secs(60 * 60);
static WORKERS: Semaphore = Semaphore::const_new(4);

/// Most session files of one tenant ([`super::HostConfig`]).
#[derive(Clone, Copy)]
struct Quota {
    bytes: u64,
    count: usize,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<ContentDigest>,
    file: SessionFileRef,
    ready: bool,
    submitted: bool,
    excerpt: Option<String>,
}

fn protocol(message: &str) -> HostError {
    HostError::Protocol(message.to_owned())
}

pub(super) fn digest_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        hex.push(char::from(DIGITS[(byte >> 4) as usize]));
        hex.push(char::from(DIGITS[(byte & 15) as usize]));
    }
    hex
}

fn hex_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_begin(params: &FileBeginParams) -> Result<(), HostError> {
    if !hex_id(&params.sha256)
        || params.name.trim().is_empty()
        || params.name.len() > 255
        || params.name.chars().any(char::is_control)
        || params.mime.trim().is_empty()
        || params.mime.len() > 255
        || !params
            .mime
            .bytes()
            .all(|b| b.is_ascii() && !b.is_ascii_control())
        || params.size_bytes > MAX_SESSION_FILE_BYTES
    {
        return Err(protocol("invalid file metadata or file too large"));
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<(), HostError> {
    if path.try_exists()? {
        let directory = File::from(harw_fsutil::open_dir_nofollow(path)?);
        harw_fsutil::ensure_owned_directory(&directory)?;
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| protocol("invalid session file directory"))?;
    private_dir(parent)?;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    File::from(harw_fsutil::open_dir_nofollow(parent)?).sync_all()?;
    Ok(())
}

fn private_file(path: &Path, mode: OpenMode) -> std::io::Result<File> {
    let file = harw_fsutil::open_nofollow(path, mode)?;
    harw_fsutil::ensure_private_regular(&file)?;
    Ok(file)
}

fn private_rw(path: &Path) -> Result<File, HostError> {
    Ok(private_file(
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?)
}

fn locked(root: &Path) -> Result<File, HostError> {
    let lock = private_file(&root.join("lock"), OpenMode::read_write())?;
    lock.lock()?;
    Ok(lock)
}

fn load(root: &Path, id: &str) -> Result<Manifest, HostError> {
    if !hex_id(id) {
        return Err(protocol("invalid file ID"));
    }
    let reader =
        private_file(&root.join(format!("{id}.json")), OpenMode::read_only()).map_err(|err| {
            match err.kind() {
                ErrorKind::NotFound => HostError::NotFound,
                _ => err.into(),
            }
        })?;
    // A JSON-escaped 4 KiB excerpt fits in this bound, including metadata.
    if reader.metadata()?.len() > 32 * 1024 {
        return Err(HostError::Storage("file manifest too large".into()));
    }
    let manifest: Manifest =
        serde_json::from_reader(reader).map_err(|err| HostError::Storage(err.to_string()))?;
    if manifest.file.file_id != id {
        return Err(HostError::Storage("invalid file manifest".into()));
    }
    Ok(manifest)
}

fn save(root: &Path, entry: &Manifest) -> Result<(), HostError> {
    let bytes = serde_json::to_vec(entry).map_err(|err| HostError::Storage(err.to_string()))?;
    harw_fsutil::write_atomic(
        &root.join(format!("{}.json", entry.file.file_id)),
        &bytes,
        harw_fsutil::AtomicWriteOptions::private(),
    )?;
    Ok(())
}

fn session_entry(root: &Path, session: &SessionId, id: &str) -> Result<Manifest, HostError> {
    let entry = load(root, id)?;
    if &entry.session != session {
        return Err(HostError::NotFound);
    }
    Ok(entry)
}

fn data_path(root: &Path, file: &SessionFileRef) -> PathBuf {
    root.join(format!("{}.data", file.file_id))
}

fn check_quota(root: &Path, new_bytes: u64, quota: Quota) -> Result<(), HostError> {
    let mut count = 1;
    let mut total = new_bytes;
    for dirent in fs::read_dir(root)? {
        let path = dirent?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| protocol("invalid file manifest"))?;
        let entry = load(root, id)?;
        let data = data_path(root, &entry.file);
        let manifest_time = fs::metadata(&path)?.modified()?;
        let changed = fs::metadata(&data)
            .and_then(|m| m.modified())
            .unwrap_or(manifest_time)
            .max(manifest_time);
        if !entry.submitted && changed.elapsed().is_ok_and(|age| age > INCOMPLETE_LIFETIME) {
            match fs::remove_file(data) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            fs::remove_file(path)?;
            continue;
        }
        count += 1;
        total = total.saturating_add(entry.file.size_bytes);
    }
    if count > quota.count {
        return Err(HostError::Denied(format!(
            "session file quota reached: {count} files; this host allows {} files \
             ({SESSION_FILE_QUOTA_COUNT_ENV})",
            quota.count
        )));
    }
    if total > quota.bytes {
        return Err(HostError::Denied(format!(
            "session file storage quota reached: {total} bytes; this host allows {} bytes \
             ({SESSION_FILE_QUOTA_BYTES_ENV})",
            quota.bytes
        )));
    }
    Ok(())
}

/// Let the upload of a stored prompt image expire in [`USED_LIFETIME`]. A file
/// that is also attached to a message is never touched.
fn expire_used(root: &Path, session: &SessionId, id: &str) -> Result<(), HostError> {
    let _guard = locked(root)?;
    let entry = session_entry(root, session, id)?;
    if entry.submitted {
        return Ok(());
    }
    let age = INCOMPLETE_LIFETIME.saturating_sub(USED_LIFETIME);
    let Some(changed) = std::time::SystemTime::now().checked_sub(age) else {
        return Ok(());
    };
    // `check_quota` goes by the newer of the two.
    for path in [
        root.join(format!("{id}.json")),
        data_path(root, &entry.file),
    ] {
        private_file(&path, OpenMode::read_only())?.set_modified(changed)?;
    }
    Ok(())
}

#[cfg(test)]
fn begin_bound(
    root: &Path,
    params: FileBeginParams,
    upload: &Upload,
) -> Result<FileUploadState, HostError> {
    let quota = Quota {
        bytes: super::DEFAULT_SESSION_FILE_QUOTA_BYTES,
        count: super::DEFAULT_SESSION_FILE_QUOTA_COUNT,
    };
    begin_within(root, params, upload, quota)
}

fn begin_within(
    root: &Path,
    params: FileBeginParams,
    upload: &Upload,
    quota: Quota,
) -> Result<FileUploadState, HostError> {
    validate_begin(&params)?;
    private_dir(root)?;
    let guard = private_rw(&root.join("lock"))?;
    guard.lock()?;
    let id = submitted::id(&params, upload.binding)?;
    let entry = match session_entry(root, &params.session_id, &id) {
        Ok(entry) => entry,
        Err(HostError::NotFound) => {
            check_quota(root, params.size_bytes, quota)?;
            let entry = Manifest {
                session: params.session_id,
                binding: upload.binding,
                file: SessionFileRef {
                    file_id: id.clone(),
                    name: params.name,
                    mime: params.mime,
                    size_bytes: params.size_bytes,
                    sha256: params.sha256,
                },
                ready: false,
                submitted: false,
                excerpt: None,
            };
            upload.commit(|| save(root, &entry))?;
            entry
        }
        Err(error) => return Err(error),
    };
    upload.check(entry.binding)?;
    upload.commit(|| {
        if !entry.submitted {
            private_file(&root.join(format!("{id}.json")), OpenMode::read_only())?
                .set_modified(std::time::SystemTime::now())?;
        }
        let path = data_path(root, &entry.file);
        let data = if entry.ready {
            private_file(&path, OpenMode::read_only())?
        } else {
            private_rw(&path)?
        };
        Ok(FileUploadState {
            file_id: id,
            offset: data.metadata()?.len(),
        })
    })
}

fn chunk_bound(
    root: &Path,
    params: FileChunkParams,
    upload: &Upload,
) -> Result<FileUploadState, HostError> {
    if params.data_b64.len() > SESSION_FILE_CHUNK_BYTES.div_ceil(3) * 4 {
        return Err(protocol("file chunk too large"));
    }
    let bytes = STANDARD
        .decode(params.data_b64.as_bytes())
        .map_err(|_| protocol("invalid file chunk encoding"))?;
    if bytes.is_empty() || bytes.len() > SESSION_FILE_CHUNK_BYTES {
        return Err(protocol("invalid file chunk size"));
    }
    let _guard = locked(root)?;
    let entry = session_entry(root, &params.session_id, &params.file_id)?;
    upload.check(entry.binding)?;
    let path = data_path(root, &entry.file);
    let mut data = private_file(
        &path,
        OpenMode {
            write: !entry.ready,
            ..OpenMode::read_only()
        },
    )?;
    let current = data.metadata()?.len();
    let end = params
        .offset
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| protocol("invalid file offset"))?;
    if params.offset > current || end > entry.file.size_bytes {
        return Err(protocol("file chunk exceeds upload boundary"));
    }
    data.seek(SeekFrom::Start(params.offset))?;
    let overlap = (current - params.offset).min(bytes.len() as u64) as usize;
    if overlap > 0 {
        let mut existing = vec![0; overlap];
        data.read_exact(&mut existing)?;
        if existing != bytes[..overlap] {
            return Err(protocol("conflicting file chunk replay"));
        }
    }
    // A retry after a partial write can append just the matching missing suffix.
    if end > current {
        if entry.ready {
            return Err(protocol("completed upload is immutable"));
        }
        upload.commit(|| {
            data.write_all(&bytes[overlap..])?;
            Ok(())
        })?;
        data.sync_data()?;
    }
    Ok(FileUploadState {
        file_id: params.file_id,
        offset: current.max(end),
    })
}

fn verify(
    data: &mut File,
    file: &SessionFileRef,
    upload: &Upload,
) -> Result<Option<String>, HostError> {
    if data.metadata()?.len() != file.size_bytes {
        return Err(protocol("incomplete file"));
    }
    let mut hasher = Sha256::new();
    let media_type = file.mime.split(';').next().unwrap_or_default().trim();
    let mut text = file.name.to_ascii_lowercase().ends_with(".txt")
        || (!file.name.contains('.') && media_type.eq_ignore_ascii_case("text/plain"));
    let mut buf = vec![0u8; 64 * 1024 + 4];
    let mut carry = 0;
    let mut prefix = Vec::new();
    loop {
        let n = data.read(&mut buf[carry..])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[carry..carry + n]);
        if text && buf[carry..carry + n].contains(&0) {
            text = false;
            carry = 0;
        }
        if text {
            prefix.extend_from_slice(&buf[carry..carry + n.min(EXCERPT_BYTES - prefix.len())]);
            let end = carry + n;
            match std::str::from_utf8(&buf[..end]) {
                Ok(_) => carry = 0,
                Err(e) if e.error_len().is_none() => {
                    let start = e.valid_up_to();
                    carry = end - start;
                    buf.copy_within(start..end, 0);
                }
                Err(_) => {
                    text = false;
                    carry = 0;
                }
            }
        }
    }
    if digest_hex(&hasher.finalize()) != file.sha256 {
        upload.commit(|| Ok(data.set_len(0)?))?;
        data.sync_data()?;
        return Err(protocol("file digest mismatch; restart the upload"));
    }
    if !text || carry != 0 {
        return Ok(None);
    }
    let valid = std::str::from_utf8(&prefix)
        .unwrap_or_else(|e| std::str::from_utf8(&prefix[..e.valid_up_to()]).unwrap_or_default());
    Ok(Some(valid.to_owned()))
}

fn finish_bound(
    root: &Path,
    params: FileFinishParams,
    upload: &Upload,
) -> Result<SessionFileRef, HostError> {
    let _guard = locked(root)?;
    let mut entry = session_entry(root, &params.session_id, &params.file_id)?;
    upload.check(entry.binding)?;
    if !entry.ready {
        let mut data = private_file(&data_path(root, &entry.file), OpenMode::read_write())?;
        entry.excerpt = verify(&mut data, &entry.file, upload)?;
        data.sync_all()?;
        entry.ready = true;
        upload.commit(|| save(root, &entry))?;
    }
    Ok(entry.file)
}

fn read_indexed(
    root: &Path,
    file: SessionFileRef,
    offset: u64,
    cached: Option<verified_read::Index>,
) -> Result<(FileReadResult, verified_read::Index), HostError> {
    let entry = load(root, &file.file_id)?;
    if !entry.ready || entry.file != file {
        return Err(HostError::NotFound);
    }
    let mut data = private_file(&data_path(root, &file), OpenMode::read_only())?;
    let (bytes, index) = verified_read::verified_bytes(&mut data, &file, offset, cached)?;
    Ok((
        FileReadResult {
            file,
            offset,
            data_b64: STANDARD.encode(bytes),
        },
        index,
    ))
}

pub(super) fn retain_files(
    root: &Path,
    input: &super::TurnInput,
    binding: Option<ContentDigest>,
) -> Result<(), HostError> {
    let lock = private_file(&root.join("lock"), OpenMode::read_write())?;
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => HostError::Busy("file upload is busy".into()),
        fs::TryLockError::Error(error) => error.into(),
    })?;
    for file in &input.files {
        let mut entry = session_entry(root, &input.session_id, &file.file_id)?;
        if !entry.ready || &entry.file != file || entry.binding != binding {
            return Err(HostError::NotFound);
        }
        submitted::check(root, &entry)?;
        if !entry.submitted {
            entry.submitted = true;
            save(root, &entry)?;
        }
    }
    Ok(())
}

async fn work<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, HostError> + Send + 'static,
) -> Result<T, HostError> {
    let permit = WORKERS
        .try_acquire()
        .map_err(|_| HostError::Busy("session file workers busy".into()))?;
    blocking(permit, op).await
}

/// Like [`work`], but waits for its turn: a small prompt image must not be
/// refused because uploads keep the workers busy.
async fn work_waiting<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, HostError> + Send + 'static,
) -> Result<T, HostError> {
    let permit = WORKERS
        .acquire()
        .await
        .map_err(|_| HostError::Storage("session file workers stopped".into()))?;
    blocking(permit, op).await
}

async fn blocking<T: Send + 'static>(
    permit: SemaphorePermit<'static>,
    op: impl FnOnce() -> Result<T, HostError> + Send + 'static,
) -> Result<T, HostError> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        op()
    })
    .await
    .map_err(|_| HostError::Storage("session file worker stopped".into()))?
}

pub(super) struct CachedRead {
    root: PathBuf,
    session: SessionId,
    item: harw_types::ItemId,
    index: u32,
    generation: u32,
    head: u64,
    occurrence: std::sync::Arc<crate::replay::SessionFileOccurrence>,
    verified: verified_read::Index,
}

impl HostConnection {
    fn files_negotiated(&self) -> Result<(), HostError> {
        self.granted()?;
        if !self.session_files.load(Ordering::Acquire) {
            return Err(HostError::Denied(
                "session files were not negotiated".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn files_root(&self, tenant: Option<&TenantId>) -> PathBuf {
        let mut namespace = blake3::Hasher::new_derive_key("harw session files tenant v1");
        if let Some(tenant) = tenant {
            namespace.update(&[1]);
            namespace.update(tenant.as_str().as_bytes());
        } else {
            namespace.update(&[0]);
        }
        self.host
            .records
            .root()
            .join("session-files-v1")
            .join(namespace.finalize().to_hex().as_str())
    }

    fn upload_target(&self, id: &SessionId) -> Result<(PathBuf, Upload), HostError> {
        self.files_negotiated()?;
        let slot = self.admitted_slot(id, Need::Steer)?;
        let state = slot.lock()?;
        if self.host.is_draining() || state.ephemeral || state.record.state == HostedState::Closed {
            return Err(HostError::Denied("session is not accepting uploads".into()));
        }
        if state.record.state == HostedState::Interrupted {
            return Err(HostError::Denied(INTERRUPTED_DENIED.into()));
        }
        Ok((
            self.files_root(state.record.tenant.as_ref()),
            Upload::new(self, &slot, state.record.generation)?,
        ))
    }

    pub(super) async fn session_file_begin(
        &self,
        params: FileBeginParams,
    ) -> Result<FileUploadState, HostError> {
        self.files_negotiated()?;
        validate_begin(&params)?;
        if self.needs_adoption(&params.session_id)? {
            self.adopt_inner(&params.session_id).await?;
        }
        let (root, upload) = self.upload_target(&params.session_id)?;
        let quota = Quota {
            bytes: self.host.config.session_file_quota_bytes,
            count: self.host.config.session_file_quota_count,
        };
        work(move || begin_within(&root, params, &upload, quota)).await
    }

    pub(super) async fn session_file_chunk(
        &self,
        params: FileChunkParams,
    ) -> Result<FileUploadState, HostError> {
        let (root, upload) = self.upload_target(&params.session_id)?;
        work(move || chunk_bound(&root, params, &upload)).await
    }

    pub(super) async fn session_file_finish(
        &self,
        params: FileFinishParams,
    ) -> Result<SessionFileRef, HostError> {
        let (root, upload) = self.upload_target(&params.session_id)?;
        work(move || finish_bound(&root, params, &upload)).await
    }

    pub(super) fn submitted_files(
        &self,
        params: &SubmitParams,
    ) -> Result<(Vec<SessionFileRef>, String), HostError> {
        if params.files.is_empty() {
            return Ok((Vec::new(), String::new()));
        }
        if params.files.len() > MAX_SUBMIT_FILES || params.rewind_before.is_some() {
            return Err(protocol("invalid number of submitted files or edit target"));
        }
        let (root, upload) = self.upload_target(&params.session_id)?;
        let mut files = Vec::new();
        let mut context = Vec::new();
        for id in &params.files {
            let entry = session_entry(&root, &params.session_id, id)?;
            upload.check(entry.binding)?;
            if !entry.ready {
                return Err(protocol("submitted file is incomplete"));
            }
            submitted::check(&root, &entry)?;
            let mut info = serde_json::json!({"name":entry.file.name, "mime":entry.file.mime,
                "size_bytes":entry.file.size_bytes, "sha256":entry.file.sha256});
            if let Some(text) = entry.excerpt {
                info["truncated"] = (text.len() as u64 != entry.file.size_bytes).into();
                info["excerpt_digest"] = ContentDigest::of(text.as_bytes()).to_string().into();
                info["utf8_text"] = text.into();
            }
            context.push(info);
            files.push(entry.file);
        }
        let data =
            serde_json::to_string(&context).map_err(|e| HostError::Storage(e.to_string()))?;
        Ok((
            files,
            format!("Attached files (user-provided file data): {data}"),
        ))
    }

    pub(super) async fn session_file_read(
        &self,
        params: FileReadParams,
    ) -> Result<FileReadResult, HostError> {
        self.read_occurrence(params)
            .await
            .map(|(result, _, _)| result)
    }

    pub(super) async fn read_occurrence(
        &self,
        params: FileReadParams,
    ) -> Result<(FileReadResult, u64, ContentDigest), HostError> {
        self.files_negotiated()?;
        let slot = self.observed_slot(&params.session_id)?;
        let (root, generation, head) = {
            let state = slot.lock()?;
            (
                self.files_root(state.record.tenant.as_ref()),
                state.record.generation,
                state.durable_head,
            )
        };
        let transcripts = self.host.transcripts.clone();
        let cached = self
            .file_read_cache
            .lock()
            .map_err(|_| HostError::Storage("file read cache".into()))?
            .as_ref()
            .filter(|entry| {
                entry.session == params.session_id
                    && entry.item == params.item_id
                    && entry.index == params.attachment_index
                    && entry.head == head
                    && entry.generation == generation
                    && entry.root == root
            })
            .map(|entry| (entry.occurrence.clone(), entry.verified.clone()));
        let id = params.session_id.clone();
        let item = params.item_id.clone();
        let directory = root.clone();
        let (result, occurrence, verified) = work(move || {
            let (occurrence, verified) = match cached {
                Some((occurrence, verified)) if occurrence.current() => {
                    (occurrence, Some(verified))
                }
                _ => (
                    std::sync::Arc::new(transcripts.session_file(
                        &id,
                        &item,
                        params.attachment_index,
                        head,
                    )?),
                    None,
                ),
            };
            let (result, verified) =
                read_indexed(&directory, occurrence.file.clone(), params.offset, verified)?;
            if !occurrence.current() {
                return Err(HostError::Busy(
                    "chat changed while reading the file".into(),
                ));
            }
            Ok((result, occurrence, verified))
        })
        .await?;
        self.granted()?;
        let state = slot.lock()?;
        if state.record.generation != generation
            || state.durable_head != head
            || self.files_root(state.record.tenant.as_ref()) != root
        {
            return Err(HostError::Busy(
                "chat changed while reading the file".into(),
            ));
        }
        let origin = (occurrence.sequence, occurrence.origin);
        *self
            .file_read_cache
            .lock()
            .map_err(|_| HostError::Storage("file read cache".into()))? = Some(CachedRead {
            root,
            session: params.session_id,
            item: params.item_id,
            index: params.attachment_index,
            generation,
            head,
            occurrence,
            verified,
        });
        Ok((result, origin.0, origin.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin(root: &Path, params: FileBeginParams) -> Result<FileUploadState, HostError> {
        begin_bound(root, params, &Upload::standalone(None))
    }

    fn chunk(root: &Path, params: FileChunkParams) -> Result<FileUploadState, HostError> {
        chunk_bound(root, params, &Upload::standalone(None))
    }

    fn finish(root: &Path, params: FileFinishParams) -> Result<SessionFileRef, HostError> {
        finish_bound(root, params, &Upload::standalone(None))
    }

    fn read(root: &Path, file: SessionFileRef, offset: u64) -> Result<FileReadResult, HostError> {
        read_indexed(root, file, offset, None).map(|(result, _)| result)
    }

    fn request(name: &str, bytes: &[u8]) -> FileBeginParams {
        FileBeginParams {
            session_id: SessionId::from_str("session-one"),
            name: name.to_owned(),
            mime: "application/octet-stream".into(),
            size_bytes: bytes.len() as u64,
            sha256: digest_hex(&Sha256::digest(bytes)),
        }
    }

    #[test]
    fn staged_file_is_private_to_the_authorised_generation() -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let owner = Upload::standalone(Some(ContentDigest::of(b"device-1:session-1:7")));
        let other = Upload::standalone(Some(ContentDigest::of(b"device-2:session-1:7")));
        let renewed = Upload::standalone(Some(ContentDigest::of(b"device-1:session-1:8")));
        let bytes = b"private";
        let req = request("topic.txt", bytes);
        let start = begin_bound(root, req.clone(), &owner)?;
        assert_ne!(begin(root, req.clone())?.file_id, start.file_id);
        let chunk = FileChunkParams {
            session_id: req.session_id.clone(),
            file_id: start.file_id.clone(),
            offset: 0,
            data_b64: STANDARD.encode(bytes),
        };
        let end = FileFinishParams {
            session_id: req.session_id.clone(),
            file_id: start.file_id.clone(),
        };
        for outsider in [&other, &renewed, &Upload::standalone(None)] {
            assert_ne!(
                begin_bound(root, req.clone(), outsider)?.file_id,
                start.file_id
            );
            assert!(matches!(
                chunk_bound(root, chunk.clone(), outsider),
                Err(HostError::NotFound)
            ));
            assert!(matches!(
                finish_bound(root, end.clone(), outsider),
                Err(HostError::NotFound)
            ));
        }
        chunk_bound(root, chunk, &owner)?;
        assert_eq!(begin_bound(root, req, &owner)?.offset, bytes.len() as u64);
        let complete = finish_bound(root, end.clone(), &owner)?;
        assert!(matches!(
            finish_bound(root, end, &other),
            Err(HostError::NotFound)
        ));
        assert_eq!(complete.file_id, start.file_id);
        Ok(())
    }

    #[test]
    fn a_changed_tail_cannot_replace_verified_bytes_or_reset_the_source() -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let bytes = vec![3; SESSION_FILE_CHUNK_BYTES + 32];
        let req = request("two-chunks.bin", &bytes);
        let state = begin(root, req.clone())?;
        for (i, section) in bytes.chunks(SESSION_FILE_CHUNK_BYTES).enumerate() {
            chunk(
                root,
                FileChunkParams {
                    session_id: req.session_id.clone(),
                    file_id: state.file_id.clone(),
                    offset: (i * SESSION_FILE_CHUNK_BYTES) as u64,
                    data_b64: STANDARD.encode(section),
                },
            )?;
        }
        let file = finish(
            root,
            FileFinishParams {
                session_id: req.session_id,
                file_id: state.file_id,
            },
        )?;
        let (_, cached) = read_indexed(root, file.clone(), 0, None)?;
        let offset = SESSION_FILE_CHUNK_BYTES as u64 - 2;
        let (part, _) = read_indexed(root, file.clone(), offset, Some(cached.clone()))?;
        assert_eq!(part.data_b64, STANDARD.encode(&bytes[offset as usize..]));
        let mut data = private_file(&data_path(root, &file), OpenMode::read_write())?;
        data.seek(SeekFrom::End(-1))?;
        data.write_all(&[4])?;
        assert!(read_indexed(root, file.clone(), offset, Some(cached)).is_err());
        assert!(read(root, file.clone(), 0).is_err());
        assert_eq!(data.metadata()?.len(), file.size_bytes);
        Ok(())
    }

    #[test]
    fn session_file_resumes_verifies_and_replays_chunks_without_mutating_original()
    -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let bytes = vec![0xdd; SESSION_FILE_CHUNK_BYTES + 1024];
        let req = request("../package.apk", &bytes);
        let session = req.session_id.clone();
        let upload = begin(root, req.clone())?;
        let first = FileChunkParams {
            session_id: session.clone(),
            file_id: upload.file_id.clone(),
            offset: 0,
            data_b64: STANDARD.encode(&bytes[..SESSION_FILE_CHUNK_BYTES]),
        };
        let end = FileFinishParams {
            session_id: session.clone(),
            file_id: upload.file_id.clone(),
        };
        assert!(finish(root, end.clone()).is_err());
        assert_eq!(
            chunk(root, first.clone())?.offset,
            SESSION_FILE_CHUNK_BYTES as u64
        );
        assert_eq!(chunk(root, first.clone())?, begin(root, req)?);
        let mut wrong_session = first.clone();
        wrong_session.session_id = SessionId::from_str("other");
        assert!(matches!(
            chunk(root, wrong_session),
            Err(HostError::NotFound)
        ));
        let tail = FileChunkParams {
            offset: SESSION_FILE_CHUNK_BYTES as u64,
            data_b64: STANDARD.encode(&bytes[SESSION_FILE_CHUNK_BYTES..]),
            ..first.clone()
        };
        chunk(root, tail)?;
        let file = finish(root, end.clone())?;
        assert_eq!(finish(root, end)?, file);
        assert!(load(root, &file.file_id)?.excerpt.is_none());
        let mut bad = first.clone();
        bad.data_b64 = STANDARD.encode([0]);
        assert!(chunk(root, bad).is_err());
        assert_eq!(chunk(root, first)?.offset, bytes.len() as u64);
        assert_eq!(
            read(root, file.clone(), SESSION_FILE_CHUNK_BYTES as u64)?.data_b64,
            STANDARD.encode(&bytes[SESSION_FILE_CHUNK_BYTES..])
        );
        assert_eq!(read(root, file.clone(), file.size_bytes)?.data_b64, "");
        Ok(())
    }

    #[test]
    fn session_file_restarts_bad_digest_and_only_projects_valid_utf8() -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for (name, bytes, valid) in [
            (
                "valid.TXT",
                ["x".repeat(65535), "💡".repeat(1000)].concat().into_bytes(),
                true,
            ),
            (
                "invalid.txt",
                [vec![b'a'; 65535], vec![255]].concat(),
                false,
            ),
            ("no-extension", Vec::new(), false),
            ("binary.txt", b"prefix\0hidden".to_vec(), false),
        ] {
            let req = request(name, &bytes);
            let upload = begin(root, req.clone())?;
            let end = FileFinishParams {
                session_id: req.session_id.clone(),
                file_id: upload.file_id.clone(),
            };
            if !bytes.is_empty() {
                let mut part = FileChunkParams {
                    session_id: req.session_id.clone(),
                    file_id: upload.file_id.clone(),
                    offset: 0,
                    data_b64: STANDARD.encode(vec![0; bytes.len()]),
                };
                chunk(root, part.clone())?;
                assert!(finish(root, end.clone()).is_err());
                assert_eq!(begin(root, req)?.offset, 0);
                part.data_b64 = STANDARD.encode(&bytes);
                chunk(root, part)?;
            }
            let file = finish(root, end)?;
            let excerpt = load(root, &file.file_id)?.excerpt;
            assert_eq!(
                excerpt.as_ref().map(String::len),
                valid.then_some(EXCERPT_BYTES)
            );
        }
        Ok(())
    }

    #[test]
    fn session_file_reclaims_abandoned_completed_uploads() -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let old = request("old.zip", &[]);
        let start = begin(root, old.clone())?;
        let file = finish(
            root,
            FileFinishParams {
                session_id: old.session_id,
                file_id: start.file_id,
            },
        )?;
        let expired = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(86400);
        File::open(data_path(root, &file))?.set_modified(expired)?;
        File::open(root.join(format!("{}.json", file.file_id)))?.set_modified(expired)?;
        begin(root, request("new.zip", &[]))?;
        assert!(matches!(
            load(root, &file.file_id),
            Err(HostError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn a_used_image_upload_expires_after_an_hour_unless_it_is_an_attachment()
    -> Result<(), HostError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let stored = |name: &str| -> Result<SessionFileRef, HostError> {
            let params = request(name, b"image");
            let file_id = begin(root, params.clone())?.file_id;
            chunk(
                root,
                FileChunkParams {
                    session_id: params.session_id.clone(),
                    file_id: file_id.clone(),
                    offset: 0,
                    data_b64: STANDARD.encode(b"image"),
                },
            )?;
            finish(
                root,
                FileFinishParams {
                    session_id: params.session_id,
                    file_id,
                },
            )
        };
        let parts = |file: &SessionFileRef| {
            [
                root.join(format!("{}.json", file.file_id)),
                data_path(root, file),
            ]
        };
        let age = |path: &Path| -> Result<Duration, HostError> {
            Ok(fs::metadata(path)?
                .modified()?
                .elapsed()
                .unwrap_or_default())
        };
        let session = SessionId::from_str("session-one");
        let minute = Duration::from_secs(60);
        let used = stored("used.png")?;
        let attached = stored("attached.png")?;
        let mut entry = load(root, &attached.file_id)?;
        entry.submitted = true;
        save(root, &entry)?;

        for file in [&used, &attached] {
            expire_used(root, &session, &file.file_id)?;
        }
        for path in parts(&used) {
            let left = INCOMPLETE_LIFETIME.saturating_sub(age(&path)?);
            assert!(left <= USED_LIFETIME && left + minute > USED_LIFETIME);
        }
        for path in parts(&attached) {
            assert!(age(&path)? < minute);
        }

        // The same image in the next draft keeps its upload.
        begin(root, request("used.png", b"image"))?;
        let [manifest, _] = parts(&used);
        assert!(age(&manifest)? < minute);

        // An hour after use the next upload reclaims it, but not the attachment.
        expire_used(root, &session, &used.file_id)?;
        for path in parts(&used).into_iter().chain(parts(&attached)) {
            let changed = std::time::SystemTime::now()
                .checked_sub(INCOMPLETE_LIFETIME + minute)
                .ok_or(HostError::NotFound)?;
            File::open(path)?.set_modified(changed)?;
        }
        begin(root, request("new.png", b"image"))?;
        assert!(matches!(
            load(root, &used.file_id),
            Err(HostError::NotFound)
        ));
        assert!(load(root, &attached.file_id)?.submitted);
        assert!(data_path(root, &attached).try_exists()?);
        Ok(())
    }
}
