//! Images of one message: inline while they fit, otherwise uploaded one after another before the
//! message is sent. Also holds the one upload implementation, which files share.
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use harw_protocol::session_wire::{
    Cursor, FileBeginParams, FileChunkParams, FileFinishParams, MAX_SUBMIT_IMAGES,
    SESSION_FILE_CHUNK_BYTES, SessionFileRef, SubmitImage, SubmitParams, features,
};
use harw_protocol::{PortFuture, SessionPort};
use harw_types::SessionId;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt};

use super::chat_files::{FILE_REQUEST_TIMEOUT, MobileChatFileScope, file_io, invalid_transfer};
use super::cloud_library::{self, MobileCloudLibraryScope};
use super::{CoreState, Link, MobileCore, Shared, session_error};
use crate::MobileError;
use crate::backend::BackendKind;

/// More base64 than this is uploaded when the host supports it.
const MAX_INLINE_B64_BYTES: usize = 256 * 1024;
/// Room for the request envelope below the connection's message limit.
const MESSAGE_MARGIN: usize = 4 * 1024;
const MAX_BUSY_RETRIES: u32 = 3;
const BUSY_DELAY: Duration = Duration::from_millis(250);

/// Finished uploads of a message that is still being prepared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PromptImageProgress {
    pub done: u32,
    pub total: u32,
}

#[uniffi::export]
impl MobileCore {
    /// Upload progress of one message; `None` whenever none of its images is being uploaded.
    pub fn prompt_image_progress(&self, client_message_id: String) -> Option<PromptImageProgress> {
        uploads(&self.shared).get(&client_message_id).copied()
    }
}

#[cfg(all(test, feature = "local-host"))]
impl MobileCore {
    pub(crate) fn submission_entries(&self) -> usize {
        self.shared.state().submissions.len()
    }
}

/// Never held across an await or together with the state lock.
fn uploads(shared: &Shared) -> MutexGuard<'_, HashMap<String, PromptImageProgress>> {
    shared
        .image_uploads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Shows the progress of one message and removes it on every exit.
struct Progress<'a> {
    shared: &'a Shared,
    message: &'a str,
    total: u32,
}

impl<'a> Progress<'a> {
    fn start(shared: &'a Shared, message: &'a str, total: usize) -> Self {
        let progress = Self {
            shared,
            message,
            total: u32::try_from(total).unwrap_or(u32::MAX),
        };
        progress.set(0);
        progress
    }

    fn set(&self, done: usize) {
        uploads(self.shared).insert(
            self.message.to_owned(),
            PromptImageProgress {
                done: u32::try_from(done).unwrap_or(u32::MAX),
                total: self.total,
            },
        );
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        uploads(self.shared).remove(self.message);
    }
}

/// What must stay unchanged while the images of one message are uploaded.
pub(super) struct UploadScope {
    pub(super) session: SessionId,
    /// The link that admitted the message.
    pub(super) link: Arc<Link>,
    pub(super) profile_epoch: u64,
    pub(super) files: Option<Arc<MobileChatFileScope>>,
    pub(super) library: Option<MobileCloudLibraryScope>,
    /// Only an ordinary message may resume an interrupted session.
    pub(super) may_resume: bool,
}

impl UploadScope {
    /// The link for the next step. A planned successor of the same visit is accepted, an ordinary
    /// reconnect is not. Readiness is not required: a refreshing attachment is briefly unready.
    fn check(&self, state: &CoreState) -> Result<Arc<Link>, MobileError> {
        let active = state.active()?;
        if self.profile_epoch != state.profile_epoch || active.overview_id != self.link.overview_id
        {
            return Err(MobileError::Disconnected);
        }
        state.session(&self.session)?;
        if let Some(files) = &self.files {
            files.check(state, &active, true)?;
        }
        if self.library.is_some() && cloud_library::scope_for(state, &active) != self.library {
            return Err(session_error("Cloud Library conversation changed"));
        }
        Ok(active)
    }
}

