//! Profil-Index: TUI-Sessions des Profil-Stores fuer das Teilen (Plan §3.2, §3.4).
//!
//! Dieses Modul enthaelt nur den Trait und die Typen; die Implementierung liegt in
//! `harw-cli/src/profile_index.rs`. Alle Index-Methoden sind lesend, bis auf das Binden
//! einer neuen Session an ihren Projektanteil. Aenderungen am Projektgedaechtnis laufen
//! nur ueber [`ProjectMemoryAuthority`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_protocol::project_memory::{
    ProjectCreateParams, ProjectCreateResult, ProjectMemoryBadge, ProjectMemoryChange,
    ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySourcesResult,
    ProjectMemoryTarget, ProjectMemoryUpdateParams, ProjectMemoryView,
};
pub use harw_protocol::session_wire::ShareMode;
use harw_protocol::session_wire::{
    HolderInfo, HolderKind as WireHolderKind, LastOrigin as WireLastOrigin, PageParams,
    ProjectSummary, ProjectsParams, SessionRowPurpose,
};
use harw_session_store::{HolderKind, LastOrigin, LeaseHolder, SessionPurpose};
use harw_types::{PermissionTier, SessionId, TenantId};

use crate::error::HostError;

/// Herkunft einer Session aus dem Thread ihres ERSTEN Datensatzes.
///
/// Praefixe: `cli-session:`, `web:`, `cli-run-session:`, `gateway-...`, `session-host:`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThreadOrigin {
    Cli,
    Web,
    Run,
    Gateway,
    /// Verified internal transcript; never inferred from thread prefix alone.
    System(SystemSessionCategory),
    Other,
}

impl ThreadOrigin {
    /// `"cli-session:"` -> Cli, `"web:"` -> Web, `"cli-run-session:"` -> Run,
    /// `"gateway-"` oder `"session-host:"` -> Gateway, sonst Other.
    #[must_use]
    pub fn from_thread(thread: &str) -> Self {
        if thread.starts_with("cli-session:") {
            Self::Cli
        } else if thread.starts_with("web:") {
            Self::Web
        } else if thread.starts_with("cli-run-session:") {
            Self::Run
        } else if thread.starts_with("gateway-") || thread.starts_with("session-host:") {
            Self::Gateway
        } else {
            Self::Other
        }
    }

    /// Nur `Cli` ist fortsetzbar.
    #[must_use]
    pub const fn is_continuable(self) -> bool {
        matches!(self, Self::Cli)
    }
}

/// Recognized metadata categories for authoritative internal transcripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SystemSessionCategory {
    Dream,
    Diary,
    Ledger,
    MemoryReconciliation,
    AutomaticWorkbench,
}

impl SystemSessionCategory {
    fn from_store(purpose: SessionPurpose) -> Option<Self> {
        Some(match purpose {
            SessionPurpose::Dream => Self::Dream,
            SessionPurpose::Diary => Self::Diary,
            SessionPurpose::Ledger => Self::Ledger,
            SessionPurpose::MemoryReconciliation => Self::MemoryReconciliation,
            SessionPurpose::AutomaticWorkbench => Self::AutomaticWorkbench,
            SessionPurpose::Internal => return None,
        })
    }

    #[must_use]
    pub const fn wire(self) -> SessionRowPurpose {
        match self {
            Self::Dream => SessionRowPurpose::Dream,
            Self::Diary => SessionRowPurpose::Diary,
            Self::Ledger => SessionRowPurpose::Ledger,
            Self::MemoryReconciliation => SessionRowPurpose::MemoryReconciliation,
            Self::AutomaticWorkbench => SessionRowPurpose::AutomaticWorkbench,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dream => "Dream",
            Self::Diary => "Diary",
            Self::Ledger => "Ledger",
            Self::MemoryReconciliation => "Memory Reconciliation",
            Self::AutomaticWorkbench => "Automatic Workbench",
        }
    }
}

/// Disjoint scopes for session-page selection, applied before sorting and pagination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileSessionSelection {
    Ordinary,
    OrdinaryWithDream,
    SystemOnly,
}

