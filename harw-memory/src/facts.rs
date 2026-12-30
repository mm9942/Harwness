//! Adressierbare Fakten (Langzeitgedächtnis v3), siehe
//! `docs/design/memory-v3-ltm.md` §3 (Der Fakt), §5.4 (Verdrängung) und §7
//! (Invarianten).
//!
//! # Verantwortungsbereich
//! Dieses Modul besitzt genau eine Datei-Wahrheit: `facts/<name>.md`, ein
//! Markdown-Dokument aus strengem YAML-ähnlichem Frontmatter plus Freitext.
//! Es implementiert:
//! - [`FactType`], [`FactScope`], [`Fact`] — die Datentypen aus §3.
//! - [`Sensitivity`], [`FactTerms`] — wie vertraulich ein Fakt ist und bis
//!   wann er gilt. Ein abgelaufener Fakt fehlt in Liste, Suche, Index und
//!   Abruf. Nur [`FactStore::read`], [`FactStore::terms`] und
//!   [`FactStore::delete`] erreichen ihn noch über seinen Namen.
//! - [`slugify`] — stabile Dateinamen aus Titeln.
//! - [`redact`] — Muster-basierte Schwärzung von Geheimnissen vor jedem
//!   Schreiben (§3: „Kein Geheimnis im Fakt").
//! - [`FactStore`] — Laden/Schreiben/Löschen/Suchen einzelner Fakten, den
//!   generierten Index `MEMORY.md` und die Nutzungszähler `usage.json`.
//!
//! Kein Modellaufruf, keine `serde_yaml`-Abhängigkeit: das Frontmatter kennt
//! nur die in §3 gezeigten Schlüssel (`name`, `description`, `type`, `scope`,
//! `created`, `updated`, `confidence`, `sources`, `tags`) und wird von Hand
//! geparst/serialisiert. `sensitivity` und `valid_until` kommen nur dazu, wenn
//! sie gesetzt sind; ältere Dateien behalten so ihre Bytes. Unbekannte
//! Schlüssel werden beim Lesen ignoriert und beim Schreiben verworfen — ein
//! Fakt trägt nur, was dieses Modul kennt.
//!
//! # Nebenläufigkeit
//! Alle Schreibvorgänge laufen über [`harw_fsutil::write_atomic`] (Tempdatei
//! + `fsync` + `rename`), sind also für sich atomar. `FactStore` serialisiert
//!   selbst nicht zwischen mehreren Schreibern über mehrere Prozesse hinweg —
//!   das ist Aufgabe des Aufrufers (vgl. `FileMemoryStore`s `maintain()`-Lock).
//!
//! # Fehler
//! [`MemoryError::Io`], [`MemoryError::FrontmatterInvalid`],
//! [`MemoryError::InvalidFactName`], [`MemoryError::InvalidEnumValue`],
//! [`MemoryError::Serde`] (nur für `usage.json`, das regulär JSON ist).

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration as StdDuration, Instant};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::{MemoryError, MemoryResult};
use crate::project_part::{
    Origin, OriginLabel, is_origin_label, is_reserved_source, labelled_sources,
};

/// Rechte-Bits für neu angelegte Fakt-Dateien und `MEMORY.md`/`usage.json`.
const FACT_FILE_MODE: u32 = 0o600;

/// Standardfrist von [`FactStore::decay`]; danach bricht der Verfall ohne
/// Teilzustand ab (siehe [`FactStore::decay_with_deadline`]).
pub const DECAY_DEFAULT_TIMEOUT: StdDuration = StdDuration::from_secs(30);

/// Ab dieser Zahl Lieferungen ohne erkannten Worttreffer wird ein Fakt als
/// möglicher Review-Kandidat angezeigt. Das ist keine Widerlegung und
/// ändert nicht automatisch seine gespeicherte Konfidenz.
pub const FEEDBACK_MIN_DELIVERIES: u64 = 5;

/// Art eines Fakts — steuert laut Design §3/§4 die Ladepriorität
/// (`preference`/`decision` werden bevorzugt geladen, `reference` nur bei
/// Stichworttreffern).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactType {
    /// Ein Sachverhalt ohne besonderen Status.
    Fact,
    /// Eine getroffene Entscheidung samt Begründung.
    Decision,
    /// Eine Präferenz des Nutzers.
    Preference,
    /// Eine bekannte Falle/ein bekannter Fehler, den man vermeiden soll.
    Pitfall,
    /// Ein Verweis auf externes Material.
    Reference,
}

impl FactType {
    /// Alle Varianten in stabiler, für Index-Gruppierung genutzter
    /// Reihenfolge.
    pub const ALL: [Self; 5] = [
        Self::Fact,
        Self::Decision,
        Self::Preference,
        Self::Pitfall,
        Self::Reference,
    ];

    /// Kanonischer Frontmatter-Wert (`type: <as_str>`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Decision => "decision",
            Self::Preference => "preference",
            Self::Pitfall => "pitfall",
            Self::Reference => "reference",
        }
    }

    /// Deutsche Überschrift für die `MEMORY.md`-Gruppierung.
    #[must_use]
    const fn heading(self) -> &'static str {
        match self {
            Self::Fact => "Fakt",
            Self::Decision => "Entscheidung",
            Self::Preference => "Präferenz",
            Self::Pitfall => "Falle",
            Self::Reference => "Referenz",
        }
    }
}

impl fmt::Display for FactType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FactType {
    type Err = MemoryError;

    /// Parst den Frontmatter-Wert von `type`.
    ///
    /// # Errors
    /// [`MemoryError::InvalidEnumValue`], wenn `s` keiner Variante entspricht.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fact" => Ok(Self::Fact),
            "decision" => Ok(Self::Decision),
            "preference" => Ok(Self::Preference),
            "pitfall" => Ok(Self::Pitfall),
            "reference" => Ok(Self::Reference),
            other => Err(MemoryError::InvalidEnumValue {
                field: "type",
                value: other.to_owned(),
            }),
        }
    }
}

/// Lebensdauer-Scope eines Fakts, siehe Design §2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactScope {
    /// `<projekt>/.harw/memories/` — bleibt im Repo.
    Project,
    /// `~/.harw/profiles/<p>/memories/` — projektübergreifend.
    Global,
}

impl FactScope {
    /// Kanonischer Frontmatter-Wert (`scope: <as_str>`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
        }
    }
}

impl fmt::Display for FactScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FactScope {
    type Err = MemoryError;

    /// Parst den Frontmatter-Wert von `scope`.
    ///
    /// # Errors
    /// [`MemoryError::InvalidEnumValue`], wenn `s` keiner Variante entspricht.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "project" => Ok(Self::Project),
            "global" => Ok(Self::Global),
            other => Err(MemoryError::InvalidEnumValue {
                field: "scope",
                value: other.to_owned(),
            }),
        }
    }
}

/// Wie vertraulich ein Fakt ist. `Unspecified` ist nicht `Normal`: niemand hat
/// den Fakt bisher eingestuft.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    /// Keine Einstufung vorhanden.
    #[default]
    Unspecified,
    /// Unbedenklich, darf automatisch abgerufen werden.
    Normal,
    /// Vertraulich, nie automatisch abrufen.
    Sensitive,
}

impl Sensitivity {
    /// Kanonischer Frontmatter-Wert (`sensitivity: <as_str>`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Normal => "normal",
            Self::Sensitive => "sensitive",
        }
    }
}

impl fmt::Display for Sensitivity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Sensitivity {
    type Err = MemoryError;

    /// Parst den Frontmatter-Wert von `sensitivity`.
    ///
    /// # Errors
    /// [`MemoryError::InvalidEnumValue`], wenn `s` keiner Variante entspricht.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "unspecified" => Ok(Self::Unspecified),
            "normal" => Ok(Self::Normal),
            "sensitive" => Ok(Self::Sensitive),
            other => Err(MemoryError::InvalidEnumValue {
                field: "sensitivity",
                value: other.to_owned(),
            }),
        }
    }
}

/// Einstufung und Gültigkeit eines Fakts. Sie stehen neben [`Fact`] in
/// derselben Datei, siehe [`FactStore::terms`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FactTerms {
    /// Vertraulichkeit; ohne Angabe [`Sensitivity::Unspecified`].
    pub sensitivity: Sensitivity,
    /// Ende der Gültigkeit; `None` heißt kein bekanntes Ende.
    pub valid_until: Option<OffsetDateTime>,
}

impl FactTerms {
    /// Ob nichts gesetzt ist.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Ob die Gültigkeit zu `now` schon zu Ende ist.
    #[must_use]
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        self.valid_until.is_some_and(|until| until <= now)
    }

    /// Ob der Fakt ohne ausdrückliche Wahl abgerufen werden darf. Das gilt
    /// nur für [`Sensitivity::Normal`], nie für eine fehlende Einstufung.
    #[must_use]
    pub fn auto_recall(&self, now: OffsetDateTime) -> bool {
        self.sensitivity == Sensitivity::Normal && !self.expired(now)
    }

    /// Die engeren Angaben zweier zusammengeführter Fakten: `Sensitive` geht
    /// vor, `Normal` gilt nur, wenn beide so eingestuft sind, und das frühere
    /// Ende zählt.
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        let sensitivity = match (self.sensitivity, other.sensitivity) {
            (Sensitivity::Sensitive, _) | (_, Sensitivity::Sensitive) => Sensitivity::Sensitive,
            (Sensitivity::Normal, Sensitivity::Normal) => Sensitivity::Normal,
            _ => Sensitivity::Unspecified,
        };
        let valid_until = match (self.valid_until, other.valid_until) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        };
        Self {
            sensitivity,
            valid_until,
        }
    }
}

/// Ein Fakt: Frontmatter-Metadaten plus Freitext-`body`, siehe Design §3.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    /// Stabiler Name (Dateiname ohne `.md`), kebab-case.
    pub name: String,
    /// Kurzbeschreibung — erscheint im `MEMORY.md`-Index.
    pub description: String,
    /// Art des Fakts.
    pub fact_type: FactType,
    /// Lebensdauer-Scope.
    pub scope: FactScope,
    /// Anlagezeitpunkt (bleibt über Updates hinweg stabil).
    pub created: OffsetDateTime,
    /// Zeitpunkt der letzten Änderung.
    pub updated: OffsetDateTime,
    /// Vertrauenswert `0.0..=1.0`, siehe §5.4 (Verdrängung).
    pub confidence: f32,
    /// Belege (`session:…`, `file:…#L…`), optional. Einträge mit `project:`
    /// (Herkunftslabel) und `promoted_from:` sind reserviert:
    /// [`FactStore::write`] verwirft sie aus der Eingabe des Aufrufers.
    pub sources: Vec<String>,
    /// Freie Schlagworte.
    pub tags: Vec<String>,
    /// Freitext-Inhalt nach dem Frontmatter.
    pub body: String,
}

/// Baut einen Titel in einen stabilen, dateinamentauglichen Slug um.
///
/// # Beschreibung
/// ASCII-Kleinschreibung, jede Nicht-alphanumerische-Sequenz wird zu einem
/// einzelnen `-`, führende/folgende `-` werden entfernt, das Ergebnis wird
/// auf 60 Zeichen gekappt (erneut ohne folgenden `-`). Ein leeres Ergebnis
/// (z. B. Titel nur aus Symbolen) liefert `"fakt"` statt einer leeren
/// Zeichenkette — [`FactStore::path_for`] verlangt ein nicht-leeres Präfix.
///
/// # Examples
/// ```
/// use harw_memory::facts::slugify;
///
/// assert_eq!(slugify("TUI Approval Arming!"), "tui-approval-arming");
/// assert_eq!(slugify("   "), "fakt");
/// assert_eq!(slugify("###"), "fakt");
/// ```
#[must_use]
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    let mut last_was_dash = false;
    for ch in title.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_was_dash = false;
        } else if !out.is_empty() && !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 60 {
        out.truncate(60);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty() {
        "fakt".to_owned()
    } else {
        out
    }
}

/// Prüft, dass `name` dem Muster `[a-z0-9][a-z0-9-]{0,59}` entspricht.
///
/// # Errors
/// [`MemoryError::InvalidFactName`] bei leerem Namen, Großbuchstaben, `/`,
/// `.` oder anderen Zeichen außerhalb der erlaubten Menge, oder bei mehr als
/// 60 Zeichen — schützt `facts/<name>.md` vor Pfad-Traversal.
fn validate_name(name: &str) -> MemoryResult<()> {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if first_ok && rest_ok && name.len() <= 60 {
        Ok(())
    } else {
        Err(MemoryError::InvalidFactName {
            name: name.to_owned(),
        })
    }
}

// ---------------------------------------------------------------------
// Redaction (§3: „Kein Geheimnis im Fakt")
// ---------------------------------------------------------------------

/// Ersetzt offensichtliche Geheimnisse in `text` durch `[redacted]`.
///
/// # Beschreibung
/// Handgeschriebene Erkennung (keine `regex`-Abhängigkeit, da `harw-memory`
/// bislang keine hat) für: `sk-…`-Schlüssel, GitHub-Tokens (`ghp_`/`gho_`/
/// `ghu_`/`ghs_`/`ghr_`), AWS-Zugriffsschlüssel (`AKIA…`), Slack-Tokens
/// (`xoxb-`/`xoxa-`/`xoxp-`/`xoxr-`/`xoxs-`), PEM-Private-Key-Blöcke
/// (`-----BEGIN … PRIVATE KEY-----` bis `-----END …-----`),
/// `Bearer <token>`-Header, `password=`/`api_key=`/`apikey=`/`token=`/
/// `secret=`-Werte, sowie jeden Base64-artigen Lauf ab 32 Zeichen, dem
/// innerhalb von 20 Zeichen `key`/`secret`/`token` vorausgeht.
/// [`FactStore::write`] ruft dies auf `body`, `description` und jedes `tag`
/// an, bevor geschrieben wird.
///
/// # Examples
/// ```
/// use harw_memory::facts::redact;
///
/// assert_eq!(redact("normaler Text ohne Geheimnis"), "normaler Text ohne Geheimnis");
/// assert!(redact("key = sk-abcdefghijklmnopqrstuvwxyz").contains("[redacted]"));
/// ```
#[must_use]
pub fn redact(text: &str) -> String {
    let mut out = text.to_owned();
    out = redact_pem_blocks(&out);
    out = redact_url_credentials(&out);
    out = redact_bearer(&out);
    out = redact_key_value_pairs(&out);
    out = redact_prefix_tokens(&out, &["sk-"], |c| c.is_ascii_alphanumeric(), 16);
    out = redact_prefix_tokens(
        &out,
        &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
        |c| c.is_ascii_alphanumeric(),
        20,
    );
    out = redact_prefix_tokens(
        &out,
        &["AKIA"],
        |c| c.is_ascii_uppercase() || c.is_ascii_digit(),
        16,
    );
    out = redact_prefix_tokens(
        &out,
        &["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"],
        |c| c.is_ascii_alphanumeric() || c == '-',
        10,
    );
    out = redact_near_keyword_base64(&out);
    out = redact_high_entropy_tokens(&out);
    out
}

/// Mindestlänge eines Laufs, den [`redact_high_entropy_tokens`] überhaupt
/// prüft.
const HIGH_ENTROPY_MIN_LEN: usize = 32;

/// Shannon-Entropie (Bit pro Zeichen) ab der ein Lauf als Geheimnis gilt.
/// Hex-Hashes (z. B. Commit-SHAs) erreichen höchstens 4,0 und bleiben
/// deshalb unangetastet.
const HIGH_ENTROPY_THRESHOLD: f64 = 4.2;

/// Shannon-Entropie von `run` in Bit pro Zeichen.
fn shannon_entropy(run: &[char]) -> f64 {
    let mut counts: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for c in run {
        *counts.entry(*c).or_insert(0) += 1;
    }
    let len = run.len() as f64;
    counts
        .values()
        .map(|&count| {
            let p = count as f64 / len;
            -p * p.log2()
        })
        .sum()
}

