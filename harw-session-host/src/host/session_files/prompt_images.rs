//! Prompt images are resolved before a message is accepted: every image is
//! checked and copied into the media store, so the queue only holds references
//! and a refused image never leaves a half accepted message behind.
use std::sync::Arc;

use harw_media::{MediaError, MediaStore};
use harw_protocol::session_wire::{MAX_SUBMIT_IMAGE_B64_BYTES, MAX_SUBMIT_IMAGES, SubmitImage};
use harw_protocol::{ImageFormat, MediaRef};

use super::super::PROMPT_IMAGE_MAX_BYTES_ENV;
use super::*;

const MIB: u64 = 1024 * 1024;
const NOT_STORED: &str = "the image could not be stored on this host";

/// The stored images of one submission, in the order of the message.
pub(in crate::host) struct PromptImages {
    pub(in crate::host) media: Vec<MediaRef>,
    /// Uploads the media store has made redundant once the message is accepted.
    pub(in crate::host) used: Option<UsedUploads>,
}

pub(in crate::host) struct UsedUploads {
    root: PathBuf,
    session: SessionId,
    ids: Vec<String>,
}

impl UsedUploads {
    /// Shorten the life of the uploads in the background. The message is
    /// already accepted, so nothing waits for this and a failure only means
    /// that the copies stay for their normal time.
    pub(in crate::host) fn expire_soon(self) {
        tokio::task::spawn_blocking(move || {
            let failed = self
                .ids
                .iter()
                .filter(|id| expire_used(&self.root, &self.session, id).is_err())
                .count();
            if failed > 0 {
                tracing::warn!(
                    failed,
                    "session host: used image uploads keep their normal lifetime"
                );
            }
        });
    }
}

impl HostConnection {
    /// Take the images out of `params`, check them and put them into the media
    /// store. The outer error refuses the caller, the inner one is the reason
    /// for `SubmitResult::Denied`.
    pub(in crate::host) async fn resolve_prompt_images(
        &self,
        params: &mut SubmitParams,
    ) -> Result<Result<PromptImages, String>, HostError> {
        if params.images.is_empty() {
            return Ok(Ok(PromptImages {
                media: Vec::new(),
                used: None,
            }));
        }
        if let Some(reason) = self.refuse_image_target(&params.session_id)? {
            return Ok(Err(reason.to_owned()));
        }
        if params.rewind_before.is_some() {
            return Ok(Err(
                "invalid exact edit target or client image payload".into()
            ));
        }
        let staged = match are_staged(&params.images) {
            Ok(staged) => staged,
            Err(reason) => return Ok(Err(reason)),
        };
        let limit = self.host.config.max_prompt_image_bytes;
        let uploads = if staged {
            if !self.staged_images.load(Ordering::Acquire) {
                return Ok(Err(
                    "uploaded images were not negotiated on this connection".into(),
                ));
            }
            match self.upload_target(&params.session_id) {
                Ok(target) => Some(target),
                Err(HostError::Denied(reason)) => return Ok(Err(reason)),
                Err(error) => return Err(error),
            }
        } else {
            if let Err(reason) = check_inline(&params.images, limit) {
                return Ok(Err(reason));
            }
            None
        };
        let images = std::mem::take(&mut params.images);
        let session = params.session_id.clone();
        let used = uploads.as_ref().map(|(root, _)| {
            let mut ids: Vec<String> = images
                .iter()
                .filter_map(|image| image.file_id.clone())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            UsedUploads {
                root: root.clone(),
                session: session.clone(),
                ids,
            }
        });
        let driver = Arc::clone(&self.host.driver);
        let media = work_waiting(move || {
            let Some(store) = driver.archive_media_store() else {
                return Ok(Err(
                    "this host has no media store for prompt images".to_owned()
                ));
            };
            Ok(match uploads {
                Some((root, upload)) => {
                    store_staged(store, &root, &upload, &session, &images, limit)
                }
                None => store_inline(store, images),
            })
        })
        .await?;
        Ok(media.map(|media| PromptImages { media, used }))
    }

