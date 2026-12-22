//! General attachments use the attached session's port on both device and gateway.
use std::io::SeekFrom;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use aws_lc_rs::digest::{Context, SHA256};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use harw_protocol::session_wire::{
    FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams, FileReadResult,
    MAX_SESSION_FILE_BYTES, MAX_SUBMIT_FILES, SESSION_FILE_CHUNK_BYTES, SessionFileRef, features,
};
use harw_types::{ItemId, SessionId};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::cloud_library::MobileCloudLibraryScope;
use super::{
    CoreState, Link, MobileCore, SubmitRoute, parse_session_id, session_error, submit,
    validate_images,
};
use crate::{MobileError, PromptImage, ServerProfile, SessionCursor, SubmitReceipt};

const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileChatFile {
    pub name: String,
    pub mime: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[uniffi(default = "")]
    pub file_id: String,
}

impl From<&SessionFileRef> for MobileChatFile {
    fn from(file: &SessionFileRef) -> Self {
        Self {
            name: file.name.clone(),
            mime: file.mime.clone(),
            size_bytes: file.size_bytes,
            sha256: file.sha256.clone(),
            file_id: file.file_id.clone(),
        }
    }
}

impl From<MobileChatFile> for SessionFileRef {
    fn from(file: MobileChatFile) -> Self {
        Self {
            name: file.name,
            mime: file.mime,
            size_bytes: file.size_bytes,
            sha256: file.sha256,
            file_id: file.file_id,
        }
    }
}

/// Captured before the platform defers file I/O. A reconnect or detach invalidates this handle.
#[derive(uniffi::Object)]
pub struct MobileChatFileScope {
    session: SessionId,
    link: Weak<Link>,
    profile_epoch: u64,
    generation: u32,
    attachment: CancellationToken,
}

impl MobileChatFileScope {
    pub(super) fn check(
        &self,
        state: &CoreState,
        link: &Arc<Link>,
        write: bool,
    ) -> Result<(), MobileError> {
        let session = state.session(&self.session)?;
        if self.attachment.is_cancelled()
            || self.profile_epoch != state.profile_epoch
            || !state.same_link(link)
            || !Weak::ptr_eq(&self.link, &Arc::downgrade(link))
            || session
                .chat_file_attachment()
                .is_none_or(|(generation, _)| generation != self.generation)
        {
            return Err(MobileError::Disconnected);
        }
        if write && !session.can_submit() {
            return Err(session_error(
                "Diese Sitzung erlaubt keine Dateiübertragung.",
            ));
        }
        Ok(())
    }
}

/// Only a host-confirmed upload can supply the file ID used in a submission.
#[derive(uniffi::Object)]
pub struct MobileStagedChatFile {
    scope: Arc<MobileChatFileScope>,
    file: SessionFileRef,
}

fn invalid_transfer() -> MobileError {
    session_error("Dateiübertragung konnte nicht verifiziert werden.")
}

fn file_io(_: std::io::Error) -> MobileError {
    session_error("Auf die lokale Datei konnte nicht zugegriffen werden.")
}

#[uniffi::export]
impl MobileCore {
    pub fn supports_chat_files(&self) -> bool {
        self.shared.state().active().is_ok_and(|link| {
            link.backend
                .features()
                .iter()
                .any(|it| it == features::SESSION_FILES_V1)
        })
    }

    pub fn chat_file_scope(
        &self,
        expected_profile: Option<ServerProfile>,
        session_id: String,
    ) -> Result<Arc<MobileChatFileScope>, MobileError> {
        let session = parse_session_id(session_id)?;
        let state = self.shared.state();
        let link = state.active()?;
        if !super::auto_title::profile_matches(&state, &link, expected_profile.as_ref()) {
            return Err(MobileError::Disconnected);
        }
        if !link
            .backend
            .features()
            .iter()
            .any(|it| it == features::SESSION_FILES_V1)
        {
            return Err(session_error(
                "Dieser Host unterstützt keine Datei-Anhänge.",
            ));
        }
        let (generation, attachment) = state
            .session(&session)?
            .chat_file_attachment()
            .ok_or(MobileError::Disconnected)?;
        Ok(Arc::new(MobileChatFileScope {
            session,
            link: Arc::downgrade(&link),
            profile_epoch: state.profile_epoch,
            generation,
            attachment,
        }))
    }

