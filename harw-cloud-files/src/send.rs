//! Sends files in sealed parts.
//!
//! A download belongs to its ID and exactly one device, not to a connection, so
//! several connections load parts of it at once and a new one continues it.
//! Neither the content key nor an open file is kept. After a restart or a long
//! pause the ID is unknown and the client begins again with the same ID and key.
use crate::{
    boundary::revision,
    browse::Publisher,
    host_session::{
        HostPeer, HostSession, PLACE_WAIT, Result, Workers, changed, lock, refusal, unavailable,
    },
    policy::{Export, Recipient},
};
use harw_protocol::cloud_files_v2::{
    FileOrigin, HostRefusal, HostReply, MAX_FILE_BYTES, TransferKey, TransferManifest, part_count,
    part_len,
};
use harw_sealed_files::part::{ContentKey, PartBinding, PartSeal};
use std::{
    collections::HashMap,
    fs::File,
    mem,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const PARTS: usize = 8;
const DIGESTS: usize = 2;
const IDLE: Duration = Duration::from_secs(15 * 60);
const DOWNLOADS_PER_DEVICE: usize = 32;
const DOWNLOADS: usize = 512;
/// Read at once for a digest. A file up to this size needs no thread.
const DIGEST_STEP: u64 = 4 * 1024 * 1024;

enum Digest {
    Open,
    Running(JoinHandle<Result<blake3::Hash>>),
    Done(blake3::Hash),
}
struct Download {
    peer: HostPeer,
    manifest: TransferManifest,
    /// Recognises the content key without keeping it.
    commitment: blake3::Hash,
    seal: PartSeal,
    /// Generation of the export when the client last began.
    generation: Mutex<String>,
    used: Mutex<Instant>,
    /// Stops the digest thread.
    ended: AtomicBool,
    /// Bytes that the digest thread has read.
    done: AtomicU64,
    digest: Mutex<Digest>,
}
impl Download {
    fn is_idle(&self, now: Instant) -> bool {
        now.saturating_duration_since(*lock(&self.used)) >= IDLE
    }
}

/// The map lock may be taken before `generation` and `used` of a download, but
/// never while its digest lock is held.
pub(crate) struct Downloads {
    open: Mutex<HashMap<String, Arc<Download>>>,
    parts: Workers,
    digests: Workers,
}
impl Default for Downloads {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            parts: Workers::new(PARTS),
            digests: Workers::new(DIGESTS),
        }
    }
}
fn drop_idle(open: &mut HashMap<String, Arc<Download>>, now: Instant) {
    open.retain(|_, download| {
        let idle = download.is_idle(now);
        if idle {
            download.ended.store(true, Ordering::Relaxed);
        }
        !idle
    });
}
impl Downloads {
    pub(crate) fn prune(&self, now: Instant) {
        drop_idle(&mut lock(&self.open), now);
    }
    /// An unknown ID and that of another device give the same answer. The
    /// client then begins again.
    fn find(&self, id: &str, peer: &HostPeer) -> Result<Arc<Download>> {
        let now = Instant::now();
        let mut open = lock(&self.open);
        drop_idle(&mut open, now);
        let download = open
            .get(id)
            .filter(|download| download.peer == *peer)
            .ok_or(HostRefusal::Reload)?;
        *lock(&download.used) = now;
        Ok(Arc::clone(download))
    }
    fn end(&self, download: &Arc<Download>) {
        download.ended.store(true, Ordering::Relaxed);
        let id = &download.manifest.transfer_id;
        let mut open = lock(&self.open);
        // A newer download may have the same ID.
        if open.get(id).is_some_and(|open| Arc::ptr_eq(open, download)) {
            open.remove(id);
        }
    }
    /// `false`: this device has no such download.
    pub(crate) fn cancel(&self, id: &str, peer: &HostPeer) -> bool {
        let mut open = lock(&self.open);
        if !open.get(id).is_some_and(|download| download.peer == *peer) {
            return false;
        }
        if let Some(download) = open.remove(id) {
            download.ended.store(true, Ordering::Relaxed);
        }
        true
    }
}

