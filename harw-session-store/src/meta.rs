//! Sitzungs-Metadaten-Sidecar: `<session-id>.meta.json` neben dem Transcript.
//!
//! Deckt Session-Titel und Resume-Picker ab (siehe `docs/design/runtime-contracts.md`).
//!
//! Dieses Modul besitzt **keinen** eigenen Store-Typ, sondern eine Handvoll
//! freier Funktionen über `<root>/<session-id>.meta.json` — bewusst analog zu
//! [`crate::store::TranscriptStore::transcript_path`], damit dieselbe
//! Session-ID-Validierung gilt (ein Sidecar kann nie außerhalb von `root`
//! landen) und dieselbe Zuordnung zu einem isolierten Teil (siehe
//! [`crate::session_route`]). [`SessionMeta`] trägt Titel, Zeitstempel,
//! Projekt-Zuordnung und eine gekürzte erste Nutzernachricht — alles, was der Resume-Picker
//! (`harw-tui/src/session_picker.rs`) und `harw -r` ohne einen vollen
//! Transcript-Read brauchen.
//!
//! # Ableitung für alte Sessions
//! Fehlt der Sidecar (ältere Session, oder er wurde nie geschrieben),
//! leitet [`load_or_derive`] die Metadaten aus dem Transcript selbst ab:
//! `created_at` ist der `recorded_at`-Wert des ersten Datensatzes,
//! `last_opened_at` der des letzten (Fallback: Datei-`mtime`, wenn das
//! Transcript keinen einzigen Datensatz enthält), und `first_user_message`
//! ist der Text des ersten `RecordKind::Item`-Datensatzes vom Typ
//! `"user_message"` (siehe `harw_protocol::items::TurnItem` — dieses Crate
//! bleibt bewusst unabhängig von `harw-protocol`/`harw-core` und liest das
//! Payload nur als `serde_json::Value`, wie es die Modul-Doku von
//! [`crate::record`] vorschreibt).
//!
//! Abgeleitet wird nur bei **fehlendem** Sidecar. Ein vorhandener, aber
//! unlesbarer (Symlink, nicht dekodierbar) ist ein Fehler und bleibt
//! unverändert liegen: das Transcript kennt kein Projekt, eine neue Ableitung
//! würde die Zuordnung der Session stillschweigend löschen. Einzige Ausnahme
//! ist [`peek`], das nur anzeigt und nie schreibt.
//!
//! ## Selbstheilung eines leeren `first_user_message`
//! Existiert bereits ein Sidecar, dessen `first_user_message` `None` ist —
//! etwa weil er für eine damals noch leere Session geschrieben wurde, bevor
//! die erste Nutzernachricht im Transcript eintraf —, rescannt
//! [`load_or_derive`] das Transcript erneut nur für diesen einen Wert und
//! speichert ihn nach, sobald er gefunden wird; `created_at` und alle
//! anderen Felder bleiben dabei unangetastet. [`peek`] leistet dieselbe
//! Ableitung/Selbstheilung rein lesend, ohne je zu speichern — für Aufrufer,
//! die nur einen Anzeigewert brauchen und keinen halbleeren Sidecar
//! einfrieren wollen (siehe
//! `harw-tui/src/app.rs::apply_session_store_started_at`).
//!
//! ## Zählweise von `turns`
//! Kein aktueller Schreiber in diesem Repository erzeugt
//! `RecordKind::Turn`-Datensätze mit einer unterscheidbaren
//! Start-/Ende-Phase (produktiv geschrieben werden nur `RecordKind::Item` und
//! `RecordKind::Lifecycle`, siehe `harw-core/src/state_store.rs`). Diese
//! Ableitung trifft daher folgende dokumentierte Entscheidung: trägt das
//! Payload eines `RecordKind::Turn`-Datensatzes ein String-Feld `"phase"`,
//! zählt nur `"phase" == "completed"` (ein `started`/`completed`-Paar wird
//! nicht doppelt gezählt); fehlt das Feld oder ist das Payload kein Objekt,
//! zählt der Datensatz — wie es der heutigen, phasenlosen Schreibweise
//! entspricht — als ein abgeschlossener Turn.
//!
//! # Nebenläufigkeit
//! Alle Funktionen sind zustandslos (`Send + Sync`). Lesen erfolgt
//! symlinkfest über [`harw_fsutil::open_nofollow`], Schreiben atomar über
//! [`harw_fsutil::write_atomic`] mit Rechten `0600`.
//!
//! ## Meta-Sperre
//! Jede schreibende Funktion (`save`, [`update`], [`load_or_derive`],
//! `touch_opened`, `set_*`, `add_*`) hält für die Dauer von
//! Lesen-Ändern-Schreiben eine blockierende Advisory-Sperre auf
//! `<id>.meta.lock` (siehe [`meta_lock_path`]); parallele Schreiber (TUI,
//! Gateway, Hintergrundjobs) verlieren so keine Änderungen. Die Sperre ist
//! **nicht reentrant**: innerhalb einer gesperrten Funktion dürfen nur die
//! internen `*_unlocked`-Varianten laufen, nie eine öffentliche
//! Schreibfunktion (Code-Review-Regel). [`load`] und [`peek`] sperren nicht;
//! sie sehen dank atomarem Ersetzen immer einen vollständigen Stand.
//!
//! # Beispiel
//! ```rust,no_run
//! use harw_session_store::meta;
//! use harw_types::SessionId;
//!
//! # fn demo() -> harw_session_store::SessionStoreResult<()> {
//! let root = std::path::Path::new("/tmp/harw-sessions");
//! let session = SessionId::from_str("session-a");
//! let current = meta::touch_opened(root, &session, jiff::Timestamp::now())?;
//! println!("{}", current.display_title());
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use fs4::FileExt;
use harw_fsutil::{AtomicWriteOptions, OpenMode, is_symlink_loop, open_nofollow, write_atomic};
use harw_types::SessionId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::durability::sync_parent_directory;
use crate::error::{SessionStoreError, SessionStoreResult};
use crate::record::RecordKind;
use crate::session_route::{
    PartId, SessionRouteError, part_sessions_root, session_dir, session_part, shown_path,
    unusable_path,
};
use crate::store::{TranscriptStore, safe_session_component};
use crate::title_seed::present;

/// Aktuelle Version des Sidecar-Formats (`SessionMeta::version`).
pub const SESSION_META_VERSION: u32 = 1;

/// Dateiendung des Sidecars: `<session-id>.meta.json`.
pub(crate) const META_EXTENSION: &str = "meta.json";

/// Endung der Meta-Sperrdatei (`<id>.meta.lock`).
const META_LOCK_EXTENSION: &str = "meta.lock";

/// Obergrenze für `first_user_message` (zeichensicher gekürzt).
const MAX_FIRST_USER_MESSAGE_CHARS: usize = 200;

/// Obergrenze für einen über [`set_title`] gesetzten Titel.
const MAX_TITLE_CHARS: usize = 80;

/// Zielbreite für [`fallback_title`] (ohne das abschließende `…`).
const FALLBACK_TITLE_CHARS: usize = 60;

/// Platzhalter-Ellipse für gekürzte Fallback-Titel.
const ELLIPSIS: char = '…';

/// Woher der aktuelle Titel einer Session stammt.
///
/// Serialisiert kleingeschrieben (`model`, `manual`, `fallback`, `none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleSource {
    /// Vom Titel-Modell generiert (`harw-runtime/src/session_title.rs`).
    Model,
    /// Von der Nutzerin explizit gesetzt (z. B. über den Picker).
    Manual,
    /// Aus der ersten Nutzernachricht abgeleitet (`fallback_title`).
    Fallback,
    /// Noch kein Titel vergeben.
    None,
}

/// Persistente Metadaten einer Session, Sidecar zum Transcript.
///
/// # Description
/// Ein `SessionMeta` beschreibt eine Session, ohne dass ihr Transcript
/// gelesen werden muss — für den Resume-Picker und `harw -r` reicht dieser
/// eine, kleine Datensatz. `first_user_message` ist immer schon auf
/// [`MAX_FIRST_USER_MESSAGE_CHARS`] Zeichen gekürzt (zeichensicher, nie
/// mitten in einem UTF-8-Codepunkt).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Format-Version des Sidecars (derzeit immer [`SESSION_META_VERSION`]).
    pub version: u32,
    /// Session, zu der dieser Sidecar gehört.
    pub session_id: SessionId,
    /// Von der Nutzerin oder dem Titel-Modell gesetzter Titel, falls vorhanden.
    pub title: Option<String>,
    /// Herkunft von `title`.
    pub title_source: TitleSource,
    /// Zeitpunkt des ersten Datensatzes der Session.
    pub created_at: Timestamp,
    /// Zeitpunkt, zu dem die Session zuletzt geöffnet/fortgesetzt wurde.
    pub last_opened_at: Timestamp,
    /// Arbeitsverzeichnis, aus dem die Session gestartet wurde.
    pub cwd: Option<PathBuf>,
    /// Kanonische Projekt-Wurzel (`harw-home::project::ProjectRoot::root`).
    pub project_root: Option<PathBuf>,
    /// Stabiler Projekt-Schlüssel (`harw-home::project::project_key`).
    pub project_key: Option<String>,
    /// Erste Nutzernachricht der Session, auf höchstens
    /// [`MAX_FIRST_USER_MESSAGE_CHARS`] Zeichen gekürzt.
    pub first_user_message: Option<String>,
    /// Anzahl der Turns dieser Session (Zählweise: siehe Modul-Doku).
    pub turns: u64,
    /// Anzahl der über [`add_usage_round`] aufgezeichneten Nutzungsrunden.
    #[serde(default)]
    pub usage_rounds: u64,
    /// Über alle Runden dieser Session aufsummierte Token-Nutzung
    /// ([`harw_types::TokenUsage::add`]).
    #[serde(default)]
    pub total_usage: harw_types::TokenUsage,
    /// Wächter-Ereignisse dieser Session (Addendum F+G), gezählt je Art.
    ///
    /// Schlüssel ist [`harw_core::guard::DriftKind::key`] (z. B.
    /// `"repeated_failing_call"`); Wert ist die Anzahl, wie oft
    /// [`add_drift_event`] mit dieser Art aufgerufen wurde. Dieses Crate
    /// bleibt bewusst unabhängig von `harw-core` (siehe Modul-Doku), daher
    /// wird die Art hier als `String` geführt statt als `DriftKind`.
    #[serde(default)]
    pub drift_events: BTreeMap<String, u64>,
    /// Plan §3.4: archivierte Sessions blendet die Liste aus.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// Wer zuletzt einen Turn geschrieben hat (`harw -r`: "zuletzt: Handy").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_origin: Option<LastOrigin>,
    /// Ende des letzten Turns (Server-Uhr). Geht in `updated_at` der Liste ein.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<Timestamp>,
}