    /// Refuse before anything is stored. Queueing repeats these checks, because
    /// the session can change while the images are resolved.
    fn refuse_image_target(&self, session: &SessionId) -> Result<Option<&'static str>, HostError> {
        let slot = self.admitted_slot(session, Need::Steer)?;
        let state = slot.lock()?;
        if self.host.is_draining() {
            return Ok(Some("host draining"));
        }
        if state.ephemeral {
            return Err(HostError::NotFound);
        }
        Ok(match state.record.state {
            HostedState::Closed => Some("session closed"),
            HostedState::Interrupted => Some(INTERRUPTED_DENIED),
            _ => None,
        })
    }
}

/// `image 7 of 12: <reason>`; `index` counts from zero.
fn positioned(index: usize, total: usize, reason: &str) -> String {
    format!("image {} of {total}: {reason}", index.saturating_add(1))
}

/// The upload an image names. An empty ID names nothing.
fn upload_id(image: &SubmitImage) -> Option<&str> {
    image.file_id.as_deref().filter(|id| !id.is_empty())
}

/// Check the shape of every image; `true` when all of them are uploads.
fn are_staged(images: &[SubmitImage]) -> Result<bool, String> {
    let mut staged = 0usize;
    for (index, image) in images.iter().enumerate() {
        let refuse = |reason: &str| Err(positioned(index, images.len(), reason));
        if ImageFormat::from_mime(&image.mime).is_none() {
            return refuse("unsupported image type");
        }
        match (image.data_b64.is_empty(), upload_id(image)) {
            (true, None) => return refuse("empty image"),
            (false, Some(_)) => return refuse("an image is either inline or uploaded, not both"),
            (true, Some(_)) => staged = staged.saturating_add(1),
            (false, None) => {}
        }
    }
    if staged != 0 && staged != images.len() {
        return Err("a message carries either inline or uploaded images, not both".into());
    }
    Ok(staged != 0)
}

fn check_total(total: u64, limit: u64) -> Result<(), String> {
    if total <= limit {
        return Ok(());
    }
    Err(format!(
        "images total {} MiB; this host allows {} MiB per message ({PROMPT_IMAGE_MAX_BYTES_ENV})",
        total.div_ceil(MIB),
        limit / MIB
    ))
}

fn check_inline(images: &[SubmitImage], limit: u64) -> Result<(), String> {
    if images.len() > MAX_SUBMIT_IMAGES {
        return Err(format!("at most {MAX_SUBMIT_IMAGES} images per message"));
    }
    let total = images.iter().fold(0usize, |total, image| {
        total.saturating_add(image.data_b64.len())
    });
    check_total(u64::try_from(total).unwrap_or(u64::MAX), limit)?;
    if total > MAX_SUBMIT_IMAGE_B64_BYTES {
        return Err(format!(
            "inline images exceed {MAX_SUBMIT_IMAGE_B64_BYTES} base64 bytes per message"
        ));
    }
    Ok(())
}

fn store_inline(store: &MediaStore, images: Vec<SubmitImage>) -> Result<Vec<MediaRef>, String> {
    let count = images.len();
    images
        .into_iter()
        .enumerate()
        .map(|(index, image)| {
            STANDARD
                .decode(image.data_b64.as_bytes())
                .map_err(|_| "image is not valid base64".to_owned())
                .and_then(|bytes| put(store, &bytes))
                .map_err(|reason| positioned(index, count, &reason))
        })
        .collect()
}

