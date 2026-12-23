//! Append-only transcript store: path derivation, durable append, replay open.
//!
//! Spec: `docs/design/knowledge-surfaces.md` §1.4 + the `harw-session-store`
//! row of `docs/design/crates-inventory.md` (hand-rolled JSONL append +
//! `fs4` advisory lock + `tempfile` `persist()` atomic rename).
//!
//! Every write uses an `fs4` advisory exclusive sidecar lock. Appends sync
//! both the transcript and its parent directory before releasing the lock;
//! compaction writes to a sibling `tempfile`, atomically persists it over the
//! live file, then syncs that parent directory.
//!
//! # Integrität (A-STORE: F-068, F-156, F-179, G-020)
//! - **Schreiblimit:** kein Record, dessen JSONL-Zeile (inkl. `\n`) größer als
//!   [`MAX_RECORD_BYTES`] ist, wird geschrieben
//!   ([`SessionStoreError::TranscriptRecordTooLarge`]). Damit ist jede
//!   geschriebene Zeile für [`TranscriptReader`] wieder lesbar.
//! - **Tail-Repair:** eine abgerissene letzte Zeile (Absturz mitten in
//!   `write_all`, nie quittiert) wird **ausschließlich unter dem exklusiven
//!   Transcript-Lock** abgeschnitten — automatisch vor jedem
//!   [`TranscriptStore::append`] und explizit über
//!   [`TranscriptStore::repair_tail`]. Die entfernten Bytes werden vorher
//!   durabel nach `<name>.corrupt-<ts>` gesichert.
//! - **Crate-weite Helfer:** [`persist_noclobber`] (atomar, schlägt fehl, wenn
//!   das Ziel existiert) und `quarantine_file` (defekte Datei per
//!   Hardlink + Unlink nach `<name>.corrupt-<ts>` verschieben, ohne ein
//!   vorhandenes Ziel zu überschreiben) werden von `job_store`, `child_lease`
//!   und `freeze` mitbenutzt.
//!
//! # Nebenläufigkeit
//! `TranscriptStore` hat keinen veränderlichen Zustand (`Send + Sync`).
//! Konkurrierende Schreiber bekommen [`SessionStoreError::LockContended`]
//! statt zu warten.
//!
//! # Besitz-Sperre (Plan §3.5)
//! Jeder Schreibpfad ([`TranscriptStore::append`], [`TranscriptStore::rewrite`],
//! [`TranscriptStore::repair_tail`]) nimmt vor dem Transcript-Lock die
//! [`SessionLease`] der Session: hält dieser Prozess sie schon, wird das
//! vorhandene Handle mitbenutzt; sonst wird sie nur für die Dauer des Aufrufs
//! genommen (Short-Take, Halter-Art [`TranscriptStore::writer_kind`]). Hält
//! ein anderer Prozess sie, schlägt der Aufruf mit
//! [`SessionStoreError::LeaseHeld`] fehl, bevor irgendetwas geschrieben wird.
//! Lock-Reihenfolge: Lease, dann Transcript-Lock. Lesen nimmt keine Lease.
//!
//! # Isolierte Teile
//! Eine an einen Teil gebundene Session liegt unter `<root>/.isolated/<PartId>/`
//! statt direkt in `root` (siehe [`crate::session_route`]). Jeder Aufruf löst
//! den Ort neu auf; ein Schreibaufruf gibt das gefundene Verzeichnis an die
//! Lease weiter. Eine nicht prüfbare Zuordnung ist ein Fehler, nie der
//! gewöhnliche Ort.
//!
//! # Beispiel
//! ```rust,no_run
//! use harw_session_store::store::TailRepair;
//! use harw_session_store::TranscriptStore;
//! use harw_types::SessionId;
//!
//! # fn demo() -> harw_session_store::SessionStoreResult<()> {
//! let store = TranscriptStore::new(std::path::Path::new("/tmp/transcripts"));
//! let session = SessionId::from_str("session-a");
//! if let TailRepair::Repaired { quarantine, .. } = store.repair_tail(&session)? {
//!     assert!(quarantine.exists());
//! }
//! let _records = store.reader(&session)?;
//! # Ok(())
//! # }
//! ```

use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fs4::FileExt;
use harw_fsutil::OpenMode;
use harw_types::{SessionId, ThreadRef};

use crate::error::{SessionStoreError, SessionStoreResult};
use crate::lease::{HolderKind, SessionLease};
pub use crate::reader::MAX_RECORD_BYTES;
use crate::reader::TranscriptReader;
use crate::record::{RecordKind, SessionPurpose, TranscriptRecord};
use crate::session_route::{shown_path, temp_file_in};

/// A purpose marker is a tiny header; never scan text/history for classification.
const SESSION_PURPOSE_READ_BYTES: u64 = 4096;
// Historical Dream opening messages include their context.
const LEGACY_OPENING_LIMIT: u64 = 128 * 1024;
// Preserve the profile index's existing allowance for reading thread provenance.
const CATALOG_THREAD_READ_BYTES: u64 = 8 * 1024 * 1024;

/// Check transcript and sidecar inputs both at lookup and on the opened file.
/// Callers inspecting a path must use `symlink_metadata` and open without following links.
///
/// # Errors
/// Reject non-regular files and, on Unix, files without exactly one directory entry.
pub fn check_session_file(metadata: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() != 1 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// The independently interpreted purpose and display provenance of the first record.
pub struct CatalogSessionOpening {
    /// A recognized typed marker or an exact historical Dream opening.
    pub purpose: Option<SessionPurpose>,
    /// The opening record's thread, when requested and readable.
    pub thread: Option<String>,
}

/// File extension used for every session transcript.
pub(crate) const TRANSCRIPT_EXT: &str = "jsonl";

/// Historical TUI session IDs persisted before transcript names were restricted.
const LEGACY_TUI_ID_PREFIX: &str = "local-tui:";
const LEGACY_TUI_ID_HEX_LEN: usize = 16;

/// Default create-mode for `create`-Aufrufe, identisch zum bisherigen Verhalten:
/// `std::fs::OpenOptions` legt ohne `.mode(...)` mit `0o666` (abzüglich `umask`) an.
const DEFAULT_CREATE_MODE: u32 = 0o666;

/// Blockgröße, in der die Tail-Suche rückwärts nach dem letzten `\n` liest.
const TAIL_SCAN_CHUNK: u64 = 64 * 1024;

/// Namensbestandteil zwischen Originalname und Zeitstempel einer Quarantäne-Datei.
const QUARANTINE_MARKER: &str = "corrupt";

/// Wie viele Namenskandidaten (`-<n>`-Suffix) eine Quarantäne höchstens probiert.
const QUARANTINE_ATTEMPTS: u32 = 16;

/// Ergebnis einer Tail-Prüfung eines Transcripts.
///
/// # Description
/// [`TailRepair::Clean`]: die Datei ist leer oder endet auf `\n`; nichts
/// wurde verändert. [`TailRepair::Repaired`]: eine abgerissene letzte Zeile
/// wurde nach `quarantine` gesichert und aus dem Transcript abgeschnitten.
///
/// # Concurrency
/// Reiner Wert (`Send + Sync`).
///
/// # Examples
/// ```rust
/// use harw_session_store::store::TailRepair;
/// assert_eq!(TailRepair::Clean, TailRepair::Clean);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailRepair {
    /// Kein abgerissener Tail vorhanden.
    Clean,
    /// Ein abgerissener Tail wurde entfernt.
    Repaired {
        /// Anzahl der abgeschnittenen Bytes.
        removed_bytes: u64,
        /// Pfad der durablen Sicherung der abgeschnittenen Bytes.
        quarantine: PathBuf,
    },
}

/// Root-anchored, append-only transcript store keyed by `SessionId`.
pub struct TranscriptStore {
    /// Directory under which per-session `<session_id>.jsonl` files live.
    root: PathBuf,
    /// Halter-Art für Short-Take-Leases dieses Stores (Standard: `Job`).
    writer_kind: HolderKind,
}