pub(super) enum Prepared {
    /// Submit on this link; it is current after the upload.
    Ready(Arc<Link>),
    /// Another client advanced the chat during the upload.
    Stale(Cursor),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageForm {
    Inline,
    Staged,
    Refused,
}

/// `staged`: the host accepts uploaded images. `fits`: the whole request stays below the message
/// limit. The count only decides about inline sending; uploads have no count limit.
fn image_form(
    kind: BackendKind,
    staged: bool,
    count: usize,
    b64_bytes: usize,
    fits: bool,
) -> ImageForm {
    let countable = count <= MAX_SUBMIT_IMAGES;
    let inline = match kind {
        _ if count == 0 => true,
        // Without uploads the on-device host names its own limit.
        BackendKind::Local => countable || !staged,
        BackendKind::Remote => countable && fits && (!staged || b64_bytes <= MAX_INLINE_B64_BYTES),
    };
    if inline {
        ImageForm::Inline
    } else if staged {
        ImageForm::Staged
    } else {
        ImageForm::Refused
    }
}

fn supports_staged(link: &Link) -> bool {
    [features::STAGED_IMAGES_V1, features::SESSION_FILES_V1]
        .iter()
        .all(|needed| {
            link.backend
                .features()
                .iter()
                .any(|feature| feature == needed)
        })
}

fn encoded_len(params: &SubmitParams) -> usize {
    serde_json::to_vec(params).map_or(usize::MAX, |bytes| bytes.len())
}

/// Refusal of an older server; `capacity` is the base64 room of one message.
fn refusal(count: usize, b64_bytes: usize, capacity: usize) -> String {
    let kilobytes = capacity / 4 * 3 / 1000;
    let fitting = (count as u128 * capacity as u128 / b64_bytes.max(1) as u128)
        .min(MAX_SUBMIT_IMAGES as u128)
        .min(count.saturating_sub(1) as u128);
    format!(
        "Dieser Server ist älter und nimmt Bilder nur direkt in der Nachricht an, zusammen \
         höchstens etwa {kilobytes} KB (ungefähr {fitting} dieser Bilder). Es wurde nichts \
         gesendet. Aktualisiere den Server oder sende weniger Bilder."
    )
}

/// Adds the likely cause when an older server refuses images with a limit of its own.
pub(super) fn explain_refusal(link: &Link, reason: String) -> String {
    with_hint(link.backend.kind(), supports_staged(link), reason)
}

fn with_hint(kind: BackendKind, staged: bool, reason: String) -> String {
    if kind == BackendKind::Remote && !staged && reason.contains("image") {
        format!(
            "{reason} (älterer Server mit eigener Bildgrenze; aktualisiere ihn oder sende \
             weniger Bilder)"
        )
    } else {
        reason
    }
}

/// Chooses how the images travel and uploads them if needed. Nothing is submitted here, so every
/// error is a plain one.
pub(super) async fn prepare(
    shared: &Arc<Shared>,
    scope: &UploadScope,
    params: &mut SubmitParams,
    displayed: Cursor,
) -> Result<Prepared, MobileError> {
    let link = &scope.link;
    let count = params.images.len();
    let b64_bytes = params.images.iter().fold(0usize, |total, image| {
        total.saturating_add(image.data_b64.len())
    });
    let limit = link
        .backend
        .max_message_bytes()
        .map(|max| max.saturating_sub(MESSAGE_MARGIN));
    let fits =
        count == 0 || limit.is_none_or(|limit| b64_bytes < limit && encoded_len(params) <= limit);
    match image_form(
        link.backend.kind(),
        supports_staged(link),
        count,
        b64_bytes,
        fits,
    ) {
        ImageForm::Inline => return Ok(Prepared::Ready(Arc::clone(link))),
        ImageForm::Refused => {
            params.images.clear();
            let capacity = limit
                .unwrap_or(usize::MAX)
                .saturating_sub(encoded_len(params));
            return Err(MobileError::Denied {
                detail: refusal(count, b64_bytes, capacity),
            });
        }
        ImageForm::Staged => {}
    }
    let images = std::mem::take(&mut params.images);
    params.images = upload_images(shared, scope, &params.client_msg_id, images).await?;
    let state = shared.state();
    let link = scope.check(&state)?;
    let head = state
        .session(&scope.session)?
        .current_submission_head(displayed)?;
    Ok(match head {
        Ok(_) => Prepared::Ready(link),
        Err(head) => Prepared::Stale(head),
    })
}

/// Uploads strictly in order; only the current image is decoded.
async fn upload_images(
    shared: &Shared,
    scope: &UploadScope,
    message: &str,
    images: Vec<SubmitImage>,
) -> Result<Vec<SubmitImage>, MobileError> {
    let current = || scope.check(&shared.state());
    let progress = Progress::start(shared, message, images.len());
    let mut staged = Vec::with_capacity(images.len());
    for (index, image) in images.into_iter().enumerate() {
        let SubmitImage { mime, data_b64, .. } = image;
        current()?;
        let bytes = STANDARD
            .decode(data_b64.as_bytes())
            .map_err(|_| session_error("Ungueltiges Bild"))?;
        drop(data_b64);
        let params = FileBeginParams {
            session_id: scope.session.clone(),
            name: file_name(&mime)?.to_owned(),
            mime: mime.clone(),
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(digest(&SHA256, &bytes)),
        };
        let mut source = std::io::Cursor::new(bytes);
        let mut stored = upload(&mut source, params.clone(), &current).await;
        // A host restart left the session interrupted: resume it and start once more.
        if index == 0
            && scope.may_resume
            && matches!(&stored, Err(MobileError::Denied { detail }) if detail.contains("session.resume"))
            && let Ok(link) = current()
            && link
                .request(link.backend.port().resume(scope.session.clone()))
                .await
                .is_ok()
        {
            stored = upload(&mut source, params, &current).await;
        }
        staged.push(SubmitImage::staged(mime, stored?.file_id));
        progress.set(staged.len());
    }
    Ok(staged)
}

fn file_name(mime: &str) -> Result<&'static str, MobileError> {
    Ok(match mime {
        "image/jpeg" => "prompt-image.jpg",
        "image/png" => "prompt-image.png",
        "image/gif" => "prompt-image.gif",
        "image/webp" => "prompt-image.webp",
        _ => return Err(session_error("Ungueltiges Bild")),
    })
}

