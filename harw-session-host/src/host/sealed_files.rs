//! Sealed Cloud Files (v2) on one Files connection.
//!
//! Which files a device may see or change is decided in `harw-cloud-files`.
//! This module bounds, checks and forwards opaque frames and holds the file
//! keys of the host. It never learns which operation a frame carries.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_cloud_files::{FileEnd, FileKeys, HostCommandPort, Publisher, SealedSession};
use harw_fsutil::{OpenMode, ensure_private_regular, open_dir_nofollow, open_nofollow};
use harw_protocol::cloud_files_v2::{
    CLOUD_FILES_V2_FEATURE, MAX_FILE_FRAMES_IN_FLIGHT, SealedFileFrame,
};
use harw_protocol::session_wire::{HelloParams, features};
use harw_protocol::{ClientCaps, PortError};
use harw_session_store::SessionStoreError;
use harw_session_store::store::persist_noclobber;
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use super::{HostConnection, SessionHost};

const KEY_FILE: &str = "file-keys.v1";
const KEY_FILE_LIMIT: u64 = 256;
/// The host cannot see which operation a sealed frame carries, so the longest
/// limit (parts) applies to all. Lists and searches have their own shorter
/// limits in `harw-cloud-files`.
const FRAME_LIMIT: Duration = Duration::from_secs(40);
const CLEAN_UP_EVERY: Duration = Duration::from_secs(60 * 60);
/// All connections together, so waiting file work can never take every blocking
/// worker of this process. The fair sharing between devices is in
/// `harw-cloud-files`.
static WORKERS: Semaphore = Semaphore::const_new(64);

/// The sealed session of one connection.
pub(super) struct Visit {
    session: SealedSession,
    negotiated: AtomicBool,
    places: Arc<Semaphore>,
}

impl Visit {
    pub(super) fn new(session: SealedSession) -> Self {
        Self {
            session,
            negotiated: AtomicBool::new(false),
            places: Arc::new(Semaphore::new(MAX_FILE_FRAMES_IN_FLIGHT)),
        }
    }

    pub(super) fn set_negotiated(&self, negotiated: bool) {
        self.negotiated.store(negotiated, Ordering::SeqCst);
    }
}

/// Whether a hello asks for the two Files versions and nothing else, so that
/// file parts never share a connection with a chat. Missing caps ask for the
/// full ceiling and are refused.
pub(super) fn bare_visit(params: &HelloParams) -> bool {
    let asks = |name: &str| params.features.iter().any(|feature| feature == name);
    params.requested_caps == Some(ClientCaps::NONE)
        && params.features.len() == 2
        && asks(features::CLOUD_FILES_V1)
        && asks(CLOUD_FILES_V2_FEATURE)
}

fn unknown_outcome() -> PortError {
    PortError::Transport("Cloud Files unavailable".into())
}

/// Runs one operation on a blocking worker. `Busy`, `Revoked` and `Denied` mean
/// that nothing was started. Whatever goes wrong later is an unknown outcome,
/// and nothing is repeated here.
async fn bounded<T: Send + 'static>(
    places: &Arc<Semaphore>,
    limit: Duration,
    live: impl Fn() -> Result<(), PortError> + Send + 'static,
    run: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let busy = |_| PortError::Busy("cloud_files.busy".into());
    let place = Arc::clone(places).try_acquire_owned().map_err(busy)?;
    let worker = WORKERS.try_acquire().map_err(busy)?;
    let work = tokio::task::spawn_blocking(move || {
        // Free again when the work has really ended, not when its time is up.
        let _held = (place, worker);
        live()?;
        let answer = run()?;
        // A finished change must not look refused.
        live().map_err(|_| unknown_outcome())?;
        Ok(answer)
    });
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(result)) => result,
        _ => Err(unknown_outcome()),
    }
}

impl HostConnection {
    /// Up to [`MAX_FILE_FRAMES_IN_FLIGHT`] calls of one connection run at once.
    pub(super) async fn answer_file_frame(
        &self,
        frame: SealedFileFrame,
    ) -> Result<SealedFileFrame, PortError> {
        self.granted()?;
        let Some((visit, enrolled)) = self.files_session.as_ref().and_then(|files| {
            let visit = files.sealed.as_ref()?;
            visit
                .negotiated
                .load(Ordering::SeqCst)
                .then(|| (Arc::clone(visit), Arc::clone(&files.enrolled)))
        }) else {
            return Err(PortError::Denied("sealed Cloud Files unavailable".into()));
        };
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let live = move || {
            if host.is_revoked(&identity) || !enrolled() {
                return Err(PortError::Revoked);
            }
            if host.is_draining() {
                return Err(PortError::Denied("host draining".into()));
            }
            Ok(())
        };
        let places = Arc::clone(&visit.places);
        let run = move || visit.session.frame(&frame).map_err(|_| unknown_outcome());
        bounded(&places, FRAME_LIMIT, live, run).await
    }