impl TranscriptStore {
    /// Creates a store rooted at `root` (the directory is not created eagerly).
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            writer_kind: HolderKind::Job,
        }
    }

    /// Setzt die Halter-Art für kurze Leases dieses Stores (Short-Take in
    /// `append`/`rewrite`/`repair_tail`). Hält der Prozess die Lease schon,
    /// bleibt deren Halter unverändert.
    #[must_use]
    pub fn with_writer_kind(mut self, kind: HolderKind) -> Self {
        self.writer_kind = kind;
        self
    }

    /// Halter-Art für kurze Leases dieses Stores (Standard [`HolderKind::Job`]).
    #[must_use]
    pub fn writer_kind(&self) -> HolderKind {
        self.writer_kind
    }

    /// Besitz-Sperre für einen Schreibaufruf: das Handle dieses Prozesses,
    /// sonst ein Short-Take mit [`Self::writer_kind`]. `dir` ist das schon
    /// aufgelöste Verzeichnis des Transcripts.
    ///
    /// # Errors
    /// [`SessionStoreError::LeaseHeld`], wenn ein anderer Prozess die Lease
    /// hält; sonst Fehler von [`SessionLease::acquire`].
    fn writer_lease(&self, dir: &Path, session_id: &SessionId) -> SessionStoreResult<SessionLease> {
        match SessionLease::held_in(dir, session_id) {
            Some(lease) => Ok(lease),
            None => SessionLease::acquire_in(dir, session_id, self.writer_kind),
        }
    }

    /// Borrows the store's root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Derives the transcript file path for a session: `<root>/<id>.jsonl`, or
    /// `<root>/.isolated/<PartId>/<id>.jsonl` for a session bound to a part.
    ///
    /// # Errors
    /// [`SessionStoreError::UnsafeTranscriptPath`] for an unsafe id, otherwise
    /// as [`crate::session_route::session_part`].
    pub fn transcript_path(&self, session_id: &SessionId) -> SessionStoreResult<PathBuf> {
        Ok(crate::session_route::session_dir(&self.root, session_id)?
            .join(safe_session_component(session_id)?)
            .with_extension(TRANSCRIPT_EXT))
    }

    /// Appends one record durably to its session transcript.
    ///
    /// The writer holds an advisory exclusive lock through tail repair,
    /// `write_all` and `sync_data`, followed by a parent-directory sync,
    /// preventing interleaved JSONL records from cooperating processes.
    ///
    /// # Description
    /// A-STORE (F-068/F-156): the encoded line (including its `\n`) must not
    /// exceed [`MAX_RECORD_BYTES`]. Under the lock, a torn final line left by
    /// an earlier crash is quarantined and cut off first, so the new record
    /// never fuses with a broken one.
    ///
    /// # Errors
    /// - [`SessionStoreError::TranscriptRecordTooLarge`]: record over the limit
    ///   (nothing is written, no lock or lease is taken).
    /// - [`SessionStoreError::LeaseHeld`]: another process holds the session
    ///   lease (Plan §3.5); nothing is written.
    /// - [`SessionStoreError::LockContended`]: another writer holds the lock.
    /// - [`SessionStoreError::UnsafeTranscriptPath`], [`SessionStoreError::Io`],
    ///   [`SessionStoreError::Serde`].
    ///
    /// # Concurrency
    /// Session lease first (this process's handle, or a short take released
    /// when the call returns; the retry window of [`SessionLease::acquire`]
    /// is the only wait), then the exclusive `fs4` try-lock on
    /// `<id>.jsonl.lock`, which never blocks.
    pub fn append(&self, record: &TranscriptRecord) -> SessionStoreResult<()> {
        self.append_positioned(record, false, |_| Ok(None))
            .map(|_| ())
    }

    /// Same durable writer; return integrity-addressed metadata only when requested.
    pub fn append_title_item(
        &self,
        record: &TranscriptRecord,
    ) -> SessionStoreResult<Option<crate::title_seed::TitleSeedLocation>> {
        self.append_positioned(record, true, |_| Ok(None))
    }

    /// Append only if the caller's validated transcript horizon is still
    /// current under the same writer fence as the append. An absent horizon
    /// requires an empty transcript and a first record at sequence zero.
    pub fn append_after_snapshot(
        &self,
        record: &TranscriptRecord,
        snapshot: Option<&TranscriptReader>,
    ) -> SessionStoreResult<()> {
        self.append_after_snapshot_with_deadline(record, snapshot, None)
    }

    /// Check the snapshot under the writer fence and, if bounded, require a
    /// live deadline when starting the write. A completed write is never
    /// rejected because the deadline elapsed while syncing it.
    pub fn append_after_snapshot_with_deadline(
        &self,
        record: &TranscriptRecord,
        snapshot: Option<&TranscriptReader>,
        deadline: Option<jiff::Timestamp>,
    ) -> SessionStoreResult<()> {
        self.append_positioned(record, false, |file| {
            let metadata = file.metadata()?;
            let current = match snapshot {
                Some(snapshot) => snapshot.matches_snapshot(&metadata),
                None => record.sequence == 0 && metadata.is_file() && metadata.len() == 0,
            };
            if !current {
                return Err(SessionStoreError::LockContended {
                    session: record.session_id.clone(),
                });
            }
            Ok(deadline)
        })
        .map(|_| ())
    }

    fn append_positioned(
        &self,
        record: &TranscriptRecord,
        locate: bool,
        authorize: impl FnOnce(&File) -> SessionStoreResult<Option<jiff::Timestamp>>,
    ) -> SessionStoreResult<Option<crate::title_seed::TitleSeedLocation>> {
        let path = self.transcript_path(&record.session_id)?;
        let line = record.to_jsonl_line()?;
        ensure_record_within_limit(&record.session_id, &line)?;
        let parent = transcript_parent(&path)?;
        std::fs::create_dir_all(parent).map_err(SessionStoreError::Io)?;
        // Lock-Reihenfolge: Lease vor Transcript-Lock; fällt nach dem Unlock.
        let _lease = self.writer_lease(parent, &record.session_id)?;
        let lock = lock_transcript(&path, &record.session_id)?;

        let write_result = (|| {
            reject_symlink(&path, "transcript")?;
            let mut file = open_transcript_for_append(&path)?;
            let deadline = authorize(&file)?;
            repair_open_tail(&mut file, &path)?;
            let location = if locate && record.kind == crate::RecordKind::Item {
                // Failure to certify an optional byte location is not a journal write failure.
                file.metadata().ok().and_then(|meta| {
                    crate::title_seed::TitleSeedLocation::from_line(record, meta.len(), &line)
                })
            } else {
                None
            };
            if deadline.is_some_and(|until| jiff::Timestamp::now() >= until) {
                return Err(SessionStoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "transcript append authorization expired",
                )));
            }
            file.write_all(line.as_bytes())
                .map_err(SessionStoreError::Io)?;
            file.sync_data().map_err(SessionStoreError::Io)?;
            sync_parent_directory(parent)?;
            Ok::<_, SessionStoreError>(location)
        })();
        let unlock_result = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        let location = write_result?;
        unlock_result?;
        Ok(location)
    }

    /// Read the typed creation-purpose marker without following symlinks,
    /// walking the transcript, or guessing from its name, title, or messages.
    /// Legacy and unrecognized records return `None`.
    pub fn session_purpose(
        &self,
        session_id: &SessionId,
    ) -> SessionStoreResult<Option<SessionPurpose>> {
        let path = self.transcript_path(session_id)?;
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SessionStoreError::Io(error)),
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        let file = open_without_following_symlinks(OpenMode::read_only(), &path)?;
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        Ok(opening_record(file)?
            .filter(|record| record.session_id == *session_id)
            .and_then(|record| SessionPurpose::from_opening_record(&record)))
    }

    /// Creation purpose for catalog isolation, with a narrow pre-marker Dream
    /// compatibility path. Ordinary titles and text alone never classify a row.
    ///
    /// # Errors
    /// Returns a store error if the exact regular transcript cannot be read.
    pub fn catalog_session_purpose(
        &self,
        session_id: &SessionId,
    ) -> SessionStoreResult<Option<SessionPurpose>> {
        let typed = self.session_purpose(session_id)?;
        if typed.is_some() || !legacy_dream_id(session_id.as_str()) {
            return Ok(typed);
        }
        // The original Dream user item includes context and can exceed the
        // marker limit. The larger read applies only to an exact producer ID.
        let path = self.transcript_path(session_id)?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let file = match open_without_following_symlinks(OpenMode::read_only(), &path) {
            Ok(file) if file.metadata()?.is_file() => file,
            Ok(_) => return Ok(None),
            Err(SessionStoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let record = opening_record_bounded(file, LEGACY_OPENING_LIMIT)?;
        Ok(record
            .filter(|row| legacy_dream_opening(session_id, row))
            .map(|_| SessionPurpose::Dream))
    }

    /// Read purpose and optional thread provenance from one opening record.
    /// The thread can be available in older records that cannot establish a purpose.
    /// # Errors
    /// Returns a store error for an invalid path or an unreadable or non-regular file.
    pub fn catalog_session_opening(
        &self,
        session_id: &SessionId,
        include_thread: bool,
    ) -> SessionStoreResult<CatalogSessionOpening> {
        let path = self.transcript_path(session_id)?;
        read_catalog_opening(&path, session_id, include_thread)
    }

    /// Reserve a new typed internal transcript under the same writer fences
    /// as ordinary append. It is idempotent for the exact unmodified opening
    /// marker, but never retroactively labels an existing untyped transcript.
    pub fn ensure_session_purpose(
        &self,
        session_id: &SessionId,
        thread: &ThreadRef,
        purpose: SessionPurpose,
    ) -> SessionStoreResult<()> {
        let path = self.transcript_path(session_id)?;
        let parent = transcript_parent(&path)?;
        let record = TranscriptRecord::new(
            session_id.clone(),
            thread.clone(),
            0,
            jiff::Timestamp::now(),
            RecordKind::Lifecycle,
            purpose.opening_payload(),
        );
        let line = record.to_jsonl_line()?;
        ensure_record_within_limit(session_id, &line)?;
        if line.len() as u64 > SESSION_PURPOSE_READ_BYTES {
            return Err(SessionStoreError::CorruptRecord {
                detail: "session purpose opening marker exceeds its read bound".into(),
            });
        }
        std::fs::create_dir_all(parent)?;
        let _lease = self.writer_lease(parent, session_id)?;
        let lock = lock_transcript(&path, session_id)?;
        let written = (|| -> SessionStoreResult<()> {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.is_file() => {
                    return Err(SessionStoreError::CorruptRecord {
                        detail: "session purpose requires a regular transcript".into(),
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(SessionStoreError::Io(error)),
            }
            let mut file = open_transcript_for_append(&path)?;
            if file.metadata()?.len() != 0 {
                file.rewind()?;
                if opening_record(&mut file)?.is_some_and(|opening| {
                    opening.session_id == *session_id
                        && opening.thread == *thread
                        && SessionPurpose::from_opening_record(&opening) == Some(purpose)
                }) {
                    // A prior attempt may have written the marker before its fsync failed.
                    file.sync_data()?;
                    return sync_parent_directory(parent);
                }
                return Err(SessionStoreError::CorruptRecord {
                    detail: "existing transcript has no matching purpose opening marker".into(),
                });
            }
            file.write_all(line.as_bytes())?;
            file.sync_data()?;
            sync_parent_directory(parent)
        })();
        let unlocked = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        written?;
        unlocked
    }

    /// Append a transaction-framed record group while holding one writer lock.
    /// A fork may physically read an in-progress group, but must reject it
    /// against the writer's published post-sync cursor. A begin/commit frame
    /// makes an interrupted group distinguishable after a crash.
    pub fn append_group(&self, records: &[TranscriptRecord]) -> SessionStoreResult<()> {
        let Some(first) = records.first() else {
            return Ok(());
        };
        let sid = &first.session_id;
        let path = self.transcript_path(sid)?;
        let mut lines = Vec::with_capacity(records.len());
        for record in records {
            if record.session_id != *sid {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "mixed session record group".into(),
                });
            }
            let line = record.to_jsonl_line()?;
            ensure_record_within_limit(sid, &line)?;
            lines.push(line);
        }
        let parent = transcript_parent(&path)?;
        std::fs::create_dir_all(parent).map_err(SessionStoreError::Io)?;
        let _lease = self.writer_lease(parent, sid)?;
        let lock = lock_transcript(&path, sid)?;
        let write_result = (|| -> SessionStoreResult<()> {
            reject_symlink(&path, "transcript")?;
            let mut file = open_transcript_for_append(&path)?;
            repair_open_tail(&mut file, &path)?;
            for line in lines {
                file.write_all(line.as_bytes())
                    .map_err(SessionStoreError::Io)?;
            }
            file.sync_data().map_err(SessionStoreError::Io)?;
            sync_parent_directory(parent)
        })();
        let unlock_result = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        write_result?;
        unlock_result
    }

    /// Open a bounded read horizon without any model, session or journal
    /// lock. The opened inode and fixed byte horizon exclude later appends.
    /// Consumers must validate their authoritative record head.
    pub fn snapshot_reader(
        &self,
        sid: &SessionId,
        max_bytes: u64,
    ) -> SessionStoreResult<TranscriptReader> {
        let mut reader = self.reader(sid)?;
        reader.pin_snapshot(max_bytes)?;
        Ok(reader)
    }

    /// Detect an append or replacement of the pinned snapshot at its path.
    pub fn snapshot_is_current(
        &self,
        sid: &SessionId,
        snapshot: &TranscriptReader,
    ) -> SessionStoreResult<bool> {
        let path = self.transcript_path(sid)?;
        Ok(snapshot.matches_snapshot(&std::fs::symlink_metadata(path)?))
    }

    /// Certify the caller's validated snapshot under the transcript writer
    /// lock, including after a restart without an in-memory commit cursor.
    /// A concurrent append or replacement requires a fresh read.
    pub fn confirm_snapshot_durable(
        &self,
        sid: &SessionId,
        snapshot: &TranscriptReader,
    ) -> SessionStoreResult<bool> {
        let path = self.transcript_path(sid)?;
        let _lock = lock_transcript(&path, sid)?;
        if !self.snapshot_is_current(sid, snapshot)? {
            return Ok(false);
        }
        snapshot.sync_snapshot_data()?;
        sync_parent_directory(transcript_parent(&path)?)?;
        self.snapshot_is_current(sid, snapshot)
    }

    /// Cuts off a torn final JSONL line under the exclusive transcript lock.
    ///
    /// # Description
    /// A-STORE (F-068/F-156): a crash in the middle of an append can leave a
    /// final line without `\n`. Such a line was never acknowledged (append
    /// returns only after `sync_data`), so dropping it loses no durable
    /// record. The removed bytes are first persisted no-clobber to
    /// `<id>.jsonl.corrupt-<ts>`; then the transcript is truncated to the end
    /// of its last complete line and synced. Call this before
    /// [`TranscriptStore::reader`] when hydrating a session.
    ///
    /// # Arguments
    /// - `session_id` (`&SessionId`): the session whose transcript is checked.
    ///
    /// # Returns
    /// [`TailRepair::Clean`] if nothing had to change, otherwise
    /// [`TailRepair::Repaired`] with the removed byte count and quarantine path.
    ///
    /// # Errors
    /// - [`SessionStoreError::NotFound`]: no transcript exists.
    /// - [`SessionStoreError::LeaseHeld`]: another process holds the session
    ///   lease; nothing is changed.
    /// - [`SessionStoreError::LockContended`]: another writer or repairer holds
    ///   the lock — the repair is **not** attempted without the lock.
    /// - [`SessionStoreError::UnsafeTranscriptPath`], [`SessionStoreError::Io`]
    ///   (including symlinked transcript or lock paths).
    ///
    /// # Concurrency
    /// Exclusive `fs4` try-lock, the same lock `append`/`rewrite` use; of
    /// several concurrent callers at most one repairs, the others observe
    /// `LockContended` or, afterwards, `Clean`.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use harw_session_store::TranscriptStore;
    /// # use harw_types::SessionId;
    /// # fn demo(store: &TranscriptStore) -> harw_session_store::SessionStoreResult<()> {
    /// let outcome = store.repair_tail(&SessionId::from_str("session-a"))?;
    /// # let _ = outcome;
    /// # Ok(())
    /// # }
    /// ```
    pub fn repair_tail(&self, session_id: &SessionId) -> SessionStoreResult<TailRepair> {
        let path = self.transcript_path(session_id)?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(symlink_error(&path, "transcript"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SessionStoreError::NotFound {
                    session: session_id.clone(),
                });
            }
            Err(error) => return Err(SessionStoreError::Io(error)),
        }
        let _lease = self.writer_lease(transcript_parent(&path)?, session_id)?;
        let lock = lock_transcript(&path, session_id)?;
        let repair_result = (|| -> SessionStoreResult<TailRepair> {
            reject_symlink(&path, "transcript")?;
            let mut file = match open_without_following_symlinks(OpenMode::read_write(), &path) {
                Ok(file) => file,
                Err(SessionStoreError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(SessionStoreError::NotFound {
                        session: session_id.clone(),
                    });
                }
                Err(error) => return Err(error),
            };
            repair_open_tail(&mut file, &path)
        })();
        let unlock_result = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        let outcome = repair_result?;
        unlock_result?;
        Ok(outcome)
    }

    /// Atomically rewrites a whole session transcript (compaction/retention).
    ///
    /// Each record must belong to `session_id`; the replacement only becomes
    /// visible after the synced sibling temp file is atomically persisted.
    ///
    /// # Errors
    /// - [`SessionStoreError::SessionMismatch`], [`SessionStoreError::TranscriptRecordTooLarge`]
    ///   (checked before any lock or lease).
    /// - [`SessionStoreError::LeaseHeld`]: another process holds the session
    ///   lease, so retention/compaction never lands inside a foreign turn.
    /// - [`SessionStoreError::LockContended`], [`SessionStoreError::UnsafeTranscriptPath`],
    ///   [`SessionStoreError::Io`], [`SessionStoreError::Serde`].
    pub fn rewrite(
        &self,
        session_id: &SessionId,
        records: &[TranscriptRecord],
    ) -> SessionStoreResult<()> {
        let path = self.transcript_path(session_id)?;
        let mut buf = String::new();
        for record in records {
            if record.session_id != *session_id {
                return Err(SessionStoreError::SessionMismatch {
                    expected: session_id.clone(),
                    actual: record.session_id.clone(),
                });
            }
            let line = record.to_jsonl_line()?;
            ensure_record_within_limit(session_id, &line)?;
            buf.push_str(&line);
        }
        let parent = transcript_parent(&path)?;
        std::fs::create_dir_all(parent).map_err(SessionStoreError::Io)?;
        let _lease = self.writer_lease(parent, session_id)?;
        let lock = lock_transcript(&path, session_id)?;

        let rewrite_result = (|| -> SessionStoreResult<()> {
            reject_symlink(&path, "transcript")?;
            let mut temp = temp_file_in(parent).map_err(SessionStoreError::Io)?;
            temp.as_file_mut()
                .write_all(buf.as_bytes())
                .map_err(SessionStoreError::Io)?;
            temp.as_file().sync_all().map_err(SessionStoreError::Io)?;
            temp.persist(&path)
                .map_err(|error| SessionStoreError::Io(error.error))?;
            sync_parent_directory(parent)?;
            Ok(())
        })();
        let unlock_result = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        rewrite_result?;
        unlock_result
    }

    /// Retention sweep of this store's directory for `class`
    /// (`SessionTranscripts` or `SessionCorruptBackups`); see
    /// [`crate::retention`]. Opt-in: nothing is deleted unless the class
    /// config says `enabled = true` and `mode` is `Apply`.
    /// Isolated parts are not included; sweep each through its own
    /// [`crate::session_route::part_sessions_root`].
    ///
    /// # Errors
    /// See [`crate::retention::retention_sweep`].
    pub fn retention_sweep(
        &self,
        class: crate::retention::StoreClass,
        cfg: &harw_retention::ClassConfig,
        mode: harw_retention::SweepMode,
        deadline: Option<std::time::Instant>,
    ) -> Result<crate::retention::StoreSweepReport, harw_retention::RetentionError> {
        crate::retention::retention_sweep(&self.root, class, cfg, mode, deadline)
    }

    /// Opens a session transcript for sequential replay.
    pub fn reader(&self, session_id: &SessionId) -> SessionStoreResult<TranscriptReader> {
        let path = self.transcript_path(session_id)?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(symlink_error(&path, "transcript"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SessionStoreError::NotFound {
                    session: session_id.clone(),
                });
            }
            Err(error) => return Err(SessionStoreError::Io(error)),
        }
        TranscriptReader::open(&path)
    }
}