/// Ersetzt Zugangsdaten in URL-Authority-Teilen
/// (`scheme://user:pw@host/...` wird zu `scheme://[redacted]@host/...`).
///
/// Erkannt wird jeder `://`-Marker, dessen Authority (bis `/`, `?`, `#` oder
/// Leerraum) ein `@` mit `:` im Userinfo-Teil enthält.
fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let head_end = pos + 3;
        out.push_str(&rest[..head_end]);
        let after = &rest[head_end..];
        let authority_end = after
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        match authority.rfind('@') {
            Some(at) if authority[..at].contains(':') => {
                out.push_str("[redacted]");
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

/// Ersetzt Läufe ab [`HIGH_ENTROPY_MIN_LEN`] Zeichen mit hoher Entropie
/// ([`HIGH_ENTROPY_THRESHOLD`]), Groß-, Kleinbuchstaben und Ziffern, sowie
/// JWT-förmige Läufe (`eyJ….….…`), ganz ohne Schlüsselwort-Kontext.
fn redact_high_entropy_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let is_tok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-');
    let is_jwt_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        if chars[i..].starts_with(&['e', 'y', 'J']) && (i == 0 || !is_jwt_char(chars[i - 1])) {
            let mut j = i;
            while j < n && is_jwt_char(chars[j]) {
                j += 1;
            }
            let run = &chars[i..j];
            if run.iter().filter(|c| **c == '.').count() == 2 && run.len() >= 20 {
                out.push_str("[redacted]");
                i = j;
                continue;
            }
        }
        if is_tok(chars[i]) {
            let mut j = i;
            while j < n && is_tok(chars[j]) {
                j += 1;
            }
            let run = &chars[i..j];
            let mixed = run.iter().any(char::is_ascii_lowercase)
                && run.iter().any(char::is_ascii_uppercase)
                && run.iter().any(char::is_ascii_digit);
            if run.len() >= HIGH_ENTROPY_MIN_LEN
                && mixed
                && shannon_entropy(run) >= HIGH_ENTROPY_THRESHOLD
            {
                out.push_str("[redacted]");
            } else {
                out.extend(run);
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Ersetzt `-----BEGIN … PRIVATE KEY-----`-Blöcke (bis zur nächsten
/// `-----END …-----`-Zeile) durch `[redacted]`.
fn redact_pem_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(begin_pos) = rest.find("-----BEGIN ") else {
            out.push_str(rest);
            return out;
        };
        let after_begin = &rest[begin_pos..];
        let line_len = after_begin.find('\n').unwrap_or(after_begin.len());
        let begin_line = &after_begin[..line_len];
        if !begin_line.contains("PRIVATE KEY") {
            let advance = (begin_pos + line_len + 1).min(rest.len());
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }
        let Some(end_rel) = after_begin.find("-----END ") else {
            out.push_str(rest);
            return out;
        };
        let after_end_marker = &after_begin[end_rel..];
        let end_line_len = after_end_marker
            .find('\n')
            .map_or(after_end_marker.len(), |p| p + 1);
        out.push_str(&rest[..begin_pos]);
        out.push_str("[redacted]");
        let consumed = begin_pos + end_rel + end_line_len;
        rest = &rest[consumed..];
    }
}

/// Byte-Vergleich, ASCII-case-insensitive; liefert einen zeichengrenzen-
/// sicheren Byte-Index (nötig, da `text` Unicode enthalten darf).
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    for start in 0..=(h.len() - n.len()) {
        if !haystack.is_char_boundary(start) {
            continue;
        }
        if h[start..start + n.len()].eq_ignore_ascii_case(n) {
            return Some(start);
        }
    }
    None
}

/// Ersetzt `Bearer <token>` (case-insensitives `bearer `) durch
/// `Bearer [redacted]`.
fn redact_bearer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(pos) = find_ci(rest, "bearer ") else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..pos]);
        out.push_str("Bearer [redacted]");
        let after = &rest[pos + "bearer ".len()..];
        let token_end = after.find(char::is_whitespace).unwrap_or(after.len());
        rest = &after[token_end..];
    }
}

/// Wortzeichen für Grenzprüfung um `key=value`-Muster.
const fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Ersetzt `password=`/`api_key=`/`apikey=`/`token=`/`secret=`-Werte.
fn redact_key_value_pairs(text: &str) -> String {
    let mut out = text.to_owned();
    for key in ["password", "api_key", "apikey", "token", "secret"] {
        out = redact_one_kv(&out, key);
    }
    out
}

/// Ersetzt genau ein `<key>=<value>`-Muster (alle Vorkommen von `key`).
fn redact_one_kv(text: &str, key: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(pos) = find_ci(rest, key) else {
            out.push_str(rest);
            return out;
        };
        let before_ok = rest[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_key = &rest[pos + key.len()..];
        let after_ok = after_key.chars().next().is_none_or(|c| !is_word_char(c));
        if !before_ok || !after_ok {
            out.push_str(&rest[..pos + key.len()]);
            rest = after_key;
            continue;
        }
        let stripped_ws = after_key.trim_start_matches(' ');
        if !stripped_ws.starts_with('=') {
            out.push_str(&rest[..pos + key.len()]);
            rest = after_key;
            continue;
        }
        let after_eq = &stripped_ws[1..];
        let value_start = after_eq.trim_start_matches(' ');
        let prefix_len = after_key.len() - value_start.len();
        let value_end = value_start
            .find(char::is_whitespace)
            .unwrap_or(value_start.len());
        out.push_str(&rest[..pos + key.len()]);
        out.push_str(&after_key[..prefix_len]);
        out.push_str("[redacted]");
        rest = &value_start[value_end..];
    }
}

