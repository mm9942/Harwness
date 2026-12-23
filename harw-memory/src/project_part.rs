//! Projektanteile und die Herkunft von Gedächtniseinträgen (Plan 24, K3/K9).
//!
//! # Verantwortungsbereich
//! - [`ProjectId`], [`PartId`]: geprüfte Kennungen. Dieses Crate vergibt keine.
//! - [`OriginLabel`], [`Origin`]: Herkunft als reservierter Eintrag in
//!   `Fact::sources`.
//! - [`TierOrigins`]: Herkunft der Tier-Zeilen in einer Beidatei.
//! - [`ProjectPartStore`]: der Datensatz `part.v1` eines Anteils mit Zustand,
//!   Revision, gebundenen und lesenden Sitzungen, den Leserbereichen je lesendem
//!   Projekt und dem absturzsicheren Löschen.
//!
//! Freigaben, Richtlinien und Sitzungsrouten gehören nicht hierher.
//!
//! # Layout
//! ```text
//! <root>/<PartId>/
//!   part.v1                        ← Datensatz (JSON, 0600)
//!   part.lock                      ← Schreibsperre
//!   readers/<lesende ProjectId>/   ← Leserbereich
//! ```
//!
//! # Nebenläufigkeit
//! Jede Änderung läuft unter `part.lock` und liest den Datensatz vorher neu.
//! Reine Lesezugriffe sind sperrfrei und sehen den zuletzt geschriebenen
//! Stand.
//!
//! # Fehler
//! [`ProjectPartError`]. Meldungen enthalten weder Kennungen noch Pfade.

mod ids;
mod lock;
mod origin;

#[cfg(test)]
mod tests;

pub use ids::{PartId, ProjectId};
pub use origin::{Origin, OriginLabel, TierOrigins, is_origin_label};
pub(crate) use origin::{
    is_reserved_source, labelled_sources, read_tier_origins, record_tier_origin,
};

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    read_dir_names, unlink_at, write_atomic_at_with_outcome,
};
use serde::{Deserialize, Serialize};

/// Dateiname des Datensatzes.
const RECORD_FILE: &str = "part.v1";
/// Dateiname der Sperre.
const LOCK_FILE: &str = "part.lock";
/// Verzeichnis der Leserbereiche.
const READERS_DIR: &str = "readers";
/// Einzige bekannte Version des Datensatzes.
const RECORD_VERSION: u32 = 1;
/// Höchstgröße des Datensatzes in Bytes.
const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;
/// Höchstgröße, bis zu der neue Sitzungen verzeichnet werden. Der Abstand zu
/// [`MAX_RECORD_BYTES`] deckt längere Zustandsnamen und Revisionen ab, damit
/// auch ein voller Anteil gelöscht werden kann.
const MAX_SESSION_RECORD_BYTES: usize = MAX_RECORD_BYTES - 64;
/// Höchstlänge einer Sitzungskennung in Bytes.
const MAX_SESSION_BYTES: usize = 128;
/// Rechte neuer Verzeichnisse.
const DIR_MODE: u32 = 0o700;
/// Leseversuche, falls der Datensatz gerade erst entsteht.
const READ_ATTEMPTS: usize = 3;

/// Fehler des Anteilspeichers. Meldungen nennen nie Kennungen oder Pfade.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProjectPartError {
    /// Eine Kennung hat eine unzulässige Form.
    InvalidId {
        /// Art der Kennung (`"project"`, `"part"`, `"session"`).
        kind: &'static str,
    },
    /// Der Anteil existiert nicht.
    NotFound,
    /// Der Datensatz ist beschädigt oder passt nicht zu seinem Ort.
    Damaged {
        /// Verletzte Regel.
        reason: &'static str,
    },
    /// Der Anteil ist für diesen Vorgang im falschen Zustand.
    NotActive {
        /// Vorgefundener Zustand.
        state: PartState,
    },
    /// Das angegebene Projekt passt nicht zum Anteil.
    ProjectMismatch,
    /// Eine Sitzung wäre zugleich gebunden und lesend.
    SessionConflict,
    /// Für das lesende Projekt ist keine Sitzung verzeichnet.
    NotAReader,
    /// Eine Obergrenze würde überschritten; es wurde nichts geschrieben.
    LimitExceeded {
        /// Welche Grenze.
        limit: &'static str,
        /// Höchstwert.
        max: usize,
    },
    /// Die Sperre blieb belegt.
    Busy,
    /// Dateisystemfehler.
    Io {
        /// Versuchter Schritt.
        action: &'static str,
        /// Ursache.
        source: io::Error,
    },
}