fn opening_record(source: impl Read) -> SessionStoreResult<Option<TranscriptRecord>> {
    opening_record_bounded(source, SESSION_PURPOSE_READ_BYTES)
}

fn opening_record_bounded(
    source: impl Read,
    max_bytes: u64,
) -> SessionStoreResult<Option<TranscriptRecord>> {
    let line = read_opening_line(source, max_bytes)?;
    Ok(decode_complete_opening(&line))
}

fn read_opening_line(source: impl Read, max_bytes: u64) -> SessionStoreResult<Vec<u8>> {
    let mut reader = BufReader::new(source.take(max_bytes));
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    Ok(line)
}

fn decode_complete_opening(line: &[u8]) -> Option<TranscriptRecord> {
    if line.last() != Some(&b'\n') {
        return None;
    }
    let text = std::str::from_utf8(line).ok()?;
    TranscriptRecord::from_jsonl_line(text).ok()
}

fn read_catalog_opening(
    path: &Path,
    session_id: &SessionId,
    include_thread: bool,
) -> SessionStoreResult<CatalogSessionOpening> {
    #[cfg(not(unix))]
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::Error::other("catalog opening requires a regular transcript").into());
    }
    let file = open_without_following_symlinks(OpenMode::read_only(), path)?;
    check_session_file(&file.metadata()?)?;
    let legacy = legacy_dream_id(session_id.as_str());
    let purpose_limit = if legacy {
        LEGACY_OPENING_LIMIT
    } else {
        SESSION_PURPOSE_READ_BYTES
    };
    let limit = if include_thread {
        CATALOG_THREAD_READ_BYTES
    } else {
        purpose_limit
    };
    let line = read_opening_line(file, limit)?;
    let bytes = line.len() as u64;
    let record = if bytes <= purpose_limit {
        decode_complete_opening(&line)
    } else {
        None
    };
    let purpose = record.as_ref().and_then(|record| {
        if record.session_id != *session_id {
            return None;
        }
        let typed = if bytes <= SESSION_PURPOSE_READ_BYTES {
            SessionPurpose::from_opening_record(record)
        } else {
            None
        };
        typed.or_else(|| {
            (legacy && legacy_dream_opening(session_id, record)).then_some(SessionPurpose::Dream)
        })
    });
    let thread = if include_thread {
        record
            .map(|record| record.thread.0)
            .or_else(|| decode_catalog_thread(&line))
    } else {
        None
    };
    Ok(CatalogSessionOpening { purpose, thread })
}

