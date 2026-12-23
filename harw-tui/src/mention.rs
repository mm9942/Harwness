//! `@`-Erwähnungen in Chat-Eingaben: Rollen-Hinweise und Dateianhänge.
//!
//! # Verantwortung
//! - [`classify_mention`] unterscheidet `@rolle` (bekannte Agentenrolle) von
//!   `@pfad` (Datei im Projekt).
//! - [`expand_authorized_mentions`] snapshots mentioned files separately from
//!   the original user text as bounded JSON data.
//! - [`role_mention_text`] formuliert `@rolle text` als *Bitte* an die UIA, an
//!   diese Rolle zu delegieren (kein direktes Routing).
//! - [`scan_mention_candidates`] liefert Dateikandidaten für das
//!   Erwähnungs-Popup (`mention_popup.rs`).
//!
//! # Sicherheitsregeln für Dateianhänge
//! - Jeder Pfad wird kanonisiert und muss unter der *kanonischen*
//!   Projektwurzel liegen — `..`-Traversal und Symlinks nach außen werden
//!   abgelehnt.
//! - Gelesen wird relativ zum einmal geöffneten Wurzel-Deskriptor, ohne
//!   Symlinks erneut zu verfolgen. Die geprüfte Dateiversion muss vor und
//!   nach dem begrenzten Lesen identisch sein.
//! - Sperrliste: `.env*`, `*.pem`, `*.key`, `id_*` sowie alles unter `.git/`
//!   (geprüft auf dem getippten *und* dem aufgelösten Pfad, damit ein
//!   harmlos benannter Symlink auf `.env` nicht durchrutscht).
//! - Schnappschüsse lesen relativ zum geöffneten Projektverzeichnis, ohne
//!   beim Öffnen Symlinks zu folgen. Reguläre Dateien mit mehreren Hardlinks
//!   werden abgelehnt, ebenso Binärdateien und ungültiges UTF-8.
//! - Größen- und Anzahlgrenzen aus [`MentionLimits`].
//!
//! Alle Ablehnungen tragen einen deutschen Grund und landen in
//! [`ExpandedChat::rejected`]; der Aufrufer zeigt sie dem Nutzer an.
//!
//! # Fehlertypen
//! Keine — alle Funktionen sind infallibel; Probleme werden als Ablehnung
//! bzw. [`MentionTarget::Unknown`] gemeldet.

use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

// ---------------------------------------------------------------------------
// Öffentliche Typen
// ---------------------------------------------------------------------------

/// Ergebnis der Klassifikation eines `@`-Tokens.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MentionTarget {
    /// Eine reguläre Datei im Projekt; enthält den **kanonischen** absoluten
    /// Pfad (garantiert unter der kanonischen Projektwurzel).
    File(PathBuf),
    /// Eine bekannte Agentenrolle; enthält den Rollennamen in der
    /// Schreibweise der übergebenen Rollenliste.
    Role(String),
    /// Weder bekannte Rolle noch zulässige Datei im Projekt.
    Unknown,
}

/// Obergrenzen für Dateianhänge per `@pfad`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MentionLimits {
    /// Maximale Größe einer einzelnen Datei in Bytes.
    pub max_file_bytes: usize,
    /// Maximale Summe aller angehängten Dateien in Bytes.
    pub max_total_bytes: usize,
    /// Maximale Anzahl angehängter Dateien je Nachricht.
    pub max_files: usize,
}

impl Default for MentionLimits {
    /// 64 KiB je Datei, 256 KiB gesamt, höchstens 8 Dateien.
    fn default() -> Self {
        Self {
            max_file_bytes: harw_core::attachments::MAX_FILE_BYTES,
            max_total_bytes: harw_core::attachments::MAX_TOTAL_BYTES,
            max_files: harw_core::attachments::MAX_FILES,
        }
    }
}

/// Ergebnis von [`expand_authorized_mentions`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ExpandedChat {
    /// Original user text, never modified by file retrieval.
    pub text: String,
    /// Host-built snapshot for TurnInput::file_context. No upload IDs are
    /// fabricated for local workspace files.
    pub file_context: String,
    /// Kanonische Pfade der angehängten Dateien (Reihenfolge des Auftretens,
    /// ohne Duplikate).
    pub attached: Vec<PathBuf>,
    /// Abgelehnte Erwähnungen als `(token, grund)`; `token` ohne führendes `@`.
    pub rejected: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// Klassifikation
// ---------------------------------------------------------------------------

/// Klassifiziert ein `@`-Token (mit oder ohne führendes `@`).
///
/// # Beschreibung
/// Eine exakte (case-insensitive) Übereinstimmung mit einem Eintrag aus
/// `roles` hat Vorrang; eine Datei, die wie eine Rolle heißt, lässt sich über
/// `./name` erwähnen. Sonst wird das Token als Pfad relativ zu `root`
/// aufgelöst und nur dann als [`MentionTarget::File`] gemeldet, wenn alle
/// Sicherheitsregeln (Wurzel, Sperrliste, reguläre Datei) erfüllt sind.
/// Größe und Inhalt prüft erst [`expand_authorized_mentions`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn classify_mention(token: &str, root: &Path, roles: &[&str]) -> MentionTarget {
    let token = token.strip_prefix('@').unwrap_or(token);
    if token.is_empty() {
        return MentionTarget::Unknown;
    }
    if let Some(role) = roles.iter().find(|role| role.eq_ignore_ascii_case(token)) {
        return MentionTarget::Role((*role).to_owned());
    }
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return MentionTarget::Unknown;
    };
    match resolve_file(token, &canonical_root) {
        Ok(resolved) => MentionTarget::File(resolved.canonical),
        Err(_) => MentionTarget::Unknown,
    }
}