impl ProfileSessionSelection {
    /// # Errors
    /// A real project or the legacy Dream flag cannot be combined with System.
    pub fn from_page(params: &PageParams) -> Result<Self, HostError> {
        if params.include_system {
            if params.project_key.is_some() || params.include_dreams {
                return Err(HostError::Protocol(
                    "invalid System session page scope".to_owned(),
                ));
            }
            return Ok(Self::SystemOnly);
        }
        Ok(if params.include_dreams && params.project_key.is_none() {
            Self::OrdinaryWithDream
        } else {
            Self::Ordinary
        })
    }

    #[must_use]
    pub const fn allows(self, row: &ProfileRow) -> bool {
        match (self, row.system_category()) {
            (Self::Ordinary | Self::OrdinaryWithDream, None) => true,
            (Self::OrdinaryWithDream, Some(SystemSessionCategory::Dream))
            | (Self::SystemOnly, Some(_)) => true,
            _ => false,
        }
    }
}

/// Eine Zeile des Profil-Index (Server-intern; Pfade verlassen den Server nie).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRow {
    pub session_id: SessionId,
    /// `SessionMeta::display_title()` (nie leer).
    pub title: String,
    /// The named title, distinct from a derived first-prompt label; phones with
    /// model-selected titles use a neutral display until this value exists.
    pub stored_title: Option<String>,
    pub project_key: Option<String>,
    /// Anzeige-Name des Projekts (Basename bzw. Teil vor dem Hash).
    pub project_label: Option<String>,
    /// max(mtime `.jsonl`, `last_opened_at`, `last_activity_at`).
    pub updated_at: jiff::Timestamp,
    pub turns: u64,
    pub first_message: Option<String>,
    pub origin: ThreadOrigin,
    pub last_origin: Option<LastOrigin>,
    pub archived: bool,
}

impl ProfileRow {
    /// Redacted metadata projection. It never reads internal context or model values.
    #[must_use]
    pub fn system_metadata(
        session_id: SessionId,
        updated_at: jiff::Timestamp,
        archived: bool,
        purpose: SessionPurpose,
    ) -> Option<Self> {
        let category = SystemSessionCategory::from_store(purpose)?;
        Some(Self {
            session_id,
            title: category.label().to_owned(),
            stored_title: Some(category.label().to_owned()),
            project_key: None,
            project_label: None,
            updated_at,
            turns: 0,
            first_message: None,
            origin: ThreadOrigin::System(category),
            last_origin: None,
            archived,
        })
    }