/// Sends one upload step on the link that is current now. Only a busy host is asked again: a step
/// is resumable and is not a message.
async fn step<T>(
    current: &(impl Fn() -> Result<Arc<Link>, MobileError> + Sync),
    request: impl for<'a> Fn(&'a dyn SessionPort) -> PortFuture<'a, T>,
) -> Result<T, MobileError> {
    let mut retries = 0;
    loop {
        let result = {
            let link = current()?;
            link.domain_request_with_timeout(FILE_REQUEST_TIMEOUT, request(link.backend.port()))
                .await
        };
        match result {
            Err(MobileError::Busy { .. }) if retries < MAX_BUSY_RETRIES => retries += 1,
            result => return result,
        }
        tokio::time::sleep(BUSY_DELAY * retries).await;
    }
}

/// Uploads one immutable file whose size and digest are already in `params`. The host resumes at
/// its acknowledged offset and verifies the complete digest before issuing a receipt. `current`
/// is asked before each step, so an upload continues on a planned successor of the link.
pub(super) async fn upload<R>(
    source: &mut R,
    params: FileBeginParams,
    current: &(impl Fn() -> Result<Arc<Link>, MobileError> + Sync),
) -> Result<SessionFileRef, MobileError>
where
    R: AsyncRead + AsyncSeek + Unpin + Send,
{
    let size_bytes = params.size_bytes;
    let begin = step(current, |port| port.file_begin(params.clone())).await?;
    if begin.offset > size_bytes || begin.file_id.is_empty() {
        return Err(invalid_transfer());
    }
    source
        .seek(SeekFrom::Start(begin.offset))
        .await
        .map_err(file_io)?;
    let mut buf = vec![0; SESSION_FILE_CHUNK_BYTES];
    let mut offset = begin.offset;
    while offset < size_bytes {
        let n = (size_bytes - offset).min(buf.len() as u64) as usize;
        source.read_exact(&mut buf[..n]).await.map_err(file_io)?;
        let chunk = FileChunkParams {
            session_id: params.session_id.clone(),
            file_id: begin.file_id.clone(),
            offset,
            data_b64: STANDARD.encode(&buf[..n]),
        };
        let part = step(current, |port| port.file_chunk(chunk.clone())).await?;
        offset += n as u64;
        if part.file_id != begin.file_id || part.offset < offset || part.offset > size_bytes {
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
    let finish = FileFinishParams {
        session_id: params.session_id.clone(),
        file_id: begin.file_id.clone(),
    };
    let file = step(current, |port| port.file_finish(finish.clone())).await?;
    let expected = SessionFileRef {
        file_id: begin.file_id,
        name: params.name,
        mime: params.mime,
        size_bytes,
        sha256: params.sha256,
    };
    if file != expected {
        return Err(invalid_transfer());
    }
    current()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use harw_protocol::session_wire::{
        ApprovalRespondParams, AttachAck, AttachParams, ClientCaps, CreateParams, FileUploadState,
        FrameEnvelope, HelloAck, HelloParams, HistoryParams, InterruptParams, RespondResult,
        SESSION_WIRE_MINOR, SessionSummary, SetEffortParams, SetModeParams, SetModelParams,
        SubmitResult,
    };
    use harw_protocol::{FrameSource, PortError};
    use tokio::sync::{Semaphore, watch};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::backend::Backend;

    const CHAT: &str = "sess-images";
    const MESSAGE: &str = "message";
    const STORED: &str = "stored-image";
    const INTERRUPTED: &str =
        "session call denied: session interrupted by a host restart; session.resume first";

    type Hook = Box<dyn FnOnce() + Send>;

    /// Stores one upload and records every call by name.
    #[derive(Default)]
    struct Port {
        calls: Mutex<Vec<&'static str>>,
        /// Answers to the next `file_begin` calls, before one succeeds.
        refusals: Mutex<VecDeque<PortError>>,
        during_begin: Mutex<Option<Hook>>,
        /// Shared by the ports of one host.
        begun: Arc<Mutex<Option<FileBeginParams>>>,
    }

    fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn port(refusals: impl IntoIterator<Item = PortError>) -> Arc<Port> {
        Arc::new(Port {
            refusals: Mutex::new(refusals.into_iter().collect()),
            ..Port::default()
        })
    }

    fn hello() -> HelloAck {
        HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![
                features::STAGED_IMAGES_V1.into(),
                features::SESSION_FILES_V1.into(),
            ],
            host_epoch: 1,
            granted: ClientCaps::OPERATE,
        }
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                lock(&self.calls).push(stringify!($name));
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for Port {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async { Ok(hello()) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn resume(&self, _: SessionId) -> PortFuture<'_, ()> {
            lock(&self.calls).push("resume");
            Box::pin(async { Ok(()) })
        }
        fn file_begin(&self, params: FileBeginParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                lock(&self.calls).push("begin");
                let refusal = lock(&self.refusals).pop_front();
                if let Some(refusal) = refusal {
                    return Err(refusal);
                }
                *lock(&self.begun) = Some(params);
                let hook = lock(&self.during_begin).take();
                if let Some(hook) = hook {
                    hook();
                }
                Ok(FileUploadState {
                    file_id: STORED.into(),
                    offset: 0,
                })
            })
        }
        fn file_chunk(&self, params: FileChunkParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                lock(&self.calls).push("chunk");
                let bytes = STANDARD
                    .decode(params.data_b64)
                    .map_err(|_| PortError::NotFound)?;
                Ok(FileUploadState {
                    file_id: params.file_id,
                    offset: params.offset + bytes.len() as u64,
                })
            })
        }
        fn file_finish(&self, params: FileFinishParams) -> PortFuture<'_, SessionFileRef> {
            Box::pin(async move {
                lock(&self.calls).push("finish");
                let begun = lock(&self.begun).clone().ok_or(PortError::NotFound)?;
                Ok(SessionFileRef {
                    file_id: params.file_id,
                    name: begun.name,
                    mime: begun.mime,
                    size_bytes: begun.size_bytes,
                    sha256: begun.sha256,
                })
            })
        }
        refused! {
            create: CreateParams => SessionSummary,
            attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
            detach: SessionId => (),
            history: HistoryParams => Vec<FrameEnvelope>,
            submit: SubmitParams => SubmitResult,
            interrupt: InterruptParams => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    fn link(port: &Arc<Port>, visit: &str) -> Arc<Link> {
        let port: Arc<dyn SessionPort> = port.clone();
        Arc::new(Link {
            overview_id: visit.into(),
            backend: Backend::local(port, hello(), Box::new(())),
            stop: CancellationToken::new(),
            failure: watch::channel(None).0,
            attaching: Semaphore::new(1),
            dod: None,
        })
    }

    /// One open chat on a fresh link to `port`.
    fn open(port: &Arc<Port>, may_resume: bool) -> (Arc<Shared>, UploadScope) {
        let shared = Arc::new(Shared::default());
        let link = link(port, "visit");
        let session = SessionId::from_str(CHAT);
        let profile_epoch = {
            let mut state = shared.state();
            state.link = Some(Arc::clone(&link));
            state.sessions.entry(session.clone()).or_default();
            state.profile_epoch
        };
        let scope = UploadScope {
            session,
            link,
            profile_epoch,
            files: None,
            library: None,
            may_resume,
        };
        (shared, scope)
    }

    /// Sends one image; its progress must be gone afterwards.
    async fn send(shared: &Shared, scope: &UploadScope) -> Result<Vec<SubmitImage>, MobileError> {
        let image = SubmitImage::inline("image/png", STANDARD.encode(b"picture"));
        let result = upload_images(shared, scope, MESSAGE, vec![image]).await;
        assert!(uploads(shared).is_empty());
        result
    }

    fn uploaded(result: &Result<Vec<SubmitImage>, MobileError>) -> bool {
        matches!(result, Ok(images) if *images == [SubmitImage::staged("image/png", STORED)])
    }

    #[tokio::test]
    async fn an_interrupted_session_is_resumed_once() {
        let denied = || PortError::Denied(INTERRUPTED.into());
        let once = port([denied()]);
        let (shared, scope) = open(&once, true);
        assert!(uploaded(&send(&shared, &scope).await));
        assert_eq!(
            *lock(&once.calls),
            ["begin", "resume", "begin", "chunk", "finish"]
        );

        let twice = port([denied(), denied()]);
        let (shared, scope) = open(&twice, true);
        assert!(matches!(
            send(&shared, &scope).await,
            Err(MobileError::Denied { .. })
        ));
        assert_eq!(*lock(&twice.calls), ["begin", "resume", "begin"]);
    }

    #[tokio::test]
    async fn a_scoped_message_never_resumes_a_session() {
        let port = port([PortError::Denied(INTERRUPTED.into())]);
        let (shared, scope) = open(&port, false);
        let result = send(&shared, &scope).await;
        assert!(matches!(
            result,
            Err(MobileError::Denied { detail }) if detail.contains("session.resume")
        ));
        assert_eq!(*lock(&port.calls), ["begin"]);
    }

    #[tokio::test]
    async fn a_busy_host_is_asked_three_more_times() {
        let busy = |times: usize| port((0..times).map(|_| PortError::Busy("workers".into())));
        let (patient, stuck) = (busy(3), busy(4));
        let (patient_shared, patient_scope) = open(&patient, true);
        let (stuck_shared, stuck_scope) = open(&stuck, true);
        let (accepted, refused) = tokio::join!(
            send(&patient_shared, &patient_scope),
            send(&stuck_shared, &stuck_scope),
        );
        assert!(uploaded(&accepted));
        assert!(matches!(refused, Err(MobileError::Busy { .. })));
        assert_eq!(
            *lock(&patient.calls),
            ["begin", "begin", "begin", "begin", "chunk", "finish"]
        );
        assert_eq!(*lock(&stuck.calls), ["begin"; 4]);
    }

    /// Replaces the link while `file_begin` runs and returns the upload result, the calls on both
    /// links and the progress seen meanwhile.
    async fn move_during_upload(
        visit: &str,
    ) -> (
        Result<Vec<SubmitImage>, MobileError>,
        [Vec<&'static str>; 2],
        Option<PromptImageProgress>,
    ) {
        let old = port([]);
        let next = Arc::new(Port {
            begun: Arc::clone(&old.begun),
            ..Port::default()
        });
        let (shared, scope) = open(&old, true);
        let successor = link(&next, visit);
        let seen = Arc::new(Mutex::new(None));
        let (moving, observed) = (Arc::clone(&shared), Arc::clone(&seen));
        *lock(&old.during_begin) = Some(Box::new(move || {
            *lock(&observed) = uploads(&moving).get(MESSAGE).copied();
            moving.state().link = Some(successor);
        }));
        let result = send(&shared, &scope).await;
        let calls = [lock(&old.calls).clone(), lock(&next.calls).clone()];
        let progress = *lock(&seen);
        (result, calls, progress)
    }

    #[tokio::test]
    async fn an_upload_continues_only_on_a_successor_of_the_same_visit() {
        let (result, [old, next], progress) = move_during_upload("visit").await;
        assert!(uploaded(&result));
        assert_eq!(old, ["begin"]);
        assert_eq!(next, ["chunk", "finish"]);
        assert_eq!(progress, Some(PromptImageProgress { done: 0, total: 1 }));

        let (result, [old, next], _) = move_during_upload("another visit").await;
        assert!(matches!(result, Err(MobileError::Disconnected)));
        assert_eq!(old, ["begin"]);
        assert!(next.is_empty());
    }

    #[tokio::test]
    async fn an_undecodable_image_is_refused_before_a_request() {
        let port = port([]);
        let (shared, scope) = open(&port, true);
        let image = SubmitImage::inline("image/png", "A");
        let result = upload_images(&shared, &scope, MESSAGE, vec![image]).await;
        assert!(matches!(result, Err(MobileError::Session { .. })));
        assert!(uploads(&shared).is_empty());
        assert!(lock(&port.calls).is_empty());
    }

    #[test]
    fn the_image_form_follows_host_size_and_count() {
        use BackendKind::{Local, Remote};
        use ImageForm::{Inline, Refused, Staged};
        const SMALL: usize = MAX_INLINE_B64_BYTES;
        const LARGE: usize = MAX_INLINE_B64_BYTES + 1;
        const MANY: usize = MAX_SUBMIT_IMAGES + 1;
        for (kind, staged, count, b64_bytes, fits, expected) in [
            (Remote, false, 0, 0, false, Inline),
            (Remote, true, 0, 0, false, Inline),
            (Local, true, MAX_SUBMIT_IMAGES, LARGE, true, Inline),
            (Local, true, MANY, SMALL, true, Staged),
            (Local, false, MANY, LARGE, true, Inline),
            (Remote, true, 1, SMALL, true, Inline),
            (Remote, true, 1, SMALL, false, Staged),
            (Remote, true, 1, LARGE, true, Staged),
            (Remote, true, MANY, SMALL, true, Staged),
            (Remote, false, 4, LARGE, true, Inline),
            (Remote, false, 5, LARGE, false, Refused),
            (Remote, false, MANY, SMALL, true, Refused),
        ] {
            assert_eq!(
                image_form(kind, staged, count, b64_bytes, fits),
                expected,
                "{kind:?}, staged {staged}, {count} images, {b64_bytes} bytes, fits {fits}"
            );
        }
    }

    #[test]
    fn an_older_server_is_named_with_the_room_it_has() {
        assert_eq!(
            refusal(5, 5 * 240_000, 1_044_000),
            "Dieser Server ist älter und nimmt Bilder nur direkt in der Nachricht an, zusammen \
             höchstens etwa 783 KB (ungefähr 4 dieser Bilder). Es wurde nichts gesendet. \
             Aktualisiere den Server oder sende weniger Bilder."
        );
        // The number is always smaller than what was refused.
        assert!(refusal(2, 10, 1_000).contains("ungefähr 1 dieser"));
        assert!(refusal(5_000, 100, 1_000).contains("ungefähr 1000 dieser"));
        assert!(refusal(1, 0, 0).contains("etwa 0 KB (ungefähr 0 dieser"));
    }

    #[test]
    fn only_an_image_limit_of_an_older_server_gets_the_hint() {
        let limit = "at most 4 images per message";
        assert_eq!(
            with_hint(BackendKind::Remote, false, limit.into()),
            "at most 4 images per message (älterer Server mit eigener Bildgrenze; aktualisiere \
             ihn oder sende weniger Bilder)"
        );
        for (kind, staged, reason) in [
            (BackendKind::Remote, false, "host draining"),
            (BackendKind::Remote, true, limit),
            (BackendKind::Local, false, limit),
        ] {
            assert_eq!(with_hint(kind, staged, reason.into()), reason);
        }
    }
}