// ---------------------------------------------------------------------------
// Rollen-Erwähnung
// ---------------------------------------------------------------------------

/// Formuliert `@rolle body` als Delegationsbitte an die UIA.
///
/// Der Text macht ausdrücklich klar, dass es sich um einen *Wunsch* handelt:
/// Die UIA entscheidet selbst, ob und wie sie an die Rolle delegiert — die
/// TUI routet nicht direkt an einen Agenten.
pub(crate) fn role_mention_text(role: &str, body: &str) -> String {
    let body = body.trim();
    let body = if body.is_empty() {
        "(kein weiterer Text)"
    } else {
        body
    };
    format!(
        "[Delegationswunsch an Rolle „{role}“]\n\
         Bitte delegiere die folgende Anfrage an einen Agenten der Rolle „{role}“. \
         Dies ist eine Bitte des Nutzers an dich (UIA), kein direktes Routing: \
         Du entscheidest, ob und wie du delegierst, und berichtest das Ergebnis.\n\n\
         {body}"
    )
}

// ---------------------------------------------------------------------------
// Dateianhänge
// ---------------------------------------------------------------------------

/// Hängt alle per `@pfad` erwähnten Dateien an `text` an.
///
/// # Beschreibung
/// Ein Erwähnungs-Token beginnt mit `@` am Textanfang oder nach Leerraum und
/// endet am nächsten Leerraum. Satzzeichen am Ende (`,;:!?)"'.`) werden
/// abgeschnitten, falls das ungekürzte Token nicht auflösbar ist. Tokens ohne
/// `/` und `.`, die nicht existieren (z. B. `@uia` oder `@jemand`), gelten
/// nicht als Dateiversuch und werden stillschweigend ignoriert; alle anderen
/// nicht anhängbaren Tokens landen mit Grund in [`ExpandedChat::rejected`].
///
/// The original user text is retained verbatim. Each successfully read file
/// is represented by its workspace-relative path, byte count, content
/// digest and full UTF-8 snapshot. Replay uses that snapshot, not a reread.
/// The core applies the common untrusted-data framing when projecting history.
///
#[cfg(test)]
pub(crate) fn expand_file_mentions(text: &str, root: &Path, limits: MentionLimits) -> ExpandedChat {
    expand_inner(text, root, limits, None)
}

pub(crate) fn expand_authorized_mentions(
    text: &str,
    root: &Path,
    limits: MentionLimits,
    access: &harw_core::attachments::WorkspaceFileAccess,
) -> ExpandedChat {
    let mut expanded = expand_inner(text, root, limits, Some(access));
    if !expanded.file_context.is_empty() {
        if let Some(scoped) = access.bind(&expanded.file_context) {
            expanded.file_context = scoped;
        } else {
            expanded.file_context.clear();
            expanded.attached.clear();
            expanded
                .rejected
                .push(("file".to_owned(), "Dateidaten ungültig".to_owned()));
        }
    }
    expanded
}

fn expand_inner(
    text: &str,
    root: &Path,
    limits: MentionLimits,
    access: Option<&harw_core::attachments::WorkspaceFileAccess>,
) -> ExpandedChat {
    let mut out = ExpandedChat {
        text: text.to_owned(),
        ..ExpandedChat::default()
    };
    let tokens = mention_tokens(text);
    if tokens.is_empty() {
        return out;
    }
    let workspace = match MentionWorkspace::open(root) {
        Ok(workspace) => workspace,
        Err(reason) => {
            for token in tokens {
                if looks_like_path(token) {
                    out.rejected.push((token.to_owned(), reason.clone()));
                }
            }
            return out;
        }
    };

    if let Some(access) = access {
        let allowed = workspace
            .root
            .metadata()
            .is_ok_and(|opened| access.permits(&workspace.canonical_root, &opened));
        if !allowed {
            for token in tokens {
                if looks_like_path(token) {
                    out.rejected
                        .push((token.to_owned(), "Arbeitsbereich wurde geändert".to_owned()));
                }
            }
            return out;
        }
    }
    let mut total_bytes = 0usize;
    let mut snapshots = Vec::new();
    for token in tokens {
        let full = token.strip_prefix("full:");
        let resolved = match resolve_with_trim(full.unwrap_or(token), &workspace.canonical_root) {
            Ok(resolved) => resolved,
            Err(ResolveError::NotFound | ResolveError::Unreadable) if !looks_like_path(token) => {
                continue;
            }
            Err(error) => {
                out.rejected.push((token.to_owned(), error.reason_de()));
                continue;
            }
        };
        if out.attached.contains(&resolved.canonical) {
            continue;
        }
        if out.attached.len() >= limits.max_files {
            out.rejected.push((
                token.to_owned(),
                format!(
                    "Höchstzahl von {} angehängten Dateien erreicht",
                    limits.max_files
                ),
            ));
            continue;
        }
        let limit = if full.is_some() {
            limits.max_total_bytes.saturating_sub(total_bytes)
        } else {
            limits.max_file_bytes
        };
        let content = match workspace.read_text_capped(&resolved, limit) {
            Ok(content) => content,
            Err(reason) => {
                out.rejected.push((token.to_owned(), reason));
                continue;
            }
        };
        if total_bytes.saturating_add(content.len()) > limits.max_total_bytes {
            out.rejected.push((
                token.to_owned(),
                format!(
                    "Gesamtgrenze von {} Bytes für Anhänge überschritten",
                    limits.max_total_bytes
                ),
            ));
            continue;
        }
        total_bytes += content.len();
        snapshots.push(serde_json::json!({
            "path": resolved.relative,
            "size_bytes": content.len(),
            "full": full.is_some(),
            "content_digest": harw_types::ContentDigest::of(content.as_bytes()).to_string(),
            "utf8_text": content,
        }));
        out.attached.push(resolved.canonical);
    }
    if !snapshots.is_empty() {
        out.file_context = serde_json::Value::Array(snapshots).to_string();
    }
    out
}