/// The current grant and the file in exactly the state of the manifest.
fn open_exact(
    publisher: &Publisher,
    recipient: &Recipient,
    manifest: &TransferManifest,
    generation: Option<&str>,
) -> Result<File> {
    let origin = &manifest.origin;
    let export = publisher
        .policy
        .authorized(recipient, &origin.export)
        .map_err(unavailable)?
        .ok_or(HostRefusal::Revoked)?;
    if generation.is_some_and(|generation| generation != export.generation) {
        return Err(HostRefusal::Reload);
    }
    let file = publisher
        .object(&export, Path::new(&origin.path))
        .map_err(refusal)?;
    let metadata = file.metadata().map_err(changed)?;
    if !metadata.is_file()
        || metadata.len() != manifest.size
        || revision(&metadata) != manifest.revision
    {
        return Err(HostRefusal::Changed);
    }
    Ok(file)
}
/// The only way to file content in this module. Grant, path and revision are
/// checked before and, on a newly opened file, after reading, so bytes of
/// another state are never released. An empty buffer only checks.
fn read_range(
    publisher: &Publisher,
    recipient: &Recipient,
    manifest: &TransferManifest,
    generation: Option<&str>,
    offset: u64,
    buffer: &mut [u8],
) -> Result<()> {
    let file = open_exact(publisher, recipient, manifest, generation)?;
    if buffer.is_empty() {
        return Ok(());
    }
    file.read_exact_at(buffer, offset).map_err(changed)?;
    open_exact(publisher, recipient, manifest, generation).map(|_| ())
}
/// Reads the whole file in steps. It stops when nobody waits for it any more or
/// when `publisher` returns nothing. A changed generation does not stop it: the
/// grant is checked in every step, and the generation before the answer.
fn digest_file(
    download: &Download,
    publisher: impl Fn() -> Option<Arc<Publisher>>,
) -> Result<blake3::Hash> {
    let recipient = download.peer.recipient();
    let size = download.manifest.size;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; size.min(DIGEST_STEP) as usize];
    let mut done = 0;
    download.done.store(done, Ordering::Relaxed);
    while done < size {
        if download.ended.load(Ordering::Relaxed) || download.is_idle(Instant::now()) {
            return Err(HostRefusal::Reload);
        }
        let publisher = publisher().ok_or(HostRefusal::Unavailable)?;
        let count = (size - done).min(DIGEST_STEP);
        let step = &mut buffer[..count as usize];
        read_range(&publisher, &recipient, &download.manifest, None, done, step)?;
        hasher.update(step);
        done += count;
        download.done.store(done, Ordering::Relaxed);
    }
    Ok(hasher.finalize())
}