impl fmt::Display for ProjectPartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { kind } => write!(f, "{kind} id has an invalid form"),
            Self::NotFound => f.write_str("project part does not exist"),
            Self::Damaged { reason } => write!(f, "project part is damaged: {reason}"),
            Self::NotActive { state } => {
                write!(f, "project part is not active: {}", state.as_str())
            }
            Self::ProjectMismatch => f.write_str("project does not match the project part"),
            Self::SessionConflict => {
                f.write_str("session cannot be both bound to and a reader of a project part")
            }
            Self::NotAReader => f.write_str("project has no recorded reader of the project part"),
            Self::LimitExceeded { limit, max } => {
                write!(f, "project part limit {limit} exceeded: maximum is {max}")
            }
            Self::Busy => f.write_str("project part is locked by another process"),
            Self::Io { action, source } => {
                write!(f, "project part I/O error ({action}): {source}")
            }
        }
    }
}

impl std::error::Error for ProjectPartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidId { .. }
            | Self::NotFound
            | Self::Damaged { .. }
            | Self::NotActive { .. }
            | Self::ProjectMismatch
            | Self::SessionConflict
            | Self::NotAReader
            | Self::LimitExceeded { .. }
            | Self::Busy => None,
        }
    }
}

/// Adapter für `map_err`: benennt den gescheiterten Schritt.
fn io_error(action: &'static str) -> impl FnOnce(io::Error) -> ProjectPartError {
    move |source| ProjectPartError::Io { action, source }
}

/// Lebenszyklus eines Anteils.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    /// In Benutzung.
    Active,
    /// Löschen ist beschlossen, Inhalte können noch vorhanden sein.
    Deleting,
    /// Inhalte sind entfernt; Datensatz und Sitzungslisten bleiben.
    Deleted,
}

impl PartState {
    /// Name des Zustands wie im Datensatz.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Deleting => "deleting",
            Self::Deleted => "deleted",
        }
    }
}

/// Eine Sitzung eines anderen Projekts, die aus dem Anteil gelesen hat.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReaderSession {
    session: String,
    project: ProjectId,
}

impl ReaderSession {
    /// Kennung der Sitzung.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// Lesendes Projekt.
    #[must_use]
    pub const fn project(&self) -> &ProjectId {
        &self.project
    }
}

/// Der Datensatz `part.v1`. Seine Sitzungslisten sind maßgeblich.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartRecord {
    version: u32,
    part: PartId,
    project: ProjectId,
    state: PartState,
    revision: u64,
    bound_sessions: BTreeSet<String>,
    readers: BTreeSet<ReaderSession>,
}

impl PartRecord {
    /// Version des Plattenformats.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Kennung des Anteils.
    #[must_use]
    pub const fn part(&self) -> &PartId {
        &self.part
    }

    /// Eigenes Projekt des Anteils.
    #[must_use]
    pub const fn project(&self) -> &ProjectId {
        &self.project
    }

    /// Zustand.
    #[must_use]
    pub const fn state(&self) -> PartState {
        self.state
    }

    /// Revision; steigt mit jeder Änderung um eins.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Dauerhaft gebundene Sitzungen.
    #[must_use]
    pub const fn bound_sessions(&self) -> &BTreeSet<String> {
        &self.bound_sessions
    }

    /// Sitzungen anderer Projekte, die gelesen haben.
    #[must_use]
    pub const fn readers(&self) -> &BTreeSet<ReaderSession> {
        &self.readers
    }

    fn is_reader(&self, session: &str) -> bool {
        self.readers.iter().any(|reader| reader.session == session)
    }