// ---------------------------------------------------------------------------
// Kandidaten für das Popup
// ---------------------------------------------------------------------------

/// Sammelt bis zu `cap` Dateipfade (relativ, `/`-getrennt, sortiert) unter
/// `root` als Kandidaten für das Erwähnungs-Popup.
///
/// # Beschreibung
/// Breitensuche mit `std::fs` (das Crate hängt nicht an `ignore`):
/// versteckte Einträge (`.`-Präfix), `target/` und `node_modules/` werden
/// übersprungen, Symlinks nicht verfolgt und gesperrte Dateien (siehe
/// Modul-Doku) ausgelassen. Zusätzlich begrenzt ein Besuchsbudget die
/// Laufzeit in sehr großen Bäumen.
pub(crate) fn scan_mention_candidates(root: &Path, cap: usize) -> Vec<String> {
    let mut found = Vec::new();
    if cap == 0 {
        return found;
    }
    let visit_budget = cap.saturating_mul(50).max(10_000);
    let mut visited = 0usize;
    let mut queue: VecDeque<(PathBuf, String)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), String::new()));

    'walk: while let Some((dir, prefix)) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<(String, fs::FileType)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let file_type = entry.file_type().ok()?;
                Some((name, file_type))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, file_type) in entries {
            visited += 1;
            if visited > visit_budget {
                break 'walk;
            }
            if name.starts_with('.') {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if file_type.is_dir() {
                if name == "target" || name == "node_modules" {
                    continue;
                }
                queue.push_back((dir.join(&name), rel));
            } else if file_type.is_file() && !is_denied_name(&name) {
                found.push(rel);
                if found.len() >= cap {
                    break 'walk;
                }
            }
        }
    }
    found.sort();
    found
}

// ---------------------------------------------------------------------------
// Interne Hilfen
// ---------------------------------------------------------------------------

/// Erfolgreich aufgelöste Datei.
struct ResolvedFile {
    canonical: PathBuf,
    /// Native path components are authority; the String is display metadata.
    relative_path: PathBuf,
    /// Pfad relativ zur kanonischen Wurzel, `/`-getrennt.
    relative: String,
    version: FileVersion,
}

/// Identity and modification witness of the file actually selected by resolution.
/// The immutable replay digest is computed from the bytes read from this version.
#[derive(Debug, PartialEq, Eq)]
struct FileVersion {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64, u64),
}

impl FileVersion {
    fn of(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            unix: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
                metadata.nlink(),
            ),
        }
    }
}

/// The authority for this expansion is a directory handle, never a later
/// pathname lookup. Canonicalization supplies display/denylist information;
/// it does not authorize an ordinary File::open of the canonical pathname.
struct MentionWorkspace {
    canonical_root: PathBuf,
    root: fs::File,
}

impl MentionWorkspace {
    fn open(selected_root: &Path) -> Result<Self, String> {
        let before = fs::metadata(selected_root)
            .map_err(|error| format!("Projektwurzel nicht lesbar: {error}"))?;
        let canonical_root = fs::canonicalize(selected_root)
            .map_err(|error| format!("Projektwurzel nicht auflösbar: {error}"))?;
        Self::open_selected(&canonical_root, &before)
    }

    fn open_selected(canonical_root: &Path, before: &fs::Metadata) -> Result<Self, String> {
        #[cfg(unix)]
        let root = {
            use std::os::fd::AsFd;
            // Pin a trusted filesystem-root descriptor, then resolve every
            // canonical component without following a substituted ancestor.
            let filesystem_root = harw_fsutil::open_dir_nofollow(Path::new("/"))
                .map_err(|error| format!("Dateisystemwurzel nicht lesbar: {error}"))?;
            let relative = canonical_root
                .strip_prefix("/")
                .map_err(|_| "Projektwurzel ist nicht absolut".to_owned())?;
            let relative = if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            };
            harw_fsutil::open_beneath(
                filesystem_root.as_fd(),
                relative,
                harw_fsutil::OpenMode::read_only(),
            )
            .map_err(|error| format!("Projektwurzel nicht sicher zu öffnen: {error}"))?
        };
        #[cfg(not(unix))]
        let root: fs::File = return Err(
            "Sicheres descriptor-relatives Lesen ist auf dieser Plattform nicht verfügbar"
                .to_owned(),
        );
        let opened = root
            .metadata()
            .map_err(|error| format!("Projektwurzel nicht lesbar: {error}"))?;
        if !before.is_dir()
            || !opened.is_dir()
            || FileVersion::of(before) != FileVersion::of(&opened)
        {
            return Err("Projektwurzel wurde während des Öffnens verändert".to_owned());
        }
        Ok(Self {
            canonical_root: canonical_root.to_owned(),
            root,
        })
    }

    /// Opens `resolved` below the pinned root and checks that it is still the
    /// selected version.
    fn open_file(&self, resolved: &ResolvedFile) -> Result<fs::File, String> {
        #[cfg(unix)]
        let file = {
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;
            let current = fs::symlink_metadata(&self.canonical_root)
                .map_err(|error| format!("Projektwurzel nicht lesbar: {error}"))?;
            let pinned = self
                .root
                .metadata()
                .map_err(|error| format!("Projektwurzel nicht lesbar: {error}"))?;
            if !current.is_dir() || (current.dev(), current.ino()) != (pinned.dev(), pinned.ino()) {
                return Err("Projektwurzel wurde ersetzt".to_owned());
            }
            harw_fsutil::open_beneath(
                self.root.as_fd(),
                &resolved.relative_path,
                harw_fsutil::OpenMode::read_only(),
            )
            .map_err(|error| format!("Dateipfad wurde verändert oder ist nicht lesbar: {error}"))?
        };
        #[cfg(not(unix))]
        let file: fs::File = return Err(
            "Sicheres descriptor-relatives Lesen ist auf dieser Plattform nicht verfügbar"
                .to_owned(),
        );

        let before = file
            .metadata()
            .map_err(|error| format!("nicht lesbar: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if before.nlink() != 1 {
                return Err("keine reguläre Datei mit genau einem Hardlink".to_owned());
            }
        }
        if !before.is_file() || FileVersion::of(&before) != resolved.version {
            return Err("Datei wurde nach der Auswahl verändert".to_owned());
        }
        Ok(file)
    }

    fn read_text_capped(
        &self,
        resolved: &ResolvedFile,
        max_bytes: usize,
    ) -> Result<String, String> {
        let mut file = self.open_file(resolved)?;
        let content = read_text_capped(&mut file, max_bytes)?;
        let after = file
            .metadata()
            .map_err(|error| format!("nicht lesbar: {error}"))?;
        if FileVersion::of(&after) != resolved.version {
            return Err("Datei wurde während des Lesens verändert".to_owned());
        }
        Ok(content)
    }
}