    #[must_use]
    pub const fn system_category(&self) -> Option<SystemSessionCategory> {
        match self.origin {
            ThreadOrigin::System(category) => Some(category),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_system(&self) -> bool {
        self.system_category().is_some()
    }

    #[must_use]
    pub const fn is_dream(&self) -> bool {
        matches!(self.system_category(), Some(SystemSessionCategory::Dream))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilePage {
    pub rows: Vec<ProfileRow>,
    pub next_cursor: Option<String>,
}

/// `active_count` ist hier immer 0; der Host traegt laufende Slots ein.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectPage {
    pub projects: Vec<ProjectSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedProject {
    pub project_key: String,
    /// Kanonisch, existiert, liegt in den bekannten Roots (und `share_roots`, falls gesetzt).
    pub project_root: PathBuf,
    pub label: String,
}

/// Wird direkt vor jedem dauerhaften Schritt aufgerufen. Ein Fehler beendet die Aenderung.
pub type Admitted<'a> = &'a dyn Fn() -> Result<(), HostError>;

/// Ergebnis einer Aenderung am Projektgedaechtnis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectMemoryOutcome<T> {
    Done(T),
    /// Es wurde nichts veraendert; der Besitzer muss die Aenderung erst bestaetigen.
    ConfirmFirst,
}

/// Projekte mit eigenem Gedaechtnis: anlegen, ansehen, aendern, loeschen. Alle Methoden
/// blockieren. Der Host hat den Besitzer bereits zugelassen und die Anfrage geprueft.
///
/// `confirmed` heisst: der Besitzer hat genau diese Anfrage bestaetigt. Ohne Bestaetigung
/// antwortet eine Aenderung, die eine braucht, vor dem ersten Schreiben mit
/// [`ProjectMemoryOutcome::ConfirmFirst`]. Ist nach dem ersten Schreiben etwas ungewiss,
/// lautet die Antwort `Unknown`, nie "nichts geaendert". Fehlertexte enthalten weder
/// Pfade noch Eingaben.
pub trait ProjectMemoryAuthority: Send + Sync {
    /// # Errors
    /// `HostError`, solange noch nichts geschrieben wurde.
    fn create(
        &self,
        params: &ProjectCreateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError>;
    /// # Errors
    /// `HostError::NotFound` fuer einen unbekannten Projektschluessel.
    fn view(&self, target: &ProjectMemoryTarget) -> Result<ProjectMemoryView, HostError>;
    /// Freigegebene Projekte, die `target` als Quelle waehlen kann.
    ///
    /// # Errors
    /// `HostError::NotFound` fuer einen unbekannten Projektschluessel.
    fn sources(
        &self,
        target: &ProjectMemoryTarget,
    ) -> Result<ProjectMemorySourcesResult, HostError>;
    /// # Errors
    /// `HostError`, solange noch nichts geschrieben wurde.
    fn update(
        &self,
        params: &ProjectMemoryUpdateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError>;
    /// Entscheidung ueber einen gesperrten Ordner; immer mit Bestaetigung.
    ///
    /// # Errors
    /// `HostError`, solange noch nichts geschrieben wurde.
    fn relink(
        &self,
        params: &ProjectMemoryRelinkParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError>;
    /// Loescht das Projektgedaechtnis; immer mit Bestaetigung.
    ///
    /// # Errors
    /// `HostError`, solange noch nichts geschrieben wurde.
    fn delete(
        &self,
        params: &ProjectMemoryDeleteParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError>;
    /// Ob der Chat `id` je Freigegebenes aus `source` gelesen hat. Was sich nicht pruefen
    /// laesst, zaehlt als ja.
    fn reads_released(&self, _id: &SessionId, _source: &ProjectMemoryView) -> bool {
        true
    }
    /// Entfernt, was das Profil ueber gelesene Freigaben eines geloeschten Chats festhaelt.
    /// Nur aufrufen, wenn dessen Dateien nachweislich weg sind.
    ///
    /// # Errors
    /// `HostError`, wenn der Eintrag nicht entfernt werden konnte.
    fn forget_released_reads(&self, _id: &SessionId) -> Result<(), HostError> {
        Ok(())
    }
}

/// Index ueber `<profile>/sessions`. Implementiert in `harw-cli/src/profile_index.rs`.
/// Alle Methoden sind synchron und fehlertolerant (eine schlechte Datei ueberspringt nur sich
/// selbst); ausser `bind_new_session` und `bind_fork` schreiben sie nie.
///
/// `projects`, `page`, `row`, `newest`, `resolve_project` und `resolve_existing_project` liefern
/// nur gewoehnliche Projekte und Sessions. Projekte mit eigenem Gedaechtnis erscheinen
/// ausschliesslich ueber die Methoden mit `isolated` im Namen; der Host ruft diese nur fuer
/// Verbindungen auf, die `project_memory_v1` ausgehandelt haben.
pub trait ProfileIndex: Send + Sync {
    /// Transcript-Wurzel (= `profile_sessions_root`).
    fn sessions_root(&self) -> &Path;
    /// This index can prove and redact Dream metadata for the opt-in page.
    fn supports_dream_session_rows(&self) -> bool {
        false
    }
    /// This index can prove and redact all recognized System session categories.
    fn supports_system_session_rows(&self) -> bool {
        false
    }
    /// Projekte, sortiert nach `last_activity` absteigend, dann `project_key` aufsteigend.
    /// `query`: Teilstring ohne Gross/Klein in `label` und `path_hint`. Archivierte zaehlen nicht.
    ///
    /// # Errors
    /// `HostError` bei ungueltigem Cursor oder Speicherfehlern.
    fn projects(&self, params: &ProjectsParams) -> Result<ProjectPage, HostError>;
    /// Sessions, sortiert nach (`updated_at` desc, `session_id` desc).
    ///
    /// # Errors
    /// `HostError` bei ungueltigem Cursor oder Speicherfehlern.
    fn page(&self, params: &PageParams) -> Result<ProfilePage, HostError>;
    /// Eine sichtbare Zeile (leer/corrupt/verwaist/vor `share_since` -> `None`; archiviert -> `Some`).
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn row(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError>;
    /// Die `limit` neuesten sichtbaren, nicht archivierten Zeilen (Legacy-Liste fuer Minor 2).
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn newest(&self, limit: usize) -> Result<Vec<ProfileRow>, HostError>;
    /// Bekannter Projektschluessel -> geprueft Root. Unbekannt oder ungueltig -> `None`.
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn resolve_project(&self, project_key: &str) -> Result<Option<ResolvedProject>, HostError>;
    /// Optional strictly non-creating resolution. The default is fail closed.
    fn supports_existing_project_assignment(&self) -> bool {
        false
    }
    /// A visible existing destination, never a create-on-lookup operation.
    ///
    /// # Errors
    /// Index/storage failures may be returned instead of a destination.
    fn resolve_existing_project(
        &self,
        _project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        Ok(None)
    }
    /// Geprueft Arbeitsordner einer Session: `project_root` aus der Meta, sonst `cwd`; muss
    /// existieren, kanonisch gleich sein und in den bekannten `project_root`s liegen
    /// (eingeschraenkt durch `share_roots`). Filtert NICHT nach leer. `None` = nur lesen.
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn workdir(&self, id: &SessionId) -> Result<Option<PathBuf>, HostError>;
    /// Verwaltung der Projekte mit eigenem Gedaechtnis; `None` = dieser Index kennt keine.
    fn project_memory(&self) -> Option<&dyn ProjectMemoryAuthority> {
        None
    }
    /// Wie [`Self::projects`], dazu Projekte mit eigenem Gedaechtnis.
    ///
    /// # Errors
    /// Wie [`Self::projects`].
    fn projects_with_isolated(&self, params: &ProjectsParams) -> Result<ProjectPage, HostError> {
        self.projects(params)
    }
    /// Wie [`Self::page`], dazu Sessions der eigenen Projektanteile.
    ///
    /// # Errors
    /// Wie [`Self::page`].
    fn page_with_isolated(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        self.page(params)
    }
    /// Wie [`Self::row`], dazu Sessions der eigenen Projektanteile.
    ///
    /// # Errors
    /// Wie [`Self::row`].
    fn row_with_isolated(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
        self.row(id)
    }
    /// Schluessel eines nutzbaren Projekts mit eigenem Gedaechtnis -> geprueft Root.
    /// Legt nie etwas an.
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn resolve_isolated_project(
        &self,
        _project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        Ok(None)
    }
    /// `Some` nur fuer eine Session, die an einen aktiven Projektanteil dieses Hosts
    /// gebunden ist.
    ///
    /// # Errors
    /// `HostError` bei Speicherfehlern.
    fn session_badge(&self, _id: &SessionId) -> Result<Option<ProjectMemoryBadge>, HostError> {
        Ok(None)
    }
    /// Bindet eine neue Session an den Projektanteil von `project`, bevor irgendetwas unter
    /// ihrer ID geschrieben wird. Ein gewoehnliches Projekt braucht keine Bindung.
    ///
    /// # Errors
    /// `HostError::Denied`, wenn das Projekt gerade nicht nutzbar ist.
    fn bind_new_session(
        &self,
        _id: &SessionId,
        _project: &ResolvedProject,
    ) -> Result<(), HostError> {
        Ok(())
    }
    /// Bindet eine Kopie an denselben Projektanteil wie ihre Quelle, bevor irgendetwas unter
    /// ihrer ID geschrieben wird. Ohne eigene Umsetzung wird eine gebundene Quelle abgelehnt.
    ///
    /// # Errors
    /// `HostError::Denied`, wenn die Quelle gebunden und ihr Anteil nicht nutzbar ist.
    fn bind_fork(&self, source: &SessionId, _new: &SessionId) -> Result<(), HostError> {
        match harw_session_store::session_part(self.sessions_root(), source) {
            Ok(None) => Ok(()),
            _ => Err(HostError::Denied(DENIED_PROJECT_MEMORY.into())),
        }
    }
}

/// Einstellungen des Teilens (aus `[session_listener]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareSettings {
    pub mode: ShareMode,
    /// Profil-Zeilen gehoeren zu diesem Tenant.
    pub tenant: TenantId,
    /// Legacy-Zeilen fuer Clients ohne Feature `projects` (Standard 100).
    pub legacy_rows: usize,
    /// Listener-Stufe (`[session_listener] tier`), fuer `ShareInfo.tier`.
    pub listener_tier: PermissionTier,
}

/// Was `SessionHost::open_with_profile` bekommt.
#[derive(Clone)]
pub struct ProfileShare {
    pub settings: ShareSettings,
    pub index: Arc<dyn ProfileIndex>,
}

const CURSOR_PREFIX: &str = "p1.";

/// Seiten-Cursor: undurchsichtig fuer Clients. Format `p1.<hex(utf8("<millis>|<key>"))>`.
#[must_use]
pub fn encode_cursor(at: jiff::Timestamp, key: &str) -> String {
    let payload = format!("{}|{key}", at.as_millisecond());
    let mut out = String::with_capacity(CURSOR_PREFIX.len() + payload.len() * 2);
    out.push_str(CURSOR_PREFIX);
    for byte in payload.as_bytes() {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    out
}

/// Umkehrung; falsches Format -> `None` (Host antwortet `HostError::Protocol("invalid cursor")`).
#[must_use]
pub fn decode_cursor(cursor: &str) -> Option<(jiff::Timestamp, String)> {
    let hex = cursor.strip_prefix(CURSOR_PREFIX)?;
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.is_ascii() {
        return None;
    }
    let raw = hex.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len() / 2);
    for pair in raw.as_chunks::<2>().0 {
        bytes.push((hex_value(pair[0])? << 4) | hex_value(pair[1])?);
    }
    let text = String::from_utf8(bytes).ok()?;
    let (millis, key) = text.split_once('|')?;
    let millis: i64 = millis.parse().ok()?;
    let at = jiff::Timestamp::from_millisecond(millis).ok()?;
    Some((at, key.to_owned()))
}

const fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'a' + (nibble - 10)) as char,
    }
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Anzeigetext fuer BUSY.
#[must_use]
pub fn busy_reason(holder: Option<HolderKind>) -> &'static str {
    match holder {
        Some(HolderKind::Tui) => "Läuft gerade in der TUI",
        Some(HolderKind::Job) => "Job läuft in der TUI",
        Some(HolderKind::Gateway) => "Läuft gerade auf dem Gateway",
        Some(HolderKind::Unknown) | None => "Session ist gerade belegt",
    }
}

/// Holder fuer die Leitung: nur `kind` und `since`, nie `pid`.
#[must_use]
pub fn wire_holder(holder: &LeaseHolder) -> HolderInfo {
    HolderInfo {
        kind: wire_holder_kind(holder.kind),
        since: holder.since,
    }
}

#[must_use]
pub fn wire_last_origin(origin: LastOrigin) -> WireLastOrigin {
    match origin {
        LastOrigin::Tui => WireLastOrigin::Tui,
        LastOrigin::Gateway => WireLastOrigin::Gateway,
        LastOrigin::Unknown => WireLastOrigin::Unknown,
    }
}

#[must_use]
pub fn wire_holder_kind(kind: HolderKind) -> WireHolderKind {
    match kind {
        HolderKind::Tui => WireHolderKind::Tui,
        HolderKind::Gateway => WireHolderKind::Gateway,
        HolderKind::Job => WireHolderKind::Job,
        HolderKind::Unknown => WireHolderKind::Unknown,
    }
}

/// Text fuer DENIED im Lese-Modus.
pub const DENIED_READ_ONLY: &str = "Gateway teilt nur lesend";
/// Text fuer DENIED bei einem Projektgedaechtnis, das gerade nicht nutzbar ist.
pub const DENIED_PROJECT_MEMORY: &str = "project memory is not available for this chat";
/// Text fuer DENIED ohne Teilen.
pub const DENIED_NOT_SHARED: &str = "Dieses Gateway teilt keine TUI-Sessions";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_origin_prefixes() {
        assert_eq!(
            ThreadOrigin::from_thread("cli-session:abc"),
            ThreadOrigin::Cli
        );
        assert_eq!(ThreadOrigin::from_thread("web:abc"), ThreadOrigin::Web);
        assert_eq!(
            ThreadOrigin::from_thread("cli-run-session:abc"),
            ThreadOrigin::Run
        );
        assert_eq!(
            ThreadOrigin::from_thread("gateway-telegram:1"),
            ThreadOrigin::Gateway
        );
        assert_eq!(
            ThreadOrigin::from_thread("session-host:x"),
            ThreadOrigin::Gateway
        );
        assert_eq!(ThreadOrigin::from_thread("anything"), ThreadOrigin::Other);
        assert_eq!(ThreadOrigin::from_thread(""), ThreadOrigin::Other);
        assert!(ThreadOrigin::Cli.is_continuable());
        for origin in [
            ThreadOrigin::Web,
            ThreadOrigin::Run,
            ThreadOrigin::Gateway,
            ThreadOrigin::Other,
        ] {
            assert!(!origin.is_continuable());
        }
    }

    #[test]
    fn cursor_round_trip_and_rejects_garbage() {
        let at = jiff::Timestamp::from_millisecond(1_764_000_000_123).expect("timestamp");
        let key = "01ABCDEF|with-pipe-ü";
        let cursor = encode_cursor(at, key);
        assert!(cursor.starts_with("p1."));
        assert_eq!(decode_cursor(&cursor), Some((at, key.to_owned())));

        for garbage in [
            "",
            "p1.",
            "p1.zz",
            "p1.abc",
            "p2.31",
            "31327c6b",
            "p1.6e6f2d70697065",
            "p1.61|62",
            "p1.ff",
        ] {
            assert_eq!(decode_cursor(garbage), None, "{garbage}");
        }
    }

    #[test]
    fn wire_holder_never_carries_pid() {
        let since = jiff::Timestamp::from_millisecond(1_764_000_000_000).expect("timestamp");
        let holder = LeaseHolder {
            kind: HolderKind::Tui,
            pid: 424_242,
            since,
        };
        let info = wire_holder(&holder);
        assert_eq!(info.kind, WireHolderKind::Tui);
        assert_eq!(info.since, since);
        let json = serde_json::to_string(&info).expect("serialize");
        assert!(!json.contains("pid"), "{json}");
        assert!(!json.contains("424242"), "{json}");
    }

    #[test]
    fn busy_reason_texts() {
        assert_eq!(
            busy_reason(Some(HolderKind::Tui)),
            "Läuft gerade in der TUI"
        );
        assert_eq!(busy_reason(Some(HolderKind::Job)), "Job läuft in der TUI");
        assert_eq!(
            busy_reason(Some(HolderKind::Gateway)),
            "Läuft gerade auf dem Gateway"
        );
        assert_eq!(
            busy_reason(Some(HolderKind::Unknown)),
            "Session ist gerade belegt"
        );
        assert_eq!(busy_reason(None), "Session ist gerade belegt");
    }

    /// An index that relies on every default of the trait.
    struct PlainIndex(PathBuf);

    impl ProfileIndex for PlainIndex {
        fn sessions_root(&self) -> &Path {
            &self.0
        }
        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Err(HostError::NotFound)
        }
        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            Err(HostError::NotFound)
        }
        fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(None)
        }
        fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
            Ok(Vec::new())
        }
        fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
            Ok(None)
        }
        fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(None)
        }
    }

    #[test]
    fn default_fork_binding_refuses_a_bound_or_unreadable_source() {
        let state = tempfile::tempdir().expect("state directory");
        let index = PlainIndex(state.path().to_path_buf());
        let (ordinary, bound) = (SessionId::new(), SessionId::new());
        let new = SessionId::new();
        assert!(index.bind_fork(&ordinary, &new).is_ok());

        let part = harw_session_store::PartId::parse(&"a".repeat(64)).expect("part id");
        harw_session_store::bind_session(state.path(), &bound, &part).expect("bind session");
        assert!(matches!(
            index.bind_fork(&bound, &new),
            Err(HostError::Denied(text)) if text == DENIED_PROJECT_MEMORY
        ));
        assert!(index.project_memory().is_none());
        assert!(matches!(index.session_badge(&bound), Ok(None)));
    }
}