impl HostSession {
    pub(crate) fn begin_download(
        &self,
        transfer_id: String,
        origin: FileOrigin,
        revision: String,
        part_size: u32,
        key: &TransferKey,
    ) -> Result<HostReply> {
        let id = origin.export.clone();
        let result = self
            .prepare_download(transfer_id, origin, revision, part_size)
            .and_then(|(export, manifest)| self.open_download(export, manifest, key));
        // A client asks again after `Busy`, which is no decision.
        if let Err(refusal) = &result
            && *refusal != HostRefusal::Busy
        {
            self.audit("download", &id, false, 0)?;
        }
        result
    }
    fn prepare_download(
        &self,
        transfer_id: String,
        origin: FileOrigin,
        expected: String,
        part_size: u32,
    ) -> Result<(Export, TransferManifest)> {
        let export = self.grant(&origin.export)?;
        let metadata = self
            .publisher
            .object(&export, Path::new(&origin.path))
            .map_err(refusal)?
            .metadata()
            .map_err(changed)?;
        if !metadata.is_file() {
            return Err(HostRefusal::Unsupported);
        }
        if revision(&metadata) != expected {
            return Err(HostRefusal::Changed);
        }
        let size = metadata.len();
        if size > MAX_FILE_BYTES {
            return Err(HostRefusal::TooLarge);
        }
        let manifest = TransferManifest {
            transfer_id,
            origin,
            revision: expected,
            size,
            part_size,
            parts: part_count(size, part_size).ok_or(HostRefusal::Unsupported)?,
        };
        self.confirm(&export)?;
        Ok((export, manifest))
    }
    fn open_download(
        &self,
        export: Export,
        manifest: TransferManifest,
        key: &TransferKey,
    ) -> Result<HostReply> {
        let binding = PartBinding::from_manifest(&manifest).map_err(unavailable)?;
        let commitment = blake3::keyed_hash(key.as_bytes(), binding.as_bytes());
        let content = ContentKey::from_transfer_key(key);
        let seal = PartSeal::new(&content, &binding, manifest.size, manifest.part_size)
            .map_err(unavailable)?;
        let now = Instant::now();
        let mut open = lock(&self.publisher.host.downloads.open);
        drop_idle(&mut open, now);
        if let Some(known) = open.get(&manifest.transfer_id) {
            if known.peer != self.peer
                || known.manifest != manifest
                || known.commitment != commitment
            {
                return Err(HostRefusal::Conflict);
            }
            *lock(&known.generation) = export.generation;
            *lock(&known.used) = now;
            return Ok(HostReply::DownloadReady { manifest });
        }
        let mut own: Vec<_> = open
            .iter()
            .filter(|(_, other)| {
                (&other.peer.tenant, &other.peer.device) == (&self.peer.tenant, &self.peer.device)
            })
            .map(|(id, other)| (*lock(&other.used), id.clone()))
            .collect();
        own.sort_unstable();
        let oldest = own
            .into_iter()
            .rev()
            .nth(DOWNLOADS_PER_DEVICE - 1)
            .map(|(_, id)| id);
        if oldest.is_none() && open.len() >= DOWNLOADS {
            return Err(HostRefusal::Busy);
        }
        // Before the download can be used, so no part leaves without a row.
        self.audit("download", &export.id, true, manifest.size)?;
        // Harmless for the client: it begins again.
        if let Some(download) = oldest.and_then(|id| open.remove(&id)) {
            download.ended.store(true, Ordering::Relaxed);
        }
        let download = Download {
            peer: self.peer.clone(),
            manifest: manifest.clone(),
            commitment,
            seal,
            generation: Mutex::new(export.generation),
            used: Mutex::new(now),
            ended: AtomicBool::new(false),
            done: AtomicU64::new(0),
            digest: Mutex::new(Digest::Open),
        };
        open.insert(manifest.transfer_id.clone(), Arc::new(download));
        Ok(HostReply::DownloadReady { manifest })
    }

    pub(crate) fn send_part(&self, id: &str, index: u32) -> Result<HostReply> {
        let downloads = &self.publisher.host.downloads;
        let _place = downloads
            .parts
            .take(&self.peer, PLACE_WAIT)
            .ok_or(HostRefusal::Busy)?;
        let download = downloads.find(id, &self.peer)?;
        let result = self.read_part(&download, index);
        self.settle(&download, result)
    }
    fn read_part(&self, download: &Download, index: u32) -> Result<HostReply> {
        let manifest = &download.manifest;
        let len =
            part_len(manifest.size, manifest.part_size, index).ok_or(HostRefusal::Unsupported)?;
        let offset = u64::from(index) * u64::from(manifest.part_size);
        let mut clear = vec![0; len as usize];
        self.read_current(download, offset, &mut clear)?;
        let bytes = download
            .seal
            .seal_part(index, &clear)
            .map_err(unavailable)?;
        Ok(HostReply::Part { index, bytes })
    }
    /// With the grant under which the client began and the current role.
    fn read_current(&self, download: &Download, offset: u64, buffer: &mut [u8]) -> Result<()> {
        let generation = lock(&download.generation).clone();
        read_range(
            &self.publisher,
            &self.recipient,
            &download.manifest,
            Some(&generation),
            offset,
            buffer,
        )?;
        if !self.admitted() {
            return Err(HostRefusal::Revoked);
        }
        Ok(())
    }
    /// Ends a download that can never continue. After `Reload` it can.
    fn settle(&self, download: &Arc<Download>, result: Result<HostReply>) -> Result<HostReply> {
        if let Err(HostRefusal::Changed | HostRefusal::Revoked | HostRefusal::NotShared) = &result {
            self.publisher.host.downloads.end(download);
        }
        result
    }