/// Why [`open_mention`] opened nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MentionError {
    NotFound,
    OutsideRoot,
    Denied,
    /// No regular file, changed, or not readable.
    Unreadable,
}

/// A mentioned file, opened under the rules of this module.
pub(crate) struct OpenedMention {
    pub(crate) canonical: PathBuf,
    /// Relative to the root, for display.
    pub(crate) relative: String,
    pub(crate) size: u64,
    pub(crate) file: fs::File,
    version: FileVersion,
}

impl OpenedMention {
    /// Whether the opened file is still the version that was selected.
    pub(crate) fn unchanged(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|metadata| FileVersion::of(&metadata) == self.version)
    }
}

/// Opens the file `token` names below `root`. Reads no content.
pub(crate) fn open_mention(token: &str, root: &Path) -> Result<OpenedMention, MentionError> {
    let workspace = MentionWorkspace::open(root).map_err(|_| MentionError::Unreadable)?;
    let resolved =
        resolve_with_trim(token, &workspace.canonical_root).map_err(|error| match error {
            ResolveError::NotFound => MentionError::NotFound,
            ResolveError::OutsideRoot => MentionError::OutsideRoot,
            ResolveError::Denied => MentionError::Denied,
            ResolveError::NotRegularFile | ResolveError::Unreadable => MentionError::Unreadable,
        })?;
    let file = workspace
        .open_file(&resolved)
        .map_err(|_| MentionError::Unreadable)?;
    Ok(OpenedMention {
        canonical: resolved.canonical,
        relative: resolved.relative,
        size: resolved.version.len,
        file,
        version: resolved.version,
    })
}

/// Gründe, warum ein Token nicht als Datei auflösbar ist.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolveError {
    NotFound,
    OutsideRoot,
    Denied,
    NotRegularFile,
    /// Vorhanden oder nicht: die Zugriffsrechte verbieten die Prüfung.
    Unreadable,
}

impl ResolveError {
    fn reason_de(&self) -> String {
        match self {
            Self::NotFound => "Datei nicht gefunden".to_owned(),
            Self::OutsideRoot => "Pfad liegt außerhalb des Projektverzeichnisses".to_owned(),
            Self::Denied => {
                "Datei ist gesperrt (Geheimnis/Schlüssel oder .git-Verzeichnis)".to_owned()
            }
            Self::NotRegularFile => "keine reguläre Datei".to_owned(),
            Self::Unreadable => "Datei ist nicht lesbar (Zugriff verweigert)".to_owned(),
        }
    }
}

/// Nur fehlende Rechte sind `Unreadable`. Überlange oder sonderbare `@`-Tokens
/// lösen andere Fehler aus und bleiben `NotFound`, also gewöhnlicher Text.
fn resolve_error(error: &std::io::Error) -> ResolveError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => ResolveError::Unreadable,
        _ => ResolveError::NotFound,
    }
}

/// Satzzeichen, die am Tokenende abgeschnitten werden dürfen.
const TRAILING_PUNCTUATION: &[char] = &[',', ';', ':', '!', '?', ')', '"', '\'', '.'];

/// Liefert alle `@`-Tokens (ohne `@`) in Auftretensreihenfolge.
pub(crate) fn mention_tokens(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .filter_map(|word| word.strip_prefix('@'))
        .filter(|token| !token.is_empty())
        .collect()
}

/// `true`, wenn das Token nach einem Pfad aussieht (enthält `/` oder `.`).
pub(crate) fn looks_like_path(token: &str) -> bool {
    token.contains('/') || token.contains('.')
}