/// Woher der letzte Turn kam. Datei: `"tui" | "gateway"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LastOrigin {
    /// Terminal-Oberfläche (`harw`).
    Tui,
    /// Gateway (Handy, Web über den Session-Host).
    Gateway,
    /// Unbekannter Wert einer neueren Fassung (sonst wäre der ganze Sidecar unlesbar).
    #[serde(other)]
    Unknown,
}

impl SessionMeta {
    /// Baut einen leeren Metadatensatz für eine Session ohne jede Historie.
    ///
    /// `created_at` und `last_opened_at` erhalten beide `now`; jeder weitere
    /// Aufruf von [`touch_opened`] verschiebt nur noch `last_opened_at`.
    fn fresh(session_id: SessionId, now: Timestamp) -> Self {
        Self {
            version: SESSION_META_VERSION,
            session_id,
            title: None,
            title_source: TitleSource::None,
            created_at: now,
            last_opened_at: now,
            cwd: None,
            project_root: None,
            project_key: None,
            first_user_message: None,
            turns: 0,
            usage_rounds: 0,
            total_usage: harw_types::TokenUsage::default(),
            drift_events: BTreeMap::new(),
            archived: false,
            last_origin: None,
            last_activity_at: None,
        }
    }

    /// Anzeigbarer Titel: gesetzter Titel, sonst aus der ersten
    /// Nutzernachricht abgeleitet, sonst `"(ohne Titel)"`.
    ///
    /// # Returns
    /// Nie leer — der Resume-Picker kann das Ergebnis ungeprüft anzeigen.
    #[must_use]
    pub fn display_title(&self) -> String {
        if let Some(title) = self.title.as_ref().filter(|title| !title.is_empty()) {
            return title.to_owned();
        }
        if let Some(first_message) = self.first_user_message.as_deref() {
            let derived = fallback_title(first_message);
            if !derived.is_empty() {
                return derived;
            }
        }
        "(ohne Titel)".to_owned()
    }
}

/// Leitet den Sidecar-Pfad `<root>/<id>.meta.json` her, bei einer isolierten
/// Session den in ihrem Teil.
///
/// # Description
/// Liest nur die Zuordnung der Session und hat keinen Fehlerfall:
/// - Eine unsichere Session-ID ergibt den rein syntaktischen Pfad; abgelehnt
///   wird sie erst in [`load`]/[`save`].
/// - Eine nicht prüfbare Zuordnung ergibt einen Pfad, auf dem jeder
///   Dateizugriff scheitert, und zwar nie mit `NotFound`.
#[must_use]
pub fn meta_path(root: &Path, id: &SessionId) -> PathBuf {
    infallible_path(root, id, meta_file)
}

/// Leitet den Pfad der Meta-Sperrdatei `<root>/<id>.meta.lock` her.
///
/// Zuordnung und Fehlerfälle wie [`meta_path`].
#[must_use]
pub fn meta_lock_path(root: &Path, id: &SessionId) -> PathBuf {
    infallible_path(root, id, meta_lock_file)
}

fn infallible_path(root: &Path, id: &SessionId, file: fn(&Path, &SessionId) -> PathBuf) -> PathBuf {
    if safe_session_component(id).is_err() {
        return file(root, id);
    }
    match session_dir(root, id) {
        Ok(dir) => file(&dir, id),
        Err(_) => unusable_path(root),
    }
}

// Sidecar im schon aufgelösten Verzeichnis der Session.
fn meta_file(dir: &Path, id: &SessionId) -> PathBuf {
    dir.join(format!("{}.{META_EXTENSION}", id.as_str()))
}

// Sperrdatei im schon aufgelösten Verzeichnis der Session.
fn meta_lock_file(dir: &Path, id: &SessionId) -> PathBuf {
    dir.join(format!("{}.{META_LOCK_EXTENSION}", id.as_str()))
}

/// Gehaltene Meta-Sperre; gibt beim Drop frei (Absturz: das Betriebssystem).
struct MetaLock {
    file: File,
}

impl MetaLock {
    /// Nimmt die blockierende Sperre auf `<id>.meta.lock`.
    ///
    /// Öffnet symlinkfest (`write+create`, `0600`); ein Symlink als
    /// Sperrdatei ergibt einen `Io`-Fehler.
    fn acquire(root: &Path, id: &SessionId) -> SessionStoreResult<Self> {
        let dir = session_dir(root, id)?;
        std::fs::create_dir_all(&dir).map_err(SessionStoreError::Io)?;
        let path = meta_lock_file(&dir, id);
        let mode = OpenMode {
            write: true,
            create: true,
            ..OpenMode::read_only()
        };
        let file = open_nofollow(&path, mode).map_err(SessionStoreError::Io)?;
        FileExt::lock(&file).map_err(SessionStoreError::Io)?;
        Ok(Self { file })
    }
}

impl Drop for MetaLock {
    fn drop(&mut self) {
        if let Err(error) = FileExt::unlock(&self.file) {
            tracing::warn!(error = %error, "failed to release session meta lock");
        }
    }
}

/// Stand des Sidecars auf der Platte; "fehlt" und "unlesbar" bleiben getrennt.
enum Sidecar {
    /// Es gibt keine Datei.
    Missing,
    /// Es gibt eine, aber sie nennt keine verwertbaren Metadaten. Der Text ist
    /// fest und enthält nie gespeicherte Werte.
    Unreadable(&'static str),
    /// Dekodiert; Session-ID und Version sind noch nicht geprüft.
    Stored(Box<SessionMeta>),
}

// Liest den Sidecar symlinkfest und ohne Meta-Sperre; schreibt nie.
fn read_sidecar(root: &Path, id: &SessionId) -> SessionStoreResult<Sidecar> {
    let path = meta_file(&session_dir(root, id)?, id);
    let mut file = match open_nofollow(&path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Sidecar::Missing),
        Err(error) if is_symlink_loop(&error) => {
            tracing::warn!(
                session = %id,
                path = %shown_path(&path),
                "session meta sidecar is a symlink; not followed and left untouched"
            );
            return Ok(Sidecar::Unreadable("session metadata is a symlink"));
        }
        Err(error) => return Err(SessionStoreError::Io(error)),
    };
    crate::store::check_session_file(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(SessionStoreError::Io)?;
    match serde_json::from_slice::<SessionMeta>(&bytes) {
        Ok(meta) => Ok(Sidecar::Stored(Box::new(meta))),
        Err(error) => {
            tracing::warn!(
                session = %id,
                path = %shown_path(&path),
                error = %error,
                "session meta sidecar is malformed; left untouched"
            );
            Ok(Sidecar::Unreadable("session metadata cannot be decoded"))
        }
    }
}

/// Liest den Sidecar einer Session, falls einer existiert.
///
/// # Description
/// `Ok(None)` heißt allein, dass es keinen Sidecar gibt (ältere oder noch nie
/// beschriebene Session). Ein vorhandener, aber unlesbarer ist ein Fehler, denn
/// was er über Projekt und Ordner sagte, ist unbekannt. Das gilt für nicht
/// dekodierbaren Inhalt und für einen Symlink, dem (über
/// [`harw_fsutil::open_nofollow`]) **nicht** gefolgt wird. Die Datei bleibt in
/// beiden Fällen unverändert.
///
/// Session-ID und Version prüft diese Funktion nicht; siehe
/// [`load_for_catalog`] und [`assigned_folder`].
///
/// # Errors
/// - [`SessionStoreError::UnsafeTranscriptPath`]: `id` ist keine gültige
///   Transcript-Session-ID.
/// - [`SessionStoreError::CorruptRecord`]: der Sidecar ist ein Symlink oder
///   nicht dekodierbar. Der Text nennt keine gespeicherten Werte.
/// - [`SessionStoreError::Io`]: sonstiger Lesefehler (z. B. Rechteproblem)
///   oder eine nicht prüfbare Zuordnung der Session.
pub fn load(root: &Path, id: &SessionId) -> SessionStoreResult<Option<SessionMeta>> {
    match read_sidecar(root, id)? {
        Sidecar::Missing => Ok(None),
        Sidecar::Stored(meta) => Ok(Some(*meta)),
        Sidecar::Unreadable(detail) => Err(SessionStoreError::CorruptRecord {
            detail: detail.to_owned(),
        }),
    }
}

/// Schreibt den Sidecar einer Session atomar und mit Rechten `0600`.
///
/// # Description
/// Nutzt [`harw_fsutil::write_atomic`] (Tempdatei im selben Verzeichnis,
/// `fsync`, `rename`): ein vorhandenes Ziel — auch ein Symlink — wird
/// ersetzt, nie gefolgt.
///
/// # Errors
/// - [`SessionStoreError::UnsafeTranscriptPath`]: `meta.session_id` ist
///   keine gültige Transcript-Session-ID.
/// - [`SessionStoreError::Io`]: Meta-Sperre, Anlegen des Verzeichnisses oder
///   atomares Schreiben ist gescheitert.
/// - [`SessionStoreError::Serde`]: `meta` ließ sich nicht kodieren.
pub fn save(root: &Path, meta: &SessionMeta) -> SessionStoreResult<()> {
    let _lock = MetaLock::acquire(root, &meta.session_id)?;
    save_unlocked(root, meta)
}

// Wie `save`, aber ohne Meta-Sperre; der Aufrufer hält sie bereits.
fn save_unlocked(root: &Path, meta: &SessionMeta) -> SessionStoreResult<()> {
    let dir = session_dir(root, &meta.session_id)?;
    let path = meta_file(&dir, &meta.session_id);
    std::fs::create_dir_all(&dir).map_err(SessionStoreError::Io)?;
    let bytes = serde_json::to_vec(meta)?;
    write_atomic(&path, &bytes, AtomicWriteOptions::private()).map_err(SessionStoreError::Io)
}

/// Liefert den Sidecar einer Session, oder leitet ihn aus dem Transcript ab.
///
/// # Description
/// Existiert ein gültiger Sidecar (siehe [`load`]) mit gesetztem
/// `first_user_message`, wird er unverändert zurückgegeben. Existiert ein
/// gültiger Sidecar mit `first_user_message: None` (siehe Modul-Doku
/// „Selbstheilung eines leeren `first_user_message`"), wird das Transcript
/// erneut über [`first_user_message_from_transcript`] nach dieser einen
/// Nachricht durchsucht; wird sie jetzt gefunden, wird nur dieses Feld
/// gesetzt, der gepatchte Sidecar gespeichert ([`save`]-Fehler werden nur mit
/// `tracing::warn!` gemeldet, nie propagiert) und zurückgegeben — alle
/// anderen Felder (insbesondere `created_at`) bleiben unverändert. Bleibt sie
/// weiterhin `None`, wird der geladene Sidecar unverändert und ungespeichert
/// zurückgegeben.
///
/// Existiert gar kein Sidecar, wird das Transcript sequenziell gelesen:
/// `created_at` kommt vom ersten Datensatz, `last_opened_at` vom letzten
/// (fehlt jeder Datensatz — leeres oder fehlendes Transcript — fällt beides
/// auf die Datei-`mtime`, sonst auf `Timestamp::now()` zurück),
/// `first_user_message` vom ersten `RecordKind::Item`-Datensatz vom Typ
/// `"user_message"` (gekürzt, siehe Modul-Doku), und `turns` zählt
/// `RecordKind::Turn`-Datensätze (Zählweise siehe Modul-Doku). Das Ergebnis
/// wird anschließend best-effort gespeichert, damit der nächste Aufruf den
/// Sidecar direkt liest.
///
/// # Errors
/// - [`SessionStoreError::UnsafeTranscriptPath`]: `id` ist keine gültige
///   Transcript-Session-ID.
/// - [`SessionStoreError::CorruptRecord`]: ein vorhandener Sidecar ist
///   unlesbar (siehe [`load`]); er wird weder ersetzt noch neu abgeleitet.
/// - [`SessionStoreError::CorruptRecord`], [`SessionStoreError::Io`]: das
///   Transcript selbst ist nicht lesbar (defekter Datensatz, Symlink, …).
pub fn load_or_derive(root: &Path, id: &SessionId) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    load_or_derive_unlocked(root, id)
}

