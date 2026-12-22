//! Herkunft von Gedächtniseinträgen: allgemein, Projekt X oder unbekannt.
//!
//! Fakten tragen die Herkunft als reservierten Eintrag in `Fact::sources`,
//! Tier-Zeilen in einer Beidatei, die nach dem Digest der Zeile geordnet ist.
//! Nur vertrauenswürdiger Laufzeitcode setzt Labels. Ein fehlendes,
//! fehlerhaftes oder widersprüchliches Label heißt „unbekannt“, nie
//! „allgemein“.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use harw_fsutil::{AtomicWriteOptions, OpenMode};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::ids::{ProjectId, is_lower_hex};
use super::lock::lock_exclusive;
use crate::error::{MemoryError, MemoryResult};
use crate::promote::PROMOTED_FROM_PREFIX;

/// Präfix der reservierten Herkunftseinträge.
const ORIGIN_PREFIX: &str = "project:";
/// Wert hinter [`ORIGIN_PREFIX`] für allgemeines Wissen.
const GENERAL_VALUE: &str = "none";
/// Präfix einer Quellsitzung in `sources`.
const SESSION_PREFIX: &str = "session:";

/// Beidatei mit der Herkunft der Tier-Zeilen.
const TIER_ORIGINS_FILE: &str = "origins.v1.json";
/// Sperrdatei zu [`TIER_ORIGINS_FILE`].
const TIER_ORIGINS_LOCK: &str = "origins.v1.lock";
/// Einzige bekannte Version der Beidatei.
const TIER_ORIGINS_VERSION: u32 = 1;
/// Beidatei-Wert für „unbekannt“.
const UNKNOWN_VALUE: &str = "unknown";
/// Länge eines Zeilen-Digests in Hex-Zeichen.
const DIGEST_HEX_LEN: usize = 64;

/// Herkunft, die vertrauenswürdiger Code einem neuen Eintrag geben darf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginLabel {
    /// Außerhalb jedes Projekts gelernt.
    General,
    /// In diesem Projekt gelernt.
    Project(ProjectId),
}

impl OriginLabel {
    /// Der reservierte `sources`-Eintrag: `project:none` oder `project:<id>`.
    #[must_use]
    pub fn as_source(&self) -> String {
        match self {
            Self::General => format!("{ORIGIN_PREFIX}{GENERAL_VALUE}"),
            Self::Project(id) => format!("{ORIGIN_PREFIX}{id}"),
        }
    }

    /// Liest genau die beiden Formen von [`Self::as_source`].
    #[must_use]
    pub fn parse_source(source: &str) -> Option<Self> {
        let value = source.strip_prefix(ORIGIN_PREFIX)?;
        if value == GENERAL_VALUE {
            return Some(Self::General);
        }
        ProjectId::parse(value).ok().map(Self::Project)
    }
}

/// Herkunft, wie sie ein Leser erfährt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Belegt allgemeines Wissen.
    General,
    /// Belegt Projektwissen; `None`, wenn die Projektkennung nicht bekannt ist.
    Project(Option<ProjectId>),
    /// Nicht belegbar. Nie gleichbedeutend mit [`Self::General`].
    Unknown,
}

impl From<&OriginLabel> for Origin {
    fn from(label: &OriginLabel) -> Self {
        match label {
            OriginLabel::General => Self::General,
            OriginLabel::Project(id) => Self::Project(Some(id.clone())),
        }
    }
}