    pub(crate) fn finish_download(&self, id: &str) -> Result<HostReply> {
        let download = self.publisher.host.downloads.find(id, &self.peer)?;
        let result = self.finished(&download);
        self.settle(&download, result)
    }
    fn finished(&self, download: &Arc<Download>) -> Result<HostReply> {
        let Some(digest) = self.whole_digest(download)? else {
            return Ok(HostReply::Pending {
                done: download.done.load(Ordering::Relaxed),
                total: download.manifest.size,
            });
        };
        self.read_current(download, 0, &mut [])?;
        Ok(HostReply::DownloadDone {
            revision: download.manifest.revision.clone(),
            digest: digest.into(),
        })
    }
    /// `None` while a thread still reads the file or no thread is free.
    fn whole_digest(&self, download: &Arc<Download>) -> Result<Option<blake3::Hash>> {
        let downloads = &self.publisher.host.downloads;
        let mut digest = lock(&download.digest);
        match &*digest {
            Digest::Done(hash) => return Ok(Some(*hash)),
            Digest::Running(thread) if !thread.is_finished() => return Ok(None),
            Digest::Running(_) | Digest::Open => {}
        }
        // After a failure the digest stays open and can be computed again.
        if let Digest::Running(thread) = mem::replace(&mut *digest, Digest::Open) {
            let hash = thread.join().map_err(unavailable)??;
            *digest = Digest::Done(hash);
            return Ok(Some(hash));
        }
        if download.manifest.size <= DIGEST_STEP {
            let _place = downloads
                .parts
                .take(&self.peer, PLACE_WAIT)
                .ok_or(HostRefusal::Busy)?;
            let hash = digest_file(download, || Some(Arc::clone(&self.publisher)))?;
            *digest = Digest::Done(hash);
            return Ok(Some(hash));
        }
        let Some(place) = downloads.digests.take(&self.peer, Duration::ZERO) else {
            return Ok(None);
        };
        let file = Arc::clone(download);
        let publisher = Arc::downgrade(&self.publisher);
        let thread = std::thread::Builder::new()
            .name("files-digest".into())
            .spawn(move || {
                let _place = place;
                digest_file(&file, || publisher.upgrade())
            })
            .map_err(unavailable)?;
        *digest = Digest::Running(thread);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host_session::tests::{Fixture, TestResult, peer, refused},
        policy::Revoke,
    };
    use harw_protocol::cloud_files_v2::HostRequest;
    use std::fs;

    const PART: u32 = 64 * 1024;
    const KEY: [u8; 32] = [7; 32];

    fn begin(f: &Fixture, id: &str, path: &str, key: [u8; 32]) -> TestResult<HostRequest> {
        Ok(HostRequest::BeginDownload {
            transfer_id: id.into(),
            origin: f.origin(path),
            revision: revision(&fs::symlink_metadata(f.path(path))?),
            part_size: PART,
            key: TransferKey::new(key),
        })
    }
    fn part(session: &HostSession, id: &str, index: u32) -> HostReply {
        session.handle(HostRequest::Part {
            transfer_id: id.into(),
            index,
        })
    }
    fn finish(session: &HostSession, id: &str) -> HostReply {
        session.handle(HostRequest::FinishDownload {
            transfer_id: id.into(),
        })
    }
    fn ready(reply: HostReply) -> TestResult<TransferManifest> {
        match reply {
            HostReply::DownloadReady { manifest } => Ok(manifest),
            other => Err(format!("a download expected, not {other:?}").into()),
        }
    }
    /// The clear bytes of a part, opened as the client does it.
    fn opened(manifest: &TransferManifest, reply: HostReply) -> TestResult<Vec<u8>> {
        let HostReply::Part { index, bytes } = reply else {
            return Err(format!("a part expected, not {reply:?}").into());
        };
        let key = ContentKey::from_transfer_key(&TransferKey::new(KEY));
        let binding = PartBinding::from_manifest(manifest)?;
        let seal = PartSeal::new(&key, &binding, manifest.size, manifest.part_size)?;
        Ok(seal.open_part(index, &bytes)?.to_vec())
    }
    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn two_sessions_share_one_download() -> TestResult {
        let f = Fixture::new()?;
        let data = content(PART as usize + 10);
        fs::write(f.path("file"), &data)?;
        let (first, second) = (f.phone()?, f.phone()?);
        let manifest = ready(first.handle(begin(&f, "t-1", "file", KEY)?))?;
        assert_eq!((manifest.size, manifest.parts), (data.len() as u64, 2));
        assert_eq!(
            ready(second.handle(begin(&f, "t-1", "file", KEY)?))?,
            manifest
        );
        let (start, end) = data.split_at(PART as usize);
        assert_eq!(opened(&manifest, part(&second, "t-1", 1))?, end);
        assert_eq!(opened(&manifest, part(&first, "t-1", 0))?, start);
        assert_eq!(part(&first, "t-1", 2), refused(HostRefusal::Unsupported));
        assert_eq!(
            finish(&second, "t-1"),
            HostReply::DownloadDone {
                revision: manifest.revision,
                digest: blake3::hash(&data).into(),
            }
        );
        assert_eq!(f.audits("download", "allow")?, 1);
        assert_eq!(f.audits("download", "deny")?, 0);
        Ok(())
    }