    fn require_active(&self) -> Result<(), ProjectPartError> {
        match self.state {
            PartState::Active => Ok(()),
            state => Err(ProjectPartError::NotActive { state }),
        }
    }

    fn require_project(&self, project: &ProjectId) -> Result<(), ProjectPartError> {
        if self.project == *project {
            Ok(())
        } else {
            Err(ProjectPartError::ProjectMismatch)
        }
    }

    /// Prüft die Regeln, die jeder gelesene Datensatz erfüllen muss.
    fn validate(&self, part: &PartId) -> Result<(), ProjectPartError> {
        let reason = if self.version != RECORD_VERSION {
            "unsupported record version"
        } else if self.part != *part {
            "record belongs to another part"
        } else if self.revision == 0 {
            "invalid revision"
        } else if !self
            .bound_sessions
            .iter()
            .map(String::as_str)
            .chain(self.readers.iter().map(ReaderSession::session))
            .all(is_session_id)
        {
            "invalid session id"
        } else if self
            .readers
            .iter()
            .any(|reader| self.bound_sessions.contains(&reader.session))
        {
            "session is both bound and reader"
        } else if self
            .readers
            .iter()
            .any(|reader| reader.project == self.project)
        {
            "own project is recorded as reader"
        } else {
            return Ok(());
        };
        Err(ProjectPartError::Damaged { reason })
    }
}

/// `true` für 1 bis 128 Bytes aus `[A-Za-z0-9_:-]`.
fn is_session_id(session: &str) -> bool {
    (1..=MAX_SESSION_BYTES).contains(&session.len())
        && session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':' | b'-'))
}

fn require_session_id(session: &str) -> Result<(), ProjectPartError> {
    if is_session_id(session) {
        Ok(())
    } else {
        Err(ProjectPartError::InvalidId { kind: "session" })
    }
}

/// Dateibasierter Speicher aller Anteile unter `<…>/project-parts`.
#[derive(Clone, Debug)]
pub struct ProjectPartStore {
    root: PathBuf,
}

impl ProjectPartStore {
    /// Speicher an `root`; greift noch nicht auf das Dateisystem zu.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Verzeichnis eines Anteils, ohne zu prüfen, ob er existiert.
    #[must_use]
    pub fn part_dir(&self, part: &PartId) -> PathBuf {
        self.root.join(part.as_str())
    }

    /// Liest den Datensatz eines Anteils.
    ///
    /// # Returns
    /// `None`, wenn der Anteil fehlt oder sein Anlegen abgebrochen wurde.
    ///
    /// # Errors
    /// [`ProjectPartError::Damaged`], wenn Inhalte ohne Datensatz vorliegen oder
    /// der Datensatz ungültig ist; [`ProjectPartError::Io`] bei Lesefehlern.
    pub fn load(&self, part: &PartId) -> Result<Option<PartRecord>, ProjectPartError> {
        match self.open_part(part)? {
            Some(dir) => read_record(&dir, part),
            None => Ok(None),
        }
    }