impl Origin {
    /// Leitet die Herkunft aus den `sources` eines Eintrags ab.
    ///
    /// # Beschreibung
    /// Fehlerhafte, mehrere verschiedene und widersprüchliche Labels ergeben
    /// [`Self::Unknown`]. Ohne Label belegen ein Vermerk `promoted_from:` oder
    /// ausschließlich Sitzungen, für die `session_in_project` zutrifft,
    /// Projektwissen. [`Self::General`] gibt es nur mit Label.
    #[must_use]
    pub fn from_sources(sources: &[String], session_in_project: impl Fn(&str) -> bool) -> Self {
        let mut labels: Vec<OriginLabel> = Vec::new();
        for source in sources.iter().filter(|source| is_origin_label(source)) {
            let Some(label) = OriginLabel::parse_source(source) else {
                return Self::Unknown;
            };
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        let promoted = sources.iter().any(|source| is_promotion_note(source));
        match labels.as_slice() {
            [OriginLabel::General] if promoted => Self::Unknown,
            [label] => Self::from(label),
            [] if promoted => Self::Project(None),
            [] => {
                let mut sessions = sources
                    .iter()
                    .filter_map(|source| source.trim_start().strip_prefix(SESSION_PREFIX))
                    .peekable();
                if sessions.peek().is_some() && sessions.all(session_in_project) {
                    Self::Project(None)
                } else {
                    Self::Unknown
                }
            }
            _ => Self::Unknown,
        }
    }

    /// Herkunft eines Texts, der aus zwei Einträgen entstanden ist.
    ///
    /// Verschiedene Klassen und zwei verschiedene Projekte ergeben
    /// [`Self::Unknown`].
    #[must_use]
    pub fn combine(&self, other: &Self) -> Self {
        match (self, other) {
            (left, right) if left == right => left.clone(),
            (Self::Project(None), Self::Project(Some(_)))
            | (Self::Project(Some(_)), Self::Project(None)) => Self::Project(None),
            _ => Self::Unknown,
        }
    }
}

/// `true` für jeden Eintrag, der ein Herkunftslabel ist oder vorgibt, eines zu
/// sein.
#[must_use]
pub fn is_origin_label(source: &str) -> bool {
    source.trim_start().starts_with(ORIGIN_PREFIX)
}

/// `true` für den Herkunftsvermerk einer Promotion.
fn is_promotion_note(source: &str) -> bool {
    source.trim_start().starts_with(PROMOTED_FROM_PREFIX)
}

/// `true` für alle `sources`-Einträge, die ein Aufrufer nicht setzen darf.
pub(crate) fn is_reserved_source(source: &str) -> bool {
    is_origin_label(source) || is_promotion_note(source)
}

/// Setzt das Label von `origin` an das Ende von `sources`.
///
/// Vorhandene Labels entfallen. Bei [`Origin::Unknown`] entfällt auch
/// `promoted_from:`, sonst läse sich gemischter Text wieder als Projektwissen.
pub(crate) fn labelled_sources(sources: &[String], origin: &Origin) -> Vec<String> {
    let mut out: Vec<String> = sources
        .iter()
        .filter(|source| {
            !is_origin_label(source) && !(*origin == Origin::Unknown && is_promotion_note(source))
        })
        .cloned()
        .collect();
    match origin {
        Origin::General => out.push(OriginLabel::General.as_source()),
        Origin::Project(Some(id)) => out.push(OriginLabel::Project(id.clone()).as_source()),
        Origin::Project(None) | Origin::Unknown => {}
    }
    out
}

// ---------------------------------------------------------------------
// Beidatei für Tier-Zeilen
// ---------------------------------------------------------------------

/// Herkunft der Zeilen in HOT, WARM und COLD.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TierOrigins {
    lines: BTreeMap<String, Origin>,
}

impl TierOrigins {
    /// Herkunft von `line`, genau so, wie `str::lines()` sie liefert.
    ///
    /// Leere und nicht verzeichnete Zeilen sind [`Origin::Unknown`].
    #[must_use]
    pub fn of_line(&self, line: &str) -> Origin {
        if line.trim().is_empty() {
            return Origin::Unknown;
        }
        self.lines
            .get(&line_key(line))
            .cloned()
            .unwrap_or(Origin::Unknown)
    }

    /// Vermerkt `label` für `line`; `true`, wenn sich etwas geändert hat.
    fn note(&mut self, line: &str, label: Option<&OriginLabel>) -> bool {
        let key = line_key(line);
        let next = match (self.lines.get(&key), label) {
            (None, None) | (Some(Origin::Unknown), _) => return false,
            (None, Some(label)) => Origin::from(label),
            (Some(current), Some(label)) if *current == Origin::from(label) => return false,
            (Some(_), _) => Origin::Unknown,
        };
        self.lines.insert(key, next);
        true
    }
}

/// Plattenformat der Beidatei.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TierOriginsFile {
    version: u32,
    lines: BTreeMap<String, String>,
}

fn line_key(line: &str) -> String {
    ContentDigest::of(line.as_bytes()).to_string()
}

fn parse_tier_value(value: &str) -> Option<Origin> {
    if value == UNKNOWN_VALUE {
        return Some(Origin::Unknown);
    }
    OriginLabel::parse_source(value).map(|label| Origin::from(&label))
}