    #[test]
    fn a_changed_file_ends_its_download() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        fs::write(f.path("file"), content(PART as usize * 2))?;
        let old = begin(&f, "t-2", "file", KEY)?;
        ready(session.handle(begin(&f, "t-1", "file", KEY)?))?;
        assert!(matches!(part(&session, "t-1", 0), HostReply::Part { .. }));
        fs::write(f.path("file"), content(PART as usize * 2 + 1))?;
        assert_eq!(part(&session, "t-1", 1), refused(HostRefusal::Changed));
        assert_eq!(part(&session, "t-1", 1), refused(HostRefusal::Reload));
        assert_eq!(session.handle(old), refused(HostRefusal::Changed));
        assert_eq!(f.audits("download", "deny")?, 1);

        // A replaced file is another file, even with the same bytes.
        fs::write(f.path("other"), content(PART as usize))?;
        ready(session.handle(begin(&f, "t-3", "other", KEY)?))?;
        fs::write(f.path("copy"), content(PART as usize))?;
        fs::rename(f.path("copy"), f.path("other"))?;
        assert_eq!(part(&session, "t-3", 0), refused(HostRefusal::Changed));
        Ok(())
    }

    #[test]
    fn a_withdrawn_grant_stops_the_next_part() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        fs::write(f.path("file"), content(10))?;
        ready(session.handle(begin(&f, "t-1", "file", KEY)?))?;
        f.admin.revoke(Revoke::Grant {
            export: &f.id,
            tenant: "tenant",
            device: "phone",
        })?;
        assert_eq!(part(&session, "t-1", 0), refused(HostRefusal::Revoked));
        assert_eq!(finish(&session, "t-1"), refused(HostRefusal::Reload));
        Ok(())
    }

    #[test]
    fn an_unrelated_share_only_asks_to_begin_again() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        fs::write(f.path("file"), content(10))?;
        let manifest = ready(session.handle(begin(&f, "t-1", "file", KEY)?))?;
        f.share()?;
        assert_eq!(part(&session, "t-1", 0), refused(HostRefusal::Reload));
        assert_eq!(finish(&session, "t-1"), refused(HostRefusal::Reload));
        ready(session.handle(begin(&f, "t-1", "file", KEY)?))?;
        assert_eq!(opened(&manifest, part(&session, "t-1", 0))?, content(10));
        assert_eq!(f.audits("download", "allow")?, 1);
        Ok(())
    }

    #[test]
    fn an_id_belongs_to_one_device_and_one_key() -> TestResult {
        let f = Fixture::new()?;
        let (phone, tablet) = (f.phone()?, f.tablet()?);
        fs::write(f.path("file"), content(10))?;
        fs::write(f.path("other"), content(10))?;
        ready(phone.handle(begin(&f, "t-1", "file", KEY)?))?;
        for (session, path, key) in [
            (&tablet, "file", KEY),
            (&phone, "file", [8; 32]),
            (&phone, "other", KEY),
        ] {
            assert_eq!(
                session.handle(begin(&f, "t-1", path, key)?),
                refused(HostRefusal::Conflict)
            );
        }
        let cancel = || HostRequest::CancelTransfer {
            transfer_id: "t-1".into(),
        };
        assert_eq!(part(&tablet, "t-1", 0), refused(HostRefusal::Reload));
        assert_eq!(tablet.handle(cancel()), refused(HostRefusal::Reload));
        assert!(matches!(part(&phone, "t-1", 0), HostReply::Part { .. }));
        assert_eq!(phone.handle(cancel()), HostReply::Cancelled);
        assert_eq!(part(&phone, "t-1", 0), refused(HostRefusal::Reload));
        Ok(())
    }

    #[test]
    fn after_a_restart_the_same_id_begins_again() -> TestResult {
        let f = Fixture::new()?;
        fs::write(f.path("file"), content(10))?;
        let manifest = ready(f.phone()?.handle(begin(&f, "t-1", "file", KEY)?))?;
        let publisher = f.restarted()?;
        let session = publisher.host_session(peer("phone", 1)?, f.owner());
        assert_eq!(part(&session, "t-1", 0), refused(HostRefusal::Reload));
        assert_eq!(
            ready(session.handle(begin(&f, "t-1", "file", KEY)?))?,
            manifest
        );
        assert_eq!(opened(&manifest, part(&session, "t-1", 0))?, content(10));
        Ok(())
    }

    #[test]
    fn an_empty_file_has_no_parts_but_a_digest() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        fs::write(f.path("empty"), b"")?;
        let manifest = ready(session.handle(begin(&f, "t-1", "empty", KEY)?))?;
        assert_eq!(manifest.parts, 0);
        assert_eq!(part(&session, "t-1", 0), refused(HostRefusal::Unsupported));
        assert!(matches!(
            finish(&session, "t-1"),
            HostReply::DownloadDone { digest, .. } if digest == *blake3::hash(b"").as_bytes()
        ));
        Ok(())
    }

    #[test]
    fn a_large_file_is_digested_in_the_background() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let data = content(DIGEST_STEP as usize + 5);
        fs::write(f.path("large"), &data)?;
        ready(session.handle(begin(&f, "t-1", "large", KEY)?))?;
        assert!(matches!(
            finish(&session, "t-1"),
            HostReply::Pending { total, .. } if total == data.len() as u64
        ));
        let deadline = Instant::now() + Duration::from_secs(60);
        let digest = loop {
            match finish(&session, "t-1") {
                HostReply::Pending { done, total } => assert!(done <= total),
                HostReply::DownloadDone { digest, .. } => break digest,
                other => return Err(format!("unexpected {other:?}").into()),
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(digest, *blake3::hash(&data).as_bytes());
        // The stored digest is not given for another state of the file.
        fs::write(f.path("large"), b"new")?;
        assert_eq!(finish(&session, "t-1"), refused(HostRefusal::Changed));
        assert_eq!(finish(&session, "t-1"), refused(HostRefusal::Reload));
        Ok(())
    }

    #[test]
    fn unused_downloads_are_dropped() -> TestResult {
        let f = Fixture::new()?;
        let session = f.phone()?;
        let downloads = &f.publisher.host.downloads;
        fs::write(f.path("file"), content(10))?;
        ready(session.handle(begin(&f, "t-1", "file", KEY)?))?;
        downloads.prune(Instant::now());
        assert!(matches!(part(&session, "t-1", 0), HostReply::Part { .. }));
        downloads.prune(Instant::now() + IDLE);
        assert_eq!(part(&session, "t-1", 0), refused(HostRefusal::Reload));

        // One device never holds more than its share.
        for number in 0..=DOWNLOADS_PER_DEVICE {
            ready(session.handle(begin(&f, &format!("n-{number}"), "file", KEY)?))?;
        }
        assert_eq!(lock(&downloads.open).len(), DOWNLOADS_PER_DEVICE);
        assert_eq!(part(&session, "n-0", 0), refused(HostRefusal::Reload));
        assert!(matches!(part(&session, "n-1", 0), HostReply::Part { .. }));
        Ok(())
    }
}