fn decode_catalog_thread(line: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct First {
        thread: String,
    }
    let text = std::str::from_utf8(line).ok()?;
    let first = serde_json::from_str::<First>(text.trim_end()).ok()?;
    Some(first.thread)
}

// Exact historical allocation grammar of harw-ops::dream_run:
// dream-<UTC YYYYMMDDTHHMMSS>[-2..99|-v4 UUID][-repair].
fn legacy_dream_id(id: &str) -> bool {
    let id = id.strip_suffix("-repair").unwrap_or(id);
    let Some(body) = id.strip_prefix("dream-") else {
        return false;
    };
    let Some((stamp, suffix)) = body.split_at_checked(15) else {
        return false;
    };
    if !stamp.is_ascii()
        || stamp.as_bytes()[8] != b'T'
        || !stamp
            .bytes()
            .enumerate()
            .all(|(i, ch)| i == 8 || ch.is_ascii_digit())
    {
        return false;
    }
    if suffix.is_empty() {
        return true;
    }
    let Some(suffix) = suffix.strip_prefix('-') else {
        return false;
    };
    if suffix.len() <= 2 {
        return !suffix.starts_with('0')
            && suffix.bytes().all(|byte| byte.is_ascii_digit())
            && suffix
                .parse::<u8>()
                .is_ok_and(|value| (2..=99).contains(&value));
    }
    // WorkId::new() historically produces a lowercase v4 UUID.
    suffix.len() == 36
        && suffix.as_bytes()[14] == b'4'
        && matches!(suffix.as_bytes()[19], b'8' | b'9' | b'a' | b'b')
        && suffix.bytes().enumerate().all(|(i, ch)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                ch == b'-'
            } else {
                ch.is_ascii_digit() || matches!(ch, b'a'..=b'f')
            }
        })
}