    /// Opens the Android-private staging copy once. The host resumes interrupted uploads
    /// at its acknowledged offset and verifies the complete digest before issuing a receipt.
    pub fn stage_chat_file(
        &self,
        scope: Arc<MobileChatFileScope>,
        source_path: String,
        name: String,
        mime: String,
    ) -> Result<Arc<MobileStagedChatFile>, MobileError> {
        let shared = self.shared.clone();
        self.run(async move {
            let link = shared.state().active()?;
            scope.check(&shared.state(), &link, true)?;
            let mut source = File::open(source_path).await.map_err(file_io)?;
            let metadata = source.metadata().await.map_err(file_io)?;
            let size_bytes = metadata.len();
            if !metadata.is_file() || size_bytes > MAX_SESSION_FILE_BYTES {
                return Err(session_error(
                    "Datei fehlt oder überschreitet die zulässige Größe.",
                ));
            }
            let mut buf = vec![0; SESSION_FILE_CHUNK_BYTES];
            let mut digest = Context::new(&SHA256);
            let mut remaining = size_bytes;
            while remaining > 0 {
                scope.check(&shared.state(), &link, true)?;
                let n = remaining.min(buf.len() as u64) as usize;
                source.read_exact(&mut buf[..n]).await.map_err(file_io)?;
                digest.update(&buf[..n]);
                remaining -= n as u64;
            }
            if source.read(&mut buf[..1]).await.map_err(file_io)? != 0 {
                return Err(invalid_transfer());
            }
            let sha256 = hex::encode(digest.finish().as_ref());
            scope.check(&shared.state(), &link, true)?;
            let port = link.backend.port();
            let begin = link
                .domain_request_with_timeout(
                    FILE_REQUEST_TIMEOUT,
                    port.file_begin(FileBeginParams {
                        session_id: scope.session.clone(),
                        name: name.clone(),
                        mime: mime.clone(),
                        size_bytes,
                        sha256: sha256.clone(),
                    }),
                )
                .await?;
            if begin.offset > size_bytes || begin.file_id.is_empty() {
                return Err(invalid_transfer());
            }
            source
                .seek(SeekFrom::Start(begin.offset))
                .await
                .map_err(file_io)?;
            let mut offset = begin.offset;
            while offset < size_bytes {
                let n = (size_bytes - offset).min(buf.len() as u64) as usize;
                source.read_exact(&mut buf[..n]).await.map_err(file_io)?;
                scope.check(&shared.state(), &link, true)?;
                let part = link
                    .domain_request_with_timeout(
                        FILE_REQUEST_TIMEOUT,
                        port.file_chunk(FileChunkParams {
                            session_id: scope.session.clone(),
                            file_id: begin.file_id.clone(),
                            offset,
                            data_b64: STANDARD.encode(&buf[..n]),
                        }),
                    )
                    .await?;
                offset += n as u64;
                if part.file_id != begin.file_id || part.offset < offset || part.offset > size_bytes
                {
                    return Err(invalid_transfer());
                }
                if part.offset > offset {
                    // Another transfer of the same immutable file already wrote this suffix.
                    offset = part.offset;
                    source
                        .seek(SeekFrom::Start(offset))
                        .await
                        .map_err(file_io)?;
                }
            }
            scope.check(&shared.state(), &link, true)?;
            let file = link
                .domain_request_with_timeout(
                    FILE_REQUEST_TIMEOUT,
                    port.file_finish(FileFinishParams {
                        session_id: scope.session.clone(),
                        file_id: begin.file_id.clone(),
                    }),
                )
                .await?;
            let expected = SessionFileRef {
                file_id: begin.file_id,
                name,
                mime,
                size_bytes,
                sha256,
            };
            if file != expected {
                return Err(invalid_transfer());
            }
            scope.check(&shared.state(), &link, true)?;
            Ok(Arc::new(MobileStagedChatFile { scope, file }))
        })
    }

    pub fn submit_chat_files(
        &self,
        scope: Arc<MobileChatFileScope>,
        text: String,
        expected_head: SessionCursor,
        client_message_id: String,
        images: Vec<PromptImage>,
        files: Vec<Arc<MobileStagedChatFile>>,
        library_scope: Option<MobileCloudLibraryScope>,
    ) -> Result<SubmitReceipt, MobileError> {
        if files.is_empty() || files.len() > MAX_SUBMIT_FILES {
            return Err(session_error("Ungültige Anzahl von Datei-Anhängen."));
        }
        super::validate_submission_parts(&text, &client_message_id, true)?;
        let images = validate_images(images)?;
        let receipts = {
            let state = self.shared.state();
            let link = state.active()?;
            scope.check(&state, &link, true)?;
            if !images.is_empty()
                && !link
                    .backend
                    .features()
                    .iter()
                    .any(|it| it == features::IMAGES)
            {
                return Err(session_error(super::NO_IMAGES_DETAIL));
            }
            if library_scope.is_some() && images.is_empty() {
                return Err(session_error("Cloud Library image missing"));
            }
            let mut receipts = Vec::with_capacity(files.len());
            for file in files {
                file.scope.check(&state, &link, true)?;
                if file.scope.session != scope.session
                    || file.scope.generation != expected_head.generation
                {
                    return Err(invalid_transfer());
                }
                receipts.push(file.file.clone());
            }
            receipts
        };
        let shared = self.shared.clone();
        self.run(submit(
            shared,
            scope.session.clone(),
            text,
            images,
            expected_head.into(),
            client_message_id,
            SubmitRoute::Files {
                scope,
                files: receipts,
                library: library_scope,
            },
        ))
    }