// Wie `load_or_derive`, aber ohne Meta-Sperre; der Aufrufer hält sie bereits.
fn load_or_derive_unlocked(root: &Path, id: &SessionId) -> SessionStoreResult<SessionMeta> {
    if let Some(mut meta) = load(root, id)? {
        if meta.first_user_message.is_none()
            && let Some(text) = first_user_message_from_transcript(root, id)?
        {
            meta.first_user_message = Some(text);
            if let Err(error) = save_unlocked(root, &meta) {
                tracing::warn!(
                    session = %id,
                    error = %error,
                    "failed to persist self-healed session meta sidecar; continuing without it"
                );
            }
        }
        return Ok(meta);
    }
    let derived = derive_from_transcript(root, id)?;
    if let Err(error) = save_unlocked(root, &derived) {
        tracing::warn!(
            session = %id,
            error = %error,
            "failed to persist derived session meta sidecar; continuing without it"
        );
    }
    Ok(derived)
}

/// Read only a supported sidecar bound to the exact requested session.
/// A different session's metadata cannot supply ordering, previews or project roots.
///
/// # Errors
/// Returns the same errors as [`load`], including
/// [`SessionStoreError::CorruptRecord`] for an unreadable sidecar.
pub fn load_for_catalog(root: &Path, id: &SessionId) -> SessionStoreResult<Option<SessionMeta>> {
    Ok(load(root, id)?
        .filter(|meta| meta.session_id == *id && meta.version == SESSION_META_VERSION))
}

/// Ordner, den die gespeicherten Metadaten einer Session nennen.
///
/// # Description
/// `Ok(None)` heißt, dass die Session nie einen Ordner genannt hat: es gibt
/// keinen Sidecar, oder er nennt weder Projekt noch Ordner. Sonst gilt
/// `project_root`, ersatzweise `cwd`; leere Werte zählen als nicht genannt.
///
/// Der Ordner selbst wird nicht angefasst. Ob er existiert und erlaubt ist,
/// prüft der Aufrufer.
///
/// # Errors
/// - [`SessionStoreError::CorruptRecord`]: der Sidecar ist unlesbar (siehe
///   [`load`]), gehört einer anderen Session, hat eine unbekannte Version oder
///   nennt ein Projekt ohne Ordner. Der Text nennt keine gespeicherten Werte.
/// - Sonst wie [`load`].
pub fn assigned_folder(root: &Path, id: &SessionId) -> SessionStoreResult<Option<PathBuf>> {
    let Some(meta) = load(root, id)? else {
        return Ok(None);
    };
    if meta.session_id != *id || meta.version != SESSION_META_VERSION {
        return Err(SessionStoreError::CorruptRecord {
            detail: "session metadata names another session or version".to_owned(),
        });
    }
    let named = |folder: &PathBuf| !folder.as_os_str().is_empty();
    let folder = meta
        .project_root
        .filter(named)
        .or_else(|| meta.cwd.filter(named));
    if folder.is_none() && meta.project_key.is_some_and(|key| !key.is_empty()) {
        return Err(SessionStoreError::CorruptRecord {
            detail: "session metadata names a project without a folder".to_owned(),
        });
    }
    Ok(folder)
}

/// Wie [`load_or_derive`] (inklusive der dort dokumentierten Selbstheilung
/// eines leeren `first_user_message`), speichert aber nie — weder den
/// Selbstheilungs-Patch noch einen frisch abgeleiteten Sidecar.
/// Bei unlesbarem Sidecar, fremder Session-ID oder unbekannter Version zählt nur
/// das Transcript, damit eine Liste die Session weiter zeigen kann.
///
/// Nur zur Anzeige: in diesen Fällen fehlt die Projekt-Zuordnung im Ergebnis,
/// ohne dass das erkennbar wäre. Der Ordner einer Session darf daher nie hieraus
/// bestimmt werden, sondern über [`assigned_folder`].
///
/// # Description
/// Für Aufrufer, die nur einen Anzeigewert brauchen (z. B.
/// `harw-tui/src/app.rs::apply_session_store_started_at` beim TUI-Start) und
/// deshalb keinen Sidecar für eine Session schreiben dürfen, deren Transcript
/// zum Aufrufzeitpunkt noch leer sein kann — sonst würde ein späterer,
/// ehrlicher Schreiber (z. B. [`load_or_derive`] selbst) diesen Sidecar nie
/// wieder als „noch abzuleiten" erkennen und `first_user_message` bliebe für
/// die gesamte Session dauerhaft `None` (siehe Modul-Doku).
///
/// # Errors
/// Wie [`load_or_derive`], aber ohne den Fehler für einen unlesbaren Sidecar und
/// abzüglich möglicher Schreibfehler — diese Funktion schreibt nie, kann also
/// auch keinen [`SessionStoreError`] daraus zurückgeben.
pub fn peek(root: &Path, id: &SessionId) -> SessionStoreResult<SessionMeta> {
    if let Sidecar::Stored(meta) = read_sidecar(root, id)?
        && meta.session_id == *id
        && meta.version == SESSION_META_VERSION
    {
        let mut meta = *meta;
        if meta.first_user_message.is_none()
            && let Some(text) = first_user_message_from_transcript(root, id)?
        {
            meta.first_user_message = Some(text);
        }
        return Ok(meta);
    }
    derive_from_transcript(root, id)
}

// Kern von `load_or_derive`, wenn kein gültiger Sidecar existiert.
fn derive_from_transcript(root: &Path, id: &SessionId) -> SessionStoreResult<SessionMeta> {
    let store = TranscriptStore::new(root);
    let transcript_path = store.transcript_path(id)?;
    let now = Timestamp::now();

    let reader = match store.reader(id) {
        Ok(reader) => reader,
        Err(SessionStoreError::NotFound { .. }) => {
            return Ok(SessionMeta::fresh(id.clone(), now));
        }
        Err(error) => return Err(error),
    };

    let mut created_at: Option<Timestamp> = None;
    let mut last_recorded_at: Option<Timestamp> = None;
    let mut turns: u64 = 0;

    for record in reader {
        let record = record?;
        if created_at.is_none() {
            created_at = Some(record.recorded_at);
        }
        last_recorded_at = Some(record.recorded_at);

        if record.kind == RecordKind::Turn && counts_as_completed_turn(&record.payload) {
            turns += 1;
        }
    }

    let first_user_message = first_user_message_from_transcript(root, id)?;

    let fallback_time = || mtime_or(&transcript_path, now);
    let created_at = created_at.unwrap_or_else(fallback_time);
    let last_opened_at = last_recorded_at.unwrap_or_else(fallback_time);

    Ok(SessionMeta {
        version: SESSION_META_VERSION,
        session_id: id.clone(),
        title: None,
        title_source: TitleSource::None,
        created_at,
        last_opened_at,
        cwd: None,
        project_root: None,
        project_key: None,
        first_user_message,
        turns,
        usage_rounds: 0,
        total_usage: harw_types::TokenUsage::default(),
        drift_events: BTreeMap::new(),
        archived: false,
        last_origin: None,
        last_activity_at: None,
    })
}