    /// Alle Anteile, auch gelöschte, sortiert nach [`PartId`].
    ///
    /// # Errors
    /// Ein einziger beschädigter Anteil lässt den ganzen Aufruf scheitern:
    /// eine unvollständige Liste dürfte nicht benutzt werden.
    pub fn list(&self) -> Result<Vec<PartRecord>, ProjectPartError> {
        let Some(root) = self.open_root()? else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        for name in read_dir_names(root.as_fd()).map_err(io_error("list parts"))? {
            let Some(part) = name.to_str().and_then(|name| PartId::parse(name).ok()) else {
                continue;
            };
            if let Some(dir) = open_part_at(&root, &part)?
                && let Some(record) = read_record(&dir, &part)?
            {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Legt einen Anteil an oder nimmt einen gelöschten wieder in Betrieb.
    ///
    /// # Beschreibung
    /// Ein aktiver Anteil desselben Projekts bleibt unverändert. Ein gelöschter
    /// wird wieder aktiv und behält beide Sitzungslisten. Das Verzeichnis über
    /// der Speicherwurzel muss bestehen.
    ///
    /// # Errors
    /// [`ProjectPartError::ProjectMismatch`] bei fremdem Projekt,
    /// [`ProjectPartError::NotActive`] während des Löschens, sonst wie
    /// [`Self::load`].
    pub fn create(
        &self,
        part: &PartId,
        project: &ProjectId,
    ) -> Result<PartRecord, ProjectPartError> {
        let root = self.ensure_root()?;
        ensure_dir(&root, part.as_str())?;
        let locked = self.lock_part(part)?;
        let Some(mut record) = read_record(&locked.dir, part)? else {
            let record = PartRecord {
                version: RECORD_VERSION,
                part: part.clone(),
                project: project.clone(),
                state: PartState::Active,
                revision: 1,
                bound_sessions: BTreeSet::new(),
                readers: BTreeSet::new(),
            };
            locked.write(&record, MAX_RECORD_BYTES)?;
            return Ok(record);
        };
        record.require_project(project)?;
        match record.state {
            PartState::Active => sync_dir(&locked.dir)?,
            PartState::Deleting => {
                return Err(ProjectPartError::NotActive {
                    state: record.state,
                });
            }
            PartState::Deleted => {
                record.state = PartState::Active;
                locked.commit(&mut record, MAX_RECORD_BYTES)?;
            }
        }
        Ok(record)
    }

    /// Bindet eine Sitzung dauerhaft an den Anteil.
    ///
    /// # Errors
    /// [`ProjectPartError::SessionConflict`], wenn die Sitzung schon als Leser
    /// verzeichnet ist; [`ProjectPartError::LimitExceeded`], wenn der Datensatz
    /// voll ist; [`ProjectPartError::InvalidId`],
    /// [`ProjectPartError::NotFound`], [`ProjectPartError::NotActive`].
    pub fn bind_session(
        &self,
        part: &PartId,
        session: &str,
    ) -> Result<PartRecord, ProjectPartError> {
        require_session_id(session)?;
        self.mutate(part, MAX_SESSION_RECORD_BYTES, |record| {
            record.require_active()?;
            if record.is_reader(session) {
                return Err(ProjectPartError::SessionConflict);
            }
            Ok(record.bound_sessions.insert(session.to_owned()))
        })
    }

    /// Verzeichnet eine lesende Sitzung, bevor ihr Inhalte geliefert werden.
    ///
    /// Der Eintrag ist dauerhaft, sobald der Aufruf erfolgreich zurückkehrt.
    ///
    /// # Errors
    /// [`ProjectPartError::SessionConflict`], wenn die Sitzung gebunden ist;
    /// [`ProjectPartError::ProjectMismatch`], wenn `reading` das eigene Projekt
    /// ist; [`ProjectPartError::LimitExceeded`], wenn der Datensatz voll ist;
    /// [`ProjectPartError::InvalidId`], [`ProjectPartError::NotFound`],
    /// [`ProjectPartError::NotActive`].
    pub fn record_reader(
        &self,
        part: &PartId,
        session: &str,
        reading: &ProjectId,
    ) -> Result<PartRecord, ProjectPartError> {
        require_session_id(session)?;
        self.mutate(part, MAX_SESSION_RECORD_BYTES, |record| {
            record.require_active()?;
            if record.project == *reading {
                return Err(ProjectPartError::ProjectMismatch);
            }
            if record.bound_sessions.contains(session) {
                return Err(ProjectPartError::SessionConflict);
            }
            Ok(record.readers.insert(ReaderSession {
                session: session.to_owned(),
                project: reading.clone(),
            }))
        })
    }

    /// Verzeichnis für das, was `reading` aus diesem Anteil gelernt hat.
    ///
    /// # Errors
    /// [`ProjectPartError::NotAReader`], solange keine Sitzung dieses Projekts
    /// verzeichnet ist; [`ProjectPartError::NotFound`],
    /// [`ProjectPartError::NotActive`], [`ProjectPartError::Io`].
    pub fn reader_area(
        &self,
        part: &PartId,
        reading: &ProjectId,
    ) -> Result<PathBuf, ProjectPartError> {
        let locked = self.lock_part(part)?;
        let record = read_record(&locked.dir, part)?.ok_or(ProjectPartError::NotFound)?;
        record.require_active()?;
        if !record
            .readers
            .iter()
            .any(|reader| reader.project == *reading)
        {
            return Err(ProjectPartError::NotAReader);
        }
        let readers = ensure_dir(&locked.dir, READERS_DIR)?;
        ensure_dir(&readers, reading.as_str())?;
        Ok(self.part_dir(part).join(READERS_DIR).join(reading.as_str()))
    }

    /// Hält den Löschbeschluss dauerhaft fest.
    ///
    /// Danach beendet der Aufrufer Freigabe und Jobs und ruft
    /// [`Self::finish_delete`]. Ein schon begonnenes oder abgeschlossenes
    /// Löschen bleibt unverändert.
    ///
    /// # Errors
    /// [`ProjectPartError::ProjectMismatch`], [`ProjectPartError::NotFound`],
    /// [`ProjectPartError::Io`].
    pub fn begin_delete(
        &self,
        part: &PartId,
        project: &ProjectId,
    ) -> Result<PartRecord, ProjectPartError> {
        self.mutate(part, MAX_RECORD_BYTES, |record| {
            record.require_project(project)?;
            if record.state != PartState::Active {
                return Ok(false);
            }
            record.state = PartState::Deleting;
            Ok(true)
        })
    }

    /// Entfernt die Inhalte eines Anteils, dessen Löschen beschlossen ist.
    ///
    /// # Beschreibung
    /// Datensatz und Sitzungslisten bleiben, weil die Chats bestehen und
    /// Träume ihre Leser weiter überspringen müssen. Symlinks werden selbst
    /// entfernt, nie ihr Ziel. Bleibt etwas übrig, bleibt auch der Zustand
    /// [`PartState::Deleting`].
    ///
    /// # Errors
    /// [`ProjectPartError::NotActive`] mit [`PartState::Active`], wenn das
    /// Löschen nicht beschlossen ist; [`ProjectPartError::NotFound`],
    /// [`ProjectPartError::Io`].
    pub fn finish_delete(&self, part: &PartId) -> Result<PartRecord, ProjectPartError> {
        let locked = self.lock_part(part)?;
        let mut record = read_record(&locked.dir, part)?.ok_or(ProjectPartError::NotFound)?;
        // Der Beschluss muss dauerhaft sein, bevor etwas verschwindet, auch wenn
        // sein eigener Schreibvorgang unsicher endete.
        sync_dir(&locked.dir)?;
        match record.state {
            PartState::Active => {
                return Err(ProjectPartError::NotActive {
                    state: record.state,
                });
            }
            PartState::Deleted => return Ok(record),
            PartState::Deleting => {}
        }
        remove_content(&locked.dir, &self.part_dir(part))?;
        sync_dir(&locked.dir)?;
        record.state = PartState::Deleted;
        locked.commit(&mut record, MAX_RECORD_BYTES)?;
        Ok(record)
    }

    /// Schließt jedes unterbrochene Löschen ab.
    ///
    /// # Returns
    /// Die dabei abgeschlossenen Anteile.
    ///
    /// # Errors
    /// Wie [`Self::list`]; sonst der erste Fehler von [`Self::finish_delete`],
    /// nachdem alle Anteile versucht wurden.
    pub fn resume_deletes(&self) -> Result<Vec<PartRecord>, ProjectPartError> {
        let mut finished = Vec::new();
        let mut failure = None;
        for record in self.list()? {
            if record.state != PartState::Deleting {
                continue;
            }
            match self.finish_delete(&record.part) {
                Ok(record) => finished.push(record),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(finished),
        }
    }

    /// Ändert den Datensatz unter der Sperre. `change` meldet, ob sich etwas
    /// geändert hat; sonst wird nur das Verzeichnis synchronisiert, damit eine
    /// Wiederholung nach unsicherem Schreiben dauerhaft ist. `max_bytes`
    /// begrenzt den geänderten Datensatz.
    fn mutate(
        &self,
        part: &PartId,
        max_bytes: usize,
        change: impl FnOnce(&mut PartRecord) -> Result<bool, ProjectPartError>,
    ) -> Result<PartRecord, ProjectPartError> {
        let locked = self.lock_part(part)?;
        let mut record = read_record(&locked.dir, part)?.ok_or(ProjectPartError::NotFound)?;
        if change(&mut record)? {
            locked.commit(&mut record, max_bytes)?;
        } else {
            sync_dir(&locked.dir)?;
        }
        Ok(record)
    }

    fn open_root(&self) -> Result<Option<File>, ProjectPartError> {
        match open_dir_nofollow(&self.root) {
            Ok(fd) => {
                let root = File::from(fd);
                ensure_owned_directory(&root).map_err(io_error("check part root"))?;
                Ok(Some(root))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error("open part root")(error)),
        }
    }

    /// Legt die Speicherwurzel an, falls sie fehlt, und macht sie dauerhaft.
    fn ensure_root(&self) -> Result<File, ProjectPartError> {
        let name = self
            .root
            .file_name()
            .ok_or_else(|| io_error("resolve part root")(io::ErrorKind::InvalidInput.into()))?;
        let parent = self
            .root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = File::open(parent).map_err(io_error("open parent of part root"))?;
        let name = Path::new(name);
        mkdir_at(parent.as_fd(), name, DIR_MODE).map_err(io_error("create part root"))?;
        let root = open_dir_at(parent.as_fd(), name).map_err(io_error("open part root"))?;
        ensure_owned_directory(&root).map_err(io_error("check part root"))?;
        sync_dir(&root)?;
        sync_dir(&parent)?;
        Ok(root)
    }

    fn open_part(&self, part: &PartId) -> Result<Option<File>, ProjectPartError> {
        match self.open_root()? {
            Some(root) => open_part_at(&root, part),
            None => Ok(None),
        }
    }

    fn lock_part(&self, part: &PartId) -> Result<LockedPart, ProjectPartError> {
        let dir = self.open_part(part)?.ok_or(ProjectPartError::NotFound)?;
        let lock = open_beneath(
            dir.as_fd(),
            Path::new(LOCK_FILE),
            OpenMode::append_create(0o600),
        )
        .map_err(io_error("open part lock"))?;
        ensure_private_regular(&lock).map_err(io_error("check part lock"))?;
        lock::lock_exclusive(&lock).map_err(|error| {
            if error.kind() == io::ErrorKind::TimedOut {
                ProjectPartError::Busy
            } else {
                io_error("lock part")(error)
            }
        })?;
        Ok(LockedPart { dir, _lock: lock })
    }
}

/// Ein geöffneter Anteil mit gehaltener Sperre.
struct LockedPart {
    dir: File,
    _lock: File,
}

impl LockedPart {
    /// Erhöht die Revision und schreibt den Datensatz.
    fn commit(&self, record: &mut PartRecord, max_bytes: usize) -> Result<(), ProjectPartError> {
        record.revision = record
            .revision
            .checked_add(1)
            .ok_or(ProjectPartError::Damaged {
                reason: "revision overflow",
            })?;
        self.write(record, max_bytes)
    }

    /// Schreibt den Datensatz atomar. Ein nicht sicher dauerhafter Stand ist ein
    /// Fehler; die Wiederholung synchronisiert ihn.
    fn write(&self, record: &PartRecord, max_bytes: usize) -> Result<(), ProjectPartError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| io_error("encode part record")(error.into()))?;
        if bytes.len() > max_bytes {
            return Err(ProjectPartError::LimitExceeded {
                limit: "part_record_bytes",
                max: max_bytes,
            });
        }
        let outcome = write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(RECORD_FILE),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(io_error("write part record"))?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => {
                Err(io_error("sync part record")(error))
            }
        }
    }
}

/// Öffnet das Verzeichnis eines Anteils, ohne Links zu folgen.
fn open_part_at(root: &File, part: &PartId) -> Result<Option<File>, ProjectPartError> {
    match open_dir_at(root.as_fd(), Path::new(part.as_str())) {
        Ok(dir) => {
            ensure_owned_directory(&dir).map_err(io_error("check part directory"))?;
            Ok(Some(dir))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("open part directory")(error)),
    }
}

/// Legt `name` in `parent` an, falls es fehlt, und macht den Eintrag dauerhaft.
fn ensure_dir(parent: &File, name: &str) -> Result<File, ProjectPartError> {
    let name = Path::new(name);
    mkdir_at(parent.as_fd(), name, DIR_MODE).map_err(io_error("create directory"))?;
    let dir = open_dir_at(parent.as_fd(), name).map_err(io_error("open directory"))?;
    ensure_owned_directory(&dir).map_err(io_error("check directory"))?;
    sync_dir(parent)?;
    Ok(dir)
}

/// `fsync` eines Verzeichnisses. Wie in `harw-fsutil` zählt `EINVAL` (vom
/// Dateisystem nicht unterstützt) nicht als Fehler.
fn sync_dir(dir: &File) -> Result<(), ProjectPartError> {
    match dir.sync_all() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        Err(error) => Err(io_error("sync directory")(error)),
    }
}