/// Löst `token` auf; scheitert das, wird ein um Satzzeichen gekürztes Token
/// versucht. Der Fehler des ungekürzten Tokens hat Vorrang, außer er ist
/// `NotFound`.
fn resolve_with_trim(token: &str, canonical_root: &Path) -> Result<ResolvedFile, ResolveError> {
    match resolve_file(token, canonical_root) {
        Ok(resolved) => Ok(resolved),
        Err(ResolveError::NotFound) => {
            let trimmed = token.trim_end_matches(TRAILING_PUNCTUATION);
            if trimmed.is_empty() || trimmed == token {
                Err(ResolveError::NotFound)
            } else {
                resolve_file(trimmed, canonical_root)
            }
        }
        Err(other) => Err(other),
    }
}

/// Kernprüfung: Sperrliste (lexikalisch), Kanonisierung, Wurzel-Präfix,
/// Sperrliste (aufgelöst), reguläre Datei.
fn resolve_file(token: &str, canonical_root: &Path) -> Result<ResolvedFile, ResolveError> {
    let typed = Path::new(token);
    if is_denied_path(typed) {
        return Err(ResolveError::Denied);
    }
    let joined = canonical_root.join(typed);
    let canonical = fs::canonicalize(&joined).map_err(|error| resolve_error(&error))?;
    let Ok(relative) = canonical.strip_prefix(canonical_root) else {
        return Err(ResolveError::OutsideRoot);
    };
    if is_denied_path(relative) {
        return Err(ResolveError::Denied);
    }
    let metadata = fs::metadata(&canonical).map_err(|error| resolve_error(&error))?;
    if !metadata.is_file() {
        return Err(ResolveError::NotRegularFile);
    }
    let relative_path = relative.to_owned();
    let relative = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    Ok(ResolvedFile {
        canonical,
        relative_path,
        relative,
        version: FileVersion::of(&metadata),
    })
}

/// `true`, wenn irgendeine Komponente `.git` ist oder der Dateiname auf der
/// Sperrliste steht.
fn is_denied_path(path: &Path) -> bool {
    let mut last = None;
    for component in path.components() {
        if let Component::Normal(part) = component {
            let part = part.to_string_lossy();
            if part == ".git" {
                return true;
            }
            last = Some(part.into_owned());
        }
    }
    last.is_some_and(|name| is_denied_name(&name))
}

/// Sperrliste für Dateinamen: `.env*`, `*.pem`, `*.key`, `id_*`.
fn is_denied_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(".env")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.starts_with("id_")
}