    /// Lets this connection run commands inside the seal. Once per connection;
    /// without it commands answer `Unsupported`. `false` without a sealed
    /// session.
    pub fn bind_host_commands(&self, commands: Arc<dyn HostCommandPort>) -> bool {
        self.files_session
            .as_ref()
            .and_then(|files| files.sealed.as_ref())
            .is_some_and(|visit| visit.session.bind_commands(commands))
    }
}

impl SessionHost {
    /// The mounted publisher, for the assistant on this machine. The caller
    /// itself checks that the device is still enrolled: a host session checks
    /// only grants and the Owner role.
    #[must_use]
    pub fn files_publisher(&self) -> Option<Arc<Publisher>> {
        self.inner.cloud_files.get().cloned()
    }

    /// Offer sealed Cloud Files and keep their store clean. Call it once after
    /// mounting the publisher and before listeners start, inside a Tokio
    /// runtime. `node` and `fingerprint` are this host's own.
    ///
    /// # Errors
    /// No publisher, a store that another host serves, or unusable file keys.
    /// v1 keeps working then.
    pub fn start_sealed_files(
        &self,
        state_dir: &Path,
        node: harw_types::NodeId,
        fingerprint: [u8; 32],
    ) -> io::Result<()> {
        let publisher = self
            .files_publisher()
            .filter(|_| fingerprint != [0; 32])
            .ok_or_else(|| io::Error::other("Cloud Files are not configured"))?;
        // Turns, space reservation and live uploads exist only in one process.
        // A second host on the same store offers v1 only and cleans nothing.
        let claim = File::from(open_dir_nofollow(state_dir)?);
        claim.try_lock().map_err(io::Error::other)?;
        self.inner
            .cloud_files_claim
            .set(claim)
            .map_err(|_| io::Error::other("sealed Cloud Files already started"))?;
        self.keep_files_clean();
        let keys = load_or_create(&state_dir.join(KEY_FILE))?;
        if publisher.enable_sealing(keys, FileEnd { node, fingerprint }) {
            Ok(())
        } else {
            Err(io::Error::other("sealed Cloud Files already started"))
        }
    }

    /// Empties the trash and removes unfinished uploads after their time, at
    /// once and then every hour while the host lives.
    fn keep_files_clean(&self) {
        let host = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                // Held only during one round: a running upload finish notices
                // by the remaining holders that the host is gone.
                let Some(publisher) = host
                    .upgrade()
                    .filter(|host| !host.is_draining())
                    .and_then(|host| host.cloud_files.get().cloned())
                else {
                    return;
                };
                let done = tokio::task::spawn_blocking(move || publisher.clean_up()).await;
                if !matches!(done, Ok(Ok(()))) {
                    tracing::warn!("Cloud Files clean-up is incomplete; it is repeated later");
                }
                tokio::time::sleep(CLEAN_UP_EVERY).await;
            }
        });
    }
}

fn unusable() -> io::Error {
    io::Error::other("file keys are unusable")
}