    /// Writes only a fresh private destination. An interrupted or unverified download
    /// drops the temporary file, leaving anything previously saved at the destination intact.
    pub fn save_chat_file(
        &self,
        scope: Arc<MobileChatFileScope>,
        item_id: String,
        file_index: u32,
        file: MobileChatFile,
        destination_path: String,
    ) -> Result<(), MobileError> {
        let item_id = ItemId::try_from_str(item_id).map_err(|_| invalid_transfer())?;
        let file = SessionFileRef::from(file);
        if file.size_bytes > MAX_SESSION_FILE_BYTES
            || file_index as usize >= MAX_SUBMIT_FILES
            || file.file_id.is_empty()
            || file.sha256.len() != 64
            || !file
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid_transfer());
        }
        let shared = self.shared.clone();
        self.run(async move {
            let link = shared.state().active()?;
            let current = |state: &CoreState| {
                scope.check(state, &link, false)?;
                if !state.session(&scope.session)?.contains_chat_file(
                    &scope.session,
                    &item_id,
                    file_index as usize,
                    &file,
                ) {
                    return Err(invalid_transfer());
                }
                Ok(())
            };
            current(&shared.state())?;
            let destination = Path::new(&destination_path);
            let parent = destination.parent().ok_or_else(invalid_transfer)?;
            let (output, temporary) = tempfile::NamedTempFile::new_in(parent)
                .map_err(file_io)?
                .into_parts();
            let mut output = File::from_std(output);
            let mut digest = Context::new(&SHA256);
            let mut offset = 0u64;
            loop {
                current(&shared.state())?;
                let part = link
                    .domain_request_with_timeout(
                        FILE_REQUEST_TIMEOUT,
                        link.backend.port().file_read(FileReadParams {
                            session_id: scope.session.clone(),
                            item_id: item_id.clone(),
                            attachment_index: file_index,
                            offset,
                        }),
                    )
                    .await?;
                let bytes = decode_part(&file, offset, part)?;
                output.write_all(&bytes).await.map_err(file_io)?;
                digest.update(&bytes);
                offset += bytes.len() as u64;
                if offset == file.size_bytes {
                    break;
                }
            }
            if hex::encode(digest.finish().as_ref()) != file.sha256 {
                return Err(invalid_transfer());
            }
            output.flush().await.map_err(file_io)?;
            drop(output);
            let state = shared.state();
            current(&state)?;
            temporary
                .persist_noclobber(destination)
                .map_err(|e| file_io(e.error))?;
            Ok(())
        })
    }
}

fn decode_part(
    expected: &SessionFileRef,
    offset: u64,
    part: FileReadResult,
) -> Result<Vec<u8>, MobileError> {
    if part.offset != offset
        || part.file != *expected
        || part.file.file_id.is_empty()
        || part.data_b64.len() > SESSION_FILE_CHUNK_BYTES.div_ceil(3) * 4
    {
        return Err(invalid_transfer());
    }
    let data = STANDARD
        .decode(part.data_b64)
        .map_err(|_| invalid_transfer())?;
    let remaining = expected
        .size_bytes
        .checked_sub(offset)
        .ok_or_else(invalid_transfer)?;
    if (data.is_empty() && remaining != 0)
        || data.len() > SESSION_FILE_CHUNK_BYTES
        || data.len() as u64 > remaining
    {
        return Err(invalid_transfer());
    }
    Ok(data)
}

#[cfg(all(test, feature = "local-host"))]
mod tests {
    use super::*;
    use crate::core::requested_features;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{Semaphore, watch};

    #[derive(Default)]
    struct ModelFileObservation(AtomicBool);

    impl harw_core::ModelProvider for ModelFileObservation {
        fn respond(&self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'_> {
            for message in request.history.to_model_messages() {
                if let harw_core::history::ModelMessage::User { text, .. } = message
                    && text.contains(crate::tests::CHAT_FILE_MARKER)
                {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            Box::pin(async { Ok(harw_core::ModelResponse::text("ok")) })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_chat_files_roundtrip() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let home = crate::home::AppHome::open(dir.path())?;
        let phone = crate::generate_identity("phone".into())?;
        let core = MobileCore::new(phone.private_key, "phone".into())?;
        // Install the real on-device backend with a deterministic model on the core's runtime.
        let shared = core.shared.clone();
        let observation = Arc::new(ModelFileObservation::default());
        let model = observation.clone();
        core.run(async move {
            let backend =
                crate::local::open_local_with_model(home, model, requested_features()).await?;
            let mut state = shared.state();
            state.link = Some(Arc::new(Link {
                overview_id: harw_types::SessionId::new().to_string(),
                backend,
                stop: CancellationToken::new(),
                failure: watch::channel(None).0,
                attaching: Semaphore::new(4),
                dod: None,
            }));
            state.phase = crate::ConnectionPhase::Connected;
            Ok(())
        })?;
        crate::tests::check_chat_files_roundtrip(&core, None, dir.path()).await?;
        assert!(
            observation.0.load(Ordering::SeqCst),
            "TXT marker missing from model-facing user input"
        );
        Ok(())
    }
}