// Sucht im Transcript unabhängig vom Sidecar-Zustand nach der ersten
// Nutzernachricht: der erste `RecordKind::Item`-Datensatz vom Typ
// `"user_message"`, zeichensicher gekürzt (siehe Modul-Doku). Kern der
// Extraktion in [`derive_from_transcript`] (dort einmalig aufgerufen), aber
// auch von [`load_or_derive`]/[`peek`] für die Selbstheilung eines
// bestehenden Sidecars mit `first_user_message: None` genutzt (siehe
// Modul-Doku „Selbstheilung eines leeren `first_user_message`"). Fehlt das
// Transcript ganz, liefert das `Ok(None)` statt eines Fehlers — derselbe
// Best-Effort-Umgang wie beim Rest dieses Moduls.
fn first_user_message_from_transcript(
    root: &Path,
    id: &SessionId,
) -> SessionStoreResult<Option<String>> {
    let store = TranscriptStore::new(root);
    let reader = match store.reader(id) {
        Ok(reader) => reader,
        Err(SessionStoreError::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    for record in reader {
        let record = record?;
        if record.kind == RecordKind::Item
            && let Some(text) = extract_user_message_text(&record.payload)
        {
            return Ok(Some(truncate_chars(&text, MAX_FIRST_USER_MESSAGE_CHARS)));
        }
    }
    Ok(None)
}

// Extrahiert den zusammengefügten Text aller Textteile eines
// `{"type": "user_message", "content": [...]}`-Payloads (die intern getaggte
// Wire-Form von `harw_protocol::items::TurnItem::UserMessage` — dieses Crate
// deserialisiert absichtlich nicht in den echten Typ, siehe Modul-Doku).
// `None`, wenn das Payload kein Nutzer-Item ist oder keinen Text enthält.
fn extract_user_message_text(payload: &serde_json::Value) -> Option<String> {
    if payload.get("type").and_then(serde_json::Value::as_str) != Some("user_message") {
        return None;
    }
    let parts = payload.get("content")?.as_array()?;
    let mut text = String::new();
    for part in parts {
        if part.get("type").and_then(serde_json::Value::as_str) != Some("text") {
            continue;
        }
        if let Some(part_text) = part.get("text").and_then(serde_json::Value::as_str) {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part_text);
        }
    }
    if text.is_empty() { None } else { Some(text) }
}

// Zählweise für `RecordKind::Turn` (siehe Modul-Doku "Zählweise von `turns`").
fn counts_as_completed_turn(payload: &serde_json::Value) -> bool {
    match payload.get("phase").and_then(serde_json::Value::as_str) {
        Some(phase) => phase == "completed",
        None => true,
    }
}

// `mtime` von `path`, oder `fallback`, wenn die Datei fehlt/unlesbar ist oder
// ihre Zeit sich nicht in einen `jiff::Timestamp` übersetzen lässt.
fn mtime_or(path: &Path, fallback: Timestamp) -> Timestamp {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| Timestamp::try_from(modified).ok())
        .unwrap_or(fallback)
}

/// Aktualisiert `last_opened_at` einer Session und speichert den Sidecar.
///
/// # Description
/// Lädt zunächst über [`load_or_derive`] (leitet also bei Bedarf ab), setzt
/// dann `last_opened_at` auf `now` und schreibt den Sidecar durch.
///
/// # Arguments
/// - `now` (`jiff::Timestamp`): Server-/Aufrufer-Uhrzeit; wird nicht selbst
///   erhoben, damit Aufrufer eine `Clock`-Abstraktion einsetzen können.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn touch_opened(
    root: &Path,
    id: &SessionId,
    now: Timestamp,
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    meta.last_opened_at = now;
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Setzt einen Titel (normalisiert) und dessen Herkunft, dann speichert.
///
/// # Description
/// `title` wird auf zusammenhängenden Text normalisiert (führende/folgende
/// Leerzeichen entfernt, innere Lauf von Leerraum zu einem einzelnen
/// Leerzeichen kollabiert) und danach zeichensicher auf höchstens
/// [`MAX_TITLE_CHARS`] Zeichen gekürzt.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn set_title(
    root: &Path,
    id: &SessionId,
    title: &str,
    source: TitleSource,
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    apply_title(&mut meta, title, source);
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Speichert ein Ergebnis der automatischen Titelvergabe nur, solange der
/// Titel noch nicht manuell gesetzt oder bereits vom Modell bestimmt wurde.
/// Prüfung und Schreiben teilen dieselbe Sperre wie eine manuelle Umbenennung.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn set_automatic_title_if_unresolved(
    root: &Path,
    id: &SessionId,
    title: &str,
    model_generated: bool,
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    if matches!(meta.title_source, TitleSource::Manual | TitleSource::Model) {
        return Ok(meta);
    }
    let source = if model_generated {
        TitleSource::Model
    } else {
        TitleSource::Fallback
    };
    apply_title(&mut meta, title, source);
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Strict compare-and-set for a model result from an interactive client.
/// Never writes over any stored title, even a fallback or a blank manual title.
/// Uses the same sidecar lock as ordinary rename and TUI title changes.
///
/// # Errors
/// Storage/lock errors and invalid title content are returned to the caller.
pub fn set_model_title_if_untitled(
    root: &Path,
    id: &SessionId,
    title: &str,
) -> SessionStoreResult<Option<SessionMeta>> {
    let title = normalize_whitespace(title);
    if title.is_empty()
        || title.chars().count() > MAX_TITLE_CHARS
        || title.chars().any(char::is_control)
    {
        return Err(SessionStoreError::CorruptRecord {
            detail: "invalid generated session title".into(),
        });
    }
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = match load(root, id)? {
        Some(meta) => meta,
        None => match std::fs::symlink_metadata(meta_file(&session_dir(root, id)?, id)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                SessionMeta::fresh(id.clone(), Timestamp::now())
            }
            Err(error) => return Err(SessionStoreError::Io(error)),
            Ok(_) => {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "Cannot prove untitled session metadata".to_owned(),
                });
            }
        },
    };
    if meta.title.is_some() || meta.title_source != TitleSource::None {
        return Ok(None);
    }
    apply_title(&mut meta, &title, TitleSource::Model);
    save_unlocked(root, &meta)?;
    Ok(Some(meta))
}

fn apply_title(meta: &mut SessionMeta, title: &str, source: TitleSource) {
    meta.title = Some(truncate_chars(
        &normalize_whitespace(title),
        MAX_TITLE_CHARS,
    ));
    meta.title_source = source;
}

/// Setzt die Projekt-Zuordnung einer Session (`cwd`, `project_root`,
/// `project_key`) und speichert. Jedes `None` löscht das jeweilige Feld.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn set_project(
    root: &Path,
    id: &SessionId,
    cwd: Option<&Path>,
    project_root: Option<&Path>,
    project_key: Option<&str>,
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    meta.cwd = cwd.map(Path::to_path_buf);
    meta.project_root = project_root.map(Path::to_path_buf);
    meta.project_key = project_key.map(str::to_owned);
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Neuer Ordner eines verknüpften Projekts für [`relink_sessions`].
#[derive(Debug, Clone, Copy)]
pub struct ProjectRelink<'a> {
    /// Bisherige Projekt-Wurzel; ein `cwd` darunter zieht mit um.
    pub old_root: &'a Path,
    /// Neue, absolute Projekt-Wurzel.
    pub new_root: &'a Path,
    /// Projekt-Schlüssel der neuen Wurzel.
    pub new_key: &'a str,
}

/// Ergebnis eines vollständigen Laufs von [`relink_sessions`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelinkReport {
    /// Sessions, deren Sidecar umgeschrieben wurde.
    pub updated: usize,
    /// Sessions, die schon auf den neuen Ordner zeigten.
    pub unchanged: usize,
    /// Sessions ohne Sidecar und ohne Transcript; für sie wird nichts angelegt.
    pub absent: usize,
}