/// Liest und prüft den Datensatz in `dir`; `None` nach abgebrochenem Anlegen.
fn read_record(dir: &File, part: &PartId) -> Result<Option<PartRecord>, ProjectPartError> {
    for _ in 0..READ_ATTEMPTS {
        match open_beneath(dir.as_fd(), Path::new(RECORD_FILE), OpenMode::read_only()) {
            Ok(file) => return decode_record(file, part).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("open part record")(error)),
        }
        let names = read_dir_names(dir.as_fd()).map_err(io_error("list part directory"))?;
        if names.iter().any(|name| name == RECORD_FILE) {
            // Zwischen beiden Schritten angelegt: erneut lesen.
            continue;
        }
        if names.iter().all(|name| is_create_residue(name)) {
            return Ok(None);
        }
        return Err(ProjectPartError::Damaged {
            reason: "content without a record",
        });
    }
    Err(ProjectPartError::Damaged {
        reason: "record is not readable",
    })
}

/// Was ein abgebrochenes Anlegen hinterlässt: die Sperre und die Tempdatei von
/// `write_atomic_at_with_outcome`.
fn is_create_residue(name: &OsStr) -> bool {
    name == LOCK_FILE
        || name.to_str().is_some_and(|name| {
            name.strip_prefix('.')
                .and_then(|rest| rest.strip_prefix(RECORD_FILE))
                .is_some_and(|rest| rest.starts_with('.') && rest.ends_with(".tmp"))
        })
}