fn legacy_dream_opening(sid: &SessionId, row: &TranscriptRecord) -> bool {
    let id = sid.as_str();
    if row.session_id != *sid
        || row.sequence != 0
        || row.kind != RecordKind::Item
        || row.thread.as_str().strip_prefix("gateway-dream:") != Some(id)
        || row.payload.get("type").and_then(serde_json::Value::as_str) != Some("user_message")
    {
        return false;
    }
    let Some(content) = row
        .payload
        .get("content")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    let [part] = content.as_slice() else {
        return false;
    };
    if part.get("type").and_then(serde_json::Value::as_str) != Some("text") {
        return false;
    }
    let Some(text) = part.get("text").and_then(serde_json::Value::as_str) else {
        return false;
    };
    // Stable, producer-written signatures, not user-entered title words.
    if id.ends_with("-repair") {
        text.starts_with("Deine letzte Antwort war nach dem Traum-Vertrag ungültig:\n")
            && text.contains("\n\nLetzte Antwort (gekürzt):\n")
            && text.contains(concat!("\n", r#"Schema: {"summary":"#))
    } else {
        text.strip_prefix("Du träumst (")
            .and_then(|rest| rest.split_once("). Konsolidiere still, was zuletzt wichtig war, "))
            .is_some_and(|(trigger, _)| !trigger.is_empty() && !trigger.contains('\n'))
            && text.contains("\n--- letzter dauerhafter Gesprächskontext ---\n")
            && text.ends_with("--- Ende Wissensstand ---")
    }
}

pub(crate) fn safe_session_component(session_id: &SessionId) -> SessionStoreResult<&str> {
    let value = session_id.as_str();
    let is_safe_current_id = !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    let is_legacy_tui_id = value
        .strip_prefix(LEGACY_TUI_ID_PREFIX)
        .is_some_and(|suffix| {
            suffix.len() == LEGACY_TUI_ID_HEX_LEN
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        });

    if !is_safe_current_id && !is_legacy_tui_id {
        return Err(SessionStoreError::UnsafeTranscriptPath(value.to_owned()));
    }
    Ok(value)
}

fn transcript_parent(path: &Path) -> SessionStoreResult<&Path> {
    path.parent().ok_or_else(|| {
        SessionStoreError::Io(std::io::Error::other("transcript path has no parent"))
    })
}

pub(crate) fn lock_transcript(path: &Path, session_id: &SessionId) -> SessionStoreResult<File> {
    let lock_path = path.with_extension(format!("{TRANSCRIPT_EXT}.lock"));
    reject_symlink(&lock_path, "transcript lock")?;
    let lock = open_lock_file(&lock_path)?;
    FileExt::try_lock(&lock).map_err(|error| match error {
        fs4::TryLockError::WouldBlock => SessionStoreError::LockContended {
            session: session_id.clone(),
        },
        fs4::TryLockError::Error(error) => SessionStoreError::Io(error),
    })?;
    Ok(lock)
}

/// Öffnet das Transcript lesend + anhängend: Lesen braucht die Tail-Prüfung,
/// `O_APPEND` garantiert, dass jeder Schreibvorgang am (ggf. gekürzten) Ende landet.
fn open_transcript_for_append(path: &Path) -> SessionStoreResult<File> {
    open_without_following_symlinks(
        OpenMode {
            read: true,
            ..OpenMode::append_create(DEFAULT_CREATE_MODE)
        },
        path,
    )
}

// Lehnt eine JSONL-Zeile ab, die das Leselimit des Readers überschreiten würde.
fn ensure_record_within_limit(session_id: &SessionId, line: &str) -> SessionStoreResult<()> {
    if line.len() > MAX_RECORD_BYTES {
        return Err(SessionStoreError::TranscriptRecordTooLarge {
            session: session_id.clone(),
            size: line.len(),
            limit: MAX_RECORD_BYTES,
        });
    }
    Ok(())
}

// Kern der Tail-Reparatur. Vorbedingung: der Aufrufer hält den exklusiven
// Transcript-Lock und `file` ist lesbar und schreibbar.
fn repair_open_tail(file: &mut File, path: &Path) -> SessionStoreResult<TailRepair> {
    let len = file.metadata().map_err(SessionStoreError::Io)?.len();
    if len == 0 {
        return Ok(TailRepair::Clean);
    }
    let mut last = [0_u8; 1];
    file.seek(SeekFrom::Start(len - 1))
        .map_err(SessionStoreError::Io)?;
    file.read_exact(&mut last).map_err(SessionStoreError::Io)?;
    if last[0] == b'\n' {
        return Ok(TailRepair::Clean);
    }

    let keep = last_line_end(file, len)?;
    let removed_len = len - keep;
    let capacity = usize::try_from(removed_len).map_err(|_| {
        SessionStoreError::Io(std::io::Error::other(
            "torn transcript tail exceeds the addressable size",
        ))
    })?;
    let mut removed = Vec::with_capacity(capacity);
    file.seek(SeekFrom::Start(keep))
        .map_err(SessionStoreError::Io)?;
    Read::by_ref(file)
        .take(removed_len)
        .read_to_end(&mut removed)
        .map_err(SessionStoreError::Io)?;

    // Erst sichern, dann kürzen: ein Absturz dazwischen verliert nichts.
    let quarantine = quarantine_bytes(path, &removed)?;
    file.set_len(keep).map_err(SessionStoreError::Io)?;
    file.sync_all().map_err(SessionStoreError::Io)?;
    tracing::warn!(
        path = %shown_path(path),
        removed_bytes = removed_len,
        quarantine = %shown_path(&quarantine),
        "torn transcript tail repaired under exclusive lock"
    );
    Ok(TailRepair::Repaired {
        removed_bytes: removed_len,
        quarantine,
    })
}

// Liefert den Offset direkt hinter dem letzten `\n` (0, wenn keines existiert).
fn last_line_end(file: &mut File, len: u64) -> SessionStoreResult<u64> {
    let mut buffer = Vec::new();
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(TAIL_SCAN_CHUNK);
        let size = usize::try_from(end - start).map_err(|_| {
            SessionStoreError::Io(std::io::Error::other("tail scan chunk exceeds usize"))
        })?;
        buffer.resize(size, 0);
        file.seek(SeekFrom::Start(start))
            .map_err(SessionStoreError::Io)?;
        file.read_exact(&mut buffer)
            .map_err(SessionStoreError::Io)?;
        if let Some(index) = buffer.iter().rposition(|byte| *byte == b'\n') {
            let index = u64::try_from(index).map_err(|_| {
                SessionStoreError::Io(std::io::Error::other("tail scan index exceeds u64"))
            })?;
            return Ok(start + index + 1);
        }
        end = start;
    }
    Ok(0)
}

/// Schreibt `bytes` atomar nach `path` und schlägt fehl, wenn `path` existiert.
///
/// # Description
/// A-STORE (F-179): Inhalt geht in eine Geschwister-`tempfile`, wird mit
/// `sync_all` gesichert und per `NamedTempFile::persist_noclobber`
/// (`renameat2(RENAME_NOREPLACE)`, sonst `link`+`unlink`) eingehängt; danach
/// wird das Elternverzeichnis gesynct. Ein Leser sieht nie eine leere oder
/// halbe Zieldatei, und ein vorhandenes Ziel (auch ein Symlink) wird nie
/// überschrieben.
///
/// # Arguments
/// - `path` (`&Path`): Zieldatei; ihr Elternverzeichnis muss existieren.
/// - `bytes` (`&[u8]`): vollständiger Dateiinhalt.
///
/// # Returns
/// `Ok(())`, sobald Datei und Verzeichniseintrag durabel sind.
///
/// # Errors
/// - [`SessionStoreError::PersistTargetExists`]: am Ziel liegt bereits ein
///   Eintrag (die temporäre Datei wird verworfen).
/// - [`SessionStoreError::Io`]: Anlegen, Schreiben, Sync oder Persist schlug fehl.
///
/// # Concurrency
/// Von beliebig vielen Threads/Prozessen aufrufbar; von mehreren Aufrufern
/// für dasselbe Ziel gewinnt genau einer.
///
/// # Examples
/// ```rust,no_run
/// use harw_session_store::store::persist_noclobber;
/// # fn demo() -> harw_session_store::SessionStoreResult<()> {
/// persist_noclobber(std::path::Path::new("/tmp/record.json"), b"{}")?;
/// # Ok(())
/// # }
/// ```
pub fn persist_noclobber(path: &Path, bytes: &[u8]) -> SessionStoreResult<()> {
    let parent = path.parent().ok_or_else(|| {
        SessionStoreError::Io(std::io::Error::other("store file path has no parent"))
    })?;
    let mut temp = temp_file_in(parent).map_err(SessionStoreError::Io)?;
    temp.as_file_mut()
        .write_all(bytes)
        .map_err(SessionStoreError::Io)?;
    temp.as_file().sync_all().map_err(SessionStoreError::Io)?;
    temp.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            SessionStoreError::PersistTargetExists {
                path: shown_path(path).to_string(),
            }
        } else {
            SessionStoreError::Io(error.error)
        }
    })?;
    sync_parent_directory(parent)
}