/// Schreibt `cwd`, `project_root` und `project_key` der `sessions` eines Teils
/// auf einen neuen Projektordner um.
///
/// # Description
/// Vor dem ersten Schreiben wird geprüft, dass jede Session genau an `part`
/// gebunden ist. Die Liste eines Teils nennt auch gewöhnliche Sessions, die ihn
/// nur gelesen haben; diese darf der Aufrufer nicht übergeben, und eine davon
/// lässt den ganzen Aufruf scheitern.
///
/// Je Session ersetzt ein atomarer Schreibvorgang alle drei Felder; andere
/// Felder bleiben unverändert. Ein `cwd` unterhalb von `old_root` behält seinen
/// relativen Rest, jedes andere (auch ein fehlendes) wird zu `new_root`.
///
/// Der Lauf endet beim ersten Fehler. Derselbe Aufruf setzt ihn fort, auch nach
/// einem Absturz: fertige Sessions werden erkannt und nicht erneut umgerechnet.
/// `Ok` heißt, dass alle Änderungen dauerhaft sind. Journal und Projektsperre
/// führt der Aufrufer. Für eine einzelne Session bleibt [`set_project`].
///
/// # Errors
/// - [`SessionStoreError::Io`] mit `InvalidInput`: `new_root` ist nicht absolut
///   oder `new_key` ist leer.
/// - [`SessionRouteError`] (in [`SessionStoreError::Io`]): eine Session gehört
///   nicht zu `part`, oder ihre Zuordnung ist nicht prüfbar.
/// - [`SessionStoreError::CorruptRecord`]: ein Sidecar ist unlesbar (siehe
///   [`load`]), gehört einer anderen Session oder hat eine unbekannte Version;
///   er bleibt unverändert.
/// - Sonst wie [`load_or_derive`] und [`save`].
pub fn relink_sessions(
    root: &Path,
    part: &PartId,
    sessions: &[SessionId],
    target: &ProjectRelink<'_>,
) -> SessionStoreResult<RelinkReport> {
    if !target.new_root.is_absolute() || target.new_key.trim().is_empty() {
        return Err(SessionStoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "relink needs an absolute project root and a project key",
        )));
    }
    for id in sessions {
        if session_part(root, id)?.as_ref() != Some(part) {
            return Err(SessionRouteError::Unverifiable {
                detail: "the session is not bound to the requested part",
            }
            .into());
        }
    }
    let mut report = RelinkReport::default();
    for id in sessions {
        let _lock = MetaLock::acquire(root, id)?;
        let mut meta = match load(root, id)? {
            Some(meta) if meta.session_id != *id || meta.version != SESSION_META_VERSION => {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "session metadata names another session or version".to_owned(),
                });
            }
            Some(meta) => meta,
            None => {
                let sidecar = meta_file(&session_dir(root, id)?, id);
                let transcript = TranscriptStore::new(root).transcript_path(id)?;
                if !present(&sidecar)? && !present(&transcript)? {
                    report.absent += 1;
                    continue;
                }
                derive_from_transcript(root, id)?
            }
        };
        if apply_relink(&mut meta, target) {
            save_unlocked(root, &meta)?;
            report.updated += 1;
        } else {
            report.unchanged += 1;
        }
    }
    // Auch ohne eigene Änderung: ein abgebrochener Lauf kann vor dem Sync des
    // Verzeichnisses geendet haben.
    if let Some(directory) = part_sessions_root(root, part)? {
        sync_parent_directory(&directory)?;
    }
    Ok(report)
}

// Setzt die drei Projektfelder; `false`, wenn sie schon stimmen. Diese Prüfung
// steht vor dem Umrechnen: liegt der neue Ordner im alten, würde eine
// Wiederholung den relativen Rest sonst ein zweites Mal anhängen.
fn apply_relink(meta: &mut SessionMeta, target: &ProjectRelink<'_>) -> bool {
    let cwd = meta.cwd.as_deref();
    if meta.project_root.as_deref() == Some(target.new_root)
        && meta.project_key.as_deref() == Some(target.new_key)
        && cwd.is_some_and(|cwd| below(target.new_root, cwd).is_some())
    {
        return false;
    }
    let rebased = match cwd.and_then(|cwd| below(target.old_root, cwd)) {
        // `join("")` würde einen abschließenden Trenner anhängen.
        Some(rest) if !rest.as_os_str().is_empty() => target.new_root.join(rest),
        _ => target.new_root.to_path_buf(),
    };
    meta.cwd = Some(rebased);
    meta.project_root = Some(target.new_root.to_path_buf());
    meta.project_key = Some(target.new_key.to_owned());
    true
}

// Rest von `path` unterhalb von `root` (leer für `root` selbst); `None`, wenn
// er außerhalb liegt oder ein `..` enthält.
fn below<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    path.strip_prefix(root).ok().filter(|rest| {
        rest.components()
            .all(|component| matches!(component, Component::Normal(_)))
    })
}

/// Zeichnet eine weitere Nutzungsrunde einer Session auf und speichert.
///
/// # Description
/// Lädt zunächst über [`load_or_derive`] (leitet also bei Bedarf ab), erhöht
/// dann sowohl `usage_rounds` als auch `turns` um je `1` und akkumuliert
/// `usage` in `total_usage` über [`harw_types::TokenUsage::add`], bevor der
/// Sidecar gespeichert wird. `turns` wird bewusst mitgezählt: eine
/// aufgezeichnete Nutzungsrunde ist immer auch ein abgeschlossener Turn (siehe
/// Modul-Doku „Zählweise von `turns`").
///
/// # Arguments
/// - `usage` (`&harw_types::TokenUsage`): Nutzung der aktuellen Runde, wird
///   additiv in `total_usage` übernommen.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn add_usage_round(
    root: &Path,
    id: &SessionId,
    usage: &harw_types::TokenUsage,
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    meta.usage_rounds += 1;
    meta.turns += 1;
    meta.total_usage.add(usage);
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Zeichnet ein weiteres Wächter-Ereignis einer Session auf und speichert
/// (Addendum F+G, Agent F-FIX).
///
/// # Description
/// Lädt zunächst über [`load_or_derive`] (leitet also bei Bedarf ab), erhöht
/// dann `meta.drift_events[kind]` um `1` (legt den Eintrag mit `1` an, falls
/// die Art noch nicht vorkam), und speichert den Sidecar — dasselbe Muster
/// wie [`add_usage_round`]. Der Aufrufer (`harw-core`,
/// `TranscriptStateStore::record_drift`) behandelt einen Fehler hier als
/// Best-Effort-Fehlschlag: das bereits durabel gespeicherte Ereignis bleibt
/// gültig, nur der Sidecar hinkt hinterher.
///
/// # Arguments
/// - `kind` (`&str`): die Wächter-Art, üblicherweise
///   `harw_core::guard::DriftKind::key()`.
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn add_drift_event(root: &Path, id: &SessionId, kind: &str) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    *meta.drift_events.entry(kind.to_owned()).or_insert(0) += 1;
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Lesen-Ändern-Schreiben unter der Meta-Sperre.
///
/// # Description
/// Lädt über die ungesperrte Variante von [`load_or_derive`], wendet `change`
/// an, speichert ungesperrt und gibt das Ergebnis zurück. `change` darf keine
/// öffentliche Schreibfunktion dieses Moduls aufrufen (Sperre nicht
/// reentrant, sonst Selbst-Deadlock).
///
/// # Errors
/// Wie [`load_or_derive`] und [`save`].
pub fn update(
    root: &Path,
    id: &SessionId,
    change: impl FnOnce(&mut SessionMeta),
) -> SessionStoreResult<SessionMeta> {
    let _lock = MetaLock::acquire(root, id)?;
    let mut meta = load_or_derive_unlocked(root, id)?;
    change(&mut meta);
    save_unlocked(root, &meta)?;
    Ok(meta)
}

/// Setzt `last_origin = origin` und `last_activity_at = Some(at)` unter der
/// Meta-Sperre.
///
/// # Errors
/// Wie [`update`].
pub fn set_last_origin(
    root: &Path,
    id: &SessionId,
    origin: LastOrigin,
    at: Timestamp,
) -> SessionStoreResult<SessionMeta> {
    update(root, id, |meta| {
        meta.last_origin = Some(origin);
        meta.last_activity_at = Some(at);
    })
}

/// Setzt `archived` unter der Meta-Sperre.
///
/// # Errors
/// Wie [`update`].
pub fn set_archived(
    root: &Path,
    id: &SessionId,
    archived: bool,
) -> SessionStoreResult<SessionMeta> {
    update(root, id, |meta| meta.archived = archived)
}

/// Leitet einen Fallback-Titel aus der ersten Nutzernachricht ab.
///
/// # Description
/// Nimmt nur die erste Zeile, normalisiert Leerraum und kürzt zeichensicher
/// auf [`FALLBACK_TITLE_CHARS`] Zeichen mit abschließendem `…`, falls nötig.
/// Eine leere oder nur aus Leerraum bestehende Nachricht ergibt einen leeren
/// String — [`SessionMeta::display_title`] fällt dann auf den Platzhalter
/// zurück, statt einen leeren Titel anzuzeigen.
#[must_use]
pub fn fallback_title(first_user_message: &str) -> String {
    let first_line = first_user_message.lines().next().unwrap_or("");
    let normalized = normalize_whitespace(first_line);
    if normalized.is_empty() {
        return String::new();
    }
    if normalized.chars().count() <= FALLBACK_TITLE_CHARS {
        return normalized;
    }
    let mut truncated = truncate_chars(&normalized, FALLBACK_TITLE_CHARS);
    truncated.push(ELLIPSIS);
    truncated
}