/// A damaged, foreign or readable key file is an error and stays as it is.
fn load_or_create(path: &Path) -> io::Result<FileKeys> {
    match open_nofollow(path, OpenMode::read_only()) {
        Ok(file) => return read_keys(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let keys = FileKeys::generate().map_err(|_| unusable())?;
    match persist_noclobber(path, &keys.to_secret_bytes()) {
        Ok(()) | Err(SessionStoreError::PersistTargetExists { .. }) => {}
        Err(_) => return Err(unusable()),
    }
    // What is stored counts, also if somebody else was faster.
    read_keys(open_nofollow(path, OpenMode::read_only())?)
}

fn read_keys(file: File) -> io::Result<FileKeys> {
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(unusable());
    }
    // Large enough from the start, so that no copy is left behind by growing.
    let mut bytes = Zeroizing::new(Vec::with_capacity(KEY_FILE_LIMIT as usize));
    file.take(KEY_FILE_LIMIT).read_to_end(&mut bytes)?;
    FileKeys::from_secret_bytes(&bytes).map_err(|_| unusable())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const LONG: Duration = Duration::from_secs(30);
    const SHORT: Duration = Duration::from_millis(20);

    fn places() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(MAX_FILE_FRAMES_IN_FLIGHT))
    }

    #[test]
    fn file_keys_are_made_once_and_stay() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(KEY_FILE);
        let first = load_or_create(&path)?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o600);
        let second = load_or_create(&path)?;
        assert!(*first.to_secret_bytes() == *second.to_secret_bytes());
        Ok(())
    }

    #[test]
    fn unusable_file_keys_are_never_replaced() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(KEY_FILE);
        load_or_create(&path)?;
        let stored = fs::read(&path)?;

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(load_or_create(&path).is_err());
        assert!(fs::read(&path)? == stored);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o644);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        let link = dir.path().join("link");
        symlink(&path, &link)?;
        assert!(load_or_create(&link).is_err());
        assert!(fs::symlink_metadata(&link)?.is_symlink());
        assert!(fs::read(&path)? == stored);

        fs::write(&path, b"damaged")?;
        assert!(load_or_create(&path).is_err());
        assert_eq!(fs::read(&path)?, b"damaged");
        Ok(())
    }

    #[test]
    fn sealed_files_need_a_visit_for_files_alone() {
        const V1: &str = features::CLOUD_FILES_V1;
        const V2: &str = CLOUD_FILES_V2_FEATURE;
        let asks = |names: &[&str], requested_caps| {
            bare_visit(&HelloParams {
                client_label: "files".into(),
                wire_minor: harw_protocol::cloud_files::WIRE_MINOR,
                features: names.iter().map(|name| (*name).to_owned()).collect(),
                requested_caps,
            })
        };
        assert!(asks(&[V1, V2], Some(ClientCaps::NONE)));
        assert!(asks(&[V2, V1], Some(ClientCaps::NONE)));
        assert!(!asks(&[V1, V2], None));
        assert!(!asks(&[V1, V2], Some(ClientCaps::OBSERVE)));
        for names in [&[V1, V2, features::HISTORY][..], &[V2], &[V2, V2]] {
            assert!(!asks(names, Some(ClientCaps::NONE)));
        }
    }

    #[tokio::test]
    async fn a_refusal_means_that_nothing_ran() {
        let ran = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&ran);
        let result = bounded(
            &places(),
            LONG,
            || Err(PortError::Revoked),
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        assert!(matches!(result, Err(PortError::Revoked)));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failure_after_the_start_is_an_unknown_outcome() {
        let ran = Arc::new(AtomicUsize::new(0));
        let (count, seen) = (Arc::clone(&ran), Arc::clone(&ran));
        // Withdrawn while the operation runs.
        let live = move || match seen.load(Ordering::SeqCst) {
            0 => Ok(()),
            _ => Err(PortError::Revoked),
        };
        let result = bounded(&places(), LONG, live, move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(matches!(result, Err(PortError::Transport(_))));
        assert_eq!(ran.load(Ordering::SeqCst), 1);

        let places = places();
        let broken = || -> Result<(), PortError> { std::panic::resume_unwind(Box::new(())) };
        let result = bounded(&places, LONG, || Ok(()), broken).await;
        assert!(matches!(result, Err(PortError::Transport(_))));
        assert_eq!(places.available_permits(), MAX_FILE_FRAMES_IN_FLIGHT);
    }

    #[tokio::test]
    async fn late_work_keeps_its_place_until_it_ends() -> TestResult {
        let places = places();
        let mut releases = Vec::new();
        for running in 1..=MAX_FILE_FRAMES_IN_FLIGHT {
            let (release, wait) = mpsc::channel::<()>();
            releases.push(release);
            let result = bounded(
                &places,
                SHORT,
                || Ok(()),
                move || {
                    // Ends when the test lets go of the sender.
                    let _ = wait.recv();
                    Ok(())
                },
            )
            .await;
            assert!(matches!(result, Err(PortError::Transport(_))));
            assert_eq!(
                places.available_permits(),
                MAX_FILE_FRAMES_IN_FLIGHT - running
            );
        }
        let ran = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&ran);
        let ninth = bounded(
            &places,
            LONG,
            || Ok(()),
            move || {
                mark.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        assert!(matches!(ninth, Err(PortError::Busy(_))));
        assert!(!ran.load(Ordering::SeqCst));

        drop(releases);
        let all = u32::try_from(MAX_FILE_FRAMES_IN_FLIGHT)?;
        let _all = tokio::time::timeout(LONG, places.acquire_many(all)).await??;
        Ok(())
    }
}