// Sichert entfernte Bytes unter `<name>.corrupt-<ts>[-<n>]` neben `path`.
fn quarantine_bytes(path: &Path, bytes: &[u8]) -> SessionStoreResult<PathBuf> {
    let (parent, file_name) = quarantine_parts(path)?;
    let stamp = jiff::Timestamp::now().as_nanosecond();
    let mut last_candidate = PathBuf::new();
    for attempt in 0..QUARANTINE_ATTEMPTS {
        let candidate = parent.join(quarantine_name(file_name, stamp, attempt));
        match persist_noclobber(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(SessionStoreError::PersistTargetExists { .. }) => last_candidate = candidate,
            Err(error) => return Err(error),
        }
    }
    Err(SessionStoreError::PersistTargetExists {
        path: shown_path(&last_candidate).to_string(),
    })
}

/// Verschiebt eine defekte reguläre Datei nach `<name>.corrupt-<ts>[-<n>]`.
///
/// Crate-intern (A-STORE, F-179/G-020): statt einen ganzen Store-Scan
/// abzubrechen, wird die Datei beiseitegelegt. Der neue Name entsteht per
/// `hard_link` (schlägt fehl, wenn er existiert — nie ein Überschreiben),
/// danach wird der alte Name entfernt und das Verzeichnis gesynct. Kein
/// Symlink wird verschoben oder verfolgt. `Ok(None)`: am Pfad liegt (nicht
/// mehr) eine reguläre Datei. Der Aufrufer muss sicherstellen, dass kein
/// Schreiber die Datei zwischenzeitlich atomar ersetzt (Record-Lock bzw.
/// No-Clobber-Schreibdisziplin).
pub(crate) fn quarantine_file(path: &Path) -> SessionStoreResult<Option<PathBuf>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SessionStoreError::Io(error)),
    }
    let (parent, file_name) = quarantine_parts(path)?;
    let stamp = jiff::Timestamp::now().as_nanosecond();
    let mut last_candidate = PathBuf::new();
    for attempt in 0..QUARANTINE_ATTEMPTS {
        let candidate = parent.join(quarantine_name(file_name, stamp, attempt));
        match std::fs::hard_link(path, &candidate) {
            Ok(()) => {
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(SessionStoreError::Io(error)),
                }
                sync_parent_directory(parent)?;
                return Ok(Some(candidate));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_candidate = candidate;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SessionStoreError::Io(error)),
        }
    }
    Err(SessionStoreError::PersistTargetExists {
        path: shown_path(&last_candidate).to_string(),
    })
}

fn quarantine_parts(path: &Path) -> SessionStoreResult<(&Path, &str)> {
    let parent = path.parent().ok_or_else(|| {
        SessionStoreError::Io(std::io::Error::other("quarantine path has no parent"))
    })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "quarantine path has no UTF-8 file name",
            ))
        })?;
    Ok((parent, file_name))
}

fn quarantine_name(file_name: &str, stamp: i128, attempt: u32) -> String {
    if attempt == 0 {
        format!("{file_name}.{QUARANTINE_MARKER}-{stamp}")
    } else {
        format!("{file_name}.{QUARANTINE_MARKER}-{stamp}-{attempt}")
    }
}

fn open_lock_file(path: &Path) -> SessionStoreResult<File> {
    open_without_following_symlinks(
        OpenMode {
            read: false,
            write: true,
            create: true,
            create_new: false,
            truncate: false,
            append: false,
            mode: DEFAULT_CREATE_MODE,
        },
        path,
    )
}

/// Öffnet `path` ohne dem letzten Pfadglied als Symlink zu folgen
/// (F-006: das architekturabhängig falsche `O_NOFOLLOW` wurde durch
/// `harw_fsutil::open_nofollow` ersetzt, das die Konstante über
/// `rustix::fs::OFlags::NOFOLLOW` plattformkorrekt bezieht).
fn open_without_following_symlinks(mode: OpenMode, path: &Path) -> SessionStoreResult<File> {
    #[cfg(unix)]
    {
        harw_fsutil::open_nofollow(path, mode).map_err(SessionStoreError::Io)
    }
    #[cfg(not(unix))]
    {
        let mut options = OpenOptions::new();
        options
            .read(mode.read)
            .write(mode.write || mode.append)
            .create(mode.create)
            .create_new(mode.create_new)
            .truncate(mode.truncate)
            .append(mode.append);
        options.open(path).map_err(SessionStoreError::Io)
    }
}

fn reject_symlink(path: &Path, description: &str) -> SessionStoreResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(symlink_error(path, description)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SessionStoreError::Io(error)),
    }
}

fn symlink_error(path: &Path, description: &str) -> SessionStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "{description} must not be a symbolic link: {}",
            shown_path(path)
        ),
    ))
}