fn tier_value(origin: &Origin) -> String {
    match origin {
        Origin::General => OriginLabel::General.as_source(),
        Origin::Project(Some(id)) => OriginLabel::Project(id.clone()).as_source(),
        Origin::Project(None) | Origin::Unknown => UNKNOWN_VALUE.to_owned(),
    }
}

fn io_error(path: &Path, source: io::Error) -> MemoryError {
    MemoryError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn damaged(path: &Path, reason: &'static str) -> MemoryError {
    io_error(path, io::Error::new(io::ErrorKind::InvalidData, reason))
}

/// Liest die Beidatei unter `root`; eine fehlende Datei ist leer.
///
/// # Errors
/// [`MemoryError::Io`] bei Lesefehlern, falschen Rechten, fremder Version oder
/// ungültigem Inhalt; [`MemoryError::Serde`] bei fehlerhaftem JSON. Eine
/// beschädigte Datei gilt nie als leer.
pub(crate) fn read_tier_origins(root: &Path) -> MemoryResult<TierOrigins> {
    let path = root.join(TIER_ORIGINS_FILE);
    let mut file = match harw_fsutil::open_nofollow(&path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(TierOrigins::default());
        }
        Err(error) => return Err(io_error(&path, error)),
    };
    harw_fsutil::ensure_private_regular(&file).map_err(|error| io_error(&path, error))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| io_error(&path, error))?;
    let stored: TierOriginsFile =
        serde_json::from_slice(&bytes).map_err(|source| MemoryError::Serde {
            context: "read tier origins",
            source,
        })?;
    if stored.version != TIER_ORIGINS_VERSION {
        return Err(damaged(&path, "unsupported tier origins version"));
    }
    let mut lines = BTreeMap::new();
    for (key, value) in stored.lines {
        if !is_lower_hex(&key, DIGEST_HEX_LEN) {
            return Err(damaged(&path, "invalid tier origins key"));
        }
        let Some(origin) = parse_tier_value(&value) else {
            return Err(damaged(&path, "invalid tier origins value"));
        };
        lines.insert(key, origin);
    }
    Ok(TierOrigins { lines })
}

/// Vermerkt die Herkunft aller Zeilen von `text`, bevor sie gespeichert werden.
///
/// # Beschreibung
/// Kommt dieselbe Zeile aus zwei Quellen oder einmal ohne Label, ist und
/// bleibt sie unbekannt. Ohne Label und ohne vorhandene Beidatei geschieht
/// nichts.
///
/// # Errors
/// Fehler von [`read_tier_origins`]; [`MemoryError::LockContention`], wenn die
/// Sperre belegt bleibt; [`MemoryError::Io`] beim Sperren oder Schreiben.
pub(crate) fn record_tier_origin(
    root: &Path,
    text: &str,
    label: Option<&OriginLabel>,
) -> MemoryResult<()> {
    let path = root.join(TIER_ORIGINS_FILE);
    if label.is_none() {
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io_error(&path, error)),
        }
    }
    let lock_path = root.join(TIER_ORIGINS_LOCK);
    let lock = harw_fsutil::open_nofollow(&lock_path, OpenMode::append_create(0o600))
        .map_err(|error| io_error(&lock_path, error))?;
    lock_exclusive(&lock).map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            MemoryError::LockContention {
                attempted: "record tier origin",
            }
        } else {
            io_error(&lock_path, error)
        }
    })?;

    let mut origins = read_tier_origins(root)?;
    // Die Tiers speichern den Text mit folgendem Zeilenumbruch. Nur so
    // zerlegt, stimmt der Digest auch bei einem `\r` am Textende.
    let stored_text = format!("{text}\n");
    let mut changed = false;
    for line in stored_text.lines().filter(|line| !line.trim().is_empty()) {
        changed |= origins.note(line, label);
    }
    if !changed {
        return Ok(());
    }
    let stored = TierOriginsFile {
        version: TIER_ORIGINS_VERSION,
        lines: origins
            .lines
            .iter()
            .map(|(key, origin)| (key.clone(), tier_value(origin)))
            .collect(),
    };
    let bytes = serde_json::to_vec_pretty(&stored).map_err(|source| MemoryError::Serde {
        context: "write tier origins",
        source,
    })?;
    harw_fsutil::write_atomic(&path, &bytes, AtomicWriteOptions::private())
        .map_err(|error| io_error(&path, error))
}