// Kollabiert jeden Lauf von Leerraum (inkl. führendem/folgendem) zu einem
// einzelnen ASCII-Leerzeichen.
fn normalize_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Kürzt `input` auf höchstens `max_chars` Unicode-Codepoints — nie mitten in
// einem Mehrbyte-Zeichen, anders als eine Byte-Kürzung.
fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_owned()
    } else {
        input.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_types::ThreadRef;

    use crate::record::TranscriptRecord;

    fn user_message_payload(text: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "user_message",
            "id": "item-1",
            "content": [{ "type": "text", "text": text }],
        })
    }

    fn expect_corrupt<T>(what: &str, result: SessionStoreResult<T>) -> TestResult {
        match result {
            Err(SessionStoreError::CorruptRecord { .. }) => Ok(()),
            Err(error) => Err(TestError::Unexpected(format!("{what}: {error}"))),
            Ok(_) => Err(TestError::Unexpected(format!("{what}: accepted"))),
        }
    }

    #[test]
    fn save_and_load_round_trip() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let meta = SessionMeta {
            version: SESSION_META_VERSION,
            session_id: session.clone(),
            title: Some("Mein Titel".to_owned()),
            title_source: TitleSource::Manual,
            created_at: Timestamp::now(),
            last_opened_at: Timestamp::now(),
            cwd: Some(PathBuf::from("/home/user/projects/harwness")),
            project_root: Some(PathBuf::from("/home/user/projects/harwness")),
            project_key: Some("harwness-abc123".to_owned()),
            first_user_message: Some("Hallo".to_owned()),
            turns: 3,
            usage_rounds: 2,
            total_usage: harw_types::TokenUsage {
                cache_separate: false,
                input_tokens: 100,
                output_tokens: 40,
                reasoning_tokens: None,
                cached_tokens: Some(10),
                cache_write_tokens: Some(5),
            },
            drift_events: BTreeMap::from([("repeated_failing_call".to_owned(), 2)]),
            archived: false,
            last_origin: None,
            last_activity_at: None,
        };

        save(temp.path(), &meta)?;
        let loaded = load(temp.path(), &session)?;

        assert_eq!(loaded, Some(meta));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_a_private_file_mode() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let meta = SessionMeta::fresh(session.clone(), Timestamp::now());

        save(temp.path(), &meta)?;

        let mode = std::fs::metadata(meta_path(temp.path(), &session))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[test]
    fn load_missing_sidecar_returns_none() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");

        assert_eq!(load(temp.path(), &session)?, None);
        Ok(())
    }

    #[test]
    fn load_or_derive_extracts_first_user_message_and_persists_sidecar() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("session-a");
        let thread = ThreadRef::from_str("root");
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread.clone(),
            0,
            Timestamp::now(),
            RecordKind::Item,
            user_message_payload("Hallo Welt, wie geht es dir heute?"),
        ))?;
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread,
            1,
            Timestamp::now(),
            RecordKind::Item,
            serde_json::json!({
                "type": "assistant_message",
                "id": "item-2",
                "content": [{ "type": "text", "text": "Mir geht es gut." }],
            }),
        ))?;

        assert!(!meta_path(temp.path(), &session).exists());
        let meta = load_or_derive(temp.path(), &session)?;

        assert_eq!(
            meta.first_user_message.as_deref(),
            Some("Hallo Welt, wie geht es dir heute?")
        );
        assert_eq!(meta.title, None);
        assert_eq!(meta.title_source, TitleSource::None);
        assert_eq!(meta.turns, 0);
        assert!(
            meta_path(temp.path(), &session).exists(),
            "load_or_derive must persist the derived sidecar"
        );
        assert_eq!(load(temp.path(), &session)?, Some(meta));
        Ok(())
    }

    #[test]
    fn load_or_derive_without_a_transcript_returns_a_fresh_meta() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");

        let meta = load_or_derive(temp.path(), &session)?;

        assert_eq!(meta.created_at, meta.last_opened_at);
        assert_eq!(meta.first_user_message, None);
        assert_eq!(meta.turns, 0);
        Ok(())
    }

    #[test]
    fn load_or_derive_counts_turn_records_respecting_phase_when_present() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let session = SessionId::from_str("session-a");
        let thread = ThreadRef::from_str("root");
        // Kein `phase`-Feld: zählt wie die heutige, phasenlose Schreibweise.
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread.clone(),
            0,
            Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({ "sequence": 0 }),
        ))?;
        // Started/completed-Paar: nur "completed" zählt, kein Doppelzählen.
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread.clone(),
            1,
            Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({ "phase": "started" }),
        ))?;
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread,
            2,
            Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({ "phase": "completed" }),
        ))?;

        let meta = load_or_derive(temp.path(), &session)?;

        assert_eq!(meta.turns, 2);
        Ok(())
    }

    #[test]
    fn load_or_derive_self_heals_a_sidecar_whose_transcript_gained_a_user_message() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        // Reproduces the TUI-startup bug: a sidecar was written for a still
        // empty session (e.g. via `SessionMeta::fresh`), so
        // `first_user_message` starts out `None`.
        let fresh = SessionMeta::fresh(session.clone(), Timestamp::now());
        save(temp.path(), &fresh)?;
        assert_eq!(fresh.first_user_message, None);

        // The session then actually starts and the transcript gains its
        // first user message, but the sidecar on disk still says `None`.
        let store = TranscriptStore::new(temp.path());
        let thread = ThreadRef::from_str("root");
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread,
            0,
            Timestamp::now(),
            RecordKind::Item,
            user_message_payload("Wie geht es dir heute?"),
        ))?;

        let healed = load_or_derive(temp.path(), &session)?;

        assert_eq!(
            healed.first_user_message.as_deref(),
            Some("Wie geht es dir heute?")
        );
        // The self-heal must never rewrite unrelated fields, especially not
        // `created_at`.
        assert_eq!(healed.created_at, fresh.created_at);
        assert_eq!(healed.title, None);
        assert_eq!(healed.title_source, TitleSource::None);
        // `display_title` now falls back to the recovered first message
        // instead of the "(ohne Titel)" placeholder.
        assert_eq!(healed.display_title(), "Wie geht es dir heute?");

        // The healed sidecar was persisted, so the next `load` sees it too.
        let reloaded =
            load(temp.path(), &session)?.ok_or(TestError::Missing("reloaded sidecar"))?;
        assert_eq!(reloaded, healed);
        Ok(())
    }

    #[test]
    fn load_or_derive_leaves_a_sidecar_untouched_while_the_transcript_still_has_no_user_message()
    -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let fresh = SessionMeta::fresh(session.clone(), Timestamp::now());
        save(temp.path(), &fresh)?;
        let path = meta_path(temp.path(), &session);
        let mtime_before = std::fs::metadata(&path)?.modified()?;

        // The transcript exists but only carries a non-user-message record.
        let store = TranscriptStore::new(temp.path());
        let thread = ThreadRef::from_str("root");
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread,
            0,
            Timestamp::now(),
            RecordKind::Item,
            serde_json::json!({
                "type": "assistant_message",
                "id": "item-1",
                "content": [{ "type": "text", "text": "Hallo!" }],
            }),
        ))?;

        let result = load_or_derive(temp.path(), &session)?;

        assert_eq!(result.first_user_message, None);
        assert_eq!(result, fresh);

        let mtime_after = std::fs::metadata(&path)?.modified()?;
        assert_eq!(
            mtime_before, mtime_after,
            "load_or_derive must not rewrite the sidecar when nothing new was found"
        );
        Ok(())
    }

    #[test]
    fn peek_never_persists_a_derived_or_self_healed_sidecar() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");

        // No sidecar at all: `peek` derives from the (empty) transcript but
        // must not write anything.
        assert!(!meta_path(temp.path(), &session).exists());
        let derived = peek(temp.path(), &session)?;
        assert_eq!(derived.first_user_message, None);
        assert!(
            !meta_path(temp.path(), &session).exists(),
            "peek must never persist a derived sidecar"
        );

        // A sidecar with `first_user_message: None` plus a transcript that
        // now has a message: `peek` must return the healed value, but still
        // must not persist it.
        save(temp.path(), &derived)?;
        let store = TranscriptStore::new(temp.path());
        let thread = ThreadRef::from_str("root");
        store.append(&TranscriptRecord::new(
            session.clone(),
            thread,
            0,
            Timestamp::now(),
            RecordKind::Item,
            user_message_payload("Peek sollte das sehen"),
        ))?;

        let peeked = peek(temp.path(), &session)?;
        assert_eq!(
            peeked.first_user_message.as_deref(),
            Some("Peek sollte das sehen")
        );

        let on_disk = load(temp.path(), &session)?.ok_or(TestError::Missing("on_disk sidecar"))?;
        assert_eq!(
            on_disk.first_user_message, None,
            "peek must not persist the self-heal"
        );
        Ok(())
    }

    #[test]
    fn touch_opened_updates_last_opened_at_and_persists() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let initial = load_or_derive(temp.path(), &session)?;
        let later = initial
            .created_at
            .checked_add(jiff::SignedDuration::from_secs(60))
            .map_err(ctx("initial.created_at + 60s"))?;

        let touched = touch_opened(temp.path(), &session, later)?;

        assert_eq!(touched.last_opened_at, later);
        assert_eq!(touched.created_at, initial.created_at);
        let reloaded =
            load(temp.path(), &session)?.ok_or(TestError::Missing("reloaded sidecar"))?;
        assert_eq!(reloaded.last_opened_at, later);
        Ok(())
    }

    #[test]
    fn set_title_normalizes_whitespace_and_enforces_max_length() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let messy = format!("  Hallo   {}  Welt  ", "x".repeat(90));

        let meta = set_title(temp.path(), &session, &messy, TitleSource::Model)?;

        assert_eq!(meta.title_source, TitleSource::Model);
        let title = meta.title.ok_or(TestError::Missing("meta.title"))?;
        assert!(!title.contains("  "));
        assert!(!title.starts_with(' ') && !title.ends_with(' '));
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
        Ok(())
    }

    #[test]
    fn automatic_title_does_not_overwrite_manual_or_model_title() -> TestResult {
        let temp = tempfile::tempdir()?;
        let manual = SessionId::from_str("manual-title-race");
        let model = SessionId::from_str("two-automatic-title-jobs");

        set_title(temp.path(), &manual, "My title", TitleSource::Manual)?;
        let manual_meta =
            set_automatic_title_if_unresolved(temp.path(), &manual, "Late model result", true)?;
        assert_eq!(manual_meta.title.as_deref(), Some("My title"));
        assert_eq!(manual_meta.title_source, TitleSource::Manual);

        set_title(
            temp.path(),
            &model,
            "Readable fallback",
            TitleSource::Fallback,
        )?;
        let improved =
            set_automatic_title_if_unresolved(temp.path(), &model, "First model result", true)?;
        assert_eq!(improved.title.as_deref(), Some("First model result"));
        assert_eq!(improved.title_source, TitleSource::Model);
        let retained =
            set_automatic_title_if_unresolved(temp.path(), &model, "Late fallback", false)?;
        assert_eq!(retained.title.as_deref(), Some("First model result"));
        assert_eq!(retained.title_source, TitleSource::Model);
        Ok(())
    }

    #[test]
    fn set_project_updates_and_clears_fields() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let cwd = PathBuf::from("/home/user/projects/harwness/sub");
        let root = PathBuf::from("/home/user/projects/harwness");

        let meta = set_project(
            temp.path(),
            &session,
            Some(cwd.as_path()),
            Some(root.as_path()),
            Some("harwness-abc123"),
        )?;
        assert_eq!(meta.cwd.as_deref(), Some(cwd.as_path()));
        assert_eq!(meta.project_root.as_deref(), Some(root.as_path()));
        assert_eq!(meta.project_key.as_deref(), Some("harwness-abc123"));

        let cleared = set_project(temp.path(), &session, None, None, None)?;
        assert_eq!(cleared.cwd, None);
        assert_eq!(cleared.project_root, None);
        assert_eq!(cleared.project_key, None);
        Ok(())
    }

    #[test]
    fn fallback_title_truncates_first_line_char_safely() -> TestResult {
        let long_line = "x".repeat(90);
        let message = format!("{long_line}\nzweite Zeile wird ignoriert");

        let title = fallback_title(&message);

        assert_eq!(title.chars().count(), FALLBACK_TITLE_CHARS + 1);
        assert!(title.ends_with(ELLIPSIS));
        Ok(())
    }

    #[test]
    fn fallback_title_of_blank_message_is_empty() -> TestResult {
        assert_eq!(fallback_title("   \n\t  "), "");
        Ok(())
    }

    #[test]
    fn display_title_prefers_title_then_fallback_then_placeholder() -> TestResult {
        let session = SessionId::from_str("session-a");
        let mut meta = SessionMeta::fresh(session, Timestamp::now());

        assert_eq!(meta.display_title(), "(ohne Titel)");

        meta.first_user_message = Some("Hallo Welt".to_owned());
        assert_eq!(meta.display_title(), "Hallo Welt");

        meta.title = Some("Eigener Titel".to_owned());
        assert_eq!(meta.display_title(), "Eigener Titel");
        Ok(())
    }

    #[test]
    fn malformed_sidecar_refuses_to_load_and_stays_untouched() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let session = SessionId::from_str("session-a");
        TranscriptStore::new(root).append(&TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("root"),
            0,
            Timestamp::now(),
            RecordKind::Item,
            user_message_payload("Hallo"),
        ))?;
        let path = meta_path(root, &session);
        std::fs::write(&path, b"{ not json")?;

        expect_corrupt("load", load(root, &session))?;
        expect_corrupt("load_or_derive", load_or_derive(root, &session))?;
        expect_corrupt("load_for_catalog", load_for_catalog(root, &session))?;
        expect_corrupt("assigned_folder", assigned_folder(root, &session))?;
        expect_corrupt(
            "touch_opened",
            touch_opened(root, &session, Timestamp::now()),
        )?;
        expect_corrupt("set_project", set_project(root, &session, None, None, None))?;
        expect_corrupt("update", update(root, &session, |meta| meta.turns += 1))?;
        expect_corrupt(
            "add_usage_round",
            add_usage_round(root, &session, &harw_types::TokenUsage::default()),
        )?;

        // Die Liste zeigt die Session weiter, ohne etwas zu schreiben.
        let shown = peek(root, &session)?;
        assert_eq!(shown.first_user_message.as_deref(), Some("Hallo"));
        assert_eq!(std::fs::read(&path)?, b"{ not json");
        Ok(())
    }

    #[test]
    fn assigned_folder_separates_never_named_from_unusable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let session = SessionId::from_str("session-a");
        assert_eq!(assigned_folder(root, &session)?, None);

        let fresh = SessionMeta::fresh(session.clone(), Timestamp::now());
        save(root, &fresh)?;
        assert_eq!(assigned_folder(root, &session)?, None);

        let project = Some(PathBuf::from("/projects/demo"));
        let cwd = Some(PathBuf::from("/projects/demo/sub"));
        let empty = Some(PathBuf::new());
        let key = Some("demo".to_owned());
        for (project_root, cwd, project_key, expected) in [
            (project.clone(), cwd.clone(), key.clone(), project.clone()),
            (None, cwd.clone(), None, cwd.clone()),
            (empty.clone(), cwd.clone(), key.clone(), cwd.clone()),
            (empty.clone(), empty.clone(), None, None),
            (None, None, Some(String::new()), None),
        ] {
            let meta = SessionMeta {
                project_root,
                cwd,
                project_key,
                ..fresh.clone()
            };
            save(root, &meta)?;
            assert_eq!(assigned_folder(root, &session)?, expected);
        }

        let without_folder = SessionMeta {
            project_key: key,
            ..fresh.clone()
        };
        save(root, &without_folder)?;
        expect_corrupt("key without folder", assigned_folder(root, &session))?;

        let foreign = SessionMeta {
            session_id: SessionId::from_str("session-b"),
            ..fresh.clone()
        };
        std::fs::write(meta_path(root, &session), serde_json::to_vec(&foreign)?)?;
        expect_corrupt("foreign session", assigned_folder(root, &session))?;

        let newer = SessionMeta {
            version: SESSION_META_VERSION + 1,
            ..fresh
        };
        save(root, &newer)?;
        expect_corrupt("newer version", assigned_folder(root, &session))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_sidecar_is_not_followed_for_read_or_write() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let path = meta_path(temp.path(), &session);
        let external = temp.path().join("outside-meta.json");
        std::fs::write(&external, b"sentinel-should-not-be-read")?;
        symlink(&external, &path)?;

        expect_corrupt("load", load(temp.path(), &session))?;
        expect_corrupt("load_or_derive", load_or_derive(temp.path(), &session))?;
        assert_eq!(peek(temp.path(), &session)?.title, None);
        assert!(std::fs::symlink_metadata(&path)?.file_type().is_symlink());
        assert_eq!(std::fs::read(&external)?, b"sentinel-should-not-be-read");

        let meta = SessionMeta::fresh(session.clone(), Timestamp::now());
        save(temp.path(), &meta)?;

        assert!(!std::fs::symlink_metadata(&path)?.file_type().is_symlink());
        assert_eq!(std::fs::read(&external)?, b"sentinel-should-not-be-read");
        assert_eq!(load(temp.path(), &session)?, Some(meta));
        Ok(())
    }

    #[test]
    fn add_usage_round_accumulates_usage_and_increments_counters() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let first = harw_types::TokenUsage {
            cache_separate: false,
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: None,
            cached_tokens: Some(10),
            cache_write_tokens: None,
        };
        let second = harw_types::TokenUsage {
            cache_separate: false,
            input_tokens: 50,
            output_tokens: 5,
            reasoning_tokens: None,
            cached_tokens: Some(5),
            cache_write_tokens: Some(3),
        };

        let after_first = add_usage_round(temp.path(), &session, &first)?;
        assert_eq!(after_first.usage_rounds, 1);
        assert_eq!(after_first.turns, 1);
        assert_eq!(after_first.total_usage, first);

        let after_second = add_usage_round(temp.path(), &session, &second)?;
        assert_eq!(after_second.usage_rounds, 2);
        assert_eq!(after_second.turns, 2);
        assert_eq!(after_second.total_usage.input_tokens, 150);
        assert_eq!(after_second.total_usage.output_tokens, 25);
        assert_eq!(after_second.total_usage.cached_tokens, Some(15));
        assert_eq!(after_second.total_usage.cache_write_tokens, Some(3));

        let reloaded =
            load(temp.path(), &session)?.ok_or(TestError::Missing("reloaded sidecar"))?;
        assert_eq!(reloaded, after_second);
        Ok(())
    }

    #[test]
    fn unsafe_session_id_is_rejected_by_load_and_save() -> TestResult {
        let temp = tempfile::tempdir()?;
        let unsafe_session = SessionId::from_str("../escape");

        assert!(matches!(
            load(temp.path(), &unsafe_session),
            Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == "../escape"
        ));
        let meta = SessionMeta::fresh(unsafe_session.clone(), Timestamp::now());
        assert!(matches!(
            save(temp.path(), &meta),
            Err(SessionStoreError::UnsafeTranscriptPath(value)) if value == "../escape"
        ));
        Ok(())
    }

    #[test]
    fn old_meta_without_new_fields_loads() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-old");
        let json = serde_json::json!({
            "version": 1,
            "session_id": "session-old",
            "title": null,
            "title_source": "none",
            "created_at": "2025-01-01T00:00:00Z",
            "last_opened_at": "2025-01-01T00:00:00Z",
            "cwd": null,
            "project_root": null,
            "project_key": null,
            "first_user_message": "Hallo",
            "turns": 1
        });
        std::fs::write(meta_path(temp.path(), &session), serde_json::to_vec(&json)?)?;
        let loaded = load(temp.path(), &session)?.ok_or(TestError::Missing("sidecar"))?;
        assert!(!loaded.archived);
        assert_eq!(loaded.last_origin, None);
        assert_eq!(loaded.last_activity_at, None);
        Ok(())
    }

    #[test]
    fn meta_without_new_values_serializes_byte_identical() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        save(
            temp.path(),
            &SessionMeta::fresh(session.clone(), Timestamp::now()),
        )?;
        let text = std::fs::read_to_string(meta_path(temp.path(), &session))?;
        for key in ["archived", "last_origin", "last_activity_at"] {
            assert!(!text.contains(key), "unexpected key {key}: {text}");
        }
        Ok(())
    }

    #[test]
    fn unknown_last_origin_decodes_to_unknown() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-new");
        let json = serde_json::json!({
            "version": 1,
            "session_id": "session-new",
            "title": null,
            "title_source": "none",
            "created_at": "2025-01-01T00:00:00Z",
            "last_opened_at": "2025-01-01T00:00:00Z",
            "cwd": null,
            "project_root": null,
            "project_key": null,
            "first_user_message": "Hallo",
            "turns": 1,
            "last_origin": "watch"
        });
        std::fs::write(meta_path(temp.path(), &session), serde_json::to_vec(&json)?)?;
        let loaded = load(temp.path(), &session)?.ok_or(TestError::Missing("sidecar"))?;
        assert_eq!(loaded.last_origin, Some(LastOrigin::Unknown));
        Ok(())
    }

    #[test]
    fn set_last_origin_sets_origin_and_activity() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        let at: Timestamp = "2026-01-02T03:04:05Z"
            .parse()
            .map_err(ctx("parse timestamp"))?;
        let meta = set_last_origin(temp.path(), &session, LastOrigin::Gateway, at)?;
        assert_eq!(meta.last_origin, Some(LastOrigin::Gateway));
        assert_eq!(meta.last_activity_at, Some(at));
        assert_eq!(load(temp.path(), &session)?, Some(meta));
        Ok(())
    }

    #[test]
    fn set_archived_round_trip() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        assert!(set_archived(temp.path(), &session, true)?.archived);
        assert_eq!(load(temp.path(), &session)?.map(|m| m.archived), Some(true));
        assert!(!set_archived(temp.path(), &session, false)?.archived);
        assert_eq!(
            load(temp.path(), &session)?.map(|m| m.archived),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn concurrent_updates_lose_nothing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        save(
            temp.path(),
            &SessionMeta::fresh(session.clone(), Timestamp::now()),
        )?;
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let root = temp.path().to_path_buf();
                let id = session.clone();
                std::thread::spawn(move || -> SessionStoreResult<()> {
                    for _ in 0..50 {
                        update(&root, &id, |meta| meta.turns += 1)?;
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .map_err(|_| TestError::Unexpected("updater thread panicked".to_owned()))??;
        }
        assert_eq!(load(temp.path(), &session)?.map(|m| m.turns), Some(100));
        Ok(())
    }

    fn test_part(digit: &str) -> TestResult<PartId> {
        PartId::parse(&digit.repeat(64)).map_err(ctx("part id"))
    }

    // Bindet eine Session und legt ihren Sidecar mit Projektfeldern an.
    fn bound_session(
        root: &Path,
        id: &str,
        part: &PartId,
        project: &str,
        cwd: Option<&str>,
    ) -> TestResult<SessionId> {
        let id = SessionId::from_str(id);
        crate::session_route::bind_session(root, &id, part)?;
        let mut meta = SessionMeta::fresh(id.clone(), Timestamp::now());
        meta.title = Some("Titel".to_owned());
        meta.title_source = TitleSource::Manual;
        meta.turns = 7;
        meta.archived = true;
        meta.cwd = cwd.map(PathBuf::from);
        meta.project_root = Some(PathBuf::from(project));
        meta.project_key = Some("old-key".to_owned());
        save(root, &meta)?;
        Ok(id)
    }

    fn stored(root: &Path, id: &SessionId) -> TestResult<SessionMeta> {
        load(root, id)?.ok_or(TestError::Missing("session meta"))
    }

    #[test]
    fn relink_rewrites_only_the_project_fields_and_is_repeatable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let cases = [
            ("below", Some("/old/project/sub/dir"), "/new/place/sub/dir"),
            ("at-root", Some("/old/project"), "/new/place"),
            ("outside", Some("/elsewhere"), "/new/place"),
            ("sibling", Some("/old/project-2/sub"), "/new/place"),
            ("parent", Some("/old/project/../other"), "/new/place"),
            ("without", None, "/new/place"),
        ];
        let mut sessions = Vec::new();
        let mut before = Vec::new();
        for (id, cwd, _) in cases {
            let id = bound_session(root, id, &part, "/old/project", cwd)?;
            before.push(stored(root, &id)?);
            sessions.push(id);
        }
        let target = ProjectRelink {
            old_root: Path::new("/old/project"),
            new_root: Path::new("/new/place"),
            new_key: "new-key",
        };

        // Teilweise fertig, wie nach einem Absturz.
        relink_sessions(root, &part, &sessions[..2], &target)?;
        assert_eq!(
            relink_sessions(root, &part, &sessions, &target)?,
            RelinkReport {
                updated: 4,
                unchanged: 2,
                absent: 0,
            }
        );
        for ((id, before), (_, _, cwd)) in sessions.iter().zip(before).zip(cases) {
            let expected = SessionMeta {
                cwd: Some(PathBuf::from(cwd)),
                project_root: Some(PathBuf::from("/new/place")),
                project_key: Some("new-key".to_owned()),
                ..before
            };
            let after = stored(root, id)?;
            assert_eq!(after, expected);
            // `PathBuf` vergleicht Komponenten; ein Trenner am Ende fiele nicht auf.
            assert_eq!(
                after.cwd.as_deref().map(Path::as_os_str),
                Some(std::ffi::OsStr::new(cwd))
            );
        }
        assert_eq!(
            relink_sessions(root, &part, &sessions, &target)?,
            RelinkReport {
                unchanged: 6,
                ..RelinkReport::default()
            }
        );
        Ok(())
    }

    #[test]
    fn relink_into_a_folder_below_the_old_one_rebases_only_once() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let id = bound_session(root, "session-a", &part, "/old", Some("/old/sub"))?;
        let target = ProjectRelink {
            old_root: Path::new("/old"),
            new_root: Path::new("/old/moved"),
            new_key: "new-key",
        };
        for _ in 0..2 {
            relink_sessions(root, &part, std::slice::from_ref(&id), &target)?;
            assert_eq!(
                stored(root, &id)?.cwd,
                Some(PathBuf::from("/old/moved/sub"))
            );
        }
        Ok(())
    }

    #[test]
    fn relink_refuses_foreign_sessions_and_bad_targets_before_any_write() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let own = bound_session(root, "own", &part, "/old", Some("/old"))?;
        let other = bound_session(root, "other", &test_part("b")?, "/old", Some("/old"))?;
        let reader = SessionId::from_str("reader");
        set_project(
            root,
            &reader,
            Some(Path::new("/old")),
            Some(Path::new("/old")),
            Some("reader-key"),
        )?;
        let before = [
            stored(root, &own)?,
            stored(root, &other)?,
            stored(root, &reader)?,
        ];
        let target = ProjectRelink {
            old_root: Path::new("/old"),
            new_root: Path::new("/new"),
            new_key: "new-key",
        };
        for foreign in [&reader, &other] {
            assert!(
                relink_sessions(root, &part, &[own.clone(), foreign.clone()], &target).is_err()
            );
        }
        for bad in [
            ProjectRelink {
                new_root: Path::new("relative"),
                ..target
            },
            ProjectRelink {
                new_key: " ",
                ..target
            },
        ] {
            assert!(relink_sessions(root, &part, std::slice::from_ref(&own), &bad).is_err());
        }
        assert_eq!(
            [
                stored(root, &own)?,
                stored(root, &other)?,
                stored(root, &reader)?,
            ],
            before
        );
        Ok(())
    }

    #[test]
    fn relink_derives_a_missing_sidecar_but_creates_none_for_an_absent_session() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let absent = SessionId::from_str("absent");
        let recorded = SessionId::from_str("recorded");
        for id in [&absent, &recorded] {
            crate::session_route::bind_session(root, id, &part)?;
        }
        TranscriptStore::new(root).append(&TranscriptRecord::new(
            recorded.clone(),
            ThreadRef::from_str("root"),
            0,
            Timestamp::now(),
            RecordKind::Item,
            user_message_payload("Hallo"),
        ))?;
        let report = relink_sessions(
            root,
            &part,
            &[absent.clone(), recorded.clone()],
            &ProjectRelink {
                old_root: Path::new("/old"),
                new_root: Path::new("/new"),
                new_key: "new-key",
            },
        )?;
        assert_eq!(
            report,
            RelinkReport {
                updated: 1,
                unchanged: 0,
                absent: 1,
            }
        );
        assert_eq!(load(root, &absent)?, None);
        let meta = stored(root, &recorded)?;
        assert_eq!(meta.first_user_message.as_deref(), Some("Hallo"));
        assert_eq!(meta.project_key.as_deref(), Some("new-key"));
        Ok(())
    }

    #[test]
    fn relink_leaves_a_foreign_or_newer_sidecar_untouched() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let id = bound_session(root, "session-a", &part, "/old", Some("/old"))?;
        let mut newer = stored(root, &id)?;
        newer.version = SESSION_META_VERSION + 1;
        save(root, &newer)?;
        assert!(matches!(
            relink_sessions(
                root,
                &part,
                std::slice::from_ref(&id),
                &ProjectRelink {
                    old_root: Path::new("/old"),
                    new_root: Path::new("/new"),
                    new_key: "new-key",
                },
            ),
            Err(SessionStoreError::CorruptRecord { .. })
        ));
        assert_eq!(stored(root, &id)?, newer);
        Ok(())
    }

    #[test]
    fn relink_leaves_an_undecodable_sidecar_untouched() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let part = test_part("a")?;
        let id = bound_session(root, "session-a", &part, "/old", Some("/old"))?;
        let path = meta_path(root, &id);
        std::fs::write(&path, b"{ not json")?;
        expect_corrupt(
            "relink",
            relink_sessions(
                root,
                &part,
                std::slice::from_ref(&id),
                &ProjectRelink {
                    old_root: Path::new("/old"),
                    new_root: Path::new("/new"),
                    new_key: "new-key",
                },
            ),
        )?;
        assert_eq!(std::fs::read(&path)?, b"{ not json");
        Ok(())
    }
}