/// Ersetzt jedes Vorkommen von `prefix` gefolgt von mindestens `min_len`
/// Zeichen aus `class` durch `[redacted]` (samt Präfix).
fn redact_prefix_tokens(
    text: &str,
    prefixes: &[&str],
    class: impl Fn(char) -> bool,
    min_len: usize,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        let mut matched = false;
        for prefix in prefixes {
            let pchars: Vec<char> = prefix.chars().collect();
            let plen = pchars.len();
            if i + plen <= n && chars[i..i + plen] == pchars[..] {
                let mut j = i + plen;
                while j < n && class(chars[j]) {
                    j += 1;
                }
                if j - (i + plen) >= min_len {
                    out.push_str("[redacted]");
                    i = j;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Ersetzt Base64-artige Läufe ab 32 Zeichen, denen innerhalb von 20 Zeichen
/// `key`/`secret`/`token` vorausgeht.
fn redact_near_keyword_base64(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let is_b64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-');
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < n {
        if is_b64(chars[i]) {
            let start = i;
            while i < n && is_b64(chars[i]) {
                i += 1;
            }
            if i - start >= 32 {
                runs.push((start, i));
            }
        } else {
            i += 1;
        }
    }
    if runs.is_empty() {
        return text.to_owned();
    }
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut redacted = vec![false; n];
    for &(start, end) in &runs {
        let window_start = start.saturating_sub(20);
        let window: String = lower[window_start..start].iter().collect();
        if ["key", "secret", "token"]
            .iter()
            .any(|k| window.contains(k))
        {
            for flag in &mut redacted[start..end] {
                *flag = true;
            }
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        if redacted[i] {
            out.push_str("[redacted]");
            while i < n && redacted[i] {
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------------
// Frontmatter: Parsen
// ---------------------------------------------------------------------

/// Ein roher Frontmatter-Wert vor der Typisierung.
enum RawValue {
    /// Ein einzelner Skalarwert.
    Scalar(String),
    /// Eine Liste (inline `[a, b]` oder Block `- item`).
    List(Vec<String>),
}

/// Entfernt umschließende `"…"`/`'…'` und entdoppelt interne Anführungszeichen
/// (YAML-artig: `""` → `"` innerhalb `"…"`, `''` → `'` innerhalb `'…'`).
fn unquote(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        return s[1..s.len() - 1].replace("\"\"", "\"");
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_owned()
}

/// Zerlegt ein Dokument in Frontmatter-Block und Body.
///
/// # Errors
/// Textbeschreibung, wenn das Dokument nicht mit `---\n` beginnt oder kein
/// schließendes `---` gefunden wird.
fn split_frontmatter(raw: &str) -> Result<(String, String), String> {
    let normalized = raw.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Err("Dokument beginnt nicht mit '---'".to_owned());
    };
    let Some(end_idx) = find_closing_delimiter(rest) else {
        return Err("kein schließendes '---' gefunden".to_owned());
    };
    let frontmatter = rest[..end_idx].to_owned();
    let after = &rest[end_idx..];
    let after_delim = after
        .strip_prefix("---\n")
        .or_else(|| after.strip_prefix("---"))
        .unwrap_or(after);
    let body = after_delim.strip_prefix('\n').unwrap_or(after_delim);
    Ok((frontmatter, body.to_owned()))
}

/// Sucht die erste Zeile, die exakt `---` lautet; liefert deren Startoffset.
fn find_closing_delimiter(text: &str) -> Option<usize> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        if trimmed == "---" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

/// Parst die Zeilen eines Frontmatter-Blocks in Schlüssel/Rohwert-Paare.
///
/// # Errors
/// Textbeschreibung bei Zeilen ohne `:`, ungültigen Schlüsseln oder
/// unvollständigen `[…]`-Listen.
fn parse_frontmatter_fields(frontmatter: &str) -> Result<HashMap<String, RawValue>, String> {
    let mut fields = HashMap::new();
    let lines: Vec<&str> = frontmatter.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        let Some(colon) = line.find(':') else {
            return Err(format!("Zeile ohne ':': {line:?}"));
        };
        let key = line[..colon].trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("ungültiger Schlüssel: {key:?}"));
        }
        let value_part = line[colon + 1..].trim();
        i += 1;
        if value_part.is_empty() {
            let mut items = Vec::new();
            let mut saw_item = false;
            while i < lines.len() {
                let candidate = lines[i];
                let trimmed = candidate.trim_start();
                if trimmed.is_empty() {
                    break;
                }
                if let Some(item) = trimmed.strip_prefix("- ") {
                    items.push(unquote(item));
                    saw_item = true;
                    i += 1;
                } else if trimmed == "-" {
                    items.push(String::new());
                    saw_item = true;
                    i += 1;
                } else {
                    break;
                }
            }
            if saw_item {
                fields.insert(key.to_owned(), RawValue::List(items));
            } else {
                fields.insert(key.to_owned(), RawValue::Scalar(String::new()));
            }
        } else if let Some(rest) = value_part.strip_prefix('[') {
            let Some(inner) = rest.strip_suffix(']') else {
                return Err(format!("nicht geschlossene Liste bei Schlüssel {key:?}"));
            };
            let items = if inner.trim().is_empty() {
                Vec::new()
            } else {
                inner.split(',').map(|s| unquote(s.trim())).collect()
            };
            fields.insert(key.to_owned(), RawValue::List(items));
        } else {
            fields.insert(key.to_owned(), RawValue::Scalar(unquote(value_part)));
        }
    }
    Ok(fields)
}

/// Parst einen RFC-3339-Zeitstempel.
fn parse_rfc3339(raw: &str) -> Result<OffsetDateTime, String> {
    OffsetDateTime::parse(raw.trim(), &time::format_description::well_known::Rfc3339)
        .map_err(|e| format!("ungültiger Zeitstempel {raw:?}: {e}"))
}

/// Baut einen [`Fact`] aus geparsten Frontmatter-Feldern und Body.
///
/// Fehlende optionale Schlüssel bekommen die in Design §3 genannten
/// Defaults: `confidence = 0.8`, `tags`/`sources` leer, `type = fact`,
/// `scope` = `default_scope` (der Scope der [`FactStore`]-Wurzel, in der der
/// Fakt liegt). `description` ist das einzige Pflichtfeld.
///
/// # Errors
/// Textbeschreibung, wenn `description` fehlt oder ein Feld nicht in seinen
/// Zieltyp parst (`type`, `scope`, `created`, `updated`, `confidence`).
fn fact_from_fields(
    fields: &HashMap<String, RawValue>,
    body: String,
    fallback_name: &str,
    default_scope: FactScope,
) -> Result<Fact, String> {
    let get_scalar = |key: &str| -> Option<String> {
        match fields.get(key) {
            Some(RawValue::Scalar(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        }
    };
    let get_list = |key: &str| -> Vec<String> {
        match fields.get(key) {
            Some(RawValue::List(items)) => items.clone(),
            _ => Vec::new(),
        }
    };

    let name = get_scalar("name").unwrap_or_else(|| fallback_name.to_owned());
    let description =
        get_scalar("description").ok_or_else(|| "Pflichtfeld 'description' fehlt".to_owned())?;
    let fact_type = match get_scalar("type") {
        Some(raw) => raw
            .parse::<FactType>()
            .map_err(|_| format!("unbekannter type: {raw:?}"))?,
        None => FactType::Fact,
    };
    let scope = match get_scalar("scope") {
        Some(raw) => raw
            .parse::<FactScope>()
            .map_err(|_| format!("unbekannter scope: {raw:?}"))?,
        None => default_scope,
    };
    let created = match get_scalar("created") {
        Some(raw) => parse_rfc3339(&raw)?,
        None => OffsetDateTime::now_utc(),
    };
    let updated = match get_scalar("updated") {
        Some(raw) => parse_rfc3339(&raw)?,
        None => created,
    };
    let confidence = match get_scalar("confidence") {
        Some(raw) => raw
            .trim()
            .parse::<f32>()
            .map_err(|_| format!("ungültige confidence: {raw:?}"))?,
        None => 0.8,
    };
    let sources = get_list("sources");
    let tags = get_list("tags");

    Ok(Fact {
        name,
        description,
        fact_type,
        scope,
        created,
        updated,
        confidence,
        sources,
        tags,
        body,
    })
}

/// Baut die [`FactTerms`] aus geparsten Frontmatter-Feldern; fehlende
/// Schlüssel heißen nicht eingestuft und ohne Ende.
///
/// # Errors
/// Textbeschreibung bei einem unlesbaren Wert, auch bei einem leeren oder
/// einer Liste. Er darf nicht als unbegrenzte Gültigkeit durchgehen.
fn terms_from_fields(fields: &HashMap<String, RawValue>) -> Result<FactTerms, String> {
    let scalar = |key: &str| match fields.get(key) {
        None => Ok(None),
        Some(RawValue::Scalar(raw)) if !raw.is_empty() => Ok(Some(raw)),
        Some(_) => Err(format!("ungültiger Wert für {key:?}")),
    };
    Ok(FactTerms {
        sensitivity: match scalar("sensitivity")? {
            Some(raw) => raw
                .parse::<Sensitivity>()
                .map_err(|_| format!("unbekannte sensitivity: {raw:?}"))?,
            None => Sensitivity::default(),
        },
        valid_until: scalar("valid_until")?
            .map(|raw| parse_rfc3339(raw))
            .transpose()?,
    })
}

/// Parst ein vollständiges `facts/<name>.md`-Dokument.
///
/// # Errors
/// Textbeschreibung bei fehlerhaftem Frontmatter (siehe
/// [`split_frontmatter`], [`parse_frontmatter_fields`],
/// [`fact_from_fields`], [`terms_from_fields`]) — nie ein Panic.
fn fact_from_markdown(
    raw: &str,
    fallback_name: &str,
    default_scope: FactScope,
) -> Result<(Fact, FactTerms), String> {
    let (frontmatter, body) = split_frontmatter(raw)?;
    let fields = parse_frontmatter_fields(&frontmatter)?;
    let terms = terms_from_fields(&fields)?;
    let fact = fact_from_fields(&fields, body, fallback_name, default_scope)?;
    Ok((fact, terms))
}

// ---------------------------------------------------------------------
// Frontmatter: Serialisieren
// ---------------------------------------------------------------------

/// Quotet einen Skalarwert, falls er Zeichen enthält, die das strenge
/// Parsing sonst falsch verstehen würde (`:`, `#`, `"`, oder ein
/// Listen-/Kommentar-einleitendes Zeichen am Anfang).
///
/// Zeilenumbrüche werden zu Leerzeichen: der Parser liest zeilenweise, ein
/// Umbruch im Wert könnte sonst einen eigenen Schlüssel (z. B. `sources`)
/// einschleusen.
fn escape_scalar(s: &str) -> String {
    let s = s.replace(['\n', '\r'], " ");
    let needs_quote = s.is_empty()
        || s.contains(':')
        || s.contains('#')
        || s.contains('"')
        || s.starts_with([' ', '-', '[', '\'']);
    if needs_quote {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Formatiert einen Zeitstempel als RFC 3339 (`…Z`).
fn format_rfc3339(ts: OffsetDateTime) -> String {
    ts.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| ts.unix_timestamp().to_string())
}

/// Serialisiert einen [`Fact`] mit seinen [`FactTerms`] als vollständiges
/// Markdown-Dokument (`---\n<frontmatter>\n---\n\n<body>`).
///
/// Schreibt ausschließlich die in Design §3 gezeigten Schlüssel, dazu
/// `sensitivity` und `valid_until`, wenn sie gesetzt sind — jedes
/// unbekannte Feld eines zuvor gelesenen Dokuments ist damit beim Schreiben
/// verloren (siehe Modul-Doku).
fn to_markdown(fact: &Fact, terms: FactTerms) -> String {
    let mut fm = String::new();
    fm.push_str(&format!("name: {}\n", fact.name));
    fm.push_str(&format!(
        "description: {}\n",
        escape_scalar(&fact.description)
    ));
    fm.push_str(&format!("type: {}\n", fact.fact_type.as_str()));
    fm.push_str(&format!("scope: {}\n", fact.scope.as_str()));
    fm.push_str(&format!("created: {}\n", format_rfc3339(fact.created)));
    fm.push_str(&format!("updated: {}\n", format_rfc3339(fact.updated)));
    fm.push_str(&format!("confidence: {:.2}\n", fact.confidence));
    if fact.sources.is_empty() {
        fm.push_str("sources: []\n");
    } else {
        fm.push_str("sources:\n");
        for source in &fact.sources {
            fm.push_str(&format!("  - {}\n", escape_scalar(source)));
        }
    }
    let tags = fact
        .tags
        .iter()
        .map(|t| escape_scalar(t))
        .collect::<Vec<_>>()
        .join(", ");
    fm.push_str(&format!("tags: [{tags}]\n"));
    if terms.sensitivity != Sensitivity::Unspecified {
        fm.push_str(&format!("sensitivity: {}\n", terms.sensitivity));
    }
    if let Some(until) = terms.valid_until {
        fm.push_str(&format!("valid_until: {}\n", format_rfc3339(until)));
    }

    let body = if fact.body.ends_with('\n') || fact.body.is_empty() {
        fact.body.clone()
    } else {
        format!("{}\n", fact.body)
    };
    format!("---\n{fm}---\n\n{body}")
}

// ---------------------------------------------------------------------
// Nutzungszähler (`usage.json`)
// ---------------------------------------------------------------------

/// Ein Eintrag in `usage.json`: Trefferzahl plus letzter Zugriff.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UsageEntry {
    /// Anzahl aufgezeichneter Nutzungen.
    count: u64,
    /// Zeitpunkt der letzten Nutzung.
    #[serde(with = "time::serde::rfc3339")]
    last_used: OffsetDateTime,
    /// Wie oft der gelieferte Fakt heuristisch erwähnt wurde.
    /// Ältere Dateien kennen das Feld
    /// nicht und lesen `0`.
    #[serde(default)]
    used: u64,
    /// Wie oft eine Korrekturheuristik nach Lieferung auf den Namen passte.
    /// Ältere Dateien lesen `0`.
    #[serde(default)]
    corrected: u64,
    /// Werkzeugaufrufe nach der Lieferung, die erfolgreich endeten (nur
    /// Beobachtung, kein Verfallskriterium). Ältere Dateien lesen `0`.
    #[serde(default)]
    outcome_ok: u64,
    /// Werkzeugaufrufe nach der Lieferung, die fehlschlugen.
    #[serde(default)]
    outcome_err: u64,
}

/// Rückmeldung zu einem Fakt: geliefert, genutzt, korrigiert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feedback {
    /// Lieferungen seit dem letzten Zurücksetzen.
    pub delivered: u64,
    /// Davon genutzt.
    pub used: u64,
    /// Korrekturen nach der Lieferung.
    pub corrected: u64,
}

impl Feedback {
    /// Heuristische Erwähnungsquote (`None` ohne Lieferung), keine
    /// verifizierte Richtigkeit oder Kausalität.
    #[must_use]
    pub fn precision(&self) -> Option<f64> {
        (self.delivered > 0).then(|| {
            // Zähler sind klein; die Rundung ist hier unkritisch.
            #[allow(clippy::cast_precision_loss)]
            let ratio = self.used as f64 / self.delivered as f64;
            ratio.min(1.0)
        })
    }
}

enum FactRead {
    Ordinary,
    Mounted { max_bytes: usize },
}

/// Liest eine Datei symlink-sicher; `Ok(None)` wenn sie nicht existiert.
fn read_optional_no_symlink(path: &Path, mode: FactRead) -> MemoryResult<Option<Vec<u8>>> {
    match harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only()) {
        Ok(mut file) => {
            let max_bytes = match mode {
                FactRead::Ordinary => None,
                FactRead::Mounted { max_bytes } => {
                    // Separate mount directories can still share a hard-linked
                    // fact. Check the opened descriptor before reading any bytes.
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let metadata = file.metadata().map_err(|source| MemoryError::Io {
                            path: path.to_path_buf(),
                            source,
                        })?;
                        if !metadata.is_file() || metadata.nlink() != 1 {
                            return Err(MemoryError::Io {
                                path: path.to_path_buf(),
                                source: io::ErrorKind::PermissionDenied.into(),
                            });
                        }
                    }
                    Some(max_bytes)
                }
            };
            let mut buf = Vec::new();
            let result = if let Some(max) = max_bytes {
                let probe = u64::try_from(max.saturating_add(1)).unwrap_or(u64::MAX);
                file.take(probe).read_to_end(&mut buf)
            } else {
                file.read_to_end(&mut buf)
            };
            result.map_err(|e| MemoryError::Io {
                path: path.to_path_buf(),
                source: e,
            })?;
            if let Some(max) = max_bytes
                && buf.len() > max
            {
                return Err(MemoryError::LimitExceeded {
                    limit: "max_fact_file_bytes",
                    max,
                    actual: buf.len(),
                });
            }
            Ok(Some(buf))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(MemoryError::Io {
            path: path.to_path_buf(),
            source: e,
        }),
    }
}

// ---------------------------------------------------------------------
// FactStore
// ---------------------------------------------------------------------

pub(crate) const MAX_RECALL_BYTES: usize = 16 * 1024;

/// Unlike explicit legacy reads, automatic selection must never infer a name,
/// scope, date or classification. Round-tripping also rejects duplicate keys.
fn decode_auto_recall(
    scope: FactScope,
    name: &str,
    bytes: &[u8],
    now: OffsetDateTime,
) -> Option<(Fact, FactTerms)> {
    if !FactStore::is_valid_name(name) || bytes.len() > MAX_RECALL_BYTES {
        return None;
    }
    let raw = std::str::from_utf8(bytes).ok()?;
    let (fact, terms) = fact_from_markdown(raw, name, scope).ok()?;
    if fact.name != name
        || fact.scope != scope
        || !terms.auto_recall(now)
        || !(0.0..=1.0).contains(&fact.confidence)
        || fact.created > fact.updated
        || fact.updated > now
        || to_markdown(&fact, terms).as_bytes() != bytes
    {
        return None;
    }
    Some((fact, terms))
}

/// A normal, valid, exact-revision fact from one already-authorized mounted
/// record. This contains no approval or proof that a source claim is true.
/// The trusted host must independently bind the record to the current part,
/// and recheck the digest and permission before using it. Metadata advisors
/// can consume the digest and bounded fields without copying the fact text.
pub struct NativeRecallSnapshot {
    fact: Fact,
    digest: harw_types::ContentDigest,
}
impl NativeRecallSnapshot {
    #[must_use]
    pub fn fact(&self) -> &Fact {
        &self.fact
    }
    #[must_use]
    pub fn digest(&self) -> harw_types::ContentDigest {
        self.digest
    }
}

/// Dateibasierter Speicher für Fakten unter einer Wurzel (Projekt oder
/// Global), siehe Design §2/§3.
///
/// # Beschreibung
/// Layout unterhalb von `root`:
/// ```text
/// <root>/
///   facts/<name>.md   ← ein Fakt je Datei
///   MEMORY.md         ← generierter Index (write_index)
///   usage.json        ← Legacy-Nutzungszähler ohne Revision
///   revision_feedback.json ← Beobachtungszähler je exakter Fakt-Revision
/// ```
pub struct FactStore {
    /// Speicherwurzel (Projekt- oder Global-Verzeichnis).
    root: PathBuf,
    /// Scope dieser Wurzel — Default für Fakten ohne `scope`-Frontmatter.
    scope: FactScope,
    /// Obergrenzen für [`Self::write`]; Vorgabe: unbegrenzt.
    limits: FactLimits,
    /// Herkunft neuer Einträge; `None` heißt unbekannt.
    origin: Option<OriginLabel>,
}

/// Optionale Obergrenzen für [`FactStore::write`] (`[memory] max_facts` und
/// `max_body_bytes`).
///
/// # Beschreibung
/// `None` heißt unbegrenzt — der Vorgabewert ([`Default`]) ändert das
/// Verhalten eines Stores nicht. Gesetzt werden die Grenzen über
/// [`FactStore::with_limits`]; sie gelten nur für diese Instanz.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FactLimits {
    /// Höchstzahl Fakten in der Wurzel. Wirkt nur auf *neue* Fakten; ein
    /// vorhandener Fakt darf auch bei vollem Store aktualisiert werden.
    pub max_facts: Option<usize>,
    /// Höchstgröße des Bodys in Bytes, gemessen nach der Schwärzung.
    pub max_body_bytes: Option<usize>,
}

impl FactStore {
    /// Öffnet den Store an `root`, legt `<root>/facts/` mit Rechten `0700`
    /// an, falls es fehlt.
    ///
    /// # Errors
    /// [`MemoryError::Io`], wenn das Verzeichnis nicht angelegt oder seine
    /// Rechte nicht gesetzt werden können.
    pub fn open(root: impl AsRef<Path>, scope: FactScope) -> MemoryResult<Self> {
        let root = root.as_ref().to_path_buf();
        let facts_dir = root.join("facts");
        fs::create_dir_all(&facts_dir).map_err(|e| MemoryError::Io {
            path: facts_dir.clone(),
            source: e,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&facts_dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                MemoryError::Io {
                    path: facts_dir.clone(),
                    source: e,
                }
            })?;
        }
        Ok(Self {
            root,
            scope,
            limits: FactLimits::default(),
            origin: None,
        })
    }

    /// Open an existing store without creating or changing any directory.
    /// The caller still owns authorization and control of the storage ancestry.
    ///
    /// # Errors
    /// Fails if the root or its facts directory is missing or is not a directory.
    pub fn open_existing(root: impl AsRef<Path>, scope: FactScope) -> MemoryResult<Self> {
        let root = root.as_ref().to_path_buf();
        let facts_dir = root.join("facts");
        for path in [&root, &facts_dir] {
            let metadata = fs::symlink_metadata(path).map_err(|source| MemoryError::Io {
                path: path.clone(),
                source,
            })?;
            if !metadata.is_dir() {
                return Err(MemoryError::Io {
                    path: path.clone(),
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "fact store directory required",
                    ),
                });
            }
        }
        Ok(Self {
            root,
            scope,
            limits: FactLimits::default(),
            origin: None,
        })
    }

    /// Whether this name can select a single fact in a store.
    #[must_use]
    pub fn is_valid_name(name: &str) -> bool {
        validate_name(name).is_ok()
    }

    pub(crate) const fn scope(&self) -> FactScope {
        self.scope
    }

    /// Setzt die Obergrenzen, die [`Self::write`] durchsetzt (Builder).
    #[must_use]
    pub fn with_limits(mut self, limits: FactLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Setzt die Herkunft, die [`Self::write`] neuen Fakten gibt (Builder).
    ///
    /// Nur vertrauenswürdiger Laufzeitcode darf das aufrufen, und nur mit einer
    /// selbst aufgelösten Herkunft, nie mit einem Wert aus Nutzer-, Modell-
    /// oder Repository-Eingaben.
    #[must_use]
    pub fn with_origin(mut self, origin: OriginLabel) -> Self {
        self.origin = Some(origin);
        self
    }

    pub(crate) const fn origin_label(&self) -> Option<&OriginLabel> {
        self.origin.as_ref()
    }

    /// Herkunft eines hier neu geschriebenen Texts. Ein Projektordner enthält
    /// nie belegtes allgemeines Wissen.
    fn write_origin(&self) -> Origin {
        match &self.origin {
            None => Origin::Unknown,
            Some(OriginLabel::General) if self.scope == FactScope::Project => Origin::Unknown,
            Some(label) => Origin::from(label),
        }
    }

    /// Herkunft von `fact`, wie dieser Store sie belegen kann.
    ///
    /// # Beschreibung
    /// Im globalen Scope gilt [`Origin::from_sources`]. Dateien im
    /// Projekt-Scope können aus einem Repository stammen: dort zählt ein Label
    /// nur, wenn es dem über [`Self::with_origin`] gesetzten Projekt
    /// entspricht, alles andere ist [`Origin::Unknown`]. Maßgeblich ist der
    /// Scope des Stores, nicht der im Fakt.
    #[must_use]
    pub fn origin_of(&self, fact: &Fact, session_in_project: impl Fn(&str) -> bool) -> Origin {
        let origin = Origin::from_sources(&fact.sources, session_in_project);
        let trusted = match self.scope {
            FactScope::Global => true,
            FactScope::Project => matches!(
                (&self.origin, &origin),
                (Some(OriginLabel::Project(own)), Origin::Project(Some(found))) if own == found
            ),
        };
        if trusted { origin } else { Origin::Unknown }
    }

    /// Anzahl der Fakt-Dateien (`facts/*.md`), ohne sie zu parsen.
    fn count_fact_files(&self) -> MemoryResult<usize> {
        let dir = self.root.join("facts");
        let entries = fs::read_dir(&dir).map_err(|e| MemoryError::Io {
            path: dir.clone(),
            source: e,
        })?;
        let mut count = 0usize;
        for entry in entries {
            let entry = entry.map_err(|e| MemoryError::Io {
                path: dir.clone(),
                source: e,
            })?;
            if entry.path().extension().and_then(|s| s.to_str()) == Some("md") {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Pfad von `facts/<name>.md`, nach Namensvalidierung.
    ///
    /// # Errors
    /// [`MemoryError::InvalidFactName`], wenn `name` nicht
    /// `[a-z0-9][a-z0-9-]{0,59}` entspricht (Pfad-Traversal-Schutz).
    pub fn path_for(&self, name: &str) -> MemoryResult<PathBuf> {
        validate_name(name)?;
        Ok(self.root.join("facts").join(format!("{name}.md")))
    }

    fn usage_path(&self) -> PathBuf {
        self.root.join("usage.json")
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("MEMORY.md")
    }

    /// Schreibt `fact` atomar nach `facts/<name>.md`.
    ///
    /// # Beschreibung
    /// `updated` wird auf jetzt gesetzt; existiert bereits eine Datei für
    /// `fact.name`, bleibt deren `created` erhalten (sonst wird
    /// `fact.created` übernommen). `body`, `description` und jedes `tag`
    /// laufen vor dem Schreiben durch [`redact`]. Regeneriert danach
    /// `MEMORY.md` über [`Self::write_index`].
    ///
    /// Reservierte Einträge in `fact.sources` (`project:`, `promoted_from:`)
    /// werden verworfen. Die Herkunft kommt aus [`Self::with_origin`]; bleibt
    /// der Inhalt eines vorhandenen Fakts gleich, bleibt auch dessen Herkunft
    /// samt Vermerk, sonst werden beide Herkünfte zusammengeführt. Einstufung
    /// und Gültigkeit einer vorhandenen Datei bleiben unverändert, siehe
    /// [`Self::write_with_terms`].
    ///
    /// # Errors
    /// [`MemoryError::InvalidFactName`] bei ungültigem `fact.name`;
    /// [`MemoryError::LimitExceeded`], wenn eine über [`Self::with_limits`]
    /// gesetzte Obergrenze überschritten würde (nichts wird geschrieben);
    /// [`MemoryError::Io`] bei Schreibfehlern; Fehler von
    /// [`Self::read`]/[`Self::write_index`] werden durchgereicht.
    pub fn write(&self, fact: &Fact) -> MemoryResult<()> {
        self.write_with_sources(fact, None, |existing, to_write| {
            self.sources_for_write(existing, to_write)
        })
    }

    /// Wie [`Self::write`], setzt aber zugleich Einstufung und Gültigkeit.
    ///
    /// # Errors
    /// Wie [`Self::write`]; [`MemoryError::InvalidEnumValue`], wenn sich
    /// `terms.valid_until` nicht als RFC 3339 ausdrücken lässt (nichts wird
    /// geschrieben).
    pub fn write_with_terms(&self, fact: &Fact, terms: FactTerms) -> MemoryResult<()> {
        if let Some(until) = terms.valid_until {
            let value = format_rfc3339(until);
            if parse_rfc3339(&value).is_err() {
                return Err(MemoryError::InvalidEnumValue {
                    field: "valid_until",
                    value,
                });
            }
        }
        self.write_with_sources(fact, Some(terms), |existing, to_write| {
            self.sources_for_write(existing, to_write)
        })
    }

    /// Wie [`Self::write`], aber mit ausdrücklich bestimmter Herkunft: die
    /// `sources` von `fact` gelten als vertrauenswürdig, die Herkunft einer
    /// vorhandenen Datei zählt nicht. Nur für Promotion und Dedupe.
    ///
    /// `terms` setzt im selben Schreibvorgang Einstufung und Gültigkeit. Sie
    /// stammen aus gespeicherten Fakten, siehe [`Self::terms`].
    ///
    /// # Errors
    /// Wie [`Self::write`].
    pub(crate) fn write_with_provenance_and_terms(
        &self,
        fact: &Fact,
        origin: &Origin,
        terms: Option<FactTerms>,
    ) -> MemoryResult<()> {
        self.write_with_sources(fact, terms, |_, to_write| {
            labelled_sources(&to_write.sources, origin)
        })
    }

    /// `sources` eines gewöhnlichen Schreibvorgangs. `to_write` ist bereits
    /// geschwärzt.
    fn sources_for_write(&self, existing: Option<&Fact>, to_write: &Fact) -> Vec<String> {
        let mut sources: Vec<String> = to_write
            .sources
            .iter()
            .filter(|source| !is_reserved_source(source))
            .cloned()
            .collect();
        let Some(existing) = existing else {
            return labelled_sources(&sources, &self.write_origin());
        };
        let reserved = existing
            .sources
            .iter()
            .filter(|source| is_reserved_source(source));
        if existing.description == to_write.description
            && existing.body.trim_end_matches('\n') == to_write.body.trim_end_matches('\n')
            && existing.tags == to_write.tags
        {
            sources.extend(reserved.cloned());
            return sources;
        }
        let origin = self
            .origin_of(existing, |_| false)
            .combine(&self.write_origin());
        sources.extend(reserved.filter(|source| !is_origin_label(source)).cloned());
        labelled_sources(&sources, &origin)
    }

    /// Gemeinsamer Ablauf von [`Self::write`], [`Self::write_with_terms`] und
    /// [`Self::write_with_provenance_and_terms`]; `sources` bestimmt die Belege aus der
    /// vorhandenen Datei und dem geschwärzten neuen Fakt. Ohne `terms` gelten
    /// die der vorhandenen Datei weiter.
    fn write_with_sources(
        &self,
        fact: &Fact,
        terms: Option<FactTerms>,
        sources: impl FnOnce(Option<&Fact>, &Fact) -> Vec<String>,
    ) -> MemoryResult<()> {
        validate_name(&fact.name)?;
        let path = self.path_for(&fact.name)?;
        let (existing, stored) = self
            .read_record(&fact.name, FactRead::Ordinary)?
            .map_or((None, FactTerms::default()), |(fact, terms)| {
                (Some(fact), terms)
            });
        let created = match &existing {
            Some(existing) => existing.created,
            None => fact.created,
        };

        let mut to_write = fact.clone();
        to_write.created = created;
        to_write.updated = OffsetDateTime::now_utc();
        to_write.description = redact(&to_write.description);
        to_write.body = redact(&to_write.body);
        to_write.tags = to_write.tags.iter().map(|t| redact(t)).collect();
        to_write.sources = sources(existing.as_ref(), &to_write);

        if let Some(max) = self.limits.max_body_bytes
            && to_write.body.len() > max
        {
            return Err(MemoryError::LimitExceeded {
                limit: "max_body_bytes",
                max,
                actual: to_write.body.len(),
            });
        }
        if existing.is_none()
            && let Some(max) = self.limits.max_facts
        {
            let count = self.count_fact_files()?;
            if count >= max {
                return Err(MemoryError::LimitExceeded {
                    limit: "max_facts",
                    max,
                    actual: count + 1,
                });
            }
        }

        let markdown = to_markdown(&to_write, terms.unwrap_or(stored));
        harw_fsutil::write_atomic(
            &path,
            markdown.as_bytes(),
            harw_fsutil::AtomicWriteOptions::with_mode(FACT_FILE_MODE),
        )
        .map_err(|e| MemoryError::Io {
            path: path.clone(),
            source: e,
        })?;
        self.write_index()
    }

    /// Schreibt `fact` ohne `created`/`updated`-Pflege und ohne erneute
    /// Redaction — genutzt von [`Self::decay`], das nur `confidence` ändert
    /// und keine „Nutzung" des Inhalts darstellt. Die [`FactTerms`] der
    /// vorhandenen Datei bleiben; ist sie nicht lesbar, wird nichts geschrieben.
    fn write_raw(&self, fact: &Fact) -> MemoryResult<()> {
        let path = self.path_for(&fact.name)?;
        let terms = self.terms(&fact.name)?.unwrap_or_default();
        // Auch der Rohpfad redigiert: ein bereits (vor dem Härten von
        // `redact`) abgelegtes Geheimnis wird beim Verfall nicht
        // weitergeschrieben.
        let mut safe = fact.clone();
        safe.description = redact(&safe.description);
        safe.body = redact(&safe.body);
        safe.tags = safe.tags.iter().map(|t| redact(t)).collect();
        let markdown = to_markdown(&safe, terms);
        harw_fsutil::write_atomic(
            &path,
            markdown.as_bytes(),
            harw_fsutil::AtomicWriteOptions::with_mode(FACT_FILE_MODE),
        )
        .map_err(|e| MemoryError::Io { path, source: e })
    }

    /// Liest `facts/<name>.md`, `Ok(None)` wenn die Datei fehlt. Auch ein
    /// abgelaufener Fakt kommt zurück, damit ihn der Eigentümer verwalten kann.
    ///
    /// # Errors
    /// [`MemoryError::InvalidFactName`] bei ungültigem `name`;
    /// [`MemoryError::FrontmatterInvalid`] bei fehlerhaftem Inhalt;
    /// [`MemoryError::Io`] bei sonstigen Lesefehlern (auch: `name` zeigt auf
    /// einen Symlink — das letzte Pfadglied wird nie verfolgt).
    pub fn read(&self, name: &str) -> MemoryResult<Option<Fact>> {
        Ok(self
            .read_record(name, FactRead::Ordinary)?
            .map(|(fact, _)| fact))
    }

    /// Einstufung und Gültigkeit von `facts/<name>.md`, `Ok(None)` wenn die
    /// Datei fehlt. Ein abgelaufener Fakt ist hier noch lesbar.
    ///
    /// # Errors
    /// Wie [`Self::read`].
    pub fn terms(&self, name: &str) -> MemoryResult<Option<FactTerms>> {
        Ok(self
            .read_record(name, FactRead::Ordinary)?
            .map(|(_, terms)| terms))
    }

    /// Decode one bounded, already-authorized record opened through a
    /// caller-held directory descriptor. Neither the file name nor its
    /// embedded scope may redirect an existing mount. An expired record is None.
    #[must_use]
    pub fn decode_mounted(scope: FactScope, name: &str, bytes: &[u8]) -> Option<Fact> {
        if !Self::is_valid_name(name) || bytes.len() > 16 * 1024 {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let (fact, terms) = fact_from_markdown(text, name, scope).ok()?;
        (fact.name == name && fact.scope == scope && !terms.expired(OffsetDateTime::now_utc()))
            .then_some(fact)
    }

    /// A native model's automatic recall decoder. The caller must open the
    /// bytes through its exact current authorized directory descriptor. This
    /// does not accept a path or scope from model input. The first rollout
    /// deliberately supports only explicitly labelled own-project records;
    /// no shared, unclassified, legacy or sensitive records. Scope, origin,
    /// sensitivity, expiration and content digest all derive from the same
    /// immutable bounded observation, not a second file read.
    #[must_use]
    pub fn decode_mounted_native_recall(
        name: &str,
        bytes: &[u8],
        expected: &OriginLabel,
        now: OffsetDateTime,
    ) -> Option<NativeRecallSnapshot> {
        if !matches!(expected, OriginLabel::Project(_)) {
            return None;
        }
        let (fact, _) = decode_auto_recall(FactScope::Project, name, bytes, now)?;
        if Origin::from_sources(&fact.sources, |_| false) != Origin::from(expected) {
            return None;
        }
        Some(NativeRecallSnapshot {
            fact,
            digest: harw_types::ContentDigest::of(bytes),
        })
    }

    /// An expired record reads like a missing one.
    pub(crate) fn read_mounted(&self, name: &str, max_bytes: usize) -> MemoryResult<Option<Fact>> {
        Ok(self
            .read_record(name, FactRead::Mounted { max_bytes })?
            .filter(|(_, terms)| !terms.expired(OffsetDateTime::now_utc()))
            .map(|(fact, _)| fact))
    }

    fn read_record(&self, name: &str, mode: FactRead) -> MemoryResult<Option<(Fact, FactTerms)>> {
        let path = self.path_for(name)?;
        let Some(bytes) = read_optional_no_symlink(&path, mode)? else {
            return Ok(None);
        };
        let raw = String::from_utf8(bytes).map_err(|e| MemoryError::FrontmatterInvalid {
            path: path.clone(),
            reason: format!("ungültiges UTF-8: {e}"),
        })?;
        fact_from_markdown(&raw, name, self.scope)
            .map(Some)
            .map_err(|reason| MemoryError::FrontmatterInvalid { path, reason })
    }

    /// Check the exact same canonical, normal, current origin rules used by
    /// automatic recall. The owner supplies a bounded descriptor snapshot;
    /// this returns no content or permission.
    pub(crate) fn recall_revision_from_bytes(&self, name: &str, bytes: &[u8])
        -> Option<harw_types::ContentDigest>
    {
        self.recall_metadata_from_bytes(name, bytes).map(|(revision, _)| revision)
    }

    pub(crate) fn recall_metadata_from_bytes(&self, name: &str, bytes: &[u8])
        -> Option<(harw_types::ContentDigest, FactType)>
    {
        let (fact, _) = decode_auto_recall(self.scope, name, bytes, OffsetDateTime::now_utc())?;
        if self.scope == FactScope::Project
            && let Some(origin) = self.origin_label()
            && (!matches!(origin, OriginLabel::Project(_))
                || self.origin_of(&fact, |_| false) != Origin::from(origin))
        {
            return None;
        }
        Some((harw_types::ContentDigest::of(bytes), fact.fact_type))
    }

    /// One bounded read per record for automatic context selection, newest
    /// first. Each revision covers the same bytes as its fact and terms.
    /// The caller owns authorization of the store and its ancestry,
    /// including origin filtering for shared stores. A matching scope alone
    /// grants no read rights. Unclassified or noncanonical facts are omitted.
    ///
    /// # Errors
    /// A mismatched store, unsafe directory or file, or failed read invalidates
    /// the selection. Callers must not substitute an explicit list or search.
    #[cfg(unix)]
    pub fn auto_recall_facts(
        &self,
        expected: FactScope,
    ) -> MemoryResult<Vec<(Fact, harw_types::ContentDigest)>> {
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;

        let failed = |source| MemoryError::Io {
            path: self.root.join("facts"),
            source,
        };
        let denied = || failed(io::ErrorKind::PermissionDenied.into());
        if self.scope != expected {
            return Err(denied());
        }
        let root = fs::File::from(harw_fsutil::open_dir_nofollow(&self.root).map_err(failed)?);
        harw_fsutil::ensure_owned_directory(&root).map_err(failed)?;
        let facts = Path::new("facts");
        let dir = harw_fsutil::open_dir_at(root.as_fd(), facts).map_err(failed)?;
        harw_fsutil::ensure_owned_directory(&dir).map_err(failed)?;
        let mut selected = Vec::new();
        let now = OffsetDateTime::now_utc();
        for entry in harw_fsutil::read_dir_names(dir.as_fd()).map_err(failed)? {
            let Some(name) = entry.to_str().and_then(|s| s.strip_suffix(".md")) else {
                continue;
            };
            if !Self::is_valid_name(name) {
                continue;
            }
            let path = Path::new(&entry);
            let record = harw_fsutil::open_beneath(
                dir.as_fd(),
                path,
                harw_fsutil::OpenMode::read_only(),
            )
            .map_err(failed)?;
            harw_fsutil::ensure_private_regular(&record).map_err(failed)?;
            if record.metadata().map_err(failed)?.nlink() != 1 {
                return Err(denied());
            }
            let mut bytes = Vec::new();
            (&record)
                .take(MAX_RECALL_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(failed)?;
            if !harw_fsutil::same_file_at(dir.as_fd(), path, &record).map_err(failed)?
                || record.metadata().map_err(failed)?.nlink() != 1
            {
                return Err(denied());
            }
            let Some((fact, terms)) = decode_auto_recall(expected, name, &bytes, now) else {
                continue;
            };
            if expected == FactScope::Project
                && let Some(origin) = self.origin_label()
                && (!matches!(origin, OriginLabel::Project(_))
                    || self.origin_of(&fact, |_| false) != Origin::from(origin))
            {
                continue;
            }
            selected.push((fact, terms, harw_types::ContentDigest::of(&bytes)));
        }
        let current = fs::File::from(harw_fsutil::open_dir_nofollow(&self.root).map_err(failed)?);
        let before = root.metadata().map_err(failed)?;
        let after = current.metadata().map_err(failed)?;
        if (before.dev(), before.ino()) != (after.dev(), after.ino())
            || !harw_fsutil::same_file_at(current.as_fd(), facts, &dir).map_err(failed)?
        {
            return Err(denied());
        }
        let finished = OffsetDateTime::now_utc();
        let mut facts: Vec<_> = selected
            .into_iter()
            .filter(|(fact, terms, _)| fact.updated <= finished && terms.auto_recall(finished))
            .map(|(fact, _, digest)| (fact, digest))
            .collect();
        facts.sort_by(|(a, _), (b, _)| b.updated.cmp(&a.updated).then_with(|| a.name.cmp(&b.name)));
        Ok(facts)
    }

    /// Automatic recall requires verified directory and file descriptors.
    ///
    /// # Errors
    /// Unsupported where that confinement is unavailable.
    #[cfg(not(unix))]
    pub fn auto_recall_facts(
        &self,
        _expected: FactScope,
    ) -> MemoryResult<Vec<(Fact, harw_types::ContentDigest)>> {
        Err(MemoryError::Io {
            path: self.root.join("facts"),
            source: io::ErrorKind::Unsupported.into(),
        })
    }

    /// Listet alle gültigen Fakten, sortiert nach `updated` absteigend.
    /// Abgelaufene fehlen, und damit auch in Suche, Index und Verfall.
    ///
    /// Beschädigte oder ungültig benannte Dateien werden übersprungen und
    /// per `tracing::warn!` gemeldet, statt den gesamten Aufruf scheitern zu
    /// lassen.
    ///
    /// # Errors
    /// [`MemoryError::Io`], wenn `facts/` selbst nicht gelesen werden kann.
    pub fn list(&self) -> MemoryResult<Vec<Fact>> {
        let dir = self.root.join("facts");
        let now = OffsetDateTime::now_utc();
        let mut out = Vec::new();
        let entries = fs::read_dir(&dir).map_err(|e| MemoryError::Io {
            path: dir.clone(),
            source: e,
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| MemoryError::Io {
                path: dir.clone(),
                source: e,
            })?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            match self.read_record(stem, FactRead::Ordinary) {
                Ok(Some((_, terms))) if terms.expired(now) => {}
                Ok(Some((fact, _))) => out.push(fact),
                Ok(None) => {}
                // The path would name the part of an isolated project.
                Err(_) => tracing::warn!("facts: überspringe defekten Fakt"),
            }
        }
        out.sort_by_key(|fact| std::cmp::Reverse(fact.updated));
        Ok(out)
    }

    /// Löscht `facts/<name>.md`, seinen `usage.json`-Eintrag und
    /// regeneriert `MEMORY.md`.
    ///
    /// # Returns
    /// `true`, wenn eine Datei gelöscht wurde; `false`, wenn keine existierte.
    ///
    /// # Errors
    /// [`MemoryError::InvalidFactName`] bei ungültigem `name`;
    /// [`MemoryError::Io`] bei Lösch-/Lesefehlern.
    pub fn delete(&self, name: &str) -> MemoryResult<bool> {
        let path = self.path_for(name)?;
        let revision_path = self.root.join(crate::revision_feedback::REVISION_FEEDBACK_FILE);
        let forget_revisions = || {
            if matches!(fs::symlink_metadata(&revision_path),
                Err(error) if error.kind() == io::ErrorKind::NotFound) { return Ok(()); }
            crate::revision_feedback::forget_name(self, name).map_err(|source| MemoryError::Io {
                path: revision_path.clone(), source,
            })
        };
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A failed post-delete accounting cleanup can be retried.
                self.remove_usage_entry(name)?;
                forget_revisions()?;
                return Ok(false);
            }
            Err(e) => {
                return Err(MemoryError::Io {
                    path: path.clone(),
                    source: e,
                });
            }
        }
        fs::remove_file(&path).map_err(|e| MemoryError::Io {
            path: path.clone(),
            source: e,
        })?;
        self.remove_usage_entry(name)?;
        forget_revisions()?;
        self.write_index()?;
        Ok(true)
    }

    /// Stichwortsuche über alle Fakten.
    ///
    /// # Beschreibung
    /// Score je Stichwort (klein geschrieben, `contains`-Vergleich):
    /// Treffer im `name` zählt 3×, in `description`/`tags` 2×, im `body` 1×.
    /// Fakten mit Score 0 fallen heraus. Sortiert nach Score absteigend,
    /// bei Gleichstand nach `updated` absteigend; liefert höchstens `limit`
    /// Treffer.
    ///
    /// # Errors
    /// Fehler von [`Self::list`].
    pub fn search(&self, keywords: &[&str], limit: usize) -> MemoryResult<Vec<Fact>> {
        Ok(Self::rank_by_keywords(self.list()?, keywords, limit, |fact| fact))
    }

    /// Rank only the supplied selection, without reopening the store. For
    /// automatic recall, filter the snapshot by current access before ranking
    /// so inaccessible records cannot displace visible ones at the cutoff.
    #[must_use]
    pub fn rank_recall(
        facts: Vec<(Fact, harw_types::ContentDigest)>,
        keywords: &[&str],
        limit: usize,
    ) -> Vec<(Fact, harw_types::ContentDigest)> {
        Self::rank_by_keywords(facts, keywords, limit, |(fact, _)| fact)
    }

    fn rank_by_keywords<T>(
        facts: Vec<T>,
        keywords: &[&str],
        limit: usize,
        fact_of: impl Fn(&T) -> &Fact,
    ) -> Vec<T> {
        let lowered: Vec<String> = keywords
            .iter()
            .map(|k| k.to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        let mut scored: Vec<(i64, T)> = facts
            .into_iter()
            .filter_map(|fact| {
                let score = score_fact(fact_of(&fact), &lowered);
                (score > 0).then_some((score, fact))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| fact_of(&b.1).updated.cmp(&fact_of(&a.1).updated))
        });
        scored.truncate(limit);
        scored.into_iter().map(|(_, fact)| fact).collect()
    }

    /// Regeneriert `MEMORY.md`: eine Überschrift je [`FactType`] (in
    /// [`FactType::ALL`]-Reihenfolge), darunter je Fakt eine Zeile,
    /// alphabetisch nach `name` sortiert — deterministisch bei jedem Lauf.
    ///
    /// # Errors
    /// Fehler von [`Self::list`]; [`MemoryError::Io`] beim Schreiben.
    pub fn write_index(&self) -> MemoryResult<()> {
        let facts = self.list()?;
        let mut by_type: HashMap<FactType, Vec<&Fact>> = HashMap::new();
        for fact in &facts {
            by_type.entry(fact.fact_type).or_default().push(fact);
        }
        let mut out = format!("# Gedächtnis ({})\n\n", self.scope.as_str());
        for fact_type in FactType::ALL {
            let Some(mut group) = by_type.remove(&fact_type) else {
                continue;
            };
            group.sort_by(|a, b| a.name.cmp(&b.name));
            out.push_str(&format!("## {}\n", fact_type.heading()));
            for fact in group {
                let desc = truncate_chars(&fact.description, 80);
                let date = format_date(fact.updated);
                out.push_str(&format!(
                    "- [{desc}](facts/{}.md) — {}, aktualisiert {date}\n",
                    fact.name,
                    fact_type.as_str()
                ));
            }
            out.push('\n');
        }
        let path = self.index_path();
        harw_fsutil::write_atomic(
            &path,
            out.as_bytes(),
            harw_fsutil::AtomicWriteOptions::with_mode(FACT_FILE_MODE),
        )
        .map_err(|e| MemoryError::Io { path, source: e })
    }

    fn read_usage_map(&self) -> MemoryResult<HashMap<String, UsageEntry>> {
        let path = self.usage_path();
        match read_optional_no_symlink(&path, FactRead::Ordinary)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| MemoryError::Serde {
                context: "usage.json lesen",
                source: e,
            }),
            None => Ok(HashMap::new()),
        }
    }

    fn write_usage_map(&self, map: &HashMap<String, UsageEntry>) -> MemoryResult<()> {
        let path = self.usage_path();
        let bytes = serde_json::to_vec_pretty(map).map_err(|e| MemoryError::Serde {
            context: "usage.json schreiben",
            source: e,
        })?;
        harw_fsutil::write_atomic(
            &path,
            &bytes,
            harw_fsutil::AtomicWriteOptions::with_mode(FACT_FILE_MODE),
        )
        .map_err(|e| MemoryError::Io { path, source: e })
    }

    fn remove_usage_entry(&self, name: &str) -> MemoryResult<()> {
        let mut map = self.read_usage_map()?;
        if map.remove(name).is_some() {
            self.write_usage_map(&map)?;
        }
        Ok(())
    }

    /// Zeichnet eine Nutzung für jeden Namen in `names` auf (Zähler +1,
    /// `last_used = jetzt`), gepuffert in einem Schreibvorgang.
    ///
    /// # Errors
    /// [`MemoryError::Serde`]/[`MemoryError::Io`] beim Lesen/Schreiben von
    /// `usage.json`.
    pub fn record_usage(&self, names: &[&str]) -> MemoryResult<()> {
        let mut map = self.read_usage_map()?;
        let now = OffsetDateTime::now_utc();
        for name in names {
            let entry = map.entry((*name).to_owned()).or_insert(UsageEntry {
                count: 0,
                last_used: now,
                used: 0,
                corrected: 0,
                outcome_ok: 0,
                outcome_err: 0,
            });
            entry.count = entry.count.saturating_add(1);
            entry.last_used = now;
        }
        self.write_usage_map(&map)
    }

    /// Zeichnet einen beobachteten Erwähnungstreffer auf, keinen Beleg der
    /// tatsächlichen Nutzung. Unbekannte Namen werden wie bei
    /// [`Self::record_usage`] angelegt; `count` (Lieferungen) bleibt unberührt.
    ///
    /// # Errors
    /// Wie [`Self::record_usage`].
    pub fn record_used(&self, names: &[&str]) -> MemoryResult<()> {
        self.update_feedback(names, |entry| entry.used = entry.used.saturating_add(1))
    }

    /// Zeichnet einen Korrekturhinweis nach Lieferung auf, keine Widerlegung.
    ///
    /// # Errors
    /// Wie [`Self::record_usage`].
    pub fn record_corrected(&self, names: &[&str]) -> MemoryResult<()> {
        self.update_feedback(names, |entry| {
            entry.corrected = entry.corrected.saturating_add(1);
        })
    }

    /// Zeichnet das Ergebnis eines Werkzeugaufrufs nach der Lieferung auf
    /// (reine Beobachtung für `harw doctor`).
    ///
    /// # Errors
    /// Wie [`Self::record_usage`].
    pub fn record_outcome(&self, names: &[&str], is_error: bool) -> MemoryResult<()> {
        self.update_feedback(names, |entry| {
            if is_error {
                entry.outcome_err = entry.outcome_err.saturating_add(1);
            } else {
                entry.outcome_ok = entry.outcome_ok.saturating_add(1);
            }
        })
    }

    /// Werkzeug-Ergebnisse nach Lieferung je Fakt: `(name, ok, fehlgeschlagen)`.
    #[must_use]
    pub fn outcomes_all(&self) -> Vec<(String, u64, u64)> {
        let Ok(map) = self.read_usage_map() else {
            return Vec::new();
        };
        let mut all: Vec<_> = map
            .into_iter()
            .filter(|(_, e)| e.outcome_ok + e.outcome_err > 0)
            .map(|(name, e)| (name, e.outcome_ok, e.outcome_err))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    fn update_feedback(
        &self,
        names: &[&str],
        update: impl Fn(&mut UsageEntry),
    ) -> MemoryResult<()> {
        let mut map = self.read_usage_map()?;
        let now = OffsetDateTime::now_utc();
        for name in names {
            let entry = map.entry((*name).to_owned()).or_insert(UsageEntry {
                count: 0,
                last_used: now,
                used: 0,
                corrected: 0,
                outcome_ok: 0,
                outcome_err: 0,
            });
            update(entry);
        }
        self.write_usage_map(&map)
    }

    /// Rückmeldung zu `name`; `None`, wenn nichts aufgezeichnet ist oder
    /// `usage.json` nicht lesbar ist.
    #[must_use]
    pub fn feedback(&self, name: &str) -> Option<Feedback> {
        let map = self.read_usage_map().ok()?;
        map.get(name).map(|entry| Feedback {
            delivered: entry.count,
            used: entry.used,
            corrected: entry.corrected,
        })
    }

    /// Rückmeldung aller Fakten mit Eintrag, nach Name sortiert (Grundlage
    /// der Präzisionsanzeige in `harw doctor` und `/memory stats`).
    #[must_use]
    pub fn feedback_all(&self) -> Vec<(String, Feedback)> {
        let Ok(map) = self.read_usage_map() else {
            return Vec::new();
        };
        let mut all: Vec<_> = map
            .into_iter()
            .map(|(name, entry)| {
                (
                    name,
                    Feedback {
                        delivered: entry.count,
                        used: entry.used,
                        corrected: entry.corrected,
                    },
                )
            })
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Liest den Nutzungszähler für `name`, `None` wenn nie genutzt oder
    /// `usage.json` nicht lesbar ist (dann wird nur `tracing::warn!`
    /// geloggt — kein Panic, kein Bubble-up für einen reinen Lesehelfer).
    #[must_use]
    pub fn usage(&self, name: &str) -> Option<(u64, OffsetDateTime)> {
        // Retention uses current revision delivery first; name-only legacy
        // counters stay separate and are only the compatibility fallback.
        if fs::symlink_metadata(self.root.join(crate::revision_feedback::REVISION_FEEDBACK_FILE)).is_ok()
            && let Ok(Some(row)) = crate::revision_feedback::current_for_name(self, name)
        {
            return Some((row.delivered, row.last_delivered));
        }
        match self.read_usage_map() {
            Ok(map) => map.get(name).map(|e| (e.count, e.last_used)),
            Err(err) => {
                tracing::warn!(error = %err, "facts: usage.json konnte nicht gelesen werden");
                None
            }
        }
    }

    /// Retention-only snapshot. Exact current delivery rows take priority;
    /// legacy name-only retention counters remain a separate fallback. Read
    /// the two files once for a maintenance pass, not per fact.
    pub(crate) fn usage_snapshot(&self) -> MemoryResult<HashMap<String, (u64, OffsetDateTime)>> {
        let mut usage: HashMap<_, _> = self.read_usage_map()?.into_iter()
            .map(|(name, entry)| (name, (entry.count, entry.last_used))).collect();
        let path = self.root.join(crate::revision_feedback::REVISION_FEEDBACK_FILE);
        if matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
            return Ok(usage);
        }
        let current = crate::revision_feedback::current(self).map_err(|source| MemoryError::Io {
            path, source,
        })?;
        for row in current {
            usage.insert(row.name, (row.delivered, row.last_delivered));
        }
        Ok(usage)
    }

    /// Verdrängung nach Design §5.4 mit Standardfrist
    /// ([`DECAY_DEFAULT_TIMEOUT`]); siehe [`Self::decay_with_deadline`].
    ///
    /// # Errors
    /// Wie [`Self::decay_with_deadline`].
    pub fn decay(&self, max_unused_days: i64, now: OffsetDateTime) -> MemoryResult<Vec<String>> {
        self.decay_with_deadline(max_unused_days, now, Instant::now() + DECAY_DEFAULT_TIMEOUT)
    }

    /// Verdrängung nach Design §5.4: für jeden Fakt ohne Nutzung
    /// (`usage_count == 0`) seit mindestens `max_unused_days` (gemessen ab
    /// `last_used`, oder — ohne Nutzungseintrag — ab `updated`) wird
    /// `confidence` halbiert und die Datei aktualisiert. Fakten, deren neue
    /// `confidence` unter `0.2` fällt, werden **nicht** gelöscht, sondern
    /// nur in der Rückgabe gemeldet.
    ///
    /// # Beschreibung
    /// Zweiphasig: erst wird der gesamte Plan berechnet und dabei `deadline`
    /// geprüft (kein Schreibzugriff); läuft die Frist ab, bricht der Aufruf
    /// ohne jeden Teilzustand ab. Erst danach werden die Dateien atomar
    /// einzeln angewendet; scheitert eine Datei, werden die bereits
    /// geschriebenen auf ihre Originalbytes zurückgesetzt.
    ///
    /// # Errors
    /// [`MemoryError::LockContention`], wenn `deadline` vor dem Anwenden
    /// abläuft (nichts wurde geändert); Fehler von
    /// [`Self::list`]/[`Self::write_index`]; `usage.json`- und Schreibfehler
    /// pro Fakt (nach Rücksetzen der bereits angewendeten Änderungen).
    pub fn decay_with_deadline(
        &self,
        max_unused_days: i64,
        now: OffsetDateTime,
        deadline: Instant,
    ) -> MemoryResult<Vec<String>> {
        let expired = || MemoryError::LockContention {
            attempted: "facts decay: deadline exceeded before apply",
        };
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let facts = self.list()?;
        let usage_map = self.usage_snapshot()?;
        // Phase 1: Plan (Fakt, Pfad, Originalbytes), ohne zu schreiben.
        let mut plan: Vec<(Fact, PathBuf, Vec<u8>)> = Vec::new();
        for mut fact in facts {
            if Instant::now() >= deadline {
                return Err(expired());
            }
            let (count, last_used) = usage_map.get(&fact.name).copied().unwrap_or((0, fact.updated));
            // The configured age-based retention policy remains separate.
            // A mention, a missing mention or a correction heuristic is
            // not a verified outcome of this fact revision.
            let unused_for_too_long =
                count == 0 && (now - last_used).whole_days() >= max_unused_days;
            if !unused_for_too_long {
                continue;
            }
            let path = self.path_for(&fact.name)?;
            let Some(original) = read_optional_no_symlink(&path, FactRead::Ordinary)? else {
                continue;
            };
            fact.confidence *= 0.5;
            plan.push((fact, path, original));
        }
        if Instant::now() >= deadline {
            return Err(expired());
        }
        // Phase 2: anwenden; bei Fehler alles Angewendete zurücksetzen.
        let mut fallen_below = Vec::new();
        for (idx, (fact, _, _)) in plan.iter().enumerate() {
            if let Err(error) = self.write_raw(fact) {
                for (_, path, original) in &plan[..idx] {
                    let _ = harw_fsutil::write_atomic(
                        path,
                        original,
                        harw_fsutil::AtomicWriteOptions::with_mode(FACT_FILE_MODE),
                    );
                }
                return Err(error);
            }
            if fact.confidence < 0.2 {
                fallen_below.push(fact.name.clone());
            }
        }
        self.write_index()?;
        Ok(fallen_below)
    }
}

/// Erste repo-/maschinenspezifische Referenz in `text`, die einen Fakt für
/// die **globale** (projektübergreifende) Ablage disqualifiziert — `None`,
/// wenn `text` sauber ist.
///
/// Erkannt werden: absolute Pfade (`/home/x/y`, `/etc/…`, `~/…`,
/// `C:\…`), repo-relative Dateipfade (`src/lib.rs`, `a/b.toml`),
/// `file:`-Verweise, Zeilenanker (`#L42`) und Git-Remote-URLs
/// (`github.com/…`, `git@…`). Geheimnisse prüft dieser Helfer nicht — dafür
/// gilt [`redact`].
///
/// # Examples
/// ```
/// use harw_memory::facts::find_repo_specific_reference;
///
/// assert!(find_repo_specific_reference("siehe /home/me/proj/src/lib.rs").is_some());
/// assert!(find_repo_specific_reference("bevorzuge kurze Commit-Messages").is_none());
/// ```
#[must_use]
pub fn find_repo_specific_reference(text: &str) -> Option<String> {
    const ABS_ROOTS: &[&str] = &[
        "home",
        "users",
        "usr",
        "etc",
        "tmp",
        "var",
        "opt",
        "root",
        "mnt",
        "srv",
        "workspace",
    ];
    const FILE_EXTS: &[&str] = &[
        "rs", "toml", "md", "json", "yaml", "yml", "ts", "tsx", "js", "py", "go", "java", "c", "h",
        "cpp", "sh", "lock", "txt", "html", "css", "sql",
    ];
    let trim_chars = |c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
    };
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(trim_chars);
        let token = token.trim_end_matches(['.', ':', '!', '?']);
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower.starts_with("file:") {
            return Some(token.to_owned());
        }
        if lower.starts_with("git@")
            || lower.contains("github.com/")
            || lower.contains("gitlab.com/")
            || lower.contains("bitbucket.org/")
        {
            return Some(token.to_owned());
        }
        if token.starts_with("~/") || token == "~" {
            return Some(token.to_owned());
        }
        let bytes = token.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return Some(token.to_owned());
        }
        if token.contains("://") {
            continue;
        }
        if let Some(rest) = token.strip_prefix('/') {
            let mut segs = rest.split('/').filter(|s| !s.is_empty());
            let first = segs.next().unwrap_or("");
            let has_more = segs.next().is_some();
            if has_more || ABS_ROOTS.contains(&first.to_ascii_lowercase().as_str()) {
                return Some(token.to_owned());
            }
            continue;
        }
        if let Some((_, anchor)) = token.rsplit_once("#L")
            && !anchor.is_empty()
            && anchor.chars().all(|c| c.is_ascii_digit() || c == '-')
        {
            return Some(token.to_owned());
        }
        if token.contains('/') {
            let last = token.rsplit('/').next().unwrap_or("");
            let last = last.split(['#', ':']).next().unwrap_or("");
            if let Some((stem, ext)) = last.rsplit_once('.')
                && !stem.is_empty()
                && FILE_EXTS.contains(&ext.to_ascii_lowercase().as_str())
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// Score einer Stichwortsuche für einen Fakt, siehe [`FactStore::search`].
fn score_fact(fact: &Fact, lowered_keywords: &[String]) -> i64 {
    let name_l = fact.name.to_lowercase();
    let desc_l = fact.description.to_lowercase();
    let body_l = fact.body.to_lowercase();
    let tags_l: Vec<String> = fact.tags.iter().map(|t| t.to_lowercase()).collect();
    let mut score = 0i64;
    for kw in lowered_keywords {
        if name_l.contains(kw.as_str()) {
            score += 3;
        }
        if desc_l.contains(kw.as_str()) || tags_l.iter().any(|t| t.contains(kw.as_str())) {
            score += 2;
        }
        if body_l.contains(kw.as_str()) {
            score += 1;
        }
    }
    score
}

/// Kürzt `s` auf höchstens `max` Zeichen (nicht Bytes) — unicode-sicher für
/// Umlaute in `description`.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        s.chars().take(max).collect()
    }
}

/// Formatiert `ts` als `yyyy-mm-dd` für den `MEMORY.md`-Index.
fn format_date(ts: OffsetDateTime) -> String {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    ts.format(&format)
        .unwrap_or_else(|_| ts.unix_timestamp().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use time::Duration;

    fn tmp_root(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("harw-facts-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn sample_fact(name: &str) -> Fact {
        let now = OffsetDateTime::now_utc();
        Fact {
            name: name.to_owned(),
            description: "Warum der Freigabe-Dialog eine Verzögerung hat".to_owned(),
            fact_type: FactType::Decision,
            scope: FactScope::Project,
            created: now,
            updated: now,
            confidence: 0.8,
            sources: vec!["session:01H".to_owned()],
            tags: vec!["tui".to_owned(), "approval".to_owned()],
            body: "Tastendrücke gelten erst nach 250 ms.\nGrund: Race mit Panel-Öffnen.\n"
                .to_owned(),
        }
    }

    // -- slugify ---------------------------------------------------------

    #[test]
    fn slugify_basic_cases() {
        assert_eq!(slugify("TUI Approval Arming!"), "tui-approval-arming");
        assert_eq!(slugify("  leading and trailing  "), "leading-and-trailing");
        assert_eq!(slugify("a---b__c"), "a-b-c");
        assert_eq!(slugify(""), "fakt");
        assert_eq!(slugify("   "), "fakt");
        assert_eq!(slugify("###"), "fakt");
    }

    #[test]
    fn slugify_caps_at_60_chars_without_trailing_dash() {
        let long = "a".repeat(70);
        let slug = slugify(&long);
        assert_eq!(slug.len(), 60);
        assert!(!slug.ends_with('-'));

        let long_with_boundary_dash = format!("{}-{}", "a".repeat(59), "b".repeat(10));
        let slug = slugify(&long_with_boundary_dash);
        assert!(slug.len() <= 60);
        assert!(!slug.ends_with('-'));
    }

    // -- round trip --------------------------------------------------------

    #[test]
    fn write_then_read_round_trips_umlauts_and_multiline_body() -> TestResult {
        let root = tmp_root("roundtrip");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let mut fact = sample_fact("tui-approval-arming");
        fact.description = "Ünïcödé: äöüß Beschreibung".to_owned();
        fact.body = "Zeile 1 mit ö.\nZeile 2 mit ü und ß.\n".to_owned();

        store.write(&fact).map_err(ctx("write"))?;
        let read_back = store
            .read("tui-approval-arming")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("tui-approval-arming"))?;

        assert_eq!(read_back.name, "tui-approval-arming");
        assert_eq!(read_back.description, fact.description);
        assert_eq!(read_back.body, fact.body);
        assert_eq!(read_back.fact_type, FactType::Decision);
        assert_eq!(read_back.scope, FactScope::Project);
        assert_eq!(read_back.sources, fact.sources);
        assert_eq!(read_back.tags, fact.tags);
        assert!((read_back.confidence - 0.8).abs() < 0.01);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn write_preserves_created_and_bumps_updated_on_overwrite() -> TestResult {
        let root = tmp_root("preserve-created");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let fact = sample_fact("stable-name");
        store.write(&fact).map_err(ctx("write"))?;
        let first = store
            .read("stable-name")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("stable-name"))?;

        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut second_write = fact.clone();
        second_write.description = "geändert".to_owned();
        store.write(&second_write).map_err(ctx("write"))?;
        let second = store
            .read("stable-name")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("stable-name"))?;

        assert_eq!(second.created, first.created);
        assert!(second.updated >= first.updated);
        assert_eq!(second.description, "geändert");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn missing_fact_reads_as_none() -> TestResult {
        let root = tmp_root("missing");
        let store = FactStore::open(&root, FactScope::Global).map_err(ctx("FactStore::open"))?;
        assert!(store.read("does-not-exist").map_err(ctx("read"))?.is_none());
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn defaults_apply_when_optional_keys_are_absent() -> TestResult {
        let root = tmp_root("defaults");
        let store = FactStore::open(&root, FactScope::Global).map_err(ctx("FactStore::open"))?;
        let raw = "---\nname: minimal\ndescription: nur das Nötigste\n---\n\nInhalt.\n";
        fs::write(root.join("facts/minimal.md"), raw).map_err(ctx("fs::write"))?;

        let fact = store
            .read("minimal")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("minimal"))?;
        assert_eq!(fact.fact_type, FactType::Fact);
        assert_eq!(fact.scope, FactScope::Global);
        assert!((fact.confidence - 0.8).abs() < f32::EPSILON);
        assert!(fact.tags.is_empty());
        assert!(fact.sources.is_empty());
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- malformed frontmatter --------------------------------------------

    #[test]
    fn missing_closing_delimiter_is_an_error() -> TestResult {
        let root = tmp_root("malformed-no-close");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        fs::write(
            root.join("facts/broken.md"),
            "---\nname: broken\ndescription: x\n\nInhalt ohne Ende.\n",
        )
        .map_err(ctx("fs::write"))?;
        let Err(err) = store.read("broken") else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert!(matches!(err, MemoryError::FrontmatterInvalid { .. }));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn missing_description_is_an_error() -> TestResult {
        let root = tmp_root("malformed-no-desc");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        fs::write(
            root.join("facts/broken.md"),
            "---\nname: broken\n---\n\nInhalt.\n",
        )
        .map_err(ctx("fs::write"))?;
        let Err(err) = store.read("broken") else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert!(matches!(err, MemoryError::FrontmatterInvalid { .. }));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn unclosed_inline_list_is_an_error() -> TestResult {
        let root = tmp_root("malformed-list");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        fs::write(
            root.join("facts/broken.md"),
            "---\nname: broken\ndescription: x\ntags: [a, b\n---\n\nInhalt.\n",
        )
        .map_err(ctx("fs::write"))?;
        let Err(err) = store.read("broken") else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert!(matches!(err, MemoryError::FrontmatterInvalid { .. }));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn list_skips_malformed_files_and_logs() -> TestResult {
        let root = tmp_root("list-skips");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store
            .write(&sample_fact("good-one"))
            .map_err(ctx("write"))?;
        fs::write(
            root.join("facts/broken.md"),
            "---\nname: broken\n---\n\nkeine description.\n",
        )
        .map_err(ctx("fs::write"))?;

        let facts = store.list().map_err(ctx("list"))?;
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].name, "good-one");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- traversal ----------------------------------------------------------

    #[test]
    fn invalid_names_are_rejected() -> TestResult {
        let root = tmp_root("traversal");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        for bad in ["../x", "a/b", "", "Uppercase", "a.b", "a b"] {
            assert!(
                matches!(
                    store.path_for(bad),
                    Err(MemoryError::InvalidFactName { .. })
                ),
                "expected rejection for {bad:?}"
            );
            assert!(matches!(
                store.read(bad),
                Err(MemoryError::InvalidFactName { .. })
            ));
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- search ---------------------------------------------------------

    #[test]
    fn search_ranks_name_match_over_body_match() -> TestResult {
        let root = tmp_root("search");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let mut name_hit = sample_fact("popup-timing");
        name_hit.description = "irrelevant".to_owned();
        name_hit.body = "irrelevant".to_owned();
        store.write(&name_hit).map_err(ctx("write"))?;

        let mut body_hit = sample_fact("other-topic");
        body_hit.description = "irrelevant".to_owned();
        body_hit.body = "erwähnt popup nur im Fließtext".to_owned();
        store.write(&body_hit).map_err(ctx("write"))?;

        let hits = store.search(&["popup"], 10).map_err(ctx("search"))?;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "popup-timing");
        assert_eq!(hits[1].name, "other-topic");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn search_with_no_match_returns_empty() -> TestResult {
        let root = tmp_root("search-empty");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store
            .write(&sample_fact("some-fact"))
            .map_err(ctx("write"))?;
        let hits = store
            .search(&["nirgendwo-erwaehnt"], 10)
            .map_err(ctx("search"))?;
        assert!(hits.is_empty());
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- index -----------------------------------------------------------

    #[test]
    fn index_groups_by_type_in_stable_order() -> TestResult {
        let root = tmp_root("index");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let mut pref = sample_fact("z-pref");
        pref.fact_type = FactType::Preference;
        store.write(&pref).map_err(ctx("write"))?;
        let mut fact_b = sample_fact("b-fact");
        fact_b.fact_type = FactType::Fact;
        store.write(&fact_b).map_err(ctx("write"))?;
        let mut fact_a = sample_fact("a-fact");
        fact_a.fact_type = FactType::Fact;
        store.write(&fact_a).map_err(ctx("write"))?;

        let index = fs::read_to_string(root.join("MEMORY.md")).map_err(ctx("read_to_string"))?;
        assert!(index.starts_with("# Gedächtnis (project)\n\n"));
        let fact_heading = index
            .find("## Fakt")
            .ok_or(TestError::Missing("## Fakt heading"))?;
        let pref_heading = index
            .find("## Präferenz")
            .ok_or(TestError::Missing("## Präferenz heading"))?;
        assert!(
            fact_heading < pref_heading,
            "Fakt muss vor Präferenz stehen"
        );
        let a_pos = index
            .find("a-fact.md")
            .ok_or(TestError::Missing("a-fact.md"))?;
        let b_pos = index
            .find("b-fact.md")
            .ok_or(TestError::Missing("b-fact.md"))?;
        assert!(a_pos < b_pos, "innerhalb der Gruppe alphabetisch nach name");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn delete_removes_file_usage_and_index_line() -> TestResult {
        let root = tmp_root("delete");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store
            .write(&sample_fact("to-delete"))
            .map_err(ctx("write"))?;
        store
            .record_usage(&["to-delete"])
            .map_err(ctx("record_usage"))?;
        assert!(store.usage("to-delete").is_some());

        let deleted = store.delete("to-delete").map_err(ctx("delete"))?;
        assert!(deleted);
        assert!(!root.join("facts/to-delete.md").exists());
        assert!(store.usage("to-delete").is_none());
        let index = fs::read_to_string(root.join("MEMORY.md")).map_err(ctx("read_to_string"))?;
        assert!(!index.contains("to-delete.md"));

        assert!(!store.delete("to-delete").map_err(ctx("delete"))?);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- usage / decay -----------------------------------------------------

    #[test]
    fn usage_counters_persist_across_calls() -> TestResult {
        let root = tmp_root("usage");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store.write(&sample_fact("tracked")).map_err(ctx("write"))?;
        store
            .record_usage(&["tracked"])
            .map_err(ctx("record_usage"))?;
        store
            .record_usage(&["tracked", "tracked"])
            .map_err(ctx("record_usage"))?;

        let (count, _last_used) = store
            .usage("tracked")
            .ok_or(TestError::Missing("tracked usage"))?;
        assert_eq!(count, 3);
        assert!(store.usage("never-used").is_none());
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn decay_halves_confidence_after_unused_window_and_reports_low_confidence() -> TestResult {
        let root = tmp_root("decay");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let mut fact = sample_fact("stale-fact");
        fact.confidence = 0.3;
        store.write(&fact).map_err(ctx("write"))?;

        let now = OffsetDateTime::now_utc();
        // Innerhalb des Fensters: keine Änderung.
        let unchanged = store.decay(90, now).map_err(ctx("decay"))?;
        assert!(unchanged.is_empty());
        let still = store
            .read("stale-fact")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("stale-fact"))?;
        assert!((still.confidence - 0.3).abs() < 0.01);

        // Nach dem Fenster (kein usage-Eintrag => Alter ab `updated`).
        let far_future = now + Duration::days(91);
        let fallen = store.decay(90, far_future).map_err(ctx("decay"))?;
        assert_eq!(fallen, vec!["stale-fact".to_owned()]);
        let decayed = store
            .read("stale-fact")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("stale-fact"))?;
        assert!((decayed.confidence - 0.15).abs() < 0.01);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn decay_skips_facts_with_recorded_usage() -> TestResult {
        let root = tmp_root("decay-used");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let fact = sample_fact("used-fact");
        store.write(&fact).map_err(ctx("write"))?;
        store
            .record_usage(&["used-fact"])
            .map_err(ctx("record_usage"))?;

        let far_future = OffsetDateTime::now_utc() + Duration::days(200);
        let fallen = store.decay(90, far_future).map_err(ctx("decay"))?;
        assert!(fallen.is_empty());
        let unchanged = store
            .read("used-fact")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("used-fact"))?;
        assert!((unchanged.confidence - 0.8).abs() < 0.01);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn feedback_counts_used_and_corrected_and_reports_precision() -> TestResult {
        let root = tmp_root("feedback");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store.write(&sample_fact("helpful")).map_err(ctx("write"))?;
        store
            .record_usage(&["helpful", "helpful", "helpful", "helpful"])
            .map_err(ctx("record_usage"))?;
        store
            .record_used(&["helpful"])
            .map_err(ctx("record_used"))?;
        store
            .record_corrected(&["helpful"])
            .map_err(ctx("record_corrected"))?;
        let feedback = store
            .feedback("helpful")
            .ok_or(TestError::Missing("feedback"))?;
        assert_eq!(
            feedback,
            Feedback {
                delivered: 4,
                used: 1,
                corrected: 1
            }
        );
        assert_eq!(feedback.precision(), Some(0.25));
        assert!(store.feedback("unknown").is_none());
        assert_eq!(store.feedback_all().len(), 1);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn old_usage_files_without_feedback_fields_still_load() -> TestResult {
        let root = tmp_root("feedback-compat");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store.write(&sample_fact("legacy")).map_err(ctx("write"))?;
        fs::write(
            root.join("usage.json"),
            r#"{"legacy":{"count":3,"last_used":"2026-01-01T00:00:00Z"}}"#,
        )
        .map_err(ctx("write usage"))?;
        let feedback = store
            .feedback("legacy")
            .ok_or(TestError::Missing("feedback"))?;
        assert_eq!(
            feedback,
            Feedback {
                delivered: 3,
                used: 0,
                corrected: 0
            }
        );
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn decay_keeps_facts_with_no_heuristic_mentions() -> TestResult {
        let root = tmp_root("decay-useless");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        for name in ["useless", "useful", "fresh"] {
            store.write(&sample_fact(name)).map_err(ctx("write"))?;
        }
        let deliveries = vec!["useless"; FEEDBACK_MIN_DELIVERIES as usize];
        store
            .record_usage(&deliveries)
            .map_err(ctx("record_usage"))?;
        let deliveries = vec!["useful"; FEEDBACK_MIN_DELIVERIES as usize];
        store
            .record_usage(&deliveries)
            .map_err(ctx("record_usage"))?;
        store.record_used(&["useful"]).map_err(ctx("record_used"))?;
        store
            .record_usage(&["fresh"])
            .map_err(ctx("record_usage"))?;

        let now = OffsetDateTime::now_utc();
        store.decay(90, now).map_err(ctx("decay"))?;
        let conf = |name: &str| -> TestResult<f32> {
            Ok(store
                .read(name)
                .map_err(ctx("read"))?
                .ok_or(TestError::Missing("fact"))?
                .confidence)
        };
        assert!((conf("useless")? - 0.8).abs() < 0.01, "no demotion from feedback");
        assert!((conf("useful")? - 0.8).abs() < 0.01, "used facts stay");
        assert!((conf("fresh")? - 0.8).abs() < 0.01, "too few deliveries");
        // Observation counters remain available for independent review.
        store.decay(90, now).map_err(ctx("decay again"))?;
        assert!((conf("useless")? - 0.8).abs() < 0.01);
        assert_eq!(store.feedback("useless").map(|f| f.delivered), Some(FEEDBACK_MIN_DELIVERIES));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn decay_does_not_demote_from_correction_heuristics() -> TestResult {
        let root = tmp_root("decay-corrected");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        store.write(&sample_fact("wrong")).map_err(ctx("write"))?;
        store
            .record_usage(&["wrong"])
            .map_err(ctx("record_usage"))?;
        store
            .record_corrected(&["wrong"])
            .map_err(ctx("record_corrected"))?;
        store
            .decay(90, OffsetDateTime::now_utc())
            .map_err(ctx("decay"))?;
        let fact = store
            .read("wrong")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("wrong"))?;
        assert!((fact.confidence - 0.8).abs() < 0.01);
        assert_eq!(store.feedback("wrong").map(|f| f.corrected), Some(1));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- redact ---------------------------------------------------------

    #[test]
    fn redact_leaves_normal_prose_untouched() {
        let prose = "Der Freigabe-Dialog wartet 250 ms, bevor er Eingaben annimmt.";
        assert_eq!(redact(prose), prose);
    }

    #[test]
    fn redact_catches_openai_style_keys() {
        let text = "geheim: sk-abcdefghijklmnopqrstuvwxyz0123456789";
        assert_eq!(redact(text), "geheim: [redacted]");
    }

    #[test]
    fn redact_catches_github_tokens() {
        let text = "token ghp_ABCDEFGHIJ0123456789klmnopqrst im Log";
        assert_eq!(redact(text), "token [redacted] im Log");
    }

    #[test]
    fn redact_catches_aws_access_keys() {
        let text = "AKIAABCDEFGHIJKLMNOP steht im Klartext";
        assert_eq!(redact(text), "[redacted] steht im Klartext");
    }

    #[test]
    fn redact_catches_slack_tokens() {
        let text = "xoxb-1234567890-abcdefghij";
        assert_eq!(redact(text), "[redacted]");
    }

    #[test]
    fn redact_catches_pem_private_key_blocks() {
        let text = "vorher\n-----BEGIN RSA PRIVATE KEY-----\nMIIBogIBAAKC\n-----END RSA PRIVATE KEY-----\nnachher";
        assert_eq!(redact(text), "vorher\n[redacted]nachher");
    }

    #[test]
    fn redact_catches_bearer_tokens() {
        let text = "Authorization: Bearer abc123.def456-ghi789";
        assert_eq!(redact(text), "Authorization: Bearer [redacted]");
    }

    #[test]
    fn redact_catches_key_value_secrets() {
        assert_eq!(redact("password=hunter2geheim"), "password=[redacted]");
        assert_eq!(redact("api_key=abcdef123456"), "api_key=[redacted]");
        assert_eq!(redact("token = zyxwv98765"), "token = [redacted]");
    }

    #[test]
    fn redact_catches_base64_run_near_keyword() {
        let text = "secret_key: aGVsbG93b3JsZGhlbGxvd29ybGRoZWxsb3dvcmxk value";
        let redacted = redact(text);
        assert!(redacted.contains("[redacted]"));
        assert!(!redacted.contains("aGVsbG93b3JsZGhlbGxvd29ybGRoZWxsb3dvcmxk"));
    }

    #[test]
    fn redact_does_not_touch_long_run_without_keyword_context() {
        let text =
            "Dieser Hash hat viele Zeichen: aGVsbG93b3JsZGhlbGxvd29ybGRoZWxsb3dvcmxk am Ende.";
        assert_eq!(redact(text), text);
    }

    #[test]
    fn redact_catches_url_credentials() {
        assert_eq!(
            redact("db: postgres://admin:s3cr3tPw@db.internal:5432/app ok"),
            "db: postgres://[redacted]@db.internal:5432/app ok"
        );
        assert_eq!(
            redact("https://user:pw@example.com/path?q=1"),
            "https://[redacted]@example.com/path?q=1"
        );
        // Ohne Zugangsdaten bleibt die URL unberührt.
        let plain = "siehe https://example.com/docs und mailto://a@b.de";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn redact_catches_high_entropy_tokens_without_keyword() {
        let secret = "Zk9xQ2vB7nLp4RtYw8Hs3DfGj6McE1aU";
        let text = format!("der Wert {secret} steht hier");
        let redacted = redact(&text);
        assert!(!redacted.contains(secret), "{redacted}");
        assert!(redacted.contains("[redacted]"));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.abcDEF123_-xyz";
        assert_eq!(redact(jwt), "[redacted]");
    }

    #[test]
    fn redact_keeps_hashes_paths_and_identifiers() {
        let sha = "commit 0123456789abcdef0123456789abcdef01234567 fertig";
        assert_eq!(redact(sha), sha);
        let path =
            "harw-runtime/src/memory_wiring.rs und harw_memory::facts::redact_url_credentials";
        assert_eq!(redact(path), path);
    }

    #[test]
    fn redact_is_idempotent() {
        let text = "postgres://u:p@h/db Bearer abc Zk9xQ2vB7nLp4RtYw8Hs3DfGj6McE1aU";
        let once = redact(text);
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn decay_write_raw_redacts_legacy_secrets() -> TestResult {
        let root = tmp_root("decay-redacts");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let fact = sample_fact("legacy");
        store.write(&fact).map_err(ctx("write"))?;
        // Ein vor dem Härten abgelegtes Geheimnis direkt in die Datei legen.
        let path = store.path_for("legacy").map_err(ctx("path"))?;
        let mut stored = store
            .read("legacy")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("legacy"))?;
        stored.body = "DSN postgres://u:topsecret@h/db".to_owned();
        fs::write(&path, to_markdown(&stored, FactTerms::default())).map_err(ctx("plant"))?;
        store
            .decay(90, OffsetDateTime::now_utc() + Duration::days(200))
            .map_err(ctx("decay"))?;
        let after = fs::read_to_string(&path).map_err(ctx("read file"))?;
        assert!(!after.contains("topsecret"), "{after}");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn decay_with_expired_deadline_aborts_without_partial_state() -> TestResult {
        let root = tmp_root("decay-deadline");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        for name in ["one", "two", "three"] {
            store.write(&sample_fact(name)).map_err(ctx("write"))?;
        }
        let paths: Vec<PathBuf> = ["one", "two", "three"]
            .iter()
            .map(|n| store.path_for(n))
            .collect::<Result<_, _>>()
            .map_err(ctx("paths"))?;
        let before: Vec<Vec<u8>> = paths
            .iter()
            .map(fs::read)
            .collect::<Result<_, _>>()
            .map_err(ctx("read before"))?;

        let far = OffsetDateTime::now_utc() + Duration::days(200);
        let expired = Instant::now();
        let result = store.decay_with_deadline(90, far, expired);
        assert!(matches!(result, Err(MemoryError::LockContention { .. })));

        let after: Vec<Vec<u8>> = paths
            .iter()
            .map(fs::read)
            .collect::<Result<_, _>>()
            .map_err(ctx("read after"))?;
        assert_eq!(before, after, "abgelaufene Frist darf nichts ändern");

        // Mit ausreichender Frist läuft derselbe Verfall durch.
        let ok = store
            .decay_with_deadline(90, far, Instant::now() + StdDuration::from_secs(30))
            .map_err(ctx("decay with deadline"))?;
        assert!(ok.is_empty());
        let one = store
            .read("one")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("one"))?;
        assert!((one.confidence - 0.4).abs() < 0.01);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn write_redacts_body_description_and_tags() -> TestResult {
        let root = tmp_root("write-redacts");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("FactStore::open"))?;
        let mut fact = sample_fact("has-secret");
        fact.description = "enthält sk-abcdefghijklmnopqrstuvwxyz".to_owned();
        fact.body = "Bearer supersecrettoken123 im Body".to_owned();
        fact.tags = vec!["AKIAABCDEFGHIJKLMNOP".to_owned()];
        store.write(&fact).map_err(ctx("write"))?;

        let read_back = store
            .read("has-secret")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("has-secret"))?;
        assert!(
            !read_back
                .description
                .contains("sk-abcdefghijklmnopqrstuvwxyz")
        );
        assert!(read_back.body.contains("[redacted]"));
        assert_eq!(read_back.tags[0], "[redacted]");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn default_limits_do_not_restrict_writes() -> TestResult {
        let root = tmp_root("limits-default");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let mut fact = sample_fact("big");
        fact.body = "x".repeat(100_000);
        store.write(&fact).map_err(ctx("write big"))?;
        for i in 0..5 {
            store
                .write(&sample_fact(&format!("f{i}")))
                .map_err(ctx("write"))?;
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn max_body_bytes_rejects_oversized_body_and_writes_nothing() -> TestResult {
        let root = tmp_root("limits-body");
        let store = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open"))?
            .with_limits(FactLimits {
                max_facts: None,
                max_body_bytes: Some(10),
            });
        let mut fact = sample_fact("too-big");
        fact.body = "x".repeat(11);
        let result = store.write(&fact);
        assert!(matches!(
            result,
            Err(MemoryError::LimitExceeded {
                limit: "max_body_bytes",
                max: 10,
                actual: 11
            })
        ));
        assert!(store.read("too-big").map_err(ctx("read"))?.is_none());
        fact.body = "x".repeat(10);
        store.write(&fact).map_err(ctx("exact fit"))?;
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn max_facts_rejects_new_fact_but_allows_update() -> TestResult {
        let root = tmp_root("limits-count");
        let store = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open"))?
            .with_limits(FactLimits {
                max_facts: Some(2),
                max_body_bytes: None,
            });
        store.write(&sample_fact("one")).map_err(ctx("one"))?;
        store.write(&sample_fact("two")).map_err(ctx("two"))?;
        let third = store.write(&sample_fact("three"));
        assert!(matches!(
            third,
            Err(MemoryError::LimitExceeded {
                limit: "max_facts",
                max: 2,
                actual: 3
            })
        ));
        assert!(store.read("three").map_err(ctx("read"))?.is_none());
        // Aktualisierung eines vorhandenen Fakts bleibt bei vollem Store möglich.
        let mut update = sample_fact("one");
        update.body = "neu".to_owned();
        store.write(&update).map_err(ctx("update"))?;
        assert_eq!(store.list().map_err(ctx("list"))?.len(), 2);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- Herkunft ----------------------------------------------------------

    fn project_origin(digit: char) -> TestResult<OriginLabel> {
        crate::project_part::ProjectId::parse(&digit.to_string().repeat(32))
            .map(OriginLabel::Project)
            .map_err(ctx("project id"))
    }

    fn open_global(root: &Path, origin: Option<OriginLabel>) -> TestResult<FactStore> {
        let store = FactStore::open(root, FactScope::Global).map_err(ctx("open"))?;
        Ok(match origin {
            Some(origin) => store.with_origin(origin),
            None => store,
        })
    }

    fn read_fact(store: &FactStore, name: &str) -> TestResult<Fact> {
        store
            .read(name)
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("fact"))
    }

    #[test]
    fn reserved_sources_of_the_caller_are_stripped() -> TestResult {
        let root = tmp_root("origin-strip");
        let store = open_global(&root, None)?;
        let mut fact = sample_fact("forged");
        fact.sources = [
            "project:none",
            "session:01H",
            " project:none",
            "promoted_from:p/f",
            "\nproject:none",
        ]
        .map(str::to_owned)
        .to_vec();
        store.write(&fact).map_err(ctx("write"))?;
        let read = read_fact(&store, "forged")?;
        assert_eq!(read.sources, ["session:01H"]);
        assert_eq!(store.origin_of(&read, |_| false), Origin::Unknown);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn labels_round_trip_and_an_unlabelled_store_adds_none() -> TestResult {
        let root = tmp_root("origin-label");
        let project = project_origin('a')?;
        for (name, origin) in [
            ("general", Some(OriginLabel::General)),
            ("project", Some(project.clone())),
            ("plain", None),
        ] {
            open_global(&root, origin)?
                .write(&sample_fact(name))
                .map_err(ctx("write"))?;
        }
        let store = open_global(&root, None)?;
        let general = read_fact(&store, "general")?;
        assert_eq!(general.sources, ["session:01H", "project:none"]);
        assert_eq!(store.origin_of(&general, |_| false), Origin::General);
        let known = read_fact(&store, "project")?;
        assert_eq!(store.origin_of(&known, |_| false), Origin::from(&project));
        let plain = read_fact(&store, "plain")?;
        assert_eq!(plain.sources, ["session:01H"]);
        assert_eq!(store.origin_of(&plain, |_| false), Origin::Unknown);
        assert_eq!(store.origin_of(&plain, |_| true), Origin::Project(None));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn an_old_unlabelled_fact_never_gains_a_label() -> TestResult {
        let root = tmp_root("origin-old");
        let mut fact = sample_fact("old");
        open_global(&root, None)?
            .write(&fact)
            .map_err(ctx("old write"))?;
        let store = open_global(&root, Some(OriginLabel::General))?;
        store.write(&fact).map_err(ctx("same content"))?;
        assert_eq!(read_fact(&store, "old")?.sources, ["session:01H"]);
        fact.body = "neuer Inhalt".to_owned();
        store.write(&fact).map_err(ctx("new content"))?;
        assert_eq!(read_fact(&store, "old")?.sources, ["session:01H"]);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn labels_survive_confidence_changes_and_decay() -> TestResult {
        let root = tmp_root("origin-confidence");
        open_global(&root, Some(OriginLabel::General))?
            .write(&sample_fact("kept"))
            .map_err(ctx("write"))?;
        // Rückmeldung und Verfall laufen über Stores ohne Herkunft.
        let store = open_global(&root, None)?;
        let mut fact = read_fact(&store, "kept")?;
        fact.confidence = 0.9;
        store.write(&fact).map_err(ctx("bump"))?;
        let bumped = read_fact(&store, "kept")?;
        assert_eq!(bumped.sources, ["session:01H", "project:none"]);
        assert!((bumped.confidence - 0.9).abs() < 0.01);
        store
            .decay(0, OffsetDateTime::now_utc() + Duration::days(1))
            .map_err(ctx("decay"))?;
        let decayed = read_fact(&store, "kept")?;
        assert!((decayed.confidence - 0.45).abs() < 0.01);
        assert_eq!(store.origin_of(&decayed, |_| false), Origin::General);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn content_from_another_origin_loses_label_and_promotion_note() -> TestResult {
        let root = tmp_root("origin-mixed");
        let project = project_origin('a')?;
        let mut fact = sample_fact("mixed");
        fact.sources.push("promoted_from:p/mixed".to_owned());
        let labelled = open_global(&root, Some(project.clone()))?;
        labelled
            .write_with_provenance_and_terms(&fact, &Origin::from(&project), None)
            .map_err(ctx("promote"))?;
        fact.body = "gleiche Herkunft".to_owned();
        labelled.write(&fact).map_err(ctx("same origin"))?;
        let read = read_fact(&labelled, "mixed")?;
        assert!(read.sources.contains(&"promoted_from:p/mixed".to_owned()));
        assert_eq!(labelled.origin_of(&read, |_| false), Origin::from(&project));

        fact.body = "andere Herkunft".to_owned();
        let general = open_global(&root, Some(OriginLabel::General))?;
        general.write(&fact).map_err(ctx("other origin"))?;
        let read = read_fact(&general, "mixed")?;
        assert_eq!(read.sources, ["session:01H"]);
        assert_eq!(general.origin_of(&read, |_| false), Origin::Unknown);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn project_folders_prove_only_their_own_project() -> TestResult {
        let root = tmp_root("origin-project");
        let own = project_origin('a')?;
        let plain = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let labelled = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open labelled"))?
            .with_origin(own.clone());
        let mut fact = sample_fact("repo");
        for (source, expected) in [
            ("project:none".to_owned(), Origin::Unknown),
            (project_origin('b')?.as_source(), Origin::Unknown),
            ("promoted_from:p/f".to_owned(), Origin::Unknown),
            (own.as_source(), Origin::from(&own)),
        ] {
            // Wie eine Datei aus dem Repository, am Store vorbei.
            fact.sources = vec![source];
            let markdown = to_markdown(&fact, FactTerms::default());
            fs::write(root.join("facts/repo.md"), markdown).map_err(ctx("repo file"))?;
            let read = read_fact(&labelled, "repo")?;
            assert_eq!(labelled.origin_of(&read, |_| true), expected);
            assert_eq!(plain.origin_of(&read, |_| true), Origin::Unknown);
        }
        // Ein Projektordner bekommt nie das Label für allgemeines Wissen.
        let general = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open general"))?
            .with_origin(OriginLabel::General);
        general
            .write(&sample_fact("new"))
            .map_err(ctx("write new"))?;
        assert_eq!(read_fact(&general, "new")?.sources, ["session:01H"]);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn line_breaks_in_values_cannot_forge_a_label() -> TestResult {
        let root = tmp_root("origin-newline");
        let store = open_global(&root, None)?;
        for line_break in ["\n", "\r\n", "\r"] {
            let injected = format!("a]{line_break}sources:{line_break}  - project:none");
            let mut fact = sample_fact("inject");
            fact.description = injected.clone();
            fact.sources = vec![format!("session:01{line_break}  - project:none")];
            fact.tags = vec![format!("{injected}{line_break}x: [b")];
            store.write(&fact).map_err(ctx("write"))?;
            let read = read_fact(&store, "inject")?;
            assert_eq!(read.sources.len(), 1, "{:?}", read.sources);
            assert!(!read.sources.iter().any(|source| is_origin_label(source)));
            assert_eq!(store.origin_of(&read, |_| false), Origin::Unknown);
            assert_eq!(read.body, fact.body);
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    // -- sensitivity / valid_until ----------------------------------------

    #[test]
    fn a_file_without_terms_is_unspecified_and_keeps_its_keys() -> TestResult {
        let root = tmp_root("terms-old");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        assert_eq!(store.terms("old").map_err(ctx("missing"))?, None);
        let fact = sample_fact("old");
        let path = store.path_for("old").map_err(ctx("path"))?;
        let old = to_markdown(&fact, FactTerms::default());
        assert!(!old.contains("sensitivity") && !old.contains("valid_until"));
        fs::write(&path, &old).map_err(ctx("plant"))?;
        let terms = store
            .terms("old")
            .map_err(ctx("terms"))?
            .ok_or(TestError::Missing("old"))?;
        assert!(terms.is_default());
        store.write(&fact).map_err(ctx("write"))?;
        let rewritten = fs::read_to_string(&path).map_err(ctx("read file"))?;
        assert!(!rewritten.contains("sensitivity") && !rewritten.contains("valid_until"));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn terms_survive_ordinary_writes_and_decay() -> TestResult {
        let root = tmp_root("terms-kept");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let terms = FactTerms {
            sensitivity: Sensitivity::Sensitive,
            valid_until: Some(OffsetDateTime::now_utc() + Duration::days(400)),
        };
        let mut fact = sample_fact("kept");
        store
            .write_with_terms(&fact, terms)
            .map_err(ctx("write terms"))?;
        assert_eq!(store.terms("kept").map_err(ctx("terms"))?, Some(terms));
        fact.body = "Neuer Text.\n".to_owned();
        store.write(&fact).map_err(ctx("write"))?;
        assert_eq!(store.terms("kept").map_err(ctx("terms"))?, Some(terms));
        store
            .write_with_provenance_and_terms(&fact, &Origin::Unknown, None)
            .map_err(ctx("provenance"))?;
        assert_eq!(store.terms("kept").map_err(ctx("terms"))?, Some(terms));
        store
            .decay(90, OffsetDateTime::now_utc() + Duration::days(200))
            .map_err(ctx("decay"))?;
        assert_eq!(store.terms("kept").map_err(ctx("terms"))?, Some(terms));
        assert!(read_fact(&store, "kept")?.confidence < 0.8);
        store
            .write_with_provenance_and_terms(&sample_fact("copied"), &Origin::Unknown, Some(terms))
            .map_err(ctx("copy"))?;
        assert_eq!(store.terms("copied").map_err(ctx("terms"))?, Some(terms));
        // Nur der ausdrückliche Weg setzt sie zurück.
        store
            .write_with_terms(&fact, FactTerms::default())
            .map_err(ctx("reset"))?;
        assert_eq!(
            store.terms("kept").map_err(ctx("terms"))?,
            Some(FactTerms::default())
        );
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn an_expired_fact_is_reachable_only_by_its_name() -> TestResult {
        let root = tmp_root("terms-expired");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        store.write(&sample_fact("valid")).map_err(ctx("valid"))?;
        let ended = FactTerms {
            sensitivity: Sensitivity::Normal,
            valid_until: Some(OffsetDateTime::now_utc() - Duration::seconds(1)),
        };
        store
            .write_with_terms(&sample_fact("ended"), ended)
            .map_err(ctx("ended"))?;
        let names = |facts: Vec<Fact>| facts.into_iter().map(|fact| fact.name).collect::<Vec<_>>();
        assert_eq!(names(store.list().map_err(ctx("list"))?), ["valid"]);
        assert_eq!(
            names(store.search(&["freigabe"], 10).map_err(ctx("search"))?),
            ["valid"]
        );
        let index = fs::read_to_string(root.join("MEMORY.md")).map_err(ctx("index"))?;
        assert!(index.contains("facts/valid.md") && !index.contains("facts/ended.md"));
        let mounted = |name| store.read_mounted(name, 16 * 1024).map_err(ctx("mounted"));
        assert!(mounted("valid")?.is_some() && mounted("ended")?.is_none());
        for (name, shown) in [("valid", true), ("ended", false)] {
            let path = store.path_for(name).map_err(ctx("path"))?;
            let bytes = fs::read(path).map_err(ctx("bytes"))?;
            let decoded = FactStore::decode_mounted(FactScope::Project, name, &bytes);
            assert_eq!(decoded.is_some(), shown);
        }
        assert_eq!(read_fact(&store, "ended")?.name, "ended");
        assert_eq!(store.terms("ended").map_err(ctx("terms"))?, Some(ended));
        assert!(store.delete("ended").map_err(ctx("delete"))?);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn malformed_terms_are_refused_and_never_reset() -> TestResult {
        let root = tmp_root("terms-malformed");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let fact = sample_fact("broken");
        let path = store.path_for("broken").map_err(ctx("path"))?;
        for line in [
            "sensitivity: secret",
            "sensitivity: [normal]",
            "valid_until: tomorrow",
            "valid_until:",
        ] {
            let text = to_markdown(&fact, FactTerms::default())
                .replace("\ntags:", &format!("\n{line}\ntags:"));
            fs::write(&path, &text).map_err(ctx("plant"))?;
            assert!(matches!(
                store.read("broken"),
                Err(MemoryError::FrontmatterInvalid { .. })
            ));
            assert!(store.terms("broken").is_err() && store.write(&fact).is_err());
            assert!(store.list().map_err(ctx("list"))?.is_empty());
            assert_eq!(fs::read_to_string(&path).map_err(ctx("read file"))?, text);
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn merged_terms_keep_the_stricter_side() {
        use Sensitivity::{Normal, Sensitive, Unspecified};
        let now = OffsetDateTime::now_utc();
        let terms = |sensitivity, valid_until| FactTerms {
            sensitivity,
            valid_until,
        };
        for (left, right, merged) in [
            (Normal, Normal, Normal),
            (Normal, Unspecified, Unspecified),
            (Normal, Sensitive, Sensitive),
            (Unspecified, Sensitive, Sensitive),
        ] {
            let (left, right) = (terms(left, Some(now)), terms(right, None));
            assert_eq!(left.strictest(right), terms(merged, Some(now)));
            assert_eq!(right.strictest(left), terms(merged, Some(now)));
        }
        let later = terms(Normal, Some(now + Duration::days(1)));
        assert_eq!(
            later.strictest(terms(Normal, Some(now))),
            terms(Normal, Some(now))
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn auto_recall_without_confined_open_is_unsupported() -> TestResult {
        let root = tmp_root("no-confined-open");
        let store = FactStore::open(&root, FactScope::Global).map_err(ctx("open"))?;
        assert!(matches!(
            store.auto_recall_facts(FactScope::Global),
            Err(MemoryError::Io { source, .. }) if source.kind() == io::ErrorKind::Unsupported
        ));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn auto_recall_binds_terms_origin_and_revision_to_the_same_record() -> TestResult {
        let root = tmp_root("auto-recall");
        let own = project_origin('a')?;
        let other = project_origin('b')?;
        let store = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open"))?
            .with_origin(own.clone());
        let normal = FactTerms {
            sensitivity: Sensitivity::Normal,
            valid_until: None,
        };
        store.write_with_terms(&sample_fact("one"), normal).map_err(ctx("write"))?;
        let path = store.path_for("one").map_err(ctx("path"))?;
        let original = fs::read_to_string(&path).map_err(ctx("read"))?;
        let recall = || store.auto_recall_facts(FactScope::Project).map_err(ctx("recall"));
        assert!(store.auto_recall_facts(FactScope::Global).is_err());
        let first = recall()?;
        let [(fact, revision)] = first.as_slice() else {
            return Err(TestError::Missing("one eligible fact"));
        };
        assert_eq!(*revision, harw_types::ContentDigest::of(original.as_bytes()));
        let mut future = fact.clone();
        future.updated += Duration::days(1);
        let mut inverted = fact.clone();
        inverted.created = inverted.updated + Duration::seconds(1);
        let expired = FactTerms {
            valid_until: Some(OffsetDateTime::UNIX_EPOCH),
            ..normal
        };
        for changed in [
            original.replace("name: one", "name: two"),
            original.replace("scope: project", "scope: global"),
            original.replace("scope: project\n", ""),
            original.replace("sensitivity: normal", "sensitivity: sensitive"),
            original.replace("sensitivity: normal\n", ""),
            original.replace("sensitivity: normal", "sensitivity: sensitive\nsensitivity: normal"),
            original.replace(&own.as_source(), &other.as_source()),
            original.replace("confidence: 0.80", "confidence: NaN"),
            to_markdown(&future, normal),
            to_markdown(&inverted, normal),
            to_markdown(fact, expired),
            format!("{original}{}", "x".repeat(MAX_RECALL_BYTES)),
        ] {
            assert_ne!(original, changed);
            fs::write(&path, changed).map_err(ctx("mutate"))?;
            assert!(recall()?.is_empty());
        }
        let updated_terms = FactTerms {
            valid_until: Some(OffsetDateTime::now_utc() + Duration::days(1)),
            ..normal
        };
        fs::write(&path, to_markdown(fact, updated_terms)).map_err(ctx("renew terms"))?;
        let later = recall()?;
        let [(same, new_revision)] = later.as_slice() else {
            return Err(TestError::Missing("renewed fact"));
        };
        assert_eq!(fact, same);
        assert_ne!(revision, new_revision);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rank_recall_keeps_selected_revisions_and_never_rereads_or_writes_usage() -> TestResult {
        let root = tmp_root("rank-recall");
        let store = FactStore::open(&root, FactScope::Global).map_err(ctx("open"))?;
        let normal = FactTerms {
            sensitivity: Sensitivity::Normal,
            valid_until: None,
        };
        for name in ["needle", "other", "private"] {
            let mut fact = sample_fact(name);
            fact.scope = FactScope::Global;
            fact.body = "needle".to_owned();
            if name == "private" {
                store.write(&fact).map_err(ctx("unclassified"))?;
            } else {
                store.write_with_terms(&fact, normal).map_err(ctx("write"))?;
            }
        }
        assert_eq!(store.search(&["needle"], 10).map_err(ctx("explicit"))?.len(), 3);
        let selected = store.auto_recall_facts(FactScope::Global).map_err(ctx("snapshot"))?;
        assert_eq!(selected.len(), 2);
        let winner = selected.iter().find(|(fact, _)| fact.name == "needle")
            .ok_or(TestError::Missing("eligible winner"))?.clone();
        assert!(store.usage("needle").is_none());
        fs::remove_dir_all(&root).map_err(ctx("remove store"))?;
        assert!(FactStore::rank_recall(selected.clone(), &["needle"], 0).is_empty());
        assert!(FactStore::rank_recall(selected.clone(), &["absent"], 10).is_empty());
        assert_eq!(FactStore::rank_recall(selected, &["NEEDLE"], 1), vec![winner]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn auto_recall_refuses_hardlinks_and_swapped_facts_directory() -> TestResult {
        let root = tmp_root("recall-links");
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        store.write_with_terms(
            &sample_fact("one"),
            FactTerms { sensitivity: Sensitivity::Normal, valid_until: None },
        ).map_err(ctx("write"))?;
        let path = store.path_for("one").map_err(ctx("path"))?;
        fs::hard_link(&path, root.join("alias")).map_err(ctx("link"))?;
        assert!(store.auto_recall_facts(FactScope::Project).is_err());
        fs::remove_file(root.join("alias")).map_err(ctx("unlink"))?;
        fs::rename(root.join("facts"), root.join("redirect")).map_err(ctx("rename"))?;
        std::os::unix::fs::symlink("redirect", root.join("facts")).map_err(ctx("redirect"))?;
        assert!(store.auto_recall_facts(FactScope::Project).is_err());
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn mounted_native_recall_uses_one_exact_normal_origin_snapshot() -> TestResult {
        let root = tmp_root("mounted-native-recall");
        let origin = project_origin('a')?;
        let other = project_origin('b')?;
        let store = FactStore::open(&root, FactScope::Project)
            .map_err(ctx("open"))?
            .with_origin(origin.clone());
        let mut fact = sample_fact("one");
        fact.scope = FactScope::Project;
        store
            .write_with_terms(
                &fact,
                FactTerms {
                    sensitivity: Sensitivity::Normal,
                    valid_until: None,
                },
            )
            .map_err(ctx("write normal"))?;
        let now = OffsetDateTime::now_utc();
        let bytes = fs::read(store.path_for("one").map_err(ctx("path"))?).map_err(ctx("file"))?;
        let snapshot = FactStore::decode_mounted_native_recall("one", &bytes, &origin, now)
            .ok_or(TestError::Missing("native snapshot"))?;
        assert_eq!(snapshot.digest(), harw_types::ContentDigest::of(&bytes));
        assert_eq!(snapshot.fact().name, "one");
        assert!(FactStore::decode_mounted_native_recall("one", &bytes, &other, now).is_none());
        assert!(FactStore::decode_mounted_native_recall("two", &bytes, &origin, now).is_none());
        assert!(
            FactStore::decode_mounted_native_recall("one", &bytes, &OriginLabel::General, now)
                .is_none()
        );
        let sensitive = to_markdown(
            &fact,
            FactTerms {
                sensitivity: Sensitivity::Sensitive,
                valid_until: None,
            },
        );
        assert!(
            FactStore::decode_mounted_native_recall("one", sensitive.as_bytes(), &origin, now)
                .is_none()
        );
        let original = String::from_utf8(bytes.clone()).map_err(ctx("utf8"))?;
        for changed in [
            original.replace("sensitivity: normal", "sensitivity: sensitive"),
            original.replace("sensitivity: normal", "sensitivity: unspecified"),
            original.replace("scope: project", "scope: global"),
            original.replace("scope: project\n", ""),
            original.replace(
                "sensitivity: normal",
                "sensitivity: sensitive\nsensitivity: normal",
            ),
            original.replace(&origin.as_source(), &other.as_source()),
        ] {
            assert_ne!(original, changed);
            assert!(
                FactStore::decode_mounted_native_recall("one", changed.as_bytes(), &origin, now)
                    .is_none()
            );
        }
        let expired = original.replace(
            "sensitivity: normal",
            &format!("sensitivity: normal\nvalid_until: {}", format_rfc3339(now)),
        );
        assert!(
            FactStore::decode_mounted_native_recall("one", expired.as_bytes(), &origin, now)
                .is_none()
        );
        let mut changed = bytes.clone();
        changed.extend_from_slice(b"\nchanged\n");
        let newer = FactStore::decode_mounted_native_recall("one", &changed, &origin, now)
            .ok_or(TestError::Missing("changed snapshot"))?;
        assert_ne!(newer.digest(), snapshot.digest());
        assert!(
            FactStore::decode_mounted_native_recall(
                "one",
                &vec![b'x'; 16 * 1024 + 1],
                &origin,
                now
            )
            .is_none()
        );
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn only_a_normal_and_valid_fact_is_recalled_automatically() {
        let now = OffsetDateTime::now_utc();
        for (sensitivity, recalled) in [
            (Sensitivity::Unspecified, false),
            (Sensitivity::Normal, true),
            (Sensitivity::Sensitive, false),
        ] {
            let mut terms = FactTerms {
                sensitivity,
                valid_until: None,
            };
            assert_eq!(terms.auto_recall(now), recalled);
            let parsed = sensitivity.as_str().parse::<Sensitivity>();
            assert_eq!(parsed.ok(), Some(sensitivity));
            terms.valid_until = Some(now);
            assert!(terms.expired(now) && !terms.auto_recall(now));
        }
    }
}