fn store_staged(
    store: &MediaStore,
    root: &Path,
    upload: &Upload,
    session: &SessionId,
    images: &[SubmitImage],
    limit: u64,
) -> Result<Vec<MediaRef>, String> {
    let files = finished_uploads(store, root, upload, session, images)?;
    let total = files
        .iter()
        .fold(0u64, |total, file| total.saturating_add(file.size_bytes));
    check_total(total, limit)?;
    // The tenant's file lock is released here: other submits must not find the
    // files busy while image bytes are read, hashed and stored.
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            verified_bytes(root, file)
                .and_then(|bytes| put(store, &bytes))
                .map_err(|reason| positioned(index, files.len(), &reason))
        })
        .collect()
}

/// Look every image up under the tenant's file lock; reads manifests only.
fn finished_uploads(
    store: &MediaStore,
    root: &Path,
    upload: &Upload,
    session: &SessionId,
    images: &[SubmitImage],
) -> Result<Vec<SessionFileRef>, String> {
    let failed =
        |index: usize, error: HostError| positioned(index, images.len(), &upload_failure(error));
    let _guard = match root.join("lock").try_exists() {
        Ok(true) => locked(root),
        // Nobody of this tenant has uploaded anything yet.
        Ok(false) => Err(HostError::NotFound),
        Err(error) => Err(error.into()),
    }
    .map_err(|error| failed(0, error))?;
    let max_bytes = store.limits().max_bytes;
    images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            finished_upload(root, upload, session, image, max_bytes)
                .map_err(|error| failed(index, error))
        })
        .collect()
}

fn finished_upload(
    root: &Path,
    upload: &Upload,
    session: &SessionId,
    image: &SubmitImage,
    max_bytes: u64,
) -> Result<SessionFileRef, HostError> {
    let entry = session_entry(root, session, upload_id(image).unwrap_or_default())?;
    upload.check(entry.binding)?;
    if !entry.ready {
        return Err(protocol("the upload is not finished"));
    }
    submitted::check(root, &entry)?;
    if entry.file.mime != image.mime {
        return Err(protocol("the type does not match the upload"));
    }
    if entry.file.size_bytes > max_bytes {
        let error = MediaError::TooLarge { limit: max_bytes };
        return Err(HostError::Denied(error.to_string()));
    }
    Ok(entry.file)
}

/// The bytes of an upload, only if they are still what its manifest promises.
fn verified_bytes(root: &Path, file: &SessionFileRef) -> Result<Vec<u8>, String> {
    let read = || -> std::io::Result<Vec<u8>> {
        let data = private_file(&data_path(root, file), OpenMode::read_only())?;
        let mut bytes = Vec::with_capacity(usize::try_from(file.size_bytes).unwrap_or(0));
        // One byte more than expected, so that a longer file is noticed.
        data.take(file.size_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|error| {
        upload_failure(match error.kind() {
            ErrorKind::NotFound => HostError::NotFound,
            _ => error.into(),
        })
    })?;
    if u64::try_from(bytes.len()).ok() != Some(file.size_bytes)
        || digest_hex(&Sha256::digest(&bytes)) != file.sha256
    {
        return Err("the upload does not match its checksum".into());
    }
    Ok(bytes)
}

fn put(store: &MediaStore, bytes: &[u8]) -> Result<MediaRef, String> {
    store.put(bytes).map_err(|error| match error {
        MediaError::Empty
        | MediaError::TooLarge { .. }
        | MediaError::UnknownFormat
        | MediaError::Malformed(_)
        | MediaError::DimensionsTooLarge { .. } => error.to_string(),
        _ => {
            tracing::warn!("session host: the media store refused a prompt image");
            NOT_STORED.to_owned()
        }
    })
}

/// What the sender may know. Storage details stay on the host.
fn upload_failure(error: HostError) -> String {
    match error {
        HostError::NotFound => "the upload was not found".into(),
        HostError::Denied(reason) | HostError::Protocol(reason) | HostError::Busy(reason) => reason,
        _ => {
            tracing::warn!("session host: an uploaded prompt image could not be read");
            NOT_STORED.into()
        }
    }
}