/// Liest höchstens `max_bytes + 1` Bytes und prüft Größe, NUL-Bytes und UTF-8.
fn read_text_capped(file: &mut fs::File, max_bytes: usize) -> Result<String, String> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("nicht lesbar: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("Datei zu groß (Grenze {max_bytes} Bytes je Datei)"));
    }
    if bytes.contains(&0) {
        return Err("Binärdatei wird nicht angehängt".to_owned());
    }
    String::from_utf8(bytes).map_err(|_| "kein gültiges UTF-8".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn project() -> TestResult<tempfile::TempDir> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        fs::create_dir_all(dir.path().join("src")).map_err(ctx("mkdir src"))?;
        fs::write(dir.path().join("src/lib.rs"), "fn main() {}\n").map_err(ctx("write lib"))?;
        fs::write(dir.path().join("README.md"), "Hallo").map_err(ctx("write readme"))?;
        Ok(dir)
    }

    fn reason_for<'a>(out: &'a ExpandedChat, token: &str) -> TestResult<&'a str> {
        out.rejected
            .iter()
            .find(|(t, _)| t == token)
            .map(|(_, reason)| reason.as_str())
            .ok_or(TestError::Unexpected(format!(
                "keine Ablehnung für {token}: {:?}",
                out.rejected
            )))
    }

    #[test]
    fn attaches_file_separately_from_user_text() -> TestResult {
        let dir = project()?;
        let out = expand_file_mentions(
            "Schau dir @src/lib.rs an, bitte.",
            dir.path(),
            MentionLimits::default(),
        );
        assert_eq!(out.attached.len(), 1);
        assert!(out.rejected.is_empty(), "{:?}", out.rejected);
        assert_eq!(out.text, "Schau dir @src/lib.rs an, bitte.");
        let snapshots: serde_json::Value =
            serde_json::from_str(&out.file_context).map_err(ctx("snapshot JSON"))?;
        assert_eq!(snapshots[0]["path"], "src/lib.rs");
        let body = snapshots[0]["utf8_text"]
            .as_str()
            .ok_or_else(|| TestError::Unexpected("missing file snapshot".to_owned()))?;
        assert_eq!(body.trim_end(), "fn main() {}");
        assert_eq!(
            snapshots[0]["content_digest"],
            harw_types::ContentDigest::of(body.as_bytes()).to_string(),
        );
        Ok(())
    }

    #[test]
    fn full_file_request_uses_the_shared_budget_without_partial_or_binary_content() -> TestResult {
        let dir = project()?;
        let limits = MentionLimits {
            max_files: 3,
            max_file_bytes: 4,
            max_total_bytes: 12,
        };
        fs::write(dir.path().join("exact.txt"), "ä".repeat(6)).map_err(ctx("exact file"))?;
        fs::write(dir.path().join("big.txt"), "x".repeat(13)).map_err(ctx("large file"))?;
        fs::write(dir.path().join("binary.txt"), b"a\0b").map_err(ctx("binary file"))?;
        let small = expand_file_mentions("@exact.txt", dir.path(), limits);
        assert!(small.attached.is_empty());
        let explicit = expand_file_mentions("@full:exact.txt @README.md", dir.path(), limits);
        assert_eq!(explicit.attached.len(), 1);
        let snapshot: serde_json::Value =
            serde_json::from_str(&explicit.file_context).map_err(ctx("full snapshot"))?;
        assert_eq!(snapshot[0]["utf8_text"], "ä".repeat(6));
        assert_eq!(snapshot[0]["size_bytes"], 12);
        assert_eq!(snapshot[0]["full"], true);
        let denied = expand_file_mentions("@full:big.txt @full:binary.txt", dir.path(), limits);
        assert_eq!(denied.rejected.len(), 2);
        assert!(denied.attached.is_empty());
        assert!(denied.file_context.is_empty());
        Ok(())
    }

    #[test]
    fn trailing_punctuation_is_trimmed_and_duplicates_skipped() -> TestResult {
        let dir = project()?;
        let out = expand_file_mentions(
            "@README.md, und nochmal @README.md.",
            dir.path(),
            MentionLimits::default(),
        );
        assert_eq!(out.attached.len(), 1);
        let snapshots: serde_json::Value =
            serde_json::from_str(&out.file_context).map_err(ctx("snapshot JSON"))?;
        assert_eq!(snapshots[0]["path"], "README.md");
        assert_eq!(
            snapshots[0]["utf8_text"].as_str().map(str::trim_end),
            Some("Hallo")
        );
        Ok(())
    }

    #[test]
    fn rejects_parent_traversal() -> TestResult {
        let outer = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let root = outer.path().join("proj");
        fs::create_dir_all(&root).map_err(ctx("mkdir"))?;
        fs::write(outer.path().join("secret.txt"), "geheim").map_err(ctx("write"))?;
        let out = expand_file_mentions("@../secret.txt", &root, MentionLimits::default());
        assert!(out.attached.is_empty());
        assert!(reason_for(&out, "../secret.txt")?.contains("außerhalb"));
        assert!(!out.text.contains("geheim"));
        assert!(!out.file_context.contains("geheim"));
        assert_eq!(
            classify_mention("@../secret.txt", &root, &[]),
            MentionTarget::Unknown
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() -> TestResult {
        let outer = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let root = outer.path().join("proj");
        fs::create_dir_all(&root).map_err(ctx("mkdir"))?;
        fs::write(outer.path().join("secret.txt"), "geheim").map_err(ctx("write"))?;
        std::os::unix::fs::symlink(outer.path().join("secret.txt"), root.join("link.txt"))
            .map_err(ctx("symlink file"))?;
        std::os::unix::fs::symlink(outer.path(), root.join("outdir"))
            .map_err(ctx("symlink dir"))?;
        let out = expand_file_mentions(
            "@link.txt @outdir/secret.txt",
            &root,
            MentionLimits::default(),
        );
        assert!(out.attached.is_empty());
        assert!(reason_for(&out, "link.txt")?.contains("außerhalb"));
        assert!(reason_for(&out, "outdir/secret.txt")?.contains("außerhalb"));
        assert!(!out.text.contains("geheim"));
        assert!(!out.file_context.contains("geheim"));
        assert_eq!(
            classify_mention("link.txt", &root, &[]),
            MentionTarget::Unknown
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_denied_file_inside_root_is_rejected() -> TestResult {
        let dir = project()?;
        fs::write(dir.path().join(".env"), "TOKEN=1").map_err(ctx("write env"))?;
        std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("harmlos.txt"))
            .map_err(ctx("symlink"))?;
        let out = expand_file_mentions("@harmlos.txt", dir.path(), MentionLimits::default());
        assert!(out.attached.is_empty());
        assert!(reason_for(&out, "harmlos.txt")?.contains("gesperrt"));
        Ok(())
    }

    #[test]
    fn denylist_blocks_secrets_and_git() -> TestResult {
        let dir = project()?;
        fs::create_dir_all(dir.path().join(".git")).map_err(ctx("mkdir git"))?;
        for name in [
            ".env",
            ".env.local",
            "server.pem",
            "tls.key",
            "id_ed25519",
            ".git/config",
        ] {
            fs::write(dir.path().join(name), "x").map_err(ctx("write denied"))?;
        }
        let out = expand_file_mentions(
            "@.env @.env.local @server.pem @tls.key @id_ed25519 @.git/config",
            dir.path(),
            MentionLimits::default(),
        );
        assert!(out.attached.is_empty());
        assert_eq!(out.rejected.len(), 6, "{:?}", out.rejected);
        for (_, reason) in &out.rejected {
            assert!(reason.contains("gesperrt"), "{reason}");
        }
        Ok(())
    }

    #[test]
    fn rejects_binary_and_invalid_utf8() -> TestResult {
        let dir = project()?;
        fs::write(dir.path().join("bild.bin"), [0x89, 0x50, 0x00, 0x01]).map_err(ctx("bin"))?;
        fs::write(dir.path().join("latin1.txt"), [0x48, 0xE4, 0x6C]).map_err(ctx("latin"))?;
        let out = expand_file_mentions(
            "@bild.bin @latin1.txt",
            dir.path(),
            MentionLimits::default(),
        );
        assert!(out.attached.is_empty());
        assert!(reason_for(&out, "bild.bin")?.contains("Binär"));
        assert!(reason_for(&out, "latin1.txt")?.contains("UTF-8"));
        Ok(())
    }

    #[test]
    fn enforces_size_total_and_count_caps() -> TestResult {
        let dir = project()?;
        for i in 0..4 {
            fs::write(dir.path().join(format!("f{i}.txt")), "0123456789")
                .map_err(ctx("write f"))?;
        }
        fs::write(dir.path().join("gross.txt"), "x".repeat(50)).map_err(ctx("gross"))?;
        let limits = MentionLimits {
            max_file_bytes: 20,
            max_total_bytes: 25,
            max_files: 3,
        };
        let out = expand_file_mentions("@gross.txt @f0.txt @f1.txt @f2.txt", dir.path(), limits);
        assert!(reason_for(&out, "gross.txt")?.contains("zu groß"));
        assert!(reason_for(&out, "f2.txt")?.contains("Gesamtgrenze"));
        assert_eq!(out.attached.len(), 2);

        let limits = MentionLimits {
            max_file_bytes: 20,
            max_total_bytes: 1000,
            max_files: 2,
        };
        let out = expand_file_mentions("@f0.txt @f1.txt @f2.txt @f3.txt", dir.path(), limits);
        assert_eq!(out.attached.len(), 2);
        assert!(reason_for(&out, "f2.txt")?.contains("Höchstzahl"));
        assert!(reason_for(&out, "f3.txt")?.contains("Höchstzahl"));
        Ok(())
    }

    #[test]
    fn default_limits_match_contract() {
        let limits = MentionLimits::default();
        assert_eq!(limits.max_file_bytes, 64 * 1024);
        assert_eq!(limits.max_total_bytes, 256 * 1024);
        assert_eq!(limits.max_files, 8);
    }

    #[test]
    fn non_path_tokens_are_ignored_but_missing_paths_rejected() -> TestResult {
        let dir = project()?;
        let out = expand_file_mentions(
            "Hallo @jemand, mail an a@b.de, siehe @fehlt.rs",
            dir.path(),
            MentionLimits::default(),
        );
        assert!(out.attached.is_empty());
        assert_eq!(out.rejected.len(), 1, "{:?}", out.rejected);
        assert!(reason_for(&out, "fehlt.rs")?.contains("nicht gefunden"));
        Ok(())
    }

    #[test]
    fn classifies_role_vs_file() -> TestResult {
        let dir = project()?;
        fs::write(dir.path().join("explorer"), "datei").map_err(ctx("write"))?;
        let roles = ["explorer", "research"];
        assert_eq!(
            classify_mention("@Research", dir.path(), &roles),
            MentionTarget::Role("research".to_owned())
        );
        // Rolle hat Vorrang; `./explorer` erreicht die gleichnamige Datei.
        assert_eq!(
            classify_mention("explorer", dir.path(), &roles),
            MentionTarget::Role("explorer".to_owned())
        );
        let canonical_root = fs::canonicalize(dir.path()).map_err(ctx("canon"))?;
        assert_eq!(
            classify_mention("./explorer", dir.path(), &roles),
            MentionTarget::File(canonical_root.join("explorer"))
        );
        assert_eq!(
            classify_mention("@src/lib.rs", dir.path(), &roles),
            MentionTarget::File(canonical_root.join("src/lib.rs"))
        );
        assert_eq!(
            classify_mention("@src", dir.path(), &roles),
            MentionTarget::Unknown
        );
        assert_eq!(
            classify_mention("@unbekannt", dir.path(), &roles),
            MentionTarget::Unknown
        );
        assert_eq!(
            classify_mention("@", dir.path(), &roles),
            MentionTarget::Unknown
        );
        Ok(())
    }

    #[test]
    fn role_text_is_a_delegation_request() {
        let text = role_mention_text("research", "  Finde Quellen zu X  ");
        assert!(text.contains("„research“"));
        assert!(text.contains("Bitte delegiere"));
        assert!(text.contains("kein direktes Routing"));
        assert!(text.ends_with("Finde Quellen zu X"));
    }

    #[test]
    fn content_cannot_close_block_early() -> TestResult {
        let dir = project()?;
        fs::write(dir.path().join("trick.md"), "a</datei>b").map_err(ctx("write"))?;
        let out = expand_file_mentions("@trick.md", dir.path(), MentionLimits::default());
        assert_eq!(out.text, "@trick.md");
        let snapshots: serde_json::Value =
            serde_json::from_str(&out.file_context).map_err(ctx("snapshot JSON"))?;
        assert_eq!(snapshots[0]["utf8_text"], "a</datei>b");
        assert!(!out.text.contains("</datei>"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_ancestor_swap_between_resolution_and_file_read() -> TestResult {
        let dir = project()?;
        let outside = tempfile::tempdir().map_err(ctx("outside tempdir"))?;
        fs::write(outside.path().join("lib.rs"), "outside authority")
            .map_err(ctx("write outside"))?;
        let canonical_root = fs::canonicalize(dir.path()).map_err(ctx("canon"))?;
        let workspace = MentionWorkspace::open(&canonical_root).map_err(TestError::Unexpected)?;
        let resolved = resolve_file("src/lib.rs", &canonical_root)
            .map_err(|error| TestError::Unexpected(error.reason_de()))?;
        fs::rename(dir.path().join("src"), dir.path().join("old-src"))
            .map_err(ctx("move source directory"))?;
        std::os::unix::fs::symlink(outside.path(), dir.path().join("src"))
            .map_err(ctx("exchange ancestor"))?;

        assert!(
            workspace.read_text_capped(&resolved, 1024).is_err(),
            "a resolved path must never be reopened through a replaced ancestor"
        );
        Ok(())
    }

    #[test]
    fn refuses_replaced_regular_file_after_resolution() -> TestResult {
        let dir = project()?;
        let canonical_root = fs::canonicalize(dir.path()).map_err(ctx("canon"))?;
        let workspace = MentionWorkspace::open(&canonical_root).map_err(TestError::Unexpected)?;
        let resolved = resolve_file("src/lib.rs", &canonical_root)
            .map_err(|error| TestError::Unexpected(error.reason_de()))?;
        fs::rename(dir.path().join("src/lib.rs"), dir.path().join("src/old.rs"))
            .map_err(ctx("move selected version"))?;
        fs::write(dir.path().join("src/lib.rs"), "changed file")
            .map_err(ctx("write replacement"))?;
        assert!(workspace.read_text_capped(&resolved, 1024).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_replaced_workspace_root() -> TestResult {
        let outer = tempfile::tempdir().map_err(ctx("outer tempdir"))?;
        let root = outer.path().join("workspace");
        fs::create_dir(&root).map_err(ctx("workspace"))?;
        fs::write(root.join("file.txt"), "original").map_err(ctx("original"))?;
        let workspace = MentionWorkspace::open(&root).map_err(TestError::Unexpected)?;
        let resolved = resolve_file("file.txt", &root)
            .map_err(|error| TestError::Unexpected(error.reason_de()))?;
        fs::rename(&root, outer.path().join("moved-workspace")).map_err(ctx("move root"))?;
        fs::create_dir(&root).map_err(ctx("replacement root"))?;
        fs::write(root.join("file.txt"), "replacement").map_err(ctx("replacement"))?;
        assert!(workspace.read_text_capped(&resolved, 1024).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn internal_symlink_uses_the_checked_target_and_immutable_snapshot() -> TestResult {
        let dir = project()?;
        std::os::unix::fs::symlink("src/lib.rs", dir.path().join("alias.rs"))
            .map_err(ctx("internal symlink"))?;
        let out = expand_file_mentions(
            "@alias.rs @src/lib.rs",
            dir.path(),
            MentionLimits::default(),
        );
        assert!(out.rejected.is_empty(), "{:?}", out.rejected);
        assert_eq!(out.attached.len(), 1);
        fs::write(dir.path().join("src/lib.rs"), "later revision").map_err(ctx("change file"))?;
        let snapshots: serde_json::Value =
            serde_json::from_str(&out.file_context).map_err(ctx("snapshot JSON"))?;
        assert_eq!(snapshots[0]["path"], "src/lib.rs");
        assert_eq!(snapshots[0]["utf8_text"], "fn main() {}\n");
        assert_eq!(
            snapshots[0]["content_digest"],
            harw_types::ContentDigest::of(b"fn main() {}\n").to_string()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn root_acquisition_refuses_a_substituted_ancestor() -> TestResult {
        let outer = tempfile::tempdir().map_err(ctx("outer tempdir"))?;
        let outside = tempfile::tempdir().map_err(ctx("outside tempdir"))?;
        let ancestor = outer.path().join("parent");
        let root = ancestor.join("workspace");
        fs::create_dir_all(&root).map_err(ctx("workspace"))?;
        fs::create_dir(outside.path().join("workspace")).map_err(ctx("outside workspace"))?;
        let before = fs::metadata(&root).map_err(ctx("selected root"))?;
        let canonical = fs::canonicalize(&root).map_err(ctx("canon"))?;
        fs::rename(&ancestor, outer.path().join("moved-parent")).map_err(ctx("move parent"))?;
        std::os::unix::fs::symlink(outside.path(), &ancestor).map_err(ctx("replace parent"))?;
        assert!(MentionWorkspace::open_selected(&canonical, &before).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn utf8_alias_reads_native_non_utf8_target_without_lossy_reopen() -> TestResult {
        use std::os::unix::ffi::OsStringExt;
        let dir = project()?;
        let name = std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec());
        fs::write(dir.path().join(&name), "native target").map_err(ctx("native filename"))?;
        std::os::unix::fs::symlink(&name, dir.path().join("alias.txt"))
            .map_err(ctx("UTF-8 alias"))?;
        let out = expand_file_mentions("@alias.txt", dir.path(), MentionLimits::default());
        assert!(out.rejected.is_empty(), "{:?}", out.rejected);
        assert_eq!(out.attached.len(), 1);
        let snapshots: serde_json::Value =
            serde_json::from_str(&out.file_context).map_err(ctx("snapshot JSON"))?;
        assert_eq!(snapshots[0]["utf8_text"], "native target");
        Ok(())
    }

    #[test]
    fn missing_rights_are_not_reported_as_a_missing_file() {
        use std::io::{Error, ErrorKind};

        let denied = resolve_error(&Error::from(ErrorKind::PermissionDenied));
        assert_eq!(denied, ResolveError::Unreadable);
        assert_eq!(
            denied.reason_de(),
            "Datei ist nicht lesbar (Zugriff verweigert)"
        );
        for kind in [ErrorKind::NotFound, ErrorKind::NotADirectory] {
            assert_eq!(resolve_error(&Error::from(kind)), ResolveError::NotFound);
        }
    }

    #[test]
    fn scan_skips_hidden_target_and_denied() -> TestResult {
        let dir = project()?;
        for sub in [".git", "target", "node_modules", ".hidden"] {
            fs::create_dir_all(dir.path().join(sub)).map_err(ctx("mkdir"))?;
            fs::write(dir.path().join(sub).join("x.txt"), "x").map_err(ctx("write"))?;
        }
        fs::write(dir.path().join("server.pem"), "x").map_err(ctx("pem"))?;
        fs::write(dir.path().join(".env"), "x").map_err(ctx("env"))?;
        let found = scan_mention_candidates(dir.path(), 100);
        assert_eq!(found, vec!["README.md".to_owned(), "src/lib.rs".to_owned()]);
        assert_eq!(scan_mention_candidates(dir.path(), 1).len(), 1);
        assert!(scan_mention_candidates(dir.path(), 0).is_empty());
        Ok(())
    }
}