// Die eine Fassung liegt in `crate::durability`; sie stand vorher in fünf
// Dateien byte-gleich. Warum ein Eltern-fsync nötig ist, steht dort.
use crate::durability::sync_parent_directory;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordKind;
    use crate::test_support::{TestError, TestResult};
    use harw_types::ThreadRef;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn record(session: &str, sequence: u64) -> TranscriptRecord {
        TranscriptRecord::new(
            SessionId::from_str(session),
            ThreadRef::from_str("root"),
            sequence,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({ "sequence": sequence }),
        )
    }

    #[test]
    fn catalog_opening_preserves_thin_provenance_without_granting_a_purpose() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = TranscriptStore::new(dir.path());
        let missing = SessionId::from_str("missing");
        assert_eq!(store.catalog_session_purpose(&missing)?, None);
        assert!(store.catalog_session_opening(&missing, true).is_err());

        let thin = SessionId::from_str("thin");
        std::fs::write(store.transcript_path(&thin)?, br#"{"thread":"web:older"}"#)?;
        let opening = store.catalog_session_opening(&thin, true)?;
        assert_eq!(opening.thread.as_deref(), Some("web:older"));
        assert_eq!(opening.purpose, None);

        let marker = SessionId::from_str("dream-20261123T193501");
        let record = TranscriptRecord::new(
            marker.clone(),
            ThreadRef::from_str("gateway-dream:older"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Lifecycle,
            serde_json::json!({"marker": "harw_session_purpose", "version": 1, "purpose": "dream"}),
        );
        let line = record.to_jsonl_line()?;
        let path = store.transcript_path(&marker)?;
        let no_newline = line.trim_end_matches('\n');
        for invalid in [
            no_newline.to_owned(),
            format!(
                "{}{}",
                " ".repeat(SESSION_PURPOSE_READ_BYTES as usize),
                line
            ),
        ] {
            std::fs::write(&path, invalid)?;
            let opening = store.catalog_session_opening(&marker, true)?;
            assert_eq!(opening.thread.as_deref(), Some("gateway-dream:older"));
            assert_eq!(opening.purpose, None);
            assert_eq!(store.catalog_session_purpose(&marker)?, None);
        }
        std::fs::write(&path, line)?;
        let opening = store.catalog_session_opening(&marker, false)?;
        assert_eq!(opening.thread, None);
        assert_eq!(opening.purpose, Some(SessionPurpose::Dream));
        Ok(())
    }

    #[test]
    fn purpose_marker_is_idempotent_and_cannot_reclassify_a_legacy_transcript() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let store = TranscriptStore::new(tmp.path());
        let purpose = SessionPurpose::Dream;
        let thread = ThreadRef::from_str("opaque-thread");
        let fresh = SessionId::from_str("fresh-purpose");
        let legacy = SessionId::from_str("legacy-with-dream-in-the-name");

        store.ensure_session_purpose(&fresh, &thread, purpose)?;
        store.ensure_session_purpose(&fresh, &thread, purpose)?;
        assert_eq!(store.session_purpose(&fresh)?, Some(purpose));
        assert_eq!(store.reader(&fresh)?.count(), 1);

        let legacy_file = store.transcript_path(&legacy)?;
        store.append(&record(legacy.as_str(), 0))?;
        let unchanged = std::fs::read(&legacy_file)?;
        assert!(
            store
                .ensure_session_purpose(&legacy, &thread, purpose)
                .is_err()
        );
        assert_eq!(store.session_purpose(&legacy)?, None);
        assert_eq!(std::fs::read(legacy_file)?, unchanged);
        Ok(())
    }

    #[test]
    fn snapshot_does_not_block_a_live_writer_or_include_later_appends() -> SessionStoreResult<()> {
        let repo = tempfile::tempdir()?;
        let store = TranscriptStore::new(repo.path());
        let sid = SessionId::from_str("snapshot-test");
        let make_record = |sequence| {
            TranscriptRecord::new(
                sid.clone(),
                harw_types::ThreadRef::from_str("snapshot-test-thread"),
                sequence,
                jiff::Timestamp::now(),
                RecordKind::Lifecycle,
                serde_json::json!({"marker":"test"}),
            )
        };
        store.append_group(&[make_record(0)])?;
        let _lease = SessionLease::acquire(repo.path(), &sid, HolderKind::Gateway)?;
        let mut snapshot = store.snapshot_reader(&sid, 4096)?;
        store.append_group(&[make_record(1)])?;
        assert_eq!(
            snapshot.next().transpose()?.map(|row| row.sequence),
            Some(0)
        );
        assert!(snapshot.next().is_none());
        assert!(!store.snapshot_is_current(&sid, &snapshot)?);
        assert_eq!(store.reader(&sid)?.count(), 2);
        assert!(store.snapshot_is_current(&sid, &store.snapshot_reader(&sid, 4096)?)?);
        Ok(())
    }

    #[test]
    fn snapshot_certification_requires_an_unchanged_unlocked_transcript() -> SessionStoreResult<()>
    {
        let repo = tempfile::tempdir()?;
        let store = TranscriptStore::new(repo.path());
        let sid = SessionId::from_str("certification-test");
        store.append(&record(sid.as_str(), 0))?;

        let mut snapshot = store.snapshot_reader(&sid, 4096)?;
        assert_eq!(
            snapshot.next().transpose()?.map(|row| row.sequence),
            Some(0)
        );
        assert!(snapshot.next().is_none());

        let path = store.transcript_path(&sid)?;
        let writer = lock_transcript(&path, &sid)?;
        assert!(matches!(
            store.confirm_snapshot_durable(&sid, &snapshot),
            Err(SessionStoreError::LockContended { session }) if session == sid
        ));
        drop(writer);
        assert!(store.confirm_snapshot_durable(&sid, &snapshot)?);

        store.append(&record(sid.as_str(), 1))?;
        assert!(!store.confirm_snapshot_durable(&sid, &snapshot)?);
        Ok(())
    }

    #[test]
    fn conditional_append_rejects_stale_transcript_without_writing() -> SessionStoreResult<()> {
        let repo = tempfile::tempdir()?;
        let store = TranscriptStore::new(repo.path());
        let sid = SessionId::from_str("conditional-append-test");
        store.append(&record(sid.as_str(), 0))?;
        let stale = store.snapshot_reader(&sid, 4096)?;

        store.append(&record(sid.as_str(), 1))?;
        let path = store.transcript_path(&sid)?;
        let before = std::fs::read(&path)?;
        let next = record(sid.as_str(), 2);
        assert!(matches!(
            store.append_after_snapshot(&next, Some(&stale)),
            Err(SessionStoreError::LockContended { session }) if session == sid
        ));
        assert_eq!(std::fs::read(&path)?, before);

        let current = store.snapshot_reader(&sid, 4096)?;
        store.append_after_snapshot(&next, Some(&current))?;
        let sequences = store
            .reader(&sid)?
            .map(|record| record.map(|record| record.sequence))
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(sequences, [0, 1, 2]);
        Ok(())
    }

    #[test]
    fn deadline_is_checked_after_snapshot_validation_before_writing() -> SessionStoreResult<()> {
        let repo = tempfile::tempdir()?;
        let store = TranscriptStore::new(repo.path());
        let sid = SessionId::from_str("append-deadline-test");
        store.append(&record(sid.as_str(), 0))?;
        let stale = store.snapshot_reader(&sid, 4096)?;
        store.append(&record(sid.as_str(), 1))?;
        let current = store.snapshot_reader(&sid, 4096)?;
        let path = store.transcript_path(&sid)?;
        let before = std::fs::read(&path)?;
        let next = record(sid.as_str(), 2);
        let expired = Some(jiff::Timestamp::MIN);

        // A stale snapshot still fails first. Expiry is enforced inside the
        // writer fence even when a caller has already admitted the append.
        assert!(matches!(
            store.append_after_snapshot_with_deadline(&next, Some(&stale), expired),
            Err(SessionStoreError::LockContended { session }) if session == sid
        ));
        assert!(matches!(
            store.append_after_snapshot_with_deadline(&next, Some(&current), expired),
            Err(SessionStoreError::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(std::fs::read(&path)?, before);
        assert!(store.snapshot_is_current(&sid, &current)?);
        store.append_after_snapshot_with_deadline(
            &next,
            Some(&current),
            Some(jiff::Timestamp::MAX),
        )?;
        let replayed = store
            .reader(&sid)?
            .map(|record| record.map(|record| record.sequence))
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(replayed, [0, 1, 2]);
        Ok(())
    }

    #[test]
    fn append_is_durable_and_replayable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        store.append(&record("session-a", 0))?;
        store.append(&record("session-a", 1))?;

        let replayed = store
            .reader(&SessionId::from_str("session-a"))?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[1].sequence, 1);
        Ok(())
    }

    #[test]
    fn rewrite_replaces_a_session_atomically() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        store.append(&record("session-a", 0))?;
        store.rewrite(&SessionId::from_str("session-a"), &[record("session-a", 9)])?;

        let replayed = store
            .reader(&SessionId::from_str("session-a"))?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(
            replayed
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![9]
        );
        Ok(())
    }

    #[test]
    fn rewrite_rejects_cross_session_records() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let Err(error) =
            store.rewrite(&SessionId::from_str("session-a"), &[record("session-b", 0)])
        else {
            return Err(TestError::Unexpected(
                "expected a cross-session rewrite to be rejected".to_owned(),
            ));
        };
        assert!(matches!(error, SessionStoreError::SessionMismatch { .. }));
        Ok(())
    }

    #[test]
    fn rewrite_respects_the_same_lock_as_append() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("session-a");
        let path = store.transcript_path(&session)?;
        let lock = lock_transcript(&path, &session)?;

        let Err(error) = store.rewrite(&session, &[record("session-a", 0)]) else {
            return Err(TestError::Unexpected(
                "expected rewrite to observe the append lock".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            SessionStoreError::LockContended { session: contended } if contended == session
        ));
        FileExt::unlock(&lock)?;
        Ok(())
    }

    #[test]
    fn transcript_path_keeps_safe_ids_under_the_store_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());

        let path = store.transcript_path(&SessionId::from_str("session_123-ABC"))?;

        assert_eq!(path, temp.path().join("session_123-ABC.jsonl"));
        assert!(path.starts_with(temp.path()));
        Ok(())
    }

    #[test]
    fn transcript_path_accepts_exact_legacy_tui_id() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = "local-tui:0123456789abcdef";

        let path = store.transcript_path(&SessionId::from_str(session))?;

        assert_eq!(path, temp.path().join(format!("{session}.jsonl")));
        assert!(path.starts_with(temp.path()));
        Ok(())
    }

    #[test]
    fn legacy_tui_transcript_is_replayable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = "local-tui:0123456789abcdef";
        store.append(&record(session, 0))?;

        let replayed = store
            .reader(&SessionId::from_str(session))?
            .collect::<SessionStoreResult<Vec<_>>>()?;

        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].session_id.as_str(), session);
        Ok(())
    }

    #[test]
    fn transcript_path_rejects_unsafe_session_ids() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());

        for session in [
            "",
            "../escape",
            "nested/session",
            "nested\\session",
            ".",
            "a.b",
            "a\n",
            "local-tui:0123456789abcde",
            "local-tui:0123456789abcdef0",
            "local-tui:0123456789abcdeF",
            "local-tui:0123456789abcdeg",
            "other-tui:0123456789abcdef",
            "safe:id",
            "local-tui:0123456789abcdef/escape",
        ] {
            assert!(matches!(
                store.transcript_path(&SessionId::from_str(session)),
                Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == session
            ));
        }
        Ok(())
    }

    #[test]
    fn transcript_operations_fail_closed_for_unsafe_session_ids() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let unsafe_session = SessionId::from_str("../escape");

        assert!(matches!(
            store.append(&record("../escape", 0)),
            Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == "../escape"
        ));
        assert!(matches!(
            store.rewrite(&unsafe_session, &[]),
            Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == "../escape"
        ));
        assert!(matches!(
            store.reader(&unsafe_session),
            Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == "../escape"
        ));
        assert!(!temp.path().join("escape.jsonl").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn transcript_symlink_is_rejected_for_append_rewrite_and_replay() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("session-a");
        let transcript_path = store.transcript_path(&session)?;
        let target = temp.path().join("outside-transcript.jsonl");
        std::fs::write(&target, "outside transcript")?;
        symlink(&target, &transcript_path)?;

        assert_symlink_rejected(store.append(&record("session-a", 0)))?;
        assert_symlink_rejected(store.rewrite(&session, &[record("session-a", 1)]))?;
        assert_symlink_rejected(store.reader(&session))?;
        assert_eq!(std::fs::read_to_string(target)?, "outside transcript");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn transcript_lock_symlink_is_rejected_for_append_and_rewrite() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("session-a");
        let transcript_path = store.transcript_path(&session)?;
        let lock_path = transcript_path.with_extension(format!("{TRANSCRIPT_EXT}.lock"));
        let target = temp.path().join("outside-transcript.lock");
        std::fs::write(&target, "outside lock")?;
        symlink(&target, &lock_path)?;

        assert_symlink_rejected(store.append(&record("session-a", 0)))?;
        assert_symlink_rejected(store.rewrite(&session, &[record("session-a", 1)]))?;
        assert_eq!(std::fs::read_to_string(target)?, "outside lock");
        assert!(!transcript_path.exists());
        Ok(())
    }

    /// Holder-JSON eines "fremden" Prozesses (synthetisch, ohne Hostname).
    const FOREIGN_HOLDER_JSON: &str =
        r#"{"holder":"tui","pid":4242,"since":"2026-11-22T10:00:00Z"}"#;

    /// Simuliert einen fremden Prozess: eigener fd auf `<id>.lease`, Holder-JSON
    /// hinein, exklusiver fs4-Lock (flock gilt je offener Datei, nicht je Prozess).
    fn hold_foreign_lease(root: &Path, session: &SessionId) -> TestResult<File> {
        let path = crate::lease::lease_path(root, session)?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(FOREIGN_HOLDER_JSON.as_bytes())?;
        file.sync_data()?;
        FileExt::try_lock(&file).map_err(|error| {
            TestError::Unexpected(format!("foreign lease lock failed: {error:?}"))
        })?;
        Ok(file)
    }

    fn assert_lease_held<T: std::fmt::Debug>(
        result: SessionStoreResult<T>,
        expected: &SessionId,
    ) -> TestResult {
        match result {
            Err(SessionStoreError::LeaseHeld { session, holder }) => {
                assert_eq!(&session, expected);
                let holder = holder.ok_or(TestError::Missing("lease holder"))?;
                assert_eq!(holder.kind, HolderKind::Tui);
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "expected LeaseHeld, got {other:?}"
            ))),
        }
    }

    #[test]
    fn writer_kind_defaults_to_job_and_is_configurable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        assert_eq!(store.writer_kind(), HolderKind::Job);
        let store = store.with_writer_kind(HolderKind::Gateway);
        assert_eq!(store.writer_kind(), HolderKind::Gateway);
        Ok(())
    }

    #[test]
    fn foreign_append_fails_while_lease_is_held() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("sess-a1");
        store.append(&record("sess-a1", 0))?;
        let path = store.transcript_path(&session)?;
        let before = std::fs::read(&path)?;

        let foreign = hold_foreign_lease(temp.path(), &session)?;
        assert_lease_held(store.append(&record("sess-a1", 1)), &session)?;
        assert_eq!(std::fs::read(&path)?, before);

        FileExt::unlock(&foreign)?;
        drop(foreign);
        store.append(&record("sess-a1", 1))?;
        let replayed = store
            .reader(&session)?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(replayed.len(), 2);
        Ok(())
    }

    #[test]
    fn append_under_own_lease_succeeds() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("sess-a2");
        let lease = SessionLease::acquire(temp.path(), &session, HolderKind::Tui)?;

        store.append(&record("sess-a2", 0))?;
        store.append(&record("sess-a2", 1))?;

        assert!(SessionLease::held_here(temp.path(), &session).is_some());
        let holder = crate::lease::peek_holder(temp.path(), &session)?
            .ok_or(TestError::Missing("own lease holder after append"))?;
        assert_eq!(holder.kind, HolderKind::Tui);
        let replayed = store
            .reader(&session)?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(replayed.len(), 2);

        drop(lease);
        assert!(SessionLease::held_here(temp.path(), &session).is_none());
        assert_eq!(crate::lease::peek_holder(temp.path(), &session)?, None);
        Ok(())
    }

    #[test]
    fn short_take_append_releases_lease_after_write() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path()).with_writer_kind(HolderKind::Gateway);
        let session = SessionId::from_str("sess-a3");

        store.append(&record("sess-a3", 0))?;

        assert!(SessionLease::held_here(temp.path(), &session).is_none());
        assert_eq!(crate::lease::peek_holder(temp.path(), &session)?, None);
        // Ein fremder Halter bekommt die Lease sofort.
        let foreign = hold_foreign_lease(temp.path(), &session)?;
        FileExt::unlock(&foreign)?;
        Ok(())
    }

    #[test]
    fn rewrite_respects_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("sess-a4");
        store.append(&record("sess-a4", 0))?;
        let path = store.transcript_path(&session)?;
        let before = std::fs::read(&path)?;

        let foreign = hold_foreign_lease(temp.path(), &session)?;
        assert_lease_held(store.rewrite(&session, &[record("sess-a4", 9)]), &session)?;
        assert_eq!(std::fs::read(&path)?, before);
        FileExt::unlock(&foreign)?;
        drop(foreign);

        store.rewrite(&session, &[record("sess-a4", 9)])?;
        let replayed = store
            .reader(&session)?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(
            replayed
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![9]
        );
        Ok(())
    }

    #[test]
    fn repair_tail_respects_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("sess-a5");
        store.append(&record("sess-a5", 0))?;
        let path = store.transcript_path(&session)?;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"{\"torn\":")?;
        drop(file);
        let before = std::fs::read(&path)?;

        let foreign = hold_foreign_lease(temp.path(), &session)?;
        assert_lease_held(store.repair_tail(&session), &session)?;
        assert_eq!(std::fs::read(&path)?, before);
        FileExt::unlock(&foreign)?;
        drop(foreign);

        assert!(matches!(
            store.repair_tail(&session)?,
            TailRepair::Repaired { .. }
        ));
        Ok(())
    }

    #[test]
    fn reader_does_not_need_the_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("sess-a6");
        store.append(&record("sess-a6", 0))?;

        let foreign = hold_foreign_lease(temp.path(), &session)?;
        let replayed = store
            .reader(&session)?
            .collect::<SessionStoreResult<Vec<_>>>()?;
        assert_eq!(replayed.len(), 1);
        FileExt::unlock(&foreign)?;
        Ok(())
    }

    #[cfg(unix)]
    fn assert_symlink_rejected<T>(result: SessionStoreResult<T>) -> TestResult {
        match result {
            Err(SessionStoreError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                Ok(())
            }
            Err(error) => Err(TestError::Unexpected(format!(
                "expected a symlink rejection, got {error:?}"
            ))),
            Ok(_) => Err(TestError::Unexpected(
                "expected a symlink rejection".to_owned(),
            )),
        }
    }
}