fn decode_record(file: File, part: &PartId) -> Result<PartRecord, ProjectPartError> {
    ensure_private_regular(&file).map_err(io_error("check part record"))?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error("read part record"))?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(ProjectPartError::Damaged {
            reason: "record is too large",
        });
    }
    // Der Parserfehler könnte Inhalte zitieren und wird deshalb verworfen.
    let record: PartRecord =
        serde_json::from_slice(&bytes).map_err(|_| ProjectPartError::Damaged {
            reason: "record cannot be parsed",
        })?;
    record.validate(part)?;
    Ok(record)
}

/// `true` für Einträge, die das Löschen übersteht.
fn survives_delete(name: &OsStr) -> bool {
    name == RECORD_FILE || name == LOCK_FILE
}

/// Entfernt alles außer Datensatz und Sperre und prüft das Ergebnis.
fn remove_content(dir: &File, path: &Path) -> Result<(), ProjectPartError> {
    let list = || read_dir_names(dir.as_fd()).map_err(io_error("list part directory"));
    for name in list()? {
        if survives_delete(&name) {
            continue;
        }
        let entry = Path::new(&name);
        let kind = entry_type_at(dir.as_fd(), entry).map_err(io_error("inspect part content"))?;
        let removed = match kind {
            None => Ok(()),
            Some(EntryType::Dir) => fs::remove_dir_all(path.join(entry)),
            Some(_) => unlink_at(dir.as_fd(), entry),
        };
        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("remove part content")(error)),
        }
    }
    if list()?.iter().all(|name| survives_delete(name)) {
        Ok(())
    } else {
        Err(io_error("remove part content")(
            io::ErrorKind::DirectoryNotEmpty.into(),
        ))
    }
}
